#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod dialogs;
mod theme;

use chrono::{DateTime, Local, Utc};
use dialogs::{
    show_conflict_dialog, show_host_key_dialog, show_invalid_names_dialog, show_profile_dialog,
    show_properties_dialog, show_settings_dialog, ConflictAction, HostKeyAction,
    InvalidNamesAction, ProfileDialogAction, ProfileDialogState, SettingsDialogAction,
};
use eframe::egui;
use egui::{Align2, Color32, ComboBox, RichText, Sense, Stroke, Vec2};
use egui_extras::{Column, TableBuilder};
use rustftp_core::storage;
use rustftp_core::{
    fmt_bytes, format_eta, join_remote, normalize_remote, parent_remote, probe_host_key,
    AppSettings, AuthCredentials, ConflictCheckResult, ConflictPolicy, ConnectionProfile,
    EngineSnapshot, FolderStats, HostKeyProbe, JobId, JobStatus, RemoteEntry, TransferDirection,
    TransferEngine, TransferRequest,
};
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::runtime::Runtime;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use walkdir::WalkDir;

#[derive(Debug, Clone)]
struct LocalEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    size: Option<u64>,
    modified: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveSide {
    Local,
    Remote,
}

enum AppEvent {
    HostKeyProbed {
        profile: ConnectionProfile,
        password: String,
        probe: HostKeyProbe,
    },
    Connected {
        profile: ConnectionProfile,
        engine: Arc<TransferEngine>,
    },
    ConnectionError(String),
    RemoteListed {
        request_id: u64,
        path: String,
        record_history: bool,
        from_back: bool,
        entries: Vec<RemoteEntry>,
    },
    RemoteListError {
        request_id: u64,
        error: String,
    },
    LocalFolderSizes {
        generation: u64,
        base: PathBuf,
        sizes: Vec<(String, u64)>,
    },
    PropertiesCalculated {
        remote: bool,
        path: String,
        name: String,
        stats: FolderStats,
        ssh_accel: Option<bool>,
    },
    ConflictCheckReady {
        direction: TransferDirection,
        items: Vec<(String, bool)>,
        local_base: PathBuf,
        remote_base: String,
        result: ConflictCheckResult,
    },
    OperationDone {
        refresh_local: bool,
        refresh_remote: bool,
        message: String,
    },
    ErrorDialog {
        title: String,
        message: String,
    },
}

struct PendingHostKey {
    profile: ConnectionProfile,
    password: String,
    probe: HostKeyProbe,
}

struct PendingPassword {
    profile: ConnectionProfile,
    input: String,
}

struct PendingConflict {
    direction: TransferDirection,
    items: Vec<(String, bool)>,
    local_base: PathBuf,
    remote_base: String,
    result: ConflictCheckResult,
    selected_policy: ConflictPolicy,
    sanitize_filenames: bool,
}

struct PendingInvalidNames {
    direction: TransferDirection,
    items: Vec<(String, bool)>,
    local_base: PathBuf,
    remote_base: String,
    result: ConflictCheckResult,
}

struct PendingInputDialog {
    title: String,
    prompt: String,
    value: String,
    kind: InputKind,
}

enum InputKind {
    NewFolder { remote: bool },
    Rename { remote: bool, old_name: String },
}

struct PendingDeleteConfirm {
    remote: bool,
    items: Vec<(String, bool)>,
}

struct PropertiesModal {
    path: String,
    stats: FolderStats,
    ssh_accel: Option<bool>,
}

struct RuStFtpApp {
    rt: Option<Runtime>,
    tx: UnboundedSender<AppEvent>,
    rx: UnboundedReceiver<AppEvent>,

    profiles: Vec<ConnectionProfile>,
    selected_profile_idx: Option<usize>,
    connected_profile_name: Option<String>,
    engine: Option<Arc<TransferEngine>>,
    connecting: bool,
    settings: AppSettings,
    theme_applied: bool,

    // Local browser state
    local_path: PathBuf,
    local_address_buf: String,
    local_history: Vec<PathBuf>,
    local_entries: Vec<LocalEntry>,
    local_selected: BTreeSet<usize>,
    local_last_clicked: Option<usize>,
    local_size_gen: Arc<AtomicU64>,
    drives: Vec<String>,

    // Remote browser state
    remote_path: String,
    remote_address_buf: String,
    remote_history: Vec<String>,
    remote_entries: Vec<RemoteEntry>,
    remote_folder_sizes: HashMap<String, u64>,
    remote_selected: BTreeSet<usize>,
    remote_last_clicked: Option<usize>,
    remote_request_id: u64,

    active_side: ActiveSide,

    // Queue state
    snapshot: EngineSnapshot,
    queue_selected: BTreeSet<JobId>,
    transfer_preflight: bool,
    had_active_transfers: bool,
    last_completed_jobs: usize,
    last_live_local_refresh: Instant,

    // Status & modals
    status_message: String,
    profile_dialog: Option<ProfileDialogState>,
    profile_choice_prompt: bool,
    settings_dialog: Option<AppSettings>,
    host_key_modal: Option<PendingHostKey>,
    password_modal: Option<PendingPassword>,
    invalid_names_modal: Option<PendingInvalidNames>,
    conflict_modal: Option<PendingConflict>,
    input_modal: Option<PendingInputDialog>,
    delete_modal: Option<PendingDeleteConfirm>,
    properties_modal: Option<PropertiesModal>,
    error_modal: Option<(String, String)>,
    clear_all_confirm: bool,
}

impl RuStFtpApp {
    fn new(cc: &eframe::CreationContext<'_>, rt: Runtime) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let profiles = storage::load_profiles().unwrap_or_default();
        let settings = storage::load_settings();
        theme::apply_theme(&cc.egui_ctx, settings.theme);

        let initial_local = dirs_home();
        let drives = enumerate_drives();

        let mut app = Self {
            rt: Some(rt),
            tx,
            rx,
            selected_profile_idx: if profiles.is_empty() { None } else { Some(0) },
            profiles,
            connected_profile_name: None,
            engine: None,
            connecting: false,
            settings,
            theme_applied: true,
            local_address_buf: initial_local.to_string_lossy().to_string(),
            local_path: initial_local.clone(),
            local_history: Vec::new(),
            local_entries: Vec::new(),
            local_selected: BTreeSet::new(),
            local_last_clicked: None,
            local_size_gen: Arc::new(AtomicU64::new(0)),
            drives,
            remote_path: "/".to_string(),
            remote_address_buf: "/".to_string(),
            remote_history: Vec::new(),
            remote_entries: Vec::new(),
            remote_folder_sizes: HashMap::new(),
            remote_selected: BTreeSet::new(),
            remote_last_clicked: None,
            remote_request_id: 0,
            active_side: ActiveSide::Local,
            snapshot: EngineSnapshot::default(),
            queue_selected: BTreeSet::new(),
            transfer_preflight: false,
            had_active_transfers: false,
            last_completed_jobs: 0,
            last_live_local_refresh: Instant::now(),
            status_message: "Ready".to_string(),
            profile_dialog: None,
            profile_choice_prompt: false,
            settings_dialog: None,
            host_key_modal: None,
            password_modal: None,
            invalid_names_modal: None,
            conflict_modal: None,
            input_modal: None,
            delete_modal: None,
            properties_modal: None,
            error_modal: None,
            clear_all_confirm: false,
        };
        app.change_local(initial_local, false);
        app
    }

    // ---- Local navigation ----

    fn change_local(&mut self, target: PathBuf, record_history: bool) {
        let canonical = match fs::canonicalize(&target) {
            Ok(p) => strip_verbatim_prefix(p),
            Err(_) if target.is_dir() => target,
            Err(e) => {
                self.local_address_buf = self.local_path.to_string_lossy().to_string();
                self.error_modal = Some(("Local folder".into(), format!("{}: {e}", target.display())));
                return;
            }
        };

        let read_dir = match fs::read_dir(&canonical) {
            Ok(rd) => rd,
            Err(e) => {
                self.local_address_buf = self.local_path.to_string_lossy().to_string();
                self.error_modal = Some(("Local folder".into(), format!("{}: {e}", canonical.display())));
                return;
            }
        };

        let mut entries = Vec::new();
        for item in read_dir.flatten() {
            let path = item.path();
            let Ok(meta) = item.metadata() else {
                continue;
            };
            let name = item.file_name().to_string_lossy().to_string();
            let is_dir = meta.is_dir();
            let size = if is_dir { None } else { Some(meta.len()) };
            let modified = meta
                .modified()
                .ok()
                .and_then(|st| st.duration_since(UNIX_EPOCH).ok())
                .and_then(|d| DateTime::<Utc>::from_timestamp(d.as_secs() as i64, 0))
                .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_default();
            entries.push(LocalEntry {
                name,
                path,
                is_dir,
                size,
                modified,
            });
        }
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });

        if record_history && canonical != self.local_path {
            self.local_history.push(self.local_path.clone());
        }
        self.local_path = canonical.clone();
        self.local_address_buf = canonical.to_string_lossy().to_string();
        self.local_entries = entries;
        self.local_selected.clear();
        self.local_last_clicked = None;

        // Remember local folder on connected profile.
        if let Some(ref conn_name) = self.connected_profile_name {
            if let Some(p) = self.profiles.iter_mut().find(|p| p.name == *conn_name) {
                let s = canonical.to_string_lossy().to_string();
                if p.local_path != s {
                    p.local_path = s;
                    let _ = storage::save_profiles(&self.profiles);
                }
            }
        }

        self.start_local_folder_size_scan(canonical);
    }

    fn rt(&self) -> &Runtime {
        self.rt.as_ref().expect("Tokio runtime active")
    }

    fn start_local_folder_size_scan(&mut self, base: PathBuf) {
        let generation = self.local_size_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let dirs: Vec<String> = self
            .local_entries
            .iter()
            .filter(|e| e.is_dir)
            .map(|e| e.name.clone())
            .collect();
        if dirs.is_empty() {
            return;
        }
        let tx = self.tx.clone();
        let gen_flag = self.local_size_gen.clone();
        self.rt().spawn_blocking(move || {
            let mut sizes = Vec::with_capacity(dirs.len());
            for name in dirs {
                if gen_flag.load(Ordering::Acquire) != generation {
                    return;
                }
                let Some(stats) =
                    local_folder_stats_cancellable(&base.join(&name), &gen_flag, generation)
                else {
                    return;
                };
                sizes.push((name, stats.total_bytes));
            }
            if gen_flag.load(Ordering::Acquire) == generation {
                let _ = tx.send(AppEvent::LocalFolderSizes {
                    generation,
                    base,
                    sizes,
                });
            }
        });
    }

    fn refresh_local(&mut self) {
        self.drives = enumerate_drives();
        let p = self.local_path.clone();
        self.change_local(p, false);
    }

    /// Refresh the local directory listing in-place while preserving the user's current selection
    /// (used for live updates as folders are created and downloaded).
    fn refresh_local_preserving_selection(&mut self) {
        let selected_names: BTreeSet<String> = self
            .local_selected
            .iter()
            .filter_map(|&i| self.local_entries.get(i))
            .map(|e| e.name.clone())
            .collect();
        let p = self.local_path.clone();
        self.change_local(p, false);
        if !selected_names.is_empty() {
            for (idx, entry) in self.local_entries.iter().enumerate() {
                if selected_names.contains(&entry.name) {
                    self.local_selected.insert(idx);
                }
            }
        }
    }

    // ---- Remote navigation ----

    fn change_remote(&mut self, requested: String, record_history: bool, from_back: bool) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let target = normalize_remote(&requested);
        self.remote_request_id += 1;
        let request_id = self.remote_request_id;
        self.remote_address_buf = target.clone();
        self.status_message = format!("Loading {target}...");
        let tx = self.tx.clone();

        self.rt().spawn(async move {
            match engine.list_dir(&target).await {
                Ok(mut entries) => {
                    entries.sort_by(|a, b| {
                        b.is_dir
                            .cmp(&a.is_dir)
                            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    });
                    let _ = tx.send(AppEvent::RemoteListed {
                        request_id,
                        path: target,
                        record_history,
                        from_back,
                        entries,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::RemoteListError {
                        request_id,
                        error: e.to_string(),
                    });
                }
            }
        });
    }

    fn refresh_remote(&mut self) {
        if self.engine.is_some() {
            let p = self.remote_path.clone();
            self.change_remote(p, false, false);
        }
    }

    // ---- Connection lifecycle ----

    fn begin_connect(&mut self) {
        let Some(idx) = self.selected_profile_idx else {
            self.error_modal = Some(("No connection".into(), "Create a connection profile first.".into()));
            return;
        };
        if self.connecting || self.engine.is_some() {
            return;
        }
        let profile = self.profiles[idx].clone();
        let saved_pw = storage::get_saved_password(&profile.name).ok().flatten();
        if profile.key_file.trim().is_empty() && saved_pw.is_none() {
            self.password_modal = Some(PendingPassword {
                profile,
                input: String::new(),
            });
            return;
        }
        self.connect_with_password(profile, saved_pw.unwrap_or_default());
    }

    fn connect_with_password(&mut self, profile: ConnectionProfile, password: String) {
        self.connecting = true;
        self.status_message = format!("Connecting to {}...", profile.name);
        let tx = self.tx.clone();

        if profile.known_hosts.trim().is_empty() && profile.host_keys.trim().is_empty() {
            // Probe host key before sending any credentials.
            self.rt().spawn(async move {
                match probe_host_key(&profile.host, profile.port).await {
                    Ok(probe) => {
                        let _ = tx.send(AppEvent::HostKeyProbed {
                            profile,
                            password,
                            probe,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::ConnectionError(e.to_string()));
                    }
                }
            });
            return;
        }

        let settings = self.settings.clone();
        self.rt().spawn(async move {
            let creds = AuthCredentials {
                password: if password.is_empty() {
                    None
                } else {
                    Some(password)
                },
                key_file: if profile.key_file.trim().is_empty() {
                    None
                } else {
                    Some(PathBuf::from(profile.key_file.trim()))
                },
                key_passphrase: None,
            };
            match TransferEngine::connect(profile.clone(), creds, settings, false).await {
                Ok(engine) => {
                    let _ = tx.send(AppEvent::Connected { profile, engine });
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::ConnectionError(e.to_string()));
                }
            }
        });
    }

    fn disconnect(&mut self) {
        let has_active = self
            .snapshot
            .jobs
            .iter()
            .any(|j| !j.status.is_terminal());
        if has_active {
            self.error_modal = Some((
                "Busy".into(),
                "Finish or cancel all active or paused transfers before disconnecting.".into(),
            ));
            return;
        }
        if let Some(engine) = self.engine.take() {
            engine.shutdown();
        }
        self.connected_profile_name = None;
        self.remote_entries.clear();
        self.remote_selected.clear();
        self.remote_history.clear();
        self.remote_folder_sizes.clear();
        self.snapshot = EngineSnapshot::default();
        self.status_message = "Disconnected".to_string();
    }

    // ---- File operations ----

    fn selected_items(&self, remote: bool) -> Vec<(String, bool)> {
        if remote {
            self.remote_selected
                .iter()
                .filter_map(|&i| self.remote_entries.get(i))
                .map(|e| (e.name.clone(), e.is_dir))
                .collect()
        } else {
            self.local_selected
                .iter()
                .filter_map(|&i| self.local_entries.get(i))
                .map(|e| (e.name.clone(), e.is_dir))
                .collect()
        }
    }

    fn begin_transfer(&mut self, direction: TransferDirection) {
        let Some(engine) = self.engine.clone() else {
            self.error_modal = Some(("Not connected".into(), "Connect to a server first.".into()));
            return;
        };
        if self.transfer_preflight {
            return;
        }
        let source_is_remote = matches!(direction, TransferDirection::Download);
        let items = self.selected_items(source_is_remote);
        if items.is_empty() {
            self.status_message = "Select files or folders to transfer.".to_string();
            return;
        }

        let local_base = self.local_path.clone();
        let remote_base = self.remote_path.clone();
        self.transfer_preflight = true;
        self.status_message = "Checking conflicts...".to_string();
        let tx = self.tx.clone();

        self.rt().spawn(async move {
            match engine
                .check_conflicts(direction, &items, &local_base, &remote_base)
                .await
            {
                Ok(result) => {
                    let _ = tx.send(AppEvent::ConflictCheckReady {
                        direction,
                        items,
                        local_base,
                        remote_base,
                        result,
                    });
                }
                Err(e) => {
                    let _ = tx.send(AppEvent::ErrorDialog {
                        title: "Transfer cannot start".into(),
                        message: e.to_string(),
                    });
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue_confirmed(
        &mut self,
        direction: TransferDirection,
        mut items: Vec<(String, bool)>,
        local_base: PathBuf,
        remote_base: String,
        mut prescanned: HashMap<String, Vec<RemoteEntry>>,
        policy: ConflictPolicy,
        sanitize_filenames: bool,
    ) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        // Sort alphabetically so jobs always enqueue and transfer in predictable order.
        items.sort_by_key(|a| a.0.to_lowercase());
        let count = items.len();
        for (name, is_dir) in items {
            let local_path = local_base.join(&name);
            let remote_path = join_remote(&remote_base, &name);
            let req = TransferRequest {
                name: name.clone(),
                is_dir,
                direction,
                remote_path,
                local_path,
                policy,
                sanitize_filenames,
                prescanned_remote: prescanned.remove(&name),
            };
            engine.enqueue(req);
        }
        self.status_message = format!("{count} item(s) queued");
    }

    fn start_properties(&mut self, remote: bool, name: String) {
        if remote {
            let Some(engine) = self.engine.clone() else {
                return;
            };
            let full = join_remote(&self.remote_path, &name);
            self.status_message = format!("Calculating properties for {name}...");
            let tx = self.tx.clone();
            self.rt().spawn(async move {
                match engine.folder_stats(&full).await {
                    Ok(stats) => {
                        let _ = tx.send(AppEvent::PropertiesCalculated {
                            remote: true,
                            path: full,
                            name,
                            stats,
                            ssh_accel: Some(engine.ssh_accel_active()),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::ErrorDialog {
                            title: "Folder properties".into(),
                            message: e.to_string(),
                        });
                    }
                }
            });
        } else {
            let full = self.local_path.join(&name);
            self.status_message = format!("Calculating properties for {name}...");
            let tx = self.tx.clone();
            self.rt().spawn_blocking(move || {
                let stats = local_folder_stats(&full);
                let _ = tx.send(AppEvent::PropertiesCalculated {
                    remote: false,
                    path: full.to_string_lossy().to_string(),
                    name,
                    stats,
                    ssh_accel: None,
                });
            });
        }
    }

    fn execute_delete(&mut self, remote: bool, items: Vec<(String, bool)>) {
        if remote {
            let Some(engine) = self.engine.clone() else {
                return;
            };
            let base = self.remote_path.clone();
            let paths: Vec<String> = items
                .iter()
                .map(|(name, _)| join_remote(&base, name))
                .collect();
            let count = paths.len();
            self.status_message = format!("Deleting {count} remote item(s)...");
            let tx = self.tx.clone();
            self.rt().spawn(async move {
                match engine.delete_paths(&paths).await {
                    Ok(()) => {
                        let _ = tx.send(AppEvent::OperationDone {
                            refresh_local: false,
                            refresh_remote: true,
                            message: format!("Deleted {count} remote item(s)"),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::ErrorDialog {
                            title: "Remote deletion".into(),
                            message: e.to_string(),
                        });
                    }
                }
            });
        } else {
            let base = self.local_path.clone();
            let count = items.len();
            let tx = self.tx.clone();
            self.rt().spawn_blocking(move || {
                for (name, is_dir) in items {
                    let target = base.join(&name);
                    let res = if is_dir {
                        fs::remove_dir_all(&target)
                    } else {
                        fs::remove_file(&target)
                    };
                    if let Err(e) = res {
                        let _ = tx.send(AppEvent::ErrorDialog {
                            title: "Local deletion".into(),
                            message: format!("{}: {e}", target.display()),
                        });
                        return;
                    }
                }
                let _ = tx.send(AppEvent::OperationDone {
                    refresh_local: true,
                    refresh_remote: false,
                    message: format!("Deleted {count} local item(s)"),
                });
            });
        }
    }

    fn execute_new_folder(&mut self, remote: bool, name: String) {
        let name = name.trim().to_string();
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
            return;
        }
        if remote {
            let Some(engine) = self.engine.clone() else {
                return;
            };
            let path = join_remote(&self.remote_path, &name);
            let tx = self.tx.clone();
            self.rt().spawn(async move {
                match engine.mkdir(&path).await {
                    Ok(()) => {
                        let _ = tx.send(AppEvent::OperationDone {
                            refresh_local: false,
                            refresh_remote: true,
                            message: format!("Created folder {name}"),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::ErrorDialog {
                            title: "Create remote folder".into(),
                            message: e.to_string(),
                        });
                    }
                }
            });
        } else {
            match fs::create_dir(self.local_path.join(&name)) {
                Ok(()) => {
                    self.refresh_local();
                    self.status_message = format!("Created folder {name}");
                }
                Err(e) => {
                    self.error_modal = Some(("Create local folder".into(), e.to_string()));
                }
            }
        }
    }

    fn execute_rename(&mut self, remote: bool, old_name: String, new_name: String) {
        let new_name = new_name.trim().to_string();
        if new_name.is_empty() || new_name == old_name {
            return;
        }
        if remote {
            let Some(engine) = self.engine.clone() else {
                return;
            };
            let old_path = join_remote(&self.remote_path, &old_name);
            let new_path = join_remote(&self.remote_path, &new_name);
            let tx = self.tx.clone();
            self.rt().spawn(async move {
                match engine.rename(&old_path, &new_path).await {
                    Ok(()) => {
                        let _ = tx.send(AppEvent::OperationDone {
                            refresh_local: false,
                            refresh_remote: true,
                            message: format!("Renamed {old_name} -> {new_name}"),
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(AppEvent::ErrorDialog {
                            title: "Rename remote item".into(),
                            message: e.to_string(),
                        });
                    }
                }
            });
        } else {
            match fs::rename(self.local_path.join(&old_name), self.local_path.join(&new_name)) {
                Ok(()) => {
                    self.refresh_local();
                    self.status_message = format!("Renamed {old_name} -> {new_name}");
                }
                Err(e) => {
                    self.error_modal = Some(("Rename local item".into(), e.to_string()));
                }
            }
        }
    }

    // ---- Drain background events ----

    fn process_events(&mut self) {
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                AppEvent::HostKeyProbed {
                    profile,
                    password,
                    probe,
                } => {
                    self.connecting = false;
                    self.host_key_modal = Some(PendingHostKey {
                        profile,
                        password,
                        probe,
                    });
                }
                AppEvent::Connected { profile, engine } => {
                    self.connecting = false;
                    let accel_str = if engine.ssh_accel_active() {
                        "SSH accel active"
                    } else {
                        "SFTP mode"
                    };
                    self.connected_profile_name = Some(profile.name.clone());
                    self.engine = Some(engine);
                    self.remote_history.clear();
                    self.remote_path = "/".to_string();
                    self.status_message = format!("Connected: {} ({accel_str})", profile.name);

                    if !profile.local_path.trim().is_empty() {
                        let target = PathBuf::from(profile.local_path.trim());
                        if target.is_dir() {
                            self.local_history.clear();
                            self.change_local(target, false);
                        }
                    }
                    let start = if profile.start_path.trim().is_empty() {
                        "/".to_string()
                    } else {
                        profile.start_path.clone()
                    };
                    self.change_remote(start, false, false);
                }
                AppEvent::ConnectionError(err) => {
                    self.connecting = false;
                    self.status_message = "Not connected".to_string();
                    self.error_modal = Some(("Connection error".into(), err));
                }
                AppEvent::RemoteListed {
                    request_id,
                    path,
                    record_history,
                    from_back,
                    entries,
                } => {
                    if request_id != self.remote_request_id {
                        continue;
                    }
                    if from_back && self.remote_history.last() == Some(&path) {
                        self.remote_history.pop();
                    } else if record_history && path != self.remote_path {
                        self.remote_history.push(self.remote_path.clone());
                    }
                    self.remote_path = path.clone();
                    self.remote_address_buf = path;
                    let count = entries.len();
                    self.remote_entries = entries;
                    self.remote_folder_sizes.clear();
                    self.remote_selected.clear();
                    self.remote_last_clicked = None;
                    self.status_message = format!("{count} remote items");
                }
                AppEvent::RemoteListError { request_id, error } => {
                    if request_id != self.remote_request_id {
                        continue;
                    }
                    self.remote_address_buf = self.remote_path.clone();
                    self.status_message = "Remote navigation failed".to_string();
                    self.error_modal = Some(("Remote folder".into(), error));
                }
                AppEvent::LocalFolderSizes {
                    generation,
                    base,
                    sizes,
                } => {
                    if generation != self.local_size_gen.load(Ordering::Acquire)
                        || base != self.local_path
                    {
                        continue;
                    }
                    let map: HashMap<String, u64> = sizes.into_iter().collect();
                    for e in &mut self.local_entries {
                        if e.is_dir {
                            if let Some(&sz) = map.get(&e.name) {
                                e.size = Some(sz);
                            }
                        }
                    }
                }
                AppEvent::PropertiesCalculated {
                    remote,
                    path,
                    name,
                    stats,
                    ssh_accel,
                } => {
                    if remote {
                        self.remote_folder_sizes.insert(name.clone(), stats.total_bytes);
                    }
                    self.status_message = format!("Properties calculated for {name}");
                    self.properties_modal = Some(PropertiesModal {
                        path,
                        stats,
                        ssh_accel,
                    });
                }
                AppEvent::ConflictCheckReady {
                    direction,
                    items,
                    local_base,
                    remote_base,
                    result,
                } => {
                    self.transfer_preflight = false;
                    if !result.invalid_names.is_empty() {
                        self.invalid_names_modal = Some(PendingInvalidNames {
                            direction,
                            items,
                            local_base,
                            remote_base,
                            result,
                        });
                    } else if result.collisions.is_empty() {
                        let prescanned: HashMap<_, _> = result.prescanned.into_iter().collect();
                        let policy = self.settings.default_conflict_policy;
                        self.enqueue_confirmed(
                            direction,
                            items,
                            local_base,
                            remote_base,
                            prescanned,
                            policy,
                            false,
                        );
                    } else {
                        self.conflict_modal = Some(PendingConflict {
                            direction,
                            items,
                            local_base,
                            remote_base,
                            result,
                            selected_policy: self.settings.default_conflict_policy,
                            sanitize_filenames: false,
                        });
                    }
                }
                AppEvent::OperationDone {
                    refresh_local,
                    refresh_remote,
                    message,
                } => {
                    self.status_message = message;
                    if refresh_local {
                        self.refresh_local();
                    }
                    if refresh_remote {
                        self.refresh_remote();
                    }
                }
                AppEvent::ErrorDialog { title, message } => {
                    self.transfer_preflight = false;
                    self.error_modal = Some((title, message));
                }
            }
        }

        if let Some(ref engine) = self.engine {
            self.snapshot = engine.snapshot();
            let now_active = self.snapshot.jobs.iter().any(|j| j.status.is_active());
            let completed_count = self
                .snapshot
                .jobs
                .iter()
                .filter(|j| matches!(j.status, JobStatus::Complete))
                .count();
            let has_running_downloads = self.snapshot.jobs.iter().any(|j| {
                j.direction == TransferDirection::Download && matches!(j.status, JobStatus::Running)
            });

            if self.had_active_transfers && !now_active {
                self.refresh_local_preserving_selection();
                self.refresh_remote();
                self.last_live_local_refresh = Instant::now();
            } else if completed_count > self.last_completed_jobs
                || (has_running_downloads
                    && self.last_live_local_refresh.elapsed() >= Duration::from_secs(3))
            {
                self.refresh_local_preserving_selection();
                self.last_live_local_refresh = Instant::now();
            }
            self.last_completed_jobs = completed_count;
            self.had_active_transfers = now_active;
        }
    }

    // ---- UI Rendering ----

    fn render_top_bar(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(self.settings.theme);
        ui.horizontal(|ui| {
            ui.label("Connection:");
            let selected_label = self
                .selected_profile_idx
                .and_then(|i| self.profiles.get(i))
                .map(|prof| prof.name.as_str())
                .unwrap_or("(none)");

            ComboBox::from_id_salt("profile_selector")
                .width(240.0)
                .selected_text(selected_label)
                .show_ui(ui, |ui| {
                    for (idx, prof) in self.profiles.iter().enumerate() {
                        ui.selectable_value(
                            &mut self.selected_profile_idx,
                            Some(idx),
                            &prof.name,
                        );
                    }
                });

            if ui.button("New / Edit").clicked() {
                if self.selected_profile_idx.is_some() {
                    self.profile_choice_prompt = true;
                } else {
                    self.profile_dialog = Some(ProfileDialogState::new_empty());
                }
            }

            let connect_btn = egui::Button::new(RichText::new("Connect").color(Color32::WHITE).strong())
                .fill(p.accent);
            if ui
                .add_enabled(!self.connecting && self.engine.is_none(), connect_btn)
                .clicked()
            {
                self.begin_connect();
            }

            if ui
                .add_enabled(self.engine.is_some(), egui::Button::new("Disconnect"))
                .clicked()
            {
                self.disconnect();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Settings").clicked() {
                    self.settings_dialog = Some(self.settings.clone());
                }
            });
        });
    }

    fn render_browser_panes(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(self.settings.theme);
        let available = ui.available_size();
        let pane_width = ((available.x - 10.0) / 2.0).max(200.0);
        let pane_height = (available.y - 4.0).max(160.0);

        ui.horizontal_top(|ui| {
            // LEFT PANE: LOCAL
            ui.vertical(|ui| {
                ui.set_width(pane_width);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!self.local_history.is_empty(), egui::Button::new("Back"))
                        .clicked()
                    {
                        if let Some(prev) = self.local_history.pop() {
                            self.change_local(prev, false);
                        }
                    }
                    let has_parent = self.local_path.parent().is_some();
                    if ui
                        .add_enabled(has_parent, egui::Button::new("Up"))
                        .clicked()
                    {
                        if let Some(parent) = self.local_path.parent().map(|p| p.to_path_buf()) {
                            self.change_local(parent, true);
                        }
                    }
                    if !self.drives.is_empty() {
                        let current_drive = current_drive_label(&self.local_path);
                        let mut picked_drive: Option<String> = None;
                        ComboBox::from_id_salt("drive_selector")
                            .width(62.0)
                            .selected_text(&current_drive)
                            .show_ui(ui, |ui| {
                                for d in &self.drives {
                                    if ui.selectable_label(*d == current_drive, d).clicked() {
                                        picked_drive = Some(d.clone());
                                    }
                                }
                            });
                        if let Some(d) = picked_drive {
                            self.change_local(PathBuf::from(d), true);
                        }
                    }
                    let addr_w = (ui.available_width() - 92.0).max(80.0);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.local_address_buf)
                            .desired_width(addr_w),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let target = PathBuf::from(self.local_address_buf.trim());
                        self.change_local(target, true);
                    }
                    if ui.button("Browse...").clicked() {
                        if let Some(dir) = rfd::FileDialog::new()
                            .set_directory(&self.local_path)
                            .pick_folder()
                        {
                            self.change_local(dir, true);
                        }
                    }
                });

                ui.add_space(4.0);
                let border = if self.active_side == ActiveSide::Local {
                    Stroke::new(1.5_f32, p.accent)
                } else {
                    Stroke::new(1.0_f32, p.border)
                };
                egui::Frame::NONE
                    .fill(p.surface_bg)
                    .stroke(border)
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        ui.set_height((pane_height - 38.0).max(120.0));
                        self.render_local_table(ui);
                    });
            });

            ui.add_space(6.0);

            // RIGHT PANE: REMOTE
            ui.vertical(|ui| {
                ui.set_width(pane_width);
                let connected = self.engine.is_some();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            connected && !self.remote_history.is_empty(),
                            egui::Button::new("Back"),
                        )
                        .clicked()
                    {
                        if let Some(prev) = self.remote_history.last().cloned() {
                            self.change_remote(prev, false, true);
                        }
                    }
                    if ui
                        .add_enabled(connected && self.remote_path != "/", egui::Button::new("Up"))
                        .clicked()
                    {
                        let parent = parent_remote(&self.remote_path);
                        self.change_remote(parent, true, false);
                    }
                    let addr_w = ui.available_width().max(80.0);
                    let resp = ui.add_enabled(
                        connected,
                        egui::TextEdit::singleline(&mut self.remote_address_buf)
                            .desired_width(addr_w),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let target = self.remote_address_buf.clone();
                        self.change_remote(target, true, false);
                    }
                });

                ui.add_space(4.0);
                let border = if self.active_side == ActiveSide::Remote {
                    Stroke::new(1.5_f32, p.accent)
                } else {
                    Stroke::new(1.0_f32, p.border)
                };
                egui::Frame::NONE
                    .fill(p.surface_bg)
                    .stroke(border)
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(4, 2))
                    .show(ui, |ui| {
                        ui.set_height((pane_height - 38.0).max(120.0));
                        self.render_remote_table(ui);
                    });
            });
        });
    }

    fn render_local_table(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(self.settings.theme);
        let mods = ui.input(|i| i.modifiers);
        let mut double_clicked_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<&'static str> = None;
        let mut ctx_props_name: Option<String> = None;

        TableBuilder::new(ui)
            .id_salt("local_table")
            .striped(true)
            .resizable(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(160.0))
            .column(Column::initial(105.0).at_least(75.0))
            .column(Column::initial(160.0).at_least(120.0))
            .sense(Sense::click())
            .header(28.0, |mut header| {
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Name");
                });
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Size");
                });
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Modified");
                });
            })
            .body(|body| {
                let count = self.local_entries.len();
                body.rows(28.0, count, |mut row| {
                    let idx = row.index();
                    let entry = &self.local_entries[idx];
                    let selected = self.local_selected.contains(&idx);
                    row.set_selected(selected);

                    row.col(|ui| {
                        ui.add_space(4.0);
                        theme::paint_entry_icon(ui, entry.is_dir, p);
                        ui.add(egui::Label::new(&entry.name).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let sz = match (entry.is_dir, entry.size) {
                            (true, None) => "Calculating...".to_string(),
                            (_, Some(b)) => fmt_bytes(b),
                            (false, None) => String::new(),
                        };
                        ui.add(egui::Label::new(sz).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add_space(6.0);
                        ui.add(egui::Label::new(&entry.modified).selectable(false));
                    });

                    let resp = row.response();
                    if resp.clicked() {
                        self.active_side = ActiveSide::Local;
                        update_selection(
                            &mut self.local_selected,
                            &mut self.local_last_clicked,
                            idx,
                            mods,
                        );
                    }
                    if resp.double_clicked() && entry.is_dir {
                        double_clicked_dir = Some(entry.path.clone());
                    }
                    let entry_name = entry.name.clone();
                    let entry_is_dir = entry.is_dir;
                    resp.context_menu(|ui| {
                        self.active_side = ActiveSide::Local;
                        if !self.local_selected.contains(&idx) {
                            self.local_selected.clear();
                            self.local_selected.insert(idx);
                        }
                        if entry_is_dir && ui.button("Open folder").clicked() {
                            double_clicked_dir = Some(self.local_path.join(&entry_name));
                            ui.close_menu();
                        }
                        if ui.button("Upload >").clicked() {
                            ctx_action = Some("upload");
                            ui.close_menu();
                        }
                        if self.local_selected.len() == 1
                            && entry_is_dir
                            && ui.button("Properties...").clicked()
                        {
                            ctx_props_name = Some(entry_name.clone());
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("New folder").clicked() {
                            ctx_action = Some("new_folder");
                            ui.close_menu();
                        }
                        if ui.button("Rename / Move").clicked() {
                            ctx_action = Some("rename");
                            ui.close_menu();
                        }
                        if ui.button("Delete").clicked() {
                            ctx_action = Some("delete");
                            ui.close_menu();
                        }
                    });
                });
            });

        if let Some(dir) = double_clicked_dir {
            self.change_local(dir, true);
        }
        if let Some(name) = ctx_props_name {
            self.start_properties(false, name);
        }
        if let Some(act) = ctx_action {
            match act {
                "upload" => self.begin_transfer(TransferDirection::Upload),
                "new_folder" => self.open_new_folder_dialog(false),
                "rename" => self.open_rename_dialog(false),
                "delete" => self.open_delete_confirm(false),
                _ => {}
            }
        }
    }

    fn render_remote_table(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(self.settings.theme);
        let mods = ui.input(|i| i.modifiers);
        let mut double_clicked_dir: Option<String> = None;
        let mut ctx_action: Option<&'static str> = None;
        let mut ctx_props_name: Option<String> = None;

        TableBuilder::new(ui)
            .id_salt("remote_table")
            .striped(true)
            .resizable(true)
            .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
            .column(Column::remainder().at_least(160.0))
            .column(Column::initial(105.0).at_least(75.0))
            .column(Column::initial(160.0).at_least(120.0))
            .sense(Sense::click())
            .header(28.0, |mut header| {
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Name");
                });
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Size");
                });
                header.col(|ui| {
                    ui.add_space(6.0);
                    ui.strong("Modified");
                });
            })
            .body(|body| {
                let count = self.remote_entries.len();
                body.rows(28.0, count, |mut row| {
                    let idx = row.index();
                    let entry = &self.remote_entries[idx];
                    let selected = self.remote_selected.contains(&idx);
                    row.set_selected(selected);

                    row.col(|ui| {
                        ui.add_space(4.0);
                        theme::paint_entry_icon(ui, entry.is_dir, p);
                        ui.add(egui::Label::new(&entry.name).selectable(false).truncate());
                    });
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let sz = if entry.is_dir {
                            self.remote_folder_sizes
                                .get(&entry.name)
                                .map(|&b| fmt_bytes(b))
                                .unwrap_or_default()
                        } else {
                            fmt_bytes(entry.size)
                        };
                        ui.add(egui::Label::new(sz).selectable(false));
                    });
                    row.col(|ui| {
                        ui.add_space(6.0);
                        let mtime = entry
                            .mtime
                            .and_then(|ts| DateTime::<Utc>::from_timestamp(ts, 0))
                            .map(|dt| dt.with_timezone(&Local).format("%Y-%m-%d %H:%M:%S").to_string())
                            .unwrap_or_default();
                        ui.add(egui::Label::new(mtime).selectable(false));
                    });

                    let resp = row.response();
                    if resp.clicked() {
                        self.active_side = ActiveSide::Remote;
                        update_selection(
                            &mut self.remote_selected,
                            &mut self.remote_last_clicked,
                            idx,
                            mods,
                        );
                    }
                    if resp.double_clicked() && entry.is_dir {
                        double_clicked_dir = Some(entry.path.clone());
                    }
                    let entry_name = entry.name.clone();
                    let entry_path = entry.path.clone();
                    let entry_is_dir = entry.is_dir;
                    resp.context_menu(|ui| {
                        self.active_side = ActiveSide::Remote;
                        if !self.remote_selected.contains(&idx) {
                            self.remote_selected.clear();
                            self.remote_selected.insert(idx);
                        }
                        if entry_is_dir && ui.button("Open folder").clicked() {
                            double_clicked_dir = Some(entry_path.clone());
                            ui.close_menu();
                        }
                        if ui.button("Download <").clicked() {
                            ctx_action = Some("download");
                            ui.close_menu();
                        }
                        if self.remote_selected.len() == 1
                            && entry_is_dir
                            && ui.button("Properties...").clicked()
                        {
                            ctx_props_name = Some(entry_name.clone());
                            ui.close_menu();
                        }
                        ui.separator();
                        if ui.button("New folder").clicked() {
                            ctx_action = Some("new_folder");
                            ui.close_menu();
                        }
                        if ui.button("Rename / Move").clicked() {
                            ctx_action = Some("rename");
                            ui.close_menu();
                        }
                        if ui.button("Delete").clicked() {
                            ctx_action = Some("delete");
                            ui.close_menu();
                        }
                    });
                });
            });

        if let Some(dir) = double_clicked_dir {
            self.change_remote(dir, true, false);
        }
        if let Some(name) = ctx_props_name {
            self.start_properties(true, name);
        }
        if let Some(act) = ctx_action {
            match act {
                "download" => self.begin_transfer(TransferDirection::Download),
                "new_folder" => self.open_new_folder_dialog(true),
                "rename" => self.open_rename_dialog(true),
                "delete" => self.open_delete_confirm(true),
                _ => {}
            }
        }
    }

    fn render_action_bar(&mut self, ui: &mut egui::Ui) {
        let is_remote = self.active_side == ActiveSide::Remote;
        ui.columns(7, |cols| {
            if cols[0]
                .add_sized([cols[0].available_width(), 28.0], egui::Button::new("Refresh"))
                .clicked()
            {
                self.refresh_local();
                self.refresh_remote();
            }
            if cols[1]
                .add_sized([cols[1].available_width(), 28.0], egui::Button::new("Download  <"))
                .clicked()
            {
                self.begin_transfer(TransferDirection::Download);
            }
            if cols[2]
                .add_sized([cols[2].available_width(), 28.0], egui::Button::new("Upload  >"))
                .clicked()
            {
                self.begin_transfer(TransferDirection::Upload);
            }
            if cols[3]
                .add_sized([cols[3].available_width(), 28.0], egui::Button::new("New folder"))
                .clicked()
            {
                self.open_new_folder_dialog(is_remote);
            }
            if cols[4]
                .add_sized(
                    [cols[4].available_width(), 28.0],
                    egui::Button::new("Rename / Move"),
                )
                .clicked()
            {
                self.open_rename_dialog(is_remote);
            }
            if cols[5]
                .add_sized([cols[5].available_width(), 28.0], egui::Button::new("Delete"))
                .clicked()
            {
                self.open_delete_confirm(is_remote);
            }
            if cols[6]
                .add_sized(
                    [cols[6].available_width(), 28.0],
                    egui::Button::new("Cancel transfer"),
                )
                .clicked()
            {
                if let Some(ref engine) = self.engine {
                    engine.cancel_all();
                }
            }
        });
    }

    fn render_queue_panel(&mut self, ui: &mut egui::Ui) {
        let p = theme::palette(self.settings.theme);

        ui.horizontal(|ui| {
            ui.strong("Transfer queue");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Clear all").clicked() {
                    let has_active = self.snapshot.jobs.iter().any(|j| !j.status.is_terminal());
                    if has_active {
                        self.clear_all_confirm = true;
                    } else if let Some(ref engine) = self.engine {
                        engine.clear_by_status(|_| true);
                    }
                }
                if ui.button("Clear paused").clicked() {
                    if let Some(ref engine) = self.engine {
                        engine.clear_by_status(|s| matches!(s, JobStatus::Paused));
                    }
                }
                if ui.button("Clear cancelled").clicked() {
                    if let Some(ref engine) = self.engine {
                        engine.clear_by_status(|s| matches!(s, JobStatus::Cancelled));
                    }
                }
                if ui.button("Clear completed").clicked() {
                    if let Some(ref engine) = self.engine {
                        engine.clear_by_status(|s| matches!(s, JobStatus::Complete));
                    }
                }
            });
        });

        ui.add_space(4.0);

        let jobs = self.snapshot.jobs.clone();
        let mods = ui.input(|i| i.modifiers);
        let mut queue_action: Option<(&'static str, Vec<JobId>)> = None;

        egui::Frame::NONE
            .fill(p.surface_bg)
            .stroke(Stroke::new(1.0_f32, p.border))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(4, 2))
            .show(ui, |ui| {
                TableBuilder::new(ui)
                    .id_salt("queue_table")
                    .striped(true)
                    .resizable(true)
                    .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                    .column(Column::remainder().at_least(180.0))
                    .column(Column::initial(160.0).at_least(120.0))
                    .column(Column::initial(110.0).at_least(85.0))
                    .column(Column::initial(110.0).at_least(85.0))
                    .column(Column::initial(110.0).at_least(85.0))
                    .column(Column::initial(85.0).at_least(65.0))
                    .sense(Sense::click())
                    .header(28.0, |mut header| {
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("Transfer");
                        });
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("State");
                        });
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("Transferred");
                        });
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("Total");
                        });
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("Speed");
                        });
                        header.col(|ui| {
                            ui.add_space(6.0);
                            ui.strong("ETA");
                        });
                    })
                    .body(|body| {
                        body.rows(28.0, jobs.len(), |mut row| {
                            let job = &jobs[row.index()];
                            let selected = self.queue_selected.contains(&job.id);
                            row.set_selected(selected);

                            row.col(|ui| {
                                ui.add_space(6.0);
                                let arrow = match job.direction {
                                    TransferDirection::Download => "DL",
                                    TransferDirection::Upload => "UL",
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(arrow).small().strong().color(p.accent),
                                    )
                                    .selectable(false),
                                );
                                ui.add(egui::Label::new(&job.name).selectable(false).truncate());
                            });

                            row.col(|ui| {
                                // Custom painted progress bar inside the State cell.
                                let rect = ui.available_rect_before_wrap().shrink2(egui::vec2(2.0, 2.0));
                                let painter = ui.painter();
                                match &job.status {
                                    JobStatus::Complete => {
                                        painter.rect_filled(rect, 3.0, p.complete_bar);
                                    }
                                    JobStatus::Running => {
                                        let frac = (job.percent / 100.0).clamp(0.0, 1.0);
                                        let mut fill = rect;
                                        fill.set_width(rect.width() * frac);
                                        painter.rect_filled(fill, 3.0, p.running_bar);
                                    }
                                    JobStatus::Failed(_) => {
                                        painter.rect_filled(rect, 3.0, p.failed_bar);
                                    }
                                    JobStatus::Paused | JobStatus::Cancelled => {
                                        painter.rect_filled(rect, 3.0, p.inactive_bar);
                                    }
                                    _ => {}
                                }
                                let text = match &job.status {
                                    JobStatus::Running => {
                                        format!("{:.0}% ({}s)", job.percent, job.active_slots)
                                    }
                                    other => other.label(),
                                };
                                painter.text(
                                    rect.center(),
                                    Align2::CENTER_CENTER,
                                    text,
                                    egui::FontId::proportional(13.5),
                                    p.text,
                                );
                            });

                            row.col(|ui| {
                                ui.add_space(6.0);
                                ui.add(egui::Label::new(fmt_bytes(job.completed_bytes)).selectable(false));
                            });
                            row.col(|ui| {
                                ui.add_space(6.0);
                                let total = if job.total_bytes > 0 {
                                    fmt_bytes(job.total_bytes)
                                } else {
                                    "-".to_string()
                                };
                                ui.add(egui::Label::new(total).selectable(false));
                            });
                            row.col(|ui| {
                                ui.add_space(6.0);
                                let spd = if job.speed_bps > 1.0 {
                                    format!("{}/s", fmt_bytes(job.speed_bps as u64))
                                } else {
                                    "-".to_string()
                                };
                                ui.add(egui::Label::new(spd).selectable(false));
                            });
                            row.col(|ui| {
                                ui.add_space(6.0);
                                ui.add(egui::Label::new(format_eta(job.eta_seconds)).selectable(false));
                            });

                            let resp = row.response();
                            if resp.clicked() {
                                if mods.ctrl || mods.command {
                                    if !self.queue_selected.remove(&job.id) {
                                        self.queue_selected.insert(job.id);
                                    }
                                } else {
                                    self.queue_selected.clear();
                                    self.queue_selected.insert(job.id);
                                }
                            }
                            let job_id = job.id;
                            resp.context_menu(|ui| {
                                if !self.queue_selected.contains(&job_id) {
                                    self.queue_selected.clear();
                                    self.queue_selected.insert(job_id);
                                }
                                let ids: Vec<JobId> = self.queue_selected.iter().copied().collect();
                                if ui.button("Pause selected").clicked() {
                                    queue_action = Some(("pause", ids.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Resume / Retry selected").clicked() {
                                    queue_action = Some(("resume", ids.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Cancel selected").clicked() {
                                    queue_action = Some(("cancel", ids.clone()));
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Clear selected").clicked() {
                                    queue_action = Some(("clear", ids));
                                    ui.close_menu();
                                }
                            });
                        });
                    });
            });

        if let (Some(engine), Some((act, ids))) = (self.engine.clone(), queue_action) {
            for id in ids {
                match act {
                    "pause" => engine.pause_job(id),
                    "resume" => engine.resume_job(id),
                    "cancel" => engine.cancel_job(id),
                    "clear" => {
                        engine.remove_job(id);
                        self.queue_selected.remove(&id);
                    }
                    _ => {}
                }
            }
        }
    }

    fn open_new_folder_dialog(&mut self, remote: bool) {
        if remote && self.engine.is_none() {
            return;
        }
        self.input_modal = Some(PendingInputDialog {
            title: "New folder".into(),
            prompt: "Folder name:".into(),
            value: String::new(),
            kind: InputKind::NewFolder { remote },
        });
    }

    fn open_rename_dialog(&mut self, remote: bool) {
        if remote && self.engine.is_none() {
            return;
        }
        let items = self.selected_items(remote);
        if items.len() != 1 {
            return;
        }
        let old_name = items[0].0.clone();
        self.input_modal = Some(PendingInputDialog {
            title: "Rename / Move".into(),
            prompt: "New name (or relative path):".into(),
            value: old_name.clone(),
            kind: InputKind::Rename { remote, old_name },
        });
    }

    fn open_delete_confirm(&mut self, remote: bool) {
        if remote && self.engine.is_none() {
            return;
        }
        let items = self.selected_items(remote);
        if items.is_empty() {
            return;
        }
        self.delete_modal = Some(PendingDeleteConfirm { remote, items });
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
        // 1. New / Edit choice prompt
        if self.profile_choice_prompt {
            let mut close = false;
            egui::Window::new("Connection profile")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("Edit the selected connection or create a new one?");
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("Edit selected").clicked() {
                            if let Some(idx) = self.selected_profile_idx {
                                if let Some(prof) = self.profiles.get(idx).cloned() {
                                    self.profile_dialog =
                                        Some(ProfileDialogState::edit_existing(idx, prof));
                                }
                            }
                            close = true;
                        }
                        if ui.button("Create new").clicked() {
                            self.profile_dialog = Some(ProfileDialogState::new_empty());
                            close = true;
                        }
                        if ui.button("Cancel").clicked() {
                            close = true;
                        }
                    });
                });
            if close {
                self.profile_choice_prompt = false;
            }
        }

        // 2. Profile editor dialog
        if let Some(mut dlg) = self.profile_dialog.take() {
            match show_profile_dialog(ctx, &mut dlg) {
                ProfileDialogAction::None => {
                    self.profile_dialog = Some(dlg);
                }
                ProfileDialogAction::Cancel => {}
                ProfileDialogAction::Delete(idx) => {
                    if idx < self.profiles.len() {
                        let removed = self.profiles.remove(idx);
                        let _ = storage::delete_saved_password(&removed.name);
                        let _ = storage::save_profiles(&self.profiles);
                        self.selected_profile_idx = if self.profiles.is_empty() {
                            None
                        } else {
                            Some(idx.min(self.profiles.len() - 1))
                        };
                    }
                }
                ProfileDialogAction::Save {
                    editing_index,
                    profile,
                    password,
                    save_password,
                } => {
                    let mut profile = *profile;
                    let duplicate = self.profiles.iter().enumerate().any(|(i, p)| {
                        p.name == profile.name && editing_index != Some(i)
                    });
                    if duplicate {
                        dlg.error = Some("Connection name already exists.".to_string());
                        self.profile_dialog = Some(dlg);
                    } else {
                        if let Some(idx) = editing_index {
                            let prev = &self.profiles[idx];
                            if prev.host == profile.host && prev.port == profile.port {
                                profile.host_keys = prev.host_keys.clone();
                            }
                            if prev.name != profile.name {
                                if let Ok(Some(old_pw)) = storage::get_saved_password(&prev.name) {
                                    let _ = storage::set_saved_password(&profile.name, &old_pw);
                                    let _ = storage::delete_saved_password(&prev.name);
                                }
                            }
                            self.profiles[idx] = profile.clone();
                            self.selected_profile_idx = Some(idx);
                        } else {
                            self.profiles.push(profile.clone());
                            self.selected_profile_idx = Some(self.profiles.len() - 1);
                        }
                        if !password.is_empty() && save_password {
                            let _ = storage::set_saved_password(&profile.name, &password);
                        }
                        let _ = storage::save_profiles(&self.profiles);
                    }
                }
            }
        }

        // 3. Settings dialog
        if let Some(mut draft) = self.settings_dialog.take() {
            match show_settings_dialog(ctx, &mut draft) {
                SettingsDialogAction::None => {
                    self.settings_dialog = Some(draft);
                }
                SettingsDialogAction::Cancel => {}
                SettingsDialogAction::Save(saved) => {
                    self.settings = saved.clone();
                    let _ = storage::save_settings(&saved);
                    theme::apply_theme(ctx, saved.theme);
                    if let Some(ref engine) = self.engine {
                        engine.update_settings(saved);
                    }
                }
            }
        }

        // 4. Host key TOFU dialog
        if let Some(pending) = self.host_key_modal.take() {
            match show_host_key_dialog(ctx, &pending.probe) {
                HostKeyAction::None => {
                    self.host_key_modal = Some(pending);
                }
                HostKeyAction::Reject => {
                    self.status_message = "Connection cancelled".to_string();
                }
                HostKeyAction::Trust => {
                    let mut prof = pending.profile;
                    prof.host_keys = pending.probe.public_key.clone();
                    if let Some(saved) = self
                        .profiles
                        .iter_mut()
                        .find(|p| p.name == prof.name && p.host == prof.host && p.port == prof.port)
                    {
                        saved.host_keys = pending.probe.public_key;
                        let _ = storage::save_profiles(&self.profiles);
                    }
                    self.connect_with_password(prof, pending.password);
                }
            }
        }

        // 5. One-time password prompt
        if let Some(mut pw_modal) = self.password_modal.take() {
            let mut action: Option<bool> = None;
            egui::Window::new("SSH password")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Password for {}@{}:",
                        pw_modal.profile.user, pw_modal.profile.host
                    ));
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut pw_modal.input)
                            .password(true)
                            .desired_width(260.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        action = Some(true);
                    }
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            action = Some(false);
                        }
                        if ui.button("Connect").clicked() {
                            action = Some(true);
                        }
                    });
                });
            match action {
                None => self.password_modal = Some(pw_modal),
                Some(false) => {}
                Some(true) => self.connect_with_password(pw_modal.profile, pw_modal.input),
            }
        }

        // 5b. Illegal filename characters modal
        if let Some(pending) = self.invalid_names_modal.take() {
            let is_download = pending.direction == TransferDirection::Download;
            match show_invalid_names_dialog(ctx, &pending.result.invalid_names, is_download) {
                InvalidNamesAction::None => {
                    self.invalid_names_modal = Some(pending);
                }
                InvalidNamesAction::Cancel => {
                    self.status_message = "Transfer cancelled".to_string();
                }
                InvalidNamesAction::RenameAndContinue => {
                    if pending.result.collisions.is_empty() {
                        let prescanned: HashMap<_, _> =
                            pending.result.prescanned.into_iter().collect();
                        let policy = self.settings.default_conflict_policy;
                        self.enqueue_confirmed(
                            pending.direction,
                            pending.items,
                            pending.local_base,
                            pending.remote_base,
                            prescanned,
                            policy,
                            true,
                        );
                    } else {
                        self.conflict_modal = Some(PendingConflict {
                            direction: pending.direction,
                            items: pending.items,
                            local_base: pending.local_base,
                            remote_base: pending.remote_base,
                            result: pending.result,
                            selected_policy: self.settings.default_conflict_policy,
                            sanitize_filenames: true,
                        });
                    }
                }
            }
        }

        // 6. Conflict resolution modal
        if let Some(mut pending) = self.conflict_modal.take() {
            match show_conflict_dialog(ctx, &pending.result.collisions, &mut pending.selected_policy) {
                ConflictAction::None => {
                    self.conflict_modal = Some(pending);
                }
                ConflictAction::Cancel => {
                    self.status_message = "Transfer cancelled".to_string();
                }
                ConflictAction::Proceed(policy) => {
                    let prescanned: HashMap<_, _> =
                        pending.result.prescanned.into_iter().collect();
                    self.enqueue_confirmed(
                        pending.direction,
                        pending.items,
                        pending.local_base,
                        pending.remote_base,
                        prescanned,
                        policy,
                        pending.sanitize_filenames,
                    );
                }
            }
        }

        // 7. New Folder / Rename modal
        if let Some(mut modal) = self.input_modal.take() {
            let mut submit: Option<bool> = None;
            egui::Window::new(&modal.title)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(&modal.prompt);
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut modal.value).desired_width(280.0),
                    );
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = Some(true);
                    }
                    ui.add_space(8.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            submit = Some(false);
                        }
                        if ui.button("OK").clicked() {
                            submit = Some(true);
                        }
                    });
                });
            match submit {
                None => self.input_modal = Some(modal),
                Some(false) => {}
                Some(true) => match modal.kind {
                    InputKind::NewFolder { remote } => self.execute_new_folder(remote, modal.value),
                    InputKind::Rename { remote, old_name } => {
                        self.execute_rename(remote, old_name, modal.value)
                    }
                },
            }
        }

        // 8. Delete confirmation modal
        if let Some(del) = self.delete_modal.take() {
            let mut confirm: Option<bool> = None;
            let side = if del.remote { "remote" } else { "local" };
            egui::Window::new("Confirm deletion")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Permanently delete {} selected item(s) from {side}?\nFolders and all their contents will be deleted.",
                        del.items.len()
                    ));
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            confirm = Some(false);
                        }
                        if ui.button("Delete").clicked() {
                            confirm = Some(true);
                        }
                    });
                });
            match confirm {
                None => self.delete_modal = Some(del),
                Some(false) => {}
                Some(true) => self.execute_delete(del.remote, del.items),
            }
        }

        // 9. Clear all active queue confirmation
        if self.clear_all_confirm {
            let mut done = false;
            egui::Window::new("Clear transfer queue")
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .show(ctx, |ui| {
                    ui.label("Cancel active and pending transfers and clear the entire queue?");
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("Cancel").clicked() {
                            done = true;
                        }
                        if ui.button("Clear all").clicked() {
                            if let Some(ref engine) = self.engine {
                                engine.cancel_all();
                                engine.clear_by_status(|_| true);
                            }
                            done = true;
                        }
                    });
                });
            if done {
                self.clear_all_confirm = false;
            }
        }

        // 10. Folder properties modal
        if let Some(ref props) = self.properties_modal {
            if show_properties_dialog(ctx, &props.path, &props.stats, props.ssh_accel) {
                self.properties_modal = None;
            }
        }

        // 11. Error modal
        if let Some((title, msg)) = self.error_modal.clone() {
            let mut close = false;
            egui::Window::new(&title)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
                .max_width(460.0)
                .show(ctx, |ui| {
                    ui.label(&msg);
                    ui.add_space(10.0);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("OK").clicked() {
                            close = true;
                        }
                    });
                });
            if close {
                self.error_modal = None;
            }
        }
    }
}

impl eframe::App for RuStFtpApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.theme_applied {
            theme::apply_theme(ctx, self.settings.theme);
            self.theme_applied = true;
        }
        self.process_events();

        // Repaint smoothly while transfers or async tasks are active.
        if self.connecting
            || self.transfer_preflight
            || self.snapshot.jobs.iter().any(|j| j.status.is_active())
        {
            ctx.request_repaint_after(Duration::from_millis(120));
        }

        egui::TopBottomPanel::top("top_connection_bar")
            .frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(8.0))
            .show(ctx, |ui| {
                self.render_top_bar(ui);
            });

        egui::TopBottomPanel::bottom("status_bar")
            .frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(10, 5)))
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(&self.status_message);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let queue_part = if self.snapshot.queue_total_bytes > 0 {
                            format!(
                                "Queue: {} / {} (ETA {})   |   ",
                                fmt_bytes(self.snapshot.queue_completed_bytes),
                                fmt_bytes(self.snapshot.queue_total_bytes),
                                format_eta(self.snapshot.queue_eta_seconds),
                            )
                        } else {
                            String::new()
                        };
                        ui.label(format!(
                            "{queue_part}Download: {}/s   |   Upload: {}/s   |   Slots: {}/{}",
                            fmt_bytes(self.snapshot.total_download_bps as u64),
                            fmt_bytes(self.snapshot.total_upload_bps as u64),
                            self.snapshot.active_slots,
                            self.settings.max_slots
                        ));
                    });
                });
            });

        egui::TopBottomPanel::bottom("transfer_queue_panel")
            .resizable(true)
            .default_height(220.0)
            .min_height(120.0)
            .frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(8.0))
            .show(ctx, |ui| {
                self.render_queue_panel(ui);
            });

        egui::TopBottomPanel::bottom("action_bar")
            .frame(egui::Frame::side_top_panel(&ctx.style()).inner_margin(egui::Margin::symmetric(8, 5)))
            .show(ctx, |ui| {
                self.render_action_bar(ui);
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(&ctx.style()).inner_margin(8.0))
            .show(ctx, |ui| {
                self.render_browser_panes(ui);
            });

        self.render_modals(ctx);

        // Pressing the Delete key triggers the same delete confirmation flow as the Delete button.
        let any_modal_open = self.profile_dialog.is_some()
            || self.profile_choice_prompt
            || self.settings_dialog.is_some()
            || self.host_key_modal.is_some()
            || self.password_modal.is_some()
            || self.invalid_names_modal.is_some()
            || self.conflict_modal.is_some()
            || self.input_modal.is_some()
            || self.delete_modal.is_some()
            || self.properties_modal.is_some()
            || self.error_modal.is_some()
            || self.clear_all_confirm;

        if !any_modal_open
            && !ctx.wants_keyboard_input()
            && ctx.input(|i| i.key_pressed(egui::Key::Delete))
        {
            self.open_delete_confirm(self.active_side == ActiveSide::Remote);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // Immediately cancel any background local folder scans.
        self.local_size_gen.fetch_add(1, Ordering::AcqRel);
        if let Some(ref engine) = self.engine {
            engine.shutdown();
        }
        // Bound Tokio runtime shutdown so closing the window never stalls on blocking threads.
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_millis(150));
        }
    }
}

fn update_selection(
    selected: &mut BTreeSet<usize>,
    last_clicked: &mut Option<usize>,
    idx: usize,
    mods: egui::Modifiers,
) {
    if mods.shift {
        if let Some(anchor) = *last_clicked {
            let (lo, hi) = if anchor <= idx {
                (anchor, idx)
            } else {
                (idx, anchor)
            };
            for i in lo..=hi {
                selected.insert(i);
            }
        } else {
            selected.insert(idx);
        }
    } else if mods.ctrl || mods.command {
        if !selected.remove(&idx) {
            selected.insert(idx);
        }
        *last_clicked = Some(idx);
    } else {
        selected.clear();
        selected.insert(idx);
        *last_clicked = Some(idx);
    }
}

fn local_folder_stats(path: &Path) -> FolderStats {
    let mut stats = FolderStats::default();
    for entry in WalkDir::new(path)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if entry.file_type().is_dir() {
            stats.folders += 1;
        } else if entry.file_type().is_file() {
            stats.files += 1;
            if let Ok(m) = entry.metadata() {
                stats.total_bytes += m.len();
            }
        }
    }
    stats
}

fn local_folder_stats_cancellable(
    path: &Path,
    gen_flag: &AtomicU64,
    expected_gen: u64,
) -> Option<FolderStats> {
    let mut stats = FolderStats::default();
    for (i, entry) in WalkDir::new(path)
        .follow_links(false)
        .min_depth(1)
        .into_iter()
        .filter_map(|e| e.ok())
        .enumerate()
    {
        if i % 64 == 0 && gen_flag.load(Ordering::Relaxed) != expected_gen {
            return None;
        }
        if entry.file_type().is_dir() {
            stats.folders += 1;
        } else if entry.file_type().is_file() {
            stats.files += 1;
            if let Ok(m) = entry.metadata() {
                stats.total_bytes += m.len();
            }
        }
    }
    Some(stats)
}

fn dirs_home() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if let Some(stripped) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(stripped);
        }
    }
    path
}

fn enumerate_drives() -> Vec<String> {
    #[cfg(windows)]
    {
        let mut out = Vec::new();
        for letter in b'A'..=b'Z' {
            let root = format!("{}:\\", letter as char);
            if Path::new(&root).exists() {
                out.push(root);
            }
        }
        out
    }
    #[cfg(not(windows))]
    {
        vec!["/".to_string()]
    }
}

fn current_drive_label(path: &Path) -> String {
    #[cfg(windows)]
    {
        let s = path.to_string_lossy();
        if s.len() >= 2 && s.as_bytes()[1] == b':' {
            return format!("{}:\\", s.chars().next().unwrap().to_ascii_uppercase());
        }
        "C:\\".to_string()
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        "/".to_string()
    }
}

fn main() -> eframe::Result<()> {
    // Log any unexpected panics to crash.log in the ruStFTP data directory.
    std::panic::set_hook(Box::new(|info| {
        let dir = storage::data_dir();
        let _ = fs::create_dir_all(&dir);
        let msg = format!(
            "[{}] PANIC: {info}\n",
            Local::now().format("%Y-%m-%d %H:%M:%S")
        );
        let _ = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.join("crash.log"))
            .and_then(|mut f| std::io::Write::write_all(&mut f, msg.as_bytes()));
    }));

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to start Tokio runtime");

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title(format!("ruStFTP {}", rustftp_core::version()))
            .with_inner_size(Vec2::new(1220.0, 780.0))
            .with_min_inner_size(Vec2::new(820.0, 520.0)),
        ..Default::default()
    };

    eframe::run_native(
        "ruStFTP",
        options,
        Box::new(move |cc| Ok(Box::new(RuStFtpApp::new(cc, rt)))),
    )
}
