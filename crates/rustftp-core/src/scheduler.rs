use crate::accel::ShellAccel;
use crate::error::{Error, Result};
use crate::path::{
    file_name_remote, join_remote, normalize_remote, sanitize_component, sanitize_rel_path,
    TargetOs,
};
use crate::resume::{
    cleanup_part_files, finalize_part_file, init_part_file_on_disk, inspect_or_plan_resume,
    read_at_exact, save_manifest, write_all_at, ResumeManifest,
};
use crate::ssh::{ConnectionPool, SftpWorker};
use crate::types::{
    AppSettings, AuthCredentials, ConflictPolicy, ConnectionProfile, EngineSnapshot, FolderStats,
    JobId, JobSnapshot, JobStatus, RemoteEntry, TransferDirection,
};
use futures::stream::{FuturesUnordered, StreamExt};
use parking_lot::{Mutex, RwLock};
use russh_sftp::protocol::StatusCode;
use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tracing::{debug, warn};
use walkdir::WalkDir;

const CTRL_RUNNING: u8 = 0;
const CTRL_PAUSED: u8 = 1;
const CTRL_CANCELLED: u8 = 2;

/// Descriptor for an item to transfer (file or folder).
#[derive(Debug, Clone)]
pub struct TransferRequest {
    pub name: String,
    pub is_dir: bool,
    pub direction: TransferDirection,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub policy: ConflictPolicy,
    /// When true, automatically sanitize destination path components that are illegal for the
    /// target OS (e.g., `:` or `?` on Windows).
    pub sanitize_filenames: bool,
    /// Optional pre-scanned entries (from conflict check) to avoid scanning twice.
    pub prescanned_remote: Option<Vec<RemoteEntry>>,
}

/// Result of a fast pre-transfer conflict and filename-validity check.
#[derive(Debug, Clone, Default)]
pub struct ConflictCheckResult {
    pub collisions: Vec<String>,
    /// `(original_rel_path, sanitized_rel_path)` pairs for names containing illegal OS characters.
    pub invalid_names: Vec<(String, String)>,
    pub prescanned: Vec<(String, Vec<RemoteEntry>)>,
}

struct DownloadFileState {
    remote_path: String,
    final_path: PathBuf,
    part_path: PathBuf,
    state_path: PathBuf,
    file_handle: Mutex<Option<Arc<File>>>,
    manifest: Mutex<ResumeManifest>,
    initialized: AtomicBool,
    finalized: AtomicBool,
}

impl DownloadFileState {
    fn open_or_get_file(&self) -> Result<Arc<File>> {
        let mut guard = self.file_handle.lock();
        if let Some(f) = guard.as_ref() {
            return Ok(f.clone());
        }
        let f = if self.initialized.load(Ordering::Acquire) && self.part_path.is_file() {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.part_path)?
        } else {
            let manifest = self.manifest.lock().clone();
            let created = init_part_file_on_disk(
                &self.final_path,
                &self.part_path,
                &self.state_path,
                &manifest,
            )?;
            self.initialized.store(true, Ordering::Release);
            created
        };
        let arc = Arc::new(f);
        *guard = Some(arc.clone());
        Ok(arc)
    }

    fn close_file(&self) {
        *self.file_handle.lock() = None;
    }
}

struct UploadFileState {
    local_path: PathBuf,
    remote_path: String,
    total_size: u64,
    total_chunks: usize,
    completed_chunks: AtomicUsize,
    prepared: AtomicBool,
}

enum WorkItem {
    DownloadChunk {
        job_id: JobId,
        file: Arc<DownloadFileState>,
        chunk_idx: usize,
        offset: u64,
        len: u64,
        retries: u8,
    },
    UploadChunk {
        job_id: JobId,
        file: Arc<UploadFileState>,
        chunk_idx: usize,
        offset: u64,
        len: u64,
        retries: u8,
    },
}

impl WorkItem {
    fn job_id(&self) -> JobId {
        match self {
            WorkItem::DownloadChunk { job_id, .. } => *job_id,
            WorkItem::UploadChunk { job_id, .. } => *job_id,
        }
    }
}

struct SpeedTracker {
    samples: VecDeque<(Instant, u64)>,
    window: Duration,
    last_speed_bps: f64,
}

impl SpeedTracker {
    fn new(window_secs: u64) -> Self {
        Self {
            samples: VecDeque::with_capacity(64),
            window: Duration::from_secs(window_secs),
            last_speed_bps: 0.0,
        }
    }

    fn update(&mut self, completed_bytes: u64) -> f64 {
        let now = Instant::now();
        // Throttle sampling slightly so 120ms UI polls don't bloat the deque.
        let should_push = self
            .samples
            .back()
            .map(|&(t, _)| now.duration_since(t) >= Duration::from_millis(100))
            .unwrap_or(true);
        if should_push {
            self.samples.push_back((now, completed_bytes));
        }
        while self.samples.len() > 2 {
            if let Some(&(t, _)) = self.samples.front() {
                if now.duration_since(t) > self.window {
                    self.samples.pop_front();
                } else {
                    break;
                }
            }
        }
        if let (Some(&(t0, b0)), Some(&(t1, b1))) = (self.samples.front(), self.samples.back()) {
            let dt = t1.duration_since(t0).as_secs_f64();
            if dt >= 0.25 {
                let speed = (b1.saturating_sub(b0) as f64) / dt;
                self.last_speed_bps = speed;
                return speed;
            }
        }
        self.last_speed_bps
    }

    fn reset(&mut self) {
        self.samples.clear();
        self.last_speed_bps = 0.0;
    }
}

struct JobState {
    id: JobId,
    name: String,
    direction: TransferDirection,
    is_dir: bool,
    remote_path: String,
    local_path: PathBuf,
    policy: ConflictPolicy,
    sanitize_filenames: bool,
    status: Mutex<JobStatus>,
    control: AtomicU8,
    total_bytes: AtomicU64,
    completed_bytes: AtomicU64,
    total_files: AtomicU64,
    completed_files: AtomicU64,
    skipped_files: AtomicU64,
    active_slots: AtomicUsize,
    pending_chunks: AtomicUsize,
    discovery_done: AtomicBool,
    download_files: Mutex<Vec<Arc<DownloadFileState>>>,
    upload_files: Mutex<Vec<Arc<UploadFileState>>>,
    pending_dirs: Mutex<Vec<PathBuf>>,
    pending_zero_files: Mutex<Vec<PathBuf>>,
    speed: Mutex<SpeedTracker>,
}

impl JobState {
    fn materialize_deferred_fs(&self) {
        let dirs: Vec<PathBuf> = self.pending_dirs.lock().drain(..).collect();
        for d in dirs {
            let _ = fs::create_dir_all(&d);
        }
        let zeros: Vec<PathBuf> = self.pending_zero_files.lock().drain(..).collect();
        for f in zeros {
            if let Some(parent) = f.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if File::create(&f).is_ok() {
                self.completed_files.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    fn is_cancelled(&self) -> bool {
        self.control.load(Ordering::Acquire) == CTRL_CANCELLED
    }

    fn is_stopped(&self) -> bool {
        self.control.load(Ordering::Acquire) != CTRL_RUNNING
    }

    fn snapshot(&self) -> JobSnapshot {
        let status = self.status.lock().clone();
        let total = self.total_bytes.load(Ordering::Relaxed);
        let done = self.completed_bytes.load(Ordering::Relaxed).min(total.max(self.completed_bytes.load(Ordering::Relaxed)));
        let speed_bps = if matches!(status, JobStatus::Running) {
            self.speed.lock().update(done)
        } else {
            0.0
        };
        let remaining = total.saturating_sub(done);
        let eta_seconds = if matches!(status, JobStatus::Running) && speed_bps > 1.0 && remaining > 0 {
            Some(remaining as f64 / speed_bps)
        } else if matches!(status, JobStatus::Complete) {
            Some(0.0)
        } else {
            None
        };
        let percent = match status {
            JobStatus::Complete => 100.0,
            _ if total > 0 => ((done as f64 / total as f64) * 100.0).min(99.9) as f32,
            _ => 0.0,
        };
        JobSnapshot {
            id: self.id,
            name: self.name.clone(),
            direction: self.direction,
            is_dir: self.is_dir,
            remote_path: self.remote_path.clone(),
            local_path: self.local_path.clone(),
            policy: self.policy,
            status,
            total_bytes: total,
            completed_bytes: done,
            total_files: self.total_files.load(Ordering::Relaxed),
            completed_files: self.completed_files.load(Ordering::Relaxed),
            skipped_files: self.skipped_files.load(Ordering::Relaxed),
            active_slots: self.active_slots.load(Ordering::Relaxed),
            speed_bps,
            eta_seconds,
            percent,
        }
    }
}

/// High-throughput unified N-slot work-stealing SFTP/SSH transfer engine.
/// Can be embedded in a GUI, driven from a CLI, or used as a library component.
pub struct TransferEngine {
    rt_handle: tokio::runtime::Handle,
    pool: Arc<ConnectionPool>,
    accel: ShellAccel,
    settings: Arc<RwLock<AppSettings>>,
    jobs: Arc<Mutex<Vec<Arc<JobState>>>>,
    queue: Arc<Mutex<VecDeque<WorkItem>>>,
    queue_notify: Arc<Notify>,
    next_job_id: AtomicU64,
    shutdown: Arc<AtomicBool>,
    global_dl_bytes: AtomicU64,
    global_ul_bytes: AtomicU64,
    global_dl_speed: Mutex<SpeedTracker>,
    global_ul_speed: Mutex<SpeedTracker>,
}

impl TransferEngine {
    /// Connect to an SFTP server, probe SSH shell acceleration, and spin up the persistent
    /// N-slot work-stealing worker pool.
    pub async fn connect(
        profile: ConnectionProfile,
        creds: AuthCredentials,
        mut settings: AppSettings,
        trust_any_host_key: bool,
    ) -> Result<Arc<Self>> {
        settings.clamp();
        let pool = Arc::new(
            ConnectionPool::connect(profile, creds, settings.max_slots, trust_any_host_key).await?,
        );
        let accel = if settings.ssh_acceleration {
            ShellAccel::probe(&pool.control()).await
        } else {
            ShellAccel::disabled()
        };

        let rt_handle = tokio::runtime::Handle::current();
        let engine = Arc::new(Self {
            rt_handle: rt_handle.clone(),
            pool,
            accel,
            settings: Arc::new(RwLock::new(settings.clone())),
            jobs: Arc::new(Mutex::new(Vec::new())),
            queue: Arc::new(Mutex::new(VecDeque::new())),
            queue_notify: Arc::new(Notify::new()),
            next_job_id: AtomicU64::new(1),
            shutdown: Arc::new(AtomicBool::new(false)),
            global_dl_bytes: AtomicU64::new(0),
            global_ul_bytes: AtomicU64::new(0),
            global_dl_speed: Mutex::new(SpeedTracker::new(5)),
            global_ul_speed: Mutex::new(SpeedTracker::new(5)),
        });

        for slot_id in 0..settings.max_slots {
            let eng = engine.clone();
            rt_handle.spawn(async move {
                eng.worker_loop(slot_id).await;
            });
        }

        Ok(engine)
    }

    pub fn profile(&self) -> &ConnectionProfile {
        self.pool.profile()
    }

    pub fn ssh_accel_active(&self) -> bool {
        self.accel.enabled
    }

    pub fn update_settings(&self, mut new_settings: AppSettings) {
        new_settings.clamp();
        *self.settings.write() = new_settings;
    }

    pub fn settings(&self) -> AppSettings {
        self.settings.read().clone()
    }

    // ---- Remote filesystem operations (run on dedicated control connection) ----

    pub async fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>> {
        self.pool.control().list_dir(remote_dir).await
    }

    pub async fn stat(&self, remote_path: &str) -> Result<RemoteEntry> {
        let norm = normalize_remote(remote_path);
        let attrs = self.pool.control().stat(&norm).await?;
        Ok(RemoteEntry {
            name: file_name_remote(&norm),
            path: norm,
            rel_path: String::new(),
            is_dir: attrs.is_dir(),
            size: attrs.size.unwrap_or(0),
            mtime: attrs.mtime.map(|m| m as i64),
        })
    }

    pub async fn mkdir(&self, remote_path: &str) -> Result<()> {
        self.pool.control().mkdir(remote_path).await
    }

    pub async fn rename(&self, old_path: &str, new_path: &str) -> Result<()> {
        self.pool.control().rename(old_path, new_path).await
    }

    pub async fn delete_paths(&self, remote_paths: &[String]) -> Result<()> {
        self.accel
            .fast_delete(&self.pool.control(), remote_paths)
            .await
    }

    pub async fn folder_stats(&self, remote_dir: &str) -> Result<FolderStats> {
        self.accel
            .folder_stats(&self.pool.control(), remote_dir)
            .await
    }

    /// Fast conflict pre-check: uses SSH `find` acceleration when available, runs folder scans
    /// concurrently, and returns the scanned entries so `enqueue` can reuse them without re-scanning.
    pub async fn check_conflicts(
        &self,
        direction: TransferDirection,
        items: &[(String, bool)], // (name, is_dir)
        local_base: &Path,
        remote_base: &str,
    ) -> Result<ConflictCheckResult> {
        let mut result = ConflictCheckResult::default();
        let control = self.pool.control();

        match direction {
            TransferDirection::Download => {
                let target_os = TargetOs::local();
                // Scan all selected remote directories concurrently (using SSH accel if available).
                let dir_futs = items
                    .iter()
                    .filter(|(_, is_dir)| *is_dir)
                    .map(|(name, _)| {
                        let remote_target = join_remote(remote_base, name);
                        let w = control.clone();
                        let accel = self.accel.clone();
                        let name = name.clone();
                        async move {
                            let entries = accel.fast_scan(&w, &remote_target).await?;
                            Ok::<_, Error>((name, entries))
                        }
                    });
                let scanned_dirs = futures::future::try_join_all(dir_futs).await?;

                for (name, entries) in scanned_dirs {
                    let (sanitized_top, top_changed) = sanitize_component(&name, target_os);
                    if top_changed {
                        result.invalid_names.push((name.clone(), sanitized_top.clone()));
                    }
                    let local_target = local_base.join(&sanitized_top);
                    for entry in &entries {
                        let (sanitized_rel, rel_changed) =
                            sanitize_rel_path(&entry.rel_path, target_os);
                        if rel_changed {
                            result.invalid_names.push((
                                format!("{name}/{}", entry.rel_path),
                                format!("{sanitized_top}/{sanitized_rel}"),
                            ));
                        }
                        if !entry.is_dir && local_target.is_dir() {
                            let rel_os =
                                sanitized_rel.replace('/', std::path::MAIN_SEPARATOR_STR);
                            if local_target.join(&rel_os).is_file() {
                                result
                                    .collisions
                                    .push(format!("{sanitized_top}/{sanitized_rel}"));
                            }
                        }
                    }
                    result.prescanned.push((name, entries));
                }

                // Individual files: validate for local OS and check local existence.
                for (name, _is_dir) in items.iter().filter(|(_, d)| !*d) {
                    let (sanitized_name, changed) = sanitize_component(name, target_os);
                    if changed {
                        result
                            .invalid_names
                            .push((name.clone(), sanitized_name.clone()));
                    }
                    if local_base.join(&sanitized_name).is_file() {
                        result.collisions.push(sanitized_name);
                    }
                }
            }
            TransferDirection::Upload => {
                // List remote_base ONCE (not once per file!).
                let remote_top = control.list_dir(remote_base).await?;
                for (name, is_dir) in items {
                    let (sanitized_top, top_changed) = sanitize_component(name, TargetOs::Posix);
                    if top_changed {
                        result
                            .invalid_names
                            .push((name.clone(), sanitized_top.clone()));
                    }
                    let local_target = local_base.join(name);
                    if *is_dir {
                        let existing_set: std::collections::HashSet<String> = if let Some(
                            existing_dir,
                        ) =
                            remote_top.iter().find(|e| e.name == sanitized_top && e.is_dir)
                        {
                            self.accel
                                .fast_scan(&control, &existing_dir.path)
                                .await?
                                .into_iter()
                                .filter(|e| !e.is_dir)
                                .map(|e| e.rel_path)
                                .collect()
                        } else {
                            std::collections::HashSet::new()
                        };
                        for entry in WalkDir::new(&local_target)
                            .follow_links(false)
                            .into_iter()
                            .filter_map(|e| e.ok())
                        {
                            if let Ok(rel) = entry.path().strip_prefix(&local_target) {
                                if rel.as_os_str().is_empty() {
                                    continue;
                                }
                                let rel_posix = rel.to_string_lossy().replace('\\', "/");
                                let (sanitized_rel, rel_changed) =
                                    sanitize_rel_path(&rel_posix, TargetOs::Posix);
                                if rel_changed {
                                    result.invalid_names.push((
                                        format!("{name}/{rel_posix}"),
                                        format!("{sanitized_top}/{sanitized_rel}"),
                                    ));
                                }
                                if entry.file_type().is_file()
                                    && existing_set.contains(&sanitized_rel)
                                {
                                    result
                                        .collisions
                                        .push(format!("{sanitized_top}/{sanitized_rel}"));
                                }
                            }
                        }
                    } else if remote_top
                        .iter()
                        .any(|e| e.name == sanitized_top && !e.is_dir)
                    {
                        result.collisions.push(sanitized_top);
                    }
                }
            }
        }

        Ok(result)
    }

    // ---- Job Queue Management ----

    /// Enqueue a transfer job. Discovery runs asynchronously and feeds chunks directly into
    /// the unified work-stealing queue so slots start pulling bytes immediately.
    pub fn enqueue(self: &Arc<Self>, req: TransferRequest) -> JobId {
        let id = self.next_job_id.fetch_add(1, Ordering::Relaxed);
        let job = Arc::new(JobState {
            id,
            name: req.name.clone(),
            direction: req.direction,
            is_dir: req.is_dir,
            remote_path: normalize_remote(&req.remote_path),
            local_path: req.local_path.clone(),
            policy: req.policy,
            sanitize_filenames: req.sanitize_filenames,
            status: Mutex::new(JobStatus::Scanning),
            control: AtomicU8::new(CTRL_RUNNING),
            total_bytes: AtomicU64::new(0),
            completed_bytes: AtomicU64::new(0),
            total_files: AtomicU64::new(0),
            completed_files: AtomicU64::new(0),
            skipped_files: AtomicU64::new(0),
            active_slots: AtomicUsize::new(0),
            pending_chunks: AtomicUsize::new(0),
            discovery_done: AtomicBool::new(false),
            download_files: Mutex::new(Vec::new()),
            upload_files: Mutex::new(Vec::new()),
            pending_dirs: Mutex::new(Vec::new()),
            pending_zero_files: Mutex::new(Vec::new()),
            speed: Mutex::new(SpeedTracker::new(5)),
        });

        self.jobs.lock().push(job.clone());

        let eng = self.clone();
        self.rt_handle.spawn(async move {
            if let Err(e) = eng.discover_and_schedule(job.clone(), req).await {
                if !job.is_cancelled() {
                    *job.status.lock() = JobStatus::Failed(e.to_string());
                }
            }
            // Wake workers in case they were waiting for this job's discovery to finish.
            eng.queue_notify.notify_waiters();
        });

        id
    }

    pub fn pause_job(&self, id: JobId) {
        let Some(job) = self.find_job(id) else {
            return;
        };
        let status = job.status.lock().clone();
        if status.is_terminal() || matches!(status, JobStatus::Paused) {
            return;
        }
        job.control.store(CTRL_PAUSED, Ordering::Release);
        *job.status.lock() = JobStatus::Paused;
        // Remove queued items for this job so slots don't waste cycles skipping them.
        let mut q = self.queue.lock();
        let before = q.len();
        q.retain(|item| item.job_id() != id);
        let removed = before - q.len();
        job.pending_chunks.fetch_sub(removed, Ordering::AcqRel);
        job.speed.lock().reset();
    }

    pub fn resume_job(self: &Arc<Self>, id: JobId) {
        let Some(job) = self.find_job(id) else {
            return;
        };
        let status = job.status.lock().clone();
        if !matches!(
            status,
            JobStatus::Paused | JobStatus::Cancelled | JobStatus::Failed(_)
        ) {
            return;
        }
        job.control.store(CTRL_RUNNING, Ordering::Release);
        job.speed.lock().reset();

        if !job.discovery_done.load(Ordering::Acquire) {
            // Re-run discovery from scratch if stopped before discovery completed.
            *job.status.lock() = JobStatus::Scanning;
            let req = TransferRequest {
                name: job.name.clone(),
                is_dir: job.is_dir,
                direction: job.direction,
                remote_path: job.remote_path.clone(),
                local_path: job.local_path.clone(),
                policy: job.policy,
                sanitize_filenames: job.sanitize_filenames,
                prescanned_remote: None,
            };
            let eng = self.clone();
            self.rt_handle.spawn(async move {
                if let Err(e) = eng.discover_and_schedule(job.clone(), req).await {
                    if !job.is_cancelled() {
                        *job.status.lock() = JobStatus::Failed(e.to_string());
                    }
                }
            });
            return;
        }

        // Re-enqueue only incomplete chunks from each file's ResumeManifest!
        let added: usize;
        match job.direction {
            TransferDirection::Download => {
                let files = job.download_files.lock().clone();
                let mut completed_sum = 0u64;
                let mut items = Vec::new();
                for f in files {
                    if f.finalized.load(Ordering::Acquire) {
                        completed_sum += f.manifest.lock().total_size;
                        continue;
                    }
                    let manifest = f.manifest.lock();
                    completed_sum += manifest.completed_bytes();
                    for (chunk_idx, offset, len) in manifest.pending_chunks() {
                        items.push(WorkItem::DownloadChunk {
                            job_id: id,
                            file: f.clone(),
                            chunk_idx,
                            offset,
                            len,
                            retries: 0,
                        });
                    }
                }
                job.completed_bytes.store(completed_sum, Ordering::Release);
                added = items.len();
                if added > 0 {
                    job.pending_chunks.store(added, Ordering::Release);
                    let mut q = self.queue.lock();
                    q.extend(items);
                    drop(q);
                    *job.status.lock() = JobStatus::Running;
                    self.queue_notify.notify_waiters();
                } else {
                    *job.status.lock() = JobStatus::Complete;
                }
            }
            TransferDirection::Upload => {
                let files = job.upload_files.lock().clone();
                let chunk_size = self.settings.read().chunk_size_mb * 1024 * 1024;
                let multipart = self.settings.read().multipart_upload;
                let mut items = Vec::new();
                for f in files {
                    if f.completed_chunks.load(Ordering::Acquire) >= f.total_chunks {
                        continue;
                    }
                    f.completed_chunks.store(0, Ordering::Release);
                    f.prepared.store(false, Ordering::Release);
                    if multipart && f.total_chunks > 1 {
                        for idx in 0..f.total_chunks {
                            let offset = (idx as u64) * chunk_size;
                            let len = chunk_size.min(f.total_size.saturating_sub(offset));
                            items.push(WorkItem::UploadChunk {
                                job_id: id,
                                file: f.clone(),
                                chunk_idx: idx,
                                offset,
                                len,
                                retries: 0,
                            });
                        }
                    } else {
                        items.push(WorkItem::UploadChunk {
                            job_id: id,
                            file: f.clone(),
                            chunk_idx: 0,
                            offset: 0,
                            len: f.total_size,
                            retries: 0,
                        });
                    }
                }
                added = items.len();
                if added > 0 {
                    job.pending_chunks.store(added, Ordering::Release);
                    let mut q = self.queue.lock();
                    q.extend(items);
                    drop(q);
                    *job.status.lock() = JobStatus::Running;
                    self.queue_notify.notify_waiters();
                } else {
                    *job.status.lock() = JobStatus::Complete;
                }
            }
        }
        debug!("Resumed job {id} with {added} pending chunk(s)");
    }

    pub fn cancel_job(&self, id: JobId) {
        let Some(job) = self.find_job(id) else {
            return;
        };
        job.control.store(CTRL_CANCELLED, Ordering::Release);
        *job.status.lock() = JobStatus::Cancelled;
        let mut q = self.queue.lock();
        q.retain(|item| item.job_id() != id);
        drop(q);
        job.pending_chunks.store(0, Ordering::Release);
        job.speed.lock().reset();
        // Close open handles and clean up partial files for incomplete downloads.
        let files = job.download_files.lock().clone();
        for f in files {
            f.close_file();
            if f.initialized.load(Ordering::Acquire) && !f.finalized.load(Ordering::Acquire) {
                cleanup_part_files(&f.final_path);
            }
        }
        job.pending_dirs.lock().clear();
        job.pending_zero_files.lock().clear();
    }

    pub fn cancel_all(&self) {
        let ids: Vec<JobId> = self.jobs.lock().iter().map(|j| j.id).collect();
        for id in ids {
            let status = self.find_job(id).map(|j| j.status.lock().clone());
            if let Some(s) = status {
                if !s.is_terminal() {
                    self.cancel_job(id);
                }
            }
        }
    }

    pub fn remove_job(&self, id: JobId) {
        self.cancel_job(id);
        self.jobs.lock().retain(|j| j.id != id);
    }

    pub fn clear_by_status<F>(&self, pred: F)
    where
        F: Fn(&JobStatus) -> bool,
    {
        let mut jobs = self.jobs.lock();
        jobs.retain(|j| !pred(&j.status.lock()));
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        let jobs_vec: Vec<JobSnapshot> = self.jobs.lock().iter().map(|j| j.snapshot()).collect();
        let mut active_slots = 0usize;
        let mut any_dl_active = false;
        let mut any_ul_active = false;
        let mut queue_completed_bytes = 0u64;
        let mut queue_total_bytes = 0u64;

        for j in &jobs_vec {
            if matches!(j.status, JobStatus::Running) {
                active_slots += j.active_slots;
                match j.direction {
                    TransferDirection::Download => any_dl_active = true,
                    TransferDirection::Upload => any_ul_active = true,
                }
            }
            if !matches!(j.status, JobStatus::Cancelled | JobStatus::Failed(_)) {
                queue_completed_bytes += j.completed_bytes.min(j.total_bytes.max(j.completed_bytes));
                queue_total_bytes += j.total_bytes;
            }
        }

        let dl_bps = if any_dl_active {
            self.global_dl_speed
                .lock()
                .update(self.global_dl_bytes.load(Ordering::Relaxed))
        } else {
            self.global_dl_speed.lock().reset();
            0.0
        };
        let ul_bps = if any_ul_active {
            self.global_ul_speed
                .lock()
                .update(self.global_ul_bytes.load(Ordering::Relaxed))
        } else {
            self.global_ul_speed.lock().reset();
            0.0
        };

        let total_bps = dl_bps + ul_bps;
        let remaining = queue_total_bytes.saturating_sub(queue_completed_bytes);
        let queue_eta_seconds = if (any_dl_active || any_ul_active) && total_bps > 1.0 && remaining > 0 {
            Some(remaining as f64 / total_bps)
        } else if queue_total_bytes > 0 && remaining == 0 && !any_dl_active && !any_ul_active {
            Some(0.0)
        } else {
            None
        };

        EngineSnapshot {
            jobs: jobs_vec,
            total_download_bps: dl_bps,
            total_upload_bps: ul_bps,
            queue_completed_bytes,
            queue_total_bytes,
            queue_eta_seconds,
            active_slots,
            max_slots: self.settings.read().max_slots,
            ssh_accel_active: self.accel.enabled,
        }
    }

    /// Wait until all currently queued/running jobs reach a terminal or paused state (useful for CLI).
    pub async fn wait_all(&self) {
        loop {
            let any_active = self
                .jobs
                .lock()
                .iter()
                .any(|j| j.status.lock().is_active());
            if !any_active {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.cancel_all();
        self.queue_notify.notify_waiters();
        self.pool.close_idle();
    }

    fn find_job(&self, id: JobId) -> Option<Arc<JobState>> {
        self.jobs.lock().iter().find(|j| j.id == id).cloned()
    }

    // ---- Discovery & Scheduling ----

    async fn discover_and_schedule(&self, job: Arc<JobState>, req: TransferRequest) -> Result<()> {
        let settings = self.settings.read().clone();
        let threshold_bytes = settings.multipart_threshold_mb * 1024 * 1024;
        let chunk_bytes = settings.chunk_size_mb * 1024 * 1024;

        match req.direction {
            TransferDirection::Download => {
                let target_os = TargetOs::local();
                let mut local_root = req.local_path.clone();
                if let Some(leaf) = local_root.file_name().and_then(|s| s.to_str()) {
                    let (clean_leaf, changed) = sanitize_component(leaf, target_os);
                    if changed {
                        if req.sanitize_filenames {
                            local_root = local_root.with_file_name(clean_leaf);
                        } else {
                            return Err(Error::InvalidPath(format!(
                                "Filename contains illegal characters for this OS: '{leaf}'"
                            )));
                        }
                    }
                }

                let mut deferred_dirs = Vec::new();
                let mut entries: Vec<(RemoteEntry, PathBuf)> = if req.is_dir {
                    // Defer creating local folders until a worker actually starts this job.
                    deferred_dirs.push(local_root.clone());
                    let scanned = match req.prescanned_remote {
                        Some(list) => list,
                        None => {
                            self.accel
                                .fast_scan(&self.pool.control(), &req.remote_path)
                                .await?
                        }
                    };
                    let mut out = Vec::new();
                    for e in scanned {
                        let (clean_rel, changed) = sanitize_rel_path(&e.rel_path, target_os);
                        if changed && !req.sanitize_filenames {
                            return Err(Error::InvalidPath(format!(
                                "Path contains illegal characters for this OS: '{}'",
                                e.rel_path
                            )));
                        }
                        let use_rel = if changed { clean_rel } else { e.rel_path.clone() };
                        let rel_local = use_rel.replace('/', std::path::MAIN_SEPARATOR_STR);
                        let dst = local_root.join(&rel_local);
                        if e.is_dir {
                            deferred_dirs.push(dst);
                        } else {
                            out.push((e, dst));
                        }
                    }
                    out.sort_by_key(|a| a.0.rel_path.to_lowercase());
                    out
                } else {
                    let meta = self.stat(&req.remote_path).await?;
                    vec![(meta, local_root)]
                };

                if job.is_stopped() {
                    return Ok(());
                }

                let mut work_items = Vec::new();
                let mut dl_files = Vec::new();
                let mut deferred_zeros = Vec::new();

                for (entry, final_path) in entries.drain(..) {
                    if job.is_stopped() {
                        return Ok(());
                    }

                    // Conflict check against existing final destination file.
                    if final_path.is_file() {
                        let existing_len = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
                        let skip = match req.policy {
                            ConflictPolicy::SkipExisting => true,
                            ConflictPolicy::OverwriteIfSizeDiffers => existing_len == entry.size,
                            ConflictPolicy::OverwriteAll => false,
                        };
                        if skip {
                            job.skipped_files.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }

                    job.total_files.fetch_add(1, Ordering::Relaxed);
                    job.total_bytes.fetch_add(entry.size, Ordering::Relaxed);

                    // Zero-byte file: defer creation until the job actually starts.
                    if entry.size == 0 {
                        deferred_zeros.push(final_path);
                        continue;
                    }

                    let file_chunk_size = if entry.size >= threshold_bytes {
                        chunk_bytes
                    } else {
                        entry.size
                    };

                    // Read-only inspect: does NOT create local folders or .part files yet!
                    let (part_path, state_path, manifest, already_on_disk) = inspect_or_plan_resume(
                        &final_path,
                        &entry.path,
                        entry.size,
                        entry.mtime,
                        file_chunk_size,
                    );

                    let already_done = manifest.completed_bytes();
                    if already_done > 0 {
                        job.completed_bytes
                            .fetch_add(already_done, Ordering::Relaxed);
                    }

                    let pending = manifest.pending_chunks();
                    let fstate = Arc::new(DownloadFileState {
                        remote_path: entry.path.clone(),
                        final_path: final_path.clone(),
                        part_path,
                        state_path,
                        file_handle: Mutex::new(None),
                        manifest: Mutex::new(manifest),
                        initialized: AtomicBool::new(already_on_disk),
                        finalized: AtomicBool::new(false),
                    });

                    if pending.is_empty() && already_on_disk {
                        finalize_part_file(&fstate.part_path, &fstate.state_path, &fstate.final_path)?;
                        fstate.finalized.store(true, Ordering::Release);
                        job.completed_files.fetch_add(1, Ordering::Relaxed);
                    } else {
                        for (chunk_idx, offset, len) in pending {
                            work_items.push(WorkItem::DownloadChunk {
                                job_id: job.id,
                                file: fstate.clone(),
                                chunk_idx,
                                offset,
                                len,
                                retries: 0,
                            });
                        }
                        dl_files.push(fstate);
                    }
                }

                *job.pending_dirs.lock() = deferred_dirs;
                *job.pending_zero_files.lock() = deferred_zeros;
                *job.download_files.lock() = dl_files;
                let count = work_items.len();
                job.pending_chunks.store(count, Ordering::Release);
                job.discovery_done.store(true, Ordering::Release);

                if count == 0 {
                    if !job.is_stopped() {
                        job.materialize_deferred_fs();
                        *job.status.lock() = JobStatus::Complete;
                    }
                } else {
                    *job.status.lock() = JobStatus::Queued;
                    self.queue.lock().extend(work_items);
                    self.queue_notify.notify_waiters();
                }
            }
            TransferDirection::Upload => {
                let control = self.pool.control();
                let mut remote_root = normalize_remote(&req.remote_path);
                let top_name = file_name_remote(&remote_root);
                let (clean_top, top_changed) = sanitize_component(&top_name, TargetOs::Posix);
                if top_changed {
                    if req.sanitize_filenames {
                        let parent = crate::path::parent_remote(&remote_root);
                        remote_root = join_remote(&parent, &clean_top);
                    } else {
                        return Err(Error::InvalidPath(format!(
                            "Remote name contains illegal POSIX characters: '{top_name}'"
                        )));
                    }
                }

                let mut pairs: Vec<(PathBuf, String, u64)> = Vec::new();

                if req.is_dir {
                    control.mkdir_all(&remote_root).await?;
                    for entry in WalkDir::new(&req.local_path)
                        .follow_links(false)
                        .into_iter()
                        .filter_map(|e| e.ok())
                    {
                        let Ok(rel) = entry.path().strip_prefix(&req.local_path) else {
                            continue;
                        };
                        if rel.as_os_str().is_empty() {
                            continue;
                        }
                        let rel_posix = rel.to_string_lossy().replace('\\', "/");
                        let (clean_rel, changed) = sanitize_rel_path(&rel_posix, TargetOs::Posix);
                        if changed && !req.sanitize_filenames {
                            return Err(Error::InvalidPath(format!(
                                "Path contains illegal POSIX characters: '{rel_posix}'"
                            )));
                        }
                        let use_rel = if changed { clean_rel } else { rel_posix };
                        let remote_dst = join_remote(&remote_root, &use_rel);
                        if entry.file_type().is_dir() {
                            let _ = control.mkdir_all(&remote_dst).await;
                        } else if entry.file_type().is_file() {
                            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                            pairs.push((entry.path().to_path_buf(), remote_dst, size));
                        }
                    }
                } else {
                    let size = fs::metadata(&req.local_path)?.len();
                    let parent = crate::path::parent_remote(&remote_root);
                    let _ = control.mkdir_all(&parent).await;
                    pairs.push((req.local_path.clone(), remote_root, size));
                }

                let mut work_items = Vec::new();
                let mut ul_files = Vec::new();

                for (local_src, remote_dst, size) in pairs {
                    if job.is_stopped() {
                        return Ok(());
                    }

                    // Conflict check on remote destination.
                    if let Ok(remote_attrs) = control.stat(&remote_dst).await {
                        let skip = match req.policy {
                            ConflictPolicy::SkipExisting => true,
                            ConflictPolicy::OverwriteIfSizeDiffers => {
                                remote_attrs.size.unwrap_or(u64::MAX) == size
                            }
                            ConflictPolicy::OverwriteAll => false,
                        };
                        if skip {
                            job.skipped_files.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    }

                    job.total_files.fetch_add(1, Ordering::Relaxed);
                    job.total_bytes.fetch_add(size, Ordering::Relaxed);

                    let use_multipart = settings.multipart_upload && size >= threshold_bytes;
                    let total_chunks = if use_multipart && size > 0 {
                        size.div_ceil(chunk_bytes) as usize
                    } else {
                        1
                    };

                    let ustate = Arc::new(UploadFileState {
                        local_path: local_src,
                        remote_path: remote_dst,
                        total_size: size,
                        total_chunks,
                        completed_chunks: AtomicUsize::new(0),
                        prepared: AtomicBool::new(false),
                    });

                    if use_multipart && total_chunks > 1 {
                        // Create/truncate remote file once before parallel chunk writes.
                        let h = control.open_write(&ustate.remote_path, true).await?;
                        let _ = control.raw.close(h).await;
                        ustate.prepared.store(true, Ordering::Release);

                        for idx in 0..total_chunks {
                            let offset = (idx as u64) * chunk_bytes;
                            let len = chunk_bytes.min(size.saturating_sub(offset));
                            work_items.push(WorkItem::UploadChunk {
                                job_id: job.id,
                                file: ustate.clone(),
                                chunk_idx: idx,
                                offset,
                                len,
                                retries: 0,
                            });
                        }
                    } else {
                        work_items.push(WorkItem::UploadChunk {
                            job_id: job.id,
                            file: ustate.clone(),
                            chunk_idx: 0,
                            offset: 0,
                            len: size,
                            retries: 0,
                        });
                    }
                    ul_files.push(ustate);
                }

                *job.upload_files.lock() = ul_files;
                let count = work_items.len();
                job.pending_chunks.store(count, Ordering::Release);
                job.discovery_done.store(true, Ordering::Release);

                if count == 0 {
                    *job.status.lock() = JobStatus::Complete;
                } else {
                    *job.status.lock() = JobStatus::Running;
                    self.queue.lock().extend(work_items);
                    self.queue_notify.notify_waiters();
                }
            }
        }

        Ok(())
    }

    // ---- Unified Work-Stealing Worker Loop ----

    async fn worker_loop(&self, slot_id: usize) {
        debug!("Worker slot {slot_id} started");
        while !self.shutdown.load(Ordering::Acquire) {
            let notified = self.queue_notify.notified();
            let item = {
                // Always pick the earliest queued job_id first (preserving alphabetical queue
                // order), and wait briefly if an even earlier job is still finishing discovery
                // so a lower-down job never jumps the line on the very first chunk.
                let mut q = self.queue.lock();
                if q.is_empty() {
                    None
                } else {
                    let best_idx = q
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, w)| w.job_id())
                        .map(|(i, _)| i)
                        .unwrap_or(0);
                    let best_job_id = q[best_idx].job_id();
                    let earlier_scanning = self.jobs.lock().iter().any(|j| {
                        j.id < best_job_id
                            && !j.is_stopped()
                            && matches!(*j.status.lock(), JobStatus::Scanning)
                    });
                    if earlier_scanning {
                        None
                    } else {
                        q.remove(best_idx)
                    }
                }
            };

            let Some(item) = item else {
                notified.await;
                continue;
            };

            let job_id = item.job_id();
            let Some(job) = self.find_job(job_id) else {
                continue;
            };
            if job.is_stopped() {
                continue;
            }

            {
                let mut st = job.status.lock();
                if matches!(*st, JobStatus::Queued) {
                    *st = JobStatus::Running;
                }
            }
            // Create local directories / zero-byte files only now that this job is actually starting.
            job.materialize_deferred_fs();

            job.active_slots.fetch_add(1, Ordering::AcqRel);
            let res = self.execute_work_item(&job, item).await;
            job.active_slots.fetch_sub(1, Ordering::AcqRel);

            match res {
                Ok(chunk_finished) => {
                    if chunk_finished {
                        let prev = job.pending_chunks.fetch_sub(1, Ordering::AcqRel);
                        if prev <= 1 && job.discovery_done.load(Ordering::Acquire) && !job.is_stopped() {
                            *job.status.lock() = JobStatus::Complete;
                        }
                    }
                }
                Err(boxed_err) => {
                    let (err, retry_item) = *boxed_err;
                    if job.is_stopped() {
                        continue;
                    }
                    if let Some(next_try) = retry_item {
                        warn!("Slot {slot_id} retrying chunk after error: {err}");
                        self.queue.lock().push_back(next_try);
                        self.queue_notify.notify_one();
                    } else {
                        warn!("Slot {slot_id} job {job_id} failed: {err}");
                        job.control.store(CTRL_CANCELLED, Ordering::Release);
                        *job.status.lock() = JobStatus::Failed(err.to_string());
                        self.queue.lock().retain(|w| w.job_id() != job_id);
                    }
                }
            }
        }
        debug!("Worker slot {slot_id} stopped");
    }

    async fn execute_work_item(
        &self,
        job: &Arc<JobState>,
        item: WorkItem,
    ) -> std::result::Result<bool, Box<(Error, Option<WorkItem>)>> {
        let mut pooled = self
            .pool
            .checkout()
            .await
            .map_err(|e| Box::new((e, retry_work_item(item_clone_for_retry(&item)))))?;
        let worker = pooled.get().clone();
        let settings = self.settings.read().clone();

        match item {
            WorkItem::DownloadChunk {
                job_id,
                file,
                chunk_idx,
                offset,
                len,
                retries,
            } => {
                match self
                    .download_chunk_pipelined(job, &worker, &file, chunk_idx, offset, len, &settings)
                    .await
                {
                    Ok(completed) => Ok(completed),
                    Err(e) => {
                        let retryable = matches!(e, Error::Ssh(_) | Error::Sftp(_));
                        if retryable {
                            pooled.mark_broken();
                        }
                        let next = if retryable && retries < 3 && !job.is_stopped() {
                            Some(WorkItem::DownloadChunk {
                                job_id,
                                file,
                                chunk_idx,
                                offset,
                                len,
                                retries: retries + 1,
                            })
                        } else {
                            None
                        };
                        Err(Box::new((e, next)))
                    }
                }
            }
            WorkItem::UploadChunk {
                job_id,
                file,
                chunk_idx,
                offset,
                len,
                retries,
            } => {
                match self
                    .upload_chunk_pipelined(job, &worker, &file, offset, len, &settings)
                    .await
                {
                    Ok(completed) => Ok(completed),
                    Err(e) => {
                        let retryable = matches!(e, Error::Ssh(_) | Error::Sftp(_));
                        if retryable {
                            pooled.mark_broken();
                        }
                        let next = if retryable && retries < 3 && !job.is_stopped() {
                            Some(WorkItem::UploadChunk {
                                job_id,
                                file,
                                chunk_idx,
                                offset,
                                len,
                                retries: retries + 1,
                            })
                        } else {
                            None
                        };
                        Err(Box::new((e, next)))
                    }
                }
            }
        }
    }

    /// Pipelined SFTP download of `[offset, offset + len)` with `pipeline_depth` concurrent
    /// read requests in flight on a single persistent SSH/SFTP connection.
    #[allow(clippy::too_many_arguments)]
    async fn download_chunk_pipelined(
        &self,
        job: &Arc<JobState>,
        worker: &Arc<SftpWorker>,
        file: &Arc<DownloadFileState>,
        chunk_idx: usize,
        offset: u64,
        len: u64,
        settings: &AppSettings,
    ) -> Result<bool> {
        let local_file = file.open_or_get_file()?;
        let remote_handle = worker.open_read(&file.remote_path).await?;
        let packet_len = (settings.packet_size_kb * 1024).min(worker.max_read_len as usize) as u32;
        let pipeline = settings.pipeline_depth.max(1);

        let end = offset + len;
        let mut next_req_offset = offset;
        let mut bytes_written_in_chunk = 0u64;
        let mut inflight = FuturesUnordered::new();

        let spawn_read = |raw: Arc<russh_sftp::client::rawsession::RawSftpSession>,
                          handle: String,
                          req_off: u64,
                          req_len: u32| async move {
            let res = raw.read(&handle, req_off, req_len).await;
            (req_off, req_len, res)
        };

        // Prime the pipeline.
        while next_req_offset < end && inflight.len() < pipeline {
            let req_len = (end - next_req_offset).min(packet_len as u64) as u32;
            inflight.push(spawn_read(
                worker.raw.clone(),
                remote_handle.clone(),
                next_req_offset,
                req_len,
            ));
            next_req_offset += req_len as u64;
        }

        let mut interrupted = false;
        while let Some((req_off, _req_len, res)) = inflight.next().await {
            if job.is_stopped() {
                interrupted = true;
                break;
            }
            match res {
                Ok(data_pkt) => {
                    let data = data_pkt.data;
                    let n = data.len() as u64;
                    if n > 0 {
                        write_all_at(&local_file, &data, req_off)?;
                        bytes_written_in_chunk += n;
                        worker.record_bytes(n);
                        self.global_dl_bytes.fetch_add(n, Ordering::Relaxed);
                        job.completed_bytes.fetch_add(n, Ordering::Relaxed);
                    }
                    // If server returned a short read (e.g. server caps read packets below our request),
                    // schedule the remainder of this slice so no gaps occur!
                    if n < (_req_len as u64) && n > 0 {
                        let rem_off = req_off + n;
                        let rem_len = (_req_len as u64 - n) as u32;
                        inflight.push(spawn_read(
                            worker.raw.clone(),
                            remote_handle.clone(),
                            rem_off,
                            rem_len,
                        ));
                    } else if next_req_offset < end {
                        let next_len = (end - next_req_offset).min(packet_len as u64) as u32;
                        inflight.push(spawn_read(
                            worker.raw.clone(),
                            remote_handle.clone(),
                            next_req_offset,
                            next_len,
                        ));
                        next_req_offset += next_len as u64;
                    }
                }
                Err(russh_sftp::client::error::Error::Status(s))
                    if s.status_code == StatusCode::Eof =>
                {
                    break;
                }
                Err(e) => {
                    let _ = worker.raw.close(remote_handle).await;
                    // Roll back uncommitted bytes from this failed chunk so progress stays accurate.
                    job.completed_bytes
                        .fetch_sub(bytes_written_in_chunk, Ordering::Relaxed);
                    return Err(Error::Sftp(format!("read {}: {e}", file.remote_path)));
                }
            }
        }

        let _ = worker.raw.close(remote_handle).await;

        if interrupted || job.is_stopped() {
            // Roll back partial progress of the interrupted chunk; completed chunks remain persisted!
            job.completed_bytes
                .fetch_sub(bytes_written_in_chunk, Ordering::Relaxed);
            return Ok(false);
        }

        // Mark chunk completed in ResumeManifest and persist `.rustftp.state`.
        let file_done = {
            let mut manifest = file.manifest.lock();
            manifest.mark_chunk_done(chunk_idx);
            let _ = save_manifest(&file.state_path, &manifest);
            manifest.is_complete()
        };

        if file_done && !file.finalized.swap(true, Ordering::AcqRel) {
            drop(local_file);
            file.close_file();
            finalize_part_file(&file.part_path, &file.state_path, &file.final_path)?;
            job.completed_files.fetch_add(1, Ordering::Relaxed);
        }

        Ok(true)
    }

    /// Pipelined SFTP upload of `[offset, offset + len)`.
    async fn upload_chunk_pipelined(
        &self,
        job: &Arc<JobState>,
        worker: &Arc<SftpWorker>,
        file: &Arc<UploadFileState>,
        offset: u64,
        len: u64,
        settings: &AppSettings,
    ) -> Result<bool> {
        let local_file = File::open(&file.local_path)?;
        let truncate = !file.prepared.load(Ordering::Acquire);
        let remote_handle = worker.open_write(&file.remote_path, truncate).await?;

        if len == 0 {
            let _ = worker.raw.close(remote_handle).await;
            let done_chunks = file.completed_chunks.fetch_add(1, Ordering::AcqRel) + 1;
            if done_chunks >= file.total_chunks {
                job.completed_files.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(true);
        }

        let packet_len = (settings.packet_size_kb * 1024).min(worker.max_write_len as usize);
        let pipeline = settings.pipeline_depth.max(1);
        let end = offset + len;
        let mut next_off = offset;
        let mut inflight = FuturesUnordered::new();

        let mut interrupted = false;
        loop {
            while next_off < end && inflight.len() < pipeline && !job.is_stopped() {
                let to_read = (end - next_off).min(packet_len as u64) as usize;
                let mut buf = vec![0u8; to_read];
                let n = read_at_exact(&local_file, &mut buf, next_off)?;
                if n == 0 {
                    next_off = end;
                    break;
                }
                buf.truncate(n);
                let write_off = next_off;
                next_off += n as u64;
                let raw = worker.raw.clone();
                let handle = remote_handle.clone();
                inflight.push(async move {
                    let res = raw.write(&handle, write_off, buf).await;
                    (n as u64, res)
                });
            }

            let Some((written_n, res)) = inflight.next().await else {
                break;
            };
            if job.is_stopped() {
                interrupted = true;
                break;
            }
            if let Err(e) = res {
                let _ = worker.raw.close(remote_handle).await;
                return Err(Error::Sftp(format!("write {}: {e}", file.remote_path)));
            }
            worker.record_bytes(written_n);
            self.global_ul_bytes.fetch_add(written_n, Ordering::Relaxed);
            job.completed_bytes.fetch_add(written_n, Ordering::Relaxed);
        }

        let _ = worker.raw.close(remote_handle).await;

        if interrupted || job.is_stopped() {
            return Ok(false);
        }

        let done_chunks = file.completed_chunks.fetch_add(1, Ordering::AcqRel) + 1;
        if done_chunks >= file.total_chunks {
            job.completed_files.fetch_add(1, Ordering::Relaxed);
        }
        Ok(true)
    }
}

fn item_clone_for_retry(item: &WorkItem) -> Option<WorkItem> {
    match item {
        WorkItem::DownloadChunk {
            job_id,
            file,
            chunk_idx,
            offset,
            len,
            retries,
        } if *retries < 3 => Some(WorkItem::DownloadChunk {
            job_id: *job_id,
            file: file.clone(),
            chunk_idx: *chunk_idx,
            offset: *offset,
            len: *len,
            retries: retries + 1,
        }),
        WorkItem::UploadChunk {
            job_id,
            file,
            chunk_idx,
            offset,
            len,
            retries,
        } if *retries < 3 => Some(WorkItem::UploadChunk {
            job_id: *job_id,
            file: file.clone(),
            chunk_idx: *chunk_idx,
            offset: *offset,
            len: *len,
            retries: retries + 1,
        }),
        _ => None,
    }
}

fn retry_work_item(opt: Option<WorkItem>) -> Option<WorkItem> {
    opt
}
