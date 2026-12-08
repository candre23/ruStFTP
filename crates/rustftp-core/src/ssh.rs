use crate::error::{Error, Result};
use crate::path::normalize_remote;
use crate::types::{AuthCredentials, ConnectionProfile, HostKeyProbe, RemoteEntry};
use base64::Engine as _;
use parking_lot::Mutex;
use russh::client::{self, AuthResult, Handle};
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey, PublicKeyBase64};
use russh::ChannelMsg;
use russh_sftp::client::rawsession::{Limits, RawSftpSession};
use russh_sftp::client::Config as SftpConfig;
use russh_sftp::extensions;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

/// Recycle a pooled SSH connection cleanly between chunks once it has transferred this many bytes,
/// staying safely below OpenSSH's 1 GiB rekey threshold so mid-stream rekey stalls never happen.
const WORKER_RECYCLE_BYTES: u64 = 768 * 1024 * 1024;

/// Compute OpenSSH `<algo> <base64>` and `SHA256:<base64>` fingerprint from a `PublicKey`.
pub fn format_host_key(key: &PublicKey) -> (String, String) {
    let algorithm = key.algorithm();
    let algo = algorithm.as_str();
    let b64 = key.public_key_base64();
    let raw = key.public_key_bytes();
    let digest = Sha256::digest(&raw);
    let fp = base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest);
    (format!("{algo} {b64}"), format!("SHA256:{fp}"))
}

#[derive(Clone)]
pub enum HostKeyPolicy {
    /// Pin to one or more `<algo> <base64>` lines.
    Pinned(Vec<String>),
    /// Verify against an OpenSSH `known_hosts` file.
    KnownHostsFile(String),
    /// Reject everything and record the presented key (used for probing).
    ProbeOnly(Arc<Mutex<Option<(String, String)>>>),
    /// Explicitly accept any host key (CLI opt-in only).
    TrustAny,
}

pub struct ClientHandler {
    host: String,
    port: u16,
    policy: HostKeyPolicy,
    rejected_key: Arc<Mutex<Option<(String, String)>>>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        let (pub_line, fingerprint) = format_host_key(server_public_key);
        match &self.policy {
            HostKeyPolicy::ProbeOnly(slot) => {
                *slot.lock() = Some((pub_line, fingerprint));
                Ok(false)
            }
            HostKeyPolicy::TrustAny => Ok(true),
            HostKeyPolicy::Pinned(allowed) => {
                let matched = allowed.iter().any(|k| k.trim() == pub_line.trim());
                if !matched {
                    *self.rejected_key.lock() = Some((pub_line, fingerprint));
                }
                Ok(matched)
            }
            HostKeyPolicy::KnownHostsFile(path) => {
                let matched = verify_known_hosts_file(Path::new(path), &self.host, self.port, &pub_line);
                if !matched {
                    *self.rejected_key.lock() = Some((pub_line, fingerprint));
                }
                Ok(matched)
            }
        }
    }
}

fn verify_known_hosts_file(path: &Path, host: &str, port: u16, pub_line: &str) -> bool {
    let Ok(content) = std::fs::read_to_string(path) else {
        return false;
    };
    let host_key_name = if port == 22 {
        host.to_string()
    } else {
        format!("[{host}]:{port}")
    };
    let mut parts = pub_line.split_whitespace();
    let (Some(want_algo), Some(want_b64)) = (parts.next(), parts.next()) else {
        return false;
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('@') {
            continue;
        }
        let mut fields = line.split_whitespace();
        let (Some(hosts_field), Some(algo), Some(b64)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        if algo != want_algo || b64 != want_b64 {
            continue;
        }
        if hosts_field.split(',').any(|h| h == host_key_name || (port == 22 && h == host)) {
            return true;
        }
    }
    false
}

fn make_ssh_config() -> Arc<client::Config> {
    Arc::new(client::Config {
        inactivity_timeout: Some(Duration::from_secs(120)),
        keepalive_interval: Some(Duration::from_secs(20)),
        keepalive_max: 3,
        // Large 16 MiB SSH window prevents window-exhaustion stalls on high-BDP gigabit links.
        window_size: 16 * 1024 * 1024,
        maximum_packet_size: 32_768,
        // Keep default 1 GiB rekey limits; pooled workers proactively recycle cleanly between
        // chunks at WORKER_RECYCLE_BYTES (768 MiB) so a mid-pipeline rekey is never triggered.
        ..Default::default()
    })
}

/// Probe an SSH server's public host key before sending any credentials.
pub async fn probe_host_key(host: &str, port: u16) -> Result<HostKeyProbe> {
    let captured: Arc<Mutex<Option<(String, String)>>> = Arc::new(Mutex::new(None));
    let handler = ClientHandler {
        host: host.to_string(),
        port,
        policy: HostKeyPolicy::ProbeOnly(captured.clone()),
        rejected_key: Arc::new(Mutex::new(None)),
    };
    let cfg = make_ssh_config();
    let addr = format!("{host}:{port}");
    let _ = tokio::time::timeout(
        Duration::from_secs(15),
        client::connect(cfg, addr.as_str(), handler),
    )
    .await
    .map_err(|_| Error::Ssh(format!("Timed out connecting to {addr}")))?;

    let guard = captured.lock();
    match guard.as_ref() {
        Some((public_key, fingerprint)) => Ok(HostKeyProbe {
            host: host.to_string(),
            port,
            public_key: public_key.clone(),
            fingerprint: fingerprint.clone(),
        }),
        None => Err(Error::Ssh(format!(
            "Server {addr} did not offer an SSH host key"
        ))),
    }
}

/// An authenticated SSH connection paired with a pipelined `RawSftpSession`.
pub struct SftpWorker {
    pub handle: Handle<ClientHandler>,
    pub raw: Arc<RawSftpSession>,
    pub limits: Limits,
    pub max_read_len: u32,
    pub max_write_len: u32,
    bytes_transferred: AtomicU64,
}

impl SftpWorker {
    pub fn record_bytes(&self, n: u64) {
        self.bytes_transferred.fetch_add(n, Ordering::Relaxed);
    }

    pub fn should_recycle(&self) -> bool {
        self.bytes_transferred.load(Ordering::Relaxed) >= WORKER_RECYCLE_BYTES
    }
    /// Open a new authenticated SSH + SFTP session.
    pub async fn connect(
        profile: &ConnectionProfile,
        creds: &AuthCredentials,
        trust_any: bool,
    ) -> Result<Self> {
        let rejected_key = Arc::new(Mutex::new(None));
        let policy = if trust_any {
            HostKeyPolicy::TrustAny
        } else if !profile.known_hosts.trim().is_empty() {
            HostKeyPolicy::KnownHostsFile(profile.known_hosts.trim().to_string())
        } else if !profile.host_keys.trim().is_empty() {
            let lines = profile
                .host_keys
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| !l.is_empty())
                .collect();
            HostKeyPolicy::Pinned(lines)
        } else {
            // Probe and return HostKeyUntrusted so caller can ask user to trust.
            let probe = probe_host_key(&profile.host, profile.port).await?;
            return Err(Error::HostKeyUntrusted {
                host: probe.host,
                port: probe.port,
                public_key: probe.public_key,
                fingerprint: probe.fingerprint,
            });
        };

        let handler = ClientHandler {
            host: profile.host.clone(),
            port: profile.port,
            policy,
            rejected_key: rejected_key.clone(),
        };

        let addr = format!("{}:{}", profile.host, profile.port);
        let mut session = tokio::time::timeout(
            Duration::from_secs(20),
            client::connect(make_ssh_config(), addr.as_str(), handler),
        )
        .await
        .map_err(|_| Error::Ssh(format!("Timed out connecting to {addr}")))?
        .map_err(|e| {
            if let Some((_, fp)) = rejected_key.lock().take() {
                Error::HostKeyMismatch {
                    host: profile.host.clone(),
                    port: profile.port,
                    got_fingerprint: fp,
                }
            } else {
                Error::Ssh(e.to_string())
            }
        })?;

        let mut authenticated = false;

        // 1. Try key-based authentication if a key file is configured.
        if let Some(key_path) = creds
            .key_file
            .as_deref()
            .filter(|p| !p.as_os_str().is_empty())
        {
            let key_pair = keys::load_secret_key(key_path, creds.key_passphrase.as_deref())
                .map_err(|e| Error::AuthFailed(format!("Failed to load SSH key: {e}")))?;
            let hash_alg = if key_pair.algorithm().is_rsa() {
                session
                    .best_supported_rsa_hash()
                    .await
                    .ok()
                    .flatten()
                    .flatten()
                    .or(Some(HashAlg::Sha256))
            } else {
                None
            };
            let res = session
                .authenticate_publickey(
                    &profile.user,
                    PrivateKeyWithHashAlg::new(Arc::new(key_pair), hash_alg),
                )
                .await
                .map_err(|e| Error::AuthFailed(e.to_string()))?;
            if matches!(res, AuthResult::Success) {
                authenticated = true;
            }
        }

        // 2. Try password authentication if provided and not yet authenticated.
        if !authenticated {
            if let Some(pw) = creds.password.as_deref() {
                let res = session
                    .authenticate_password(&profile.user, pw)
                    .await
                    .map_err(|e| Error::AuthFailed(e.to_string()))?;
                if matches!(res, AuthResult::Success) {
                    authenticated = true;
                }
            }
        }

        if !authenticated {
            return Err(Error::AuthFailed(format!(
                "Authentication failed for {}@{}",
                profile.user, addr
            )));
        }

        // Open SFTP subsystem channel.
        let channel = session
            .channel_open_session()
            .await
            .map_err(|e| Error::Ssh(format!("Failed to open SFTP channel: {e}")))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| Error::Sftp(format!("Failed to start SFTP subsystem: {e}")))?;

        let sftp_cfg = SftpConfig {
            request_timeout_secs: 15,
            ..Default::default()
        };
        let mut raw = RawSftpSession::new_with_config(channel.into_stream(), sftp_cfg);
        let version = raw
            .init()
            .await
            .map_err(|e| Error::Sftp(format!("SFTP init failed: {e}")))?;

        let mut limits = Limits::default();
        if version
            .extensions
            .get(extensions::LIMITS)
            .is_some_and(|v| v == "1")
        {
            if let Ok(ext_limits) = raw.limits().await {
                limits = Limits::from(ext_limits);
                raw.set_limits(limits);
            }
        }

        let max_read_len = limits
            .read_len
            .map(|v| (v as u32).clamp(32_768, 262_144))
            .unwrap_or(131_072);
        let max_write_len = limits
            .write_len
            .map(|v| (v as u32).clamp(32_768, 262_144))
            .unwrap_or(131_072);

        Ok(Self {
            handle: session,
            raw: Arc::new(raw),
            limits,
            max_read_len,
            max_write_len,
            bytes_transferred: AtomicU64::new(0),
        })
    }

    /// Execute a command on a fresh SSH exec channel over this same TCP/SSH connection.
    /// Returns `(exit_code, stdout, stderr)`.
    pub async fn exec_command(
        &self,
        command: &str,
        timeout: Duration,
    ) -> Result<(u32, Vec<u8>, Vec<u8>)> {
        let mut channel = self
            .handle
            .channel_open_session()
            .await
            .map_err(|e| Error::Ssh(format!("Failed to open exec channel: {e}")))?;
        channel
            .exec(true, command)
            .await
            .map_err(|e| Error::Ssh(format!("Failed to exec command: {e}")))?;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let mut exit_code: Option<u32> = None;

        let fut = async {
            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                    ChannelMsg::ExtendedData { data, ext } => {
                        if ext == 1 {
                            stderr.extend_from_slice(&data);
                        }
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        exit_code = Some(exit_status);
                    }
                    ChannelMsg::Eof | ChannelMsg::Close => {}
                    _ => {}
                }
            }
        };

        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| Error::Ssh("SSH exec command timed out".to_string()))?;

        Ok((exit_code.unwrap_or(1), stdout, stderr))
    }

    /// Resolve a remote path via SFTP `REALPATH`.
    pub async fn realpath(&self, path: &str) -> Result<String> {
        let name = self
            .raw
            .realpath(path)
            .await
            .map_err(|e| Error::Sftp(e.to_string()))?;
        name.files
            .first()
            .map(|f| f.filename.clone())
            .ok_or_else(|| Error::Sftp(format!("realpath returned no entries for {path}")))
    }

    /// Stat a remote file or directory.
    pub async fn stat(&self, path: &str) -> Result<FileAttributes> {
        let attrs = self
            .raw
            .stat(path)
            .await
            .map_err(|e| Error::Sftp(e.to_string()))?;
        Ok(attrs.attrs)
    }

    /// List a single remote directory (non-recursive).
    pub async fn list_dir(&self, remote_dir: &str) -> Result<Vec<RemoteEntry>> {
        let norm_dir = normalize_remote(remote_dir);
        let handle = self
            .raw
            .opendir(norm_dir.as_str())
            .await
            .map_err(|e| Error::Sftp(format!("opendir {norm_dir}: {e}")))?
            .handle;

        let mut entries = Vec::new();
        loop {
            match self.raw.readdir(handle.as_str()).await {
                Ok(name_pkt) => {
                    for f in name_pkt.files {
                        if f.filename == "." || f.filename == ".." {
                            continue;
                        }
                        let is_dir = f.attrs.is_dir();
                        let size = f.attrs.size.unwrap_or(0);
                        let mtime = f.attrs.mtime.map(|m| m as i64);
                        let full = crate::path::join_remote(&norm_dir, &f.filename);
                        entries.push(RemoteEntry {
                            name: f.filename,
                            path: full,
                            rel_path: String::new(),
                            is_dir,
                            size,
                            mtime,
                        });
                    }
                }
                Err(russh_sftp::client::error::Error::Status(s))
                    if s.status_code == StatusCode::Eof =>
                {
                    break;
                }
                Err(e) => {
                    let _ = self.raw.close(handle).await;
                    return Err(Error::Sftp(format!("readdir {norm_dir}: {e}")));
                }
            }
        }
        let _ = self.raw.close(handle).await;
        Ok(entries)
    }

    pub async fn mkdir(&self, remote_path: &str) -> Result<()> {
        let norm = normalize_remote(remote_path);
        self.raw
            .mkdir(norm.as_str(), FileAttributes::empty())
            .await
            .map_err(|e| Error::Sftp(format!("mkdir {norm}: {e}")))?;
        Ok(())
    }

    /// Ensure a remote directory and all parent directories exist.
    pub async fn mkdir_all(&self, remote_path: &str) -> Result<()> {
        let norm = normalize_remote(remote_path);
        if norm == "/" {
            return Ok(());
        }
        if self.stat(&norm).await.is_ok() {
            return Ok(());
        }
        let mut current = String::new();
        for seg in norm.split('/').filter(|s| !s.is_empty()) {
            current.push('/');
            current.push_str(seg);
            if self.stat(&current).await.is_err() {
                let _ = self.raw.mkdir(current.as_str(), FileAttributes::empty()).await;
            }
        }
        Ok(())
    }

    pub async fn rename(&self, old_path: &str, new_path: &str) -> Result<()> {
        let old = normalize_remote(old_path);
        let new = normalize_remote(new_path);
        self.raw
            .rename(old.as_str(), new.as_str())
            .await
            .map_err(|e| Error::Sftp(format!("rename {old} -> {new}: {e}")))?;
        Ok(())
    }

    pub async fn remove_file(&self, remote_path: &str) -> Result<()> {
        let norm = normalize_remote(remote_path);
        self.raw
            .remove(norm.as_str())
            .await
            .map_err(|e| Error::Sftp(format!("remove {norm}: {e}")))?;
        Ok(())
    }

    pub async fn remove_dir(&self, remote_path: &str) -> Result<()> {
        let norm = normalize_remote(remote_path);
        self.raw
            .rmdir(norm.as_str())
            .await
            .map_err(|e| Error::Sftp(format!("rmdir {norm}: {e}")))?;
        Ok(())
    }

    pub async fn open_read(&self, remote_path: &str) -> Result<String> {
        let norm = normalize_remote(remote_path);
        let handle = self
            .raw
            .open(norm.as_str(), OpenFlags::READ, FileAttributes::empty())
            .await
            .map_err(|e| Error::Sftp(format!("open(R) {norm}: {e}")))?;
        Ok(handle.handle)
    }

    pub async fn open_write(&self, remote_path: &str, create_truncate: bool) -> Result<String> {
        let norm = normalize_remote(remote_path);
        let flags = if create_truncate {
            OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE
        } else {
            OpenFlags::WRITE | OpenFlags::CREATE
        };
        let handle = self
            .raw
            .open(norm.as_str(), flags, FileAttributes::empty())
            .await
            .map_err(|e| Error::Sftp(format!("open(W) {norm}: {e}")))?;
        Ok(handle.handle)
    }
}

/// Persistent pool of authenticated SSH/SFTP workers for high-throughput parallel transfers.
/// Keeps a dedicated control connection for UI browsing and shell commands, plus up to
/// `max_slots` reusable transfer connections.
pub struct ConnectionPool {
    profile: ConnectionProfile,
    creds: AuthCredentials,
    trust_any: bool,
    control: Arc<SftpWorker>,
    idle: Mutex<VecDeque<Arc<SftpWorker>>>,
    permits: Arc<Semaphore>,
}

impl ConnectionPool {
    pub async fn connect(
        profile: ConnectionProfile,
        creds: AuthCredentials,
        max_slots: usize,
        trust_any: bool,
    ) -> Result<Self> {
        let control = Arc::new(SftpWorker::connect(&profile, &creds, trust_any).await?);
        Ok(Self {
            profile,
            creds,
            trust_any,
            control,
            idle: Mutex::new(VecDeque::new()),
            permits: Arc::new(Semaphore::new(max_slots.max(1))),
        })
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// Dedicated control connection for browsing, metadata, and SSH shell commands.
    pub fn control(&self) -> Arc<SftpWorker> {
        self.control.clone()
    }

    /// Checkout a persistent transfer worker (reusing an idle connection or opening one lazily).
    pub async fn checkout(&self) -> Result<PooledWorker<'_>> {
        let permit = self
            .permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::NotConnected)?;

        if let Some(worker) = self.idle.lock().pop_front() {
            return Ok(PooledWorker {
                pool: self,
                worker: Some(worker),
                _permit: permit,
                broken: false,
            });
        }

        let worker = Arc::new(
            SftpWorker::connect(&self.profile, &self.creds, self.trust_any).await?,
        );
        Ok(PooledWorker {
            pool: self,
            worker: Some(worker),
            _permit: permit,
            broken: false,
        })
    }

    fn return_worker(&self, worker: Arc<SftpWorker>) {
        self.idle.lock().push_back(worker);
    }

    /// Close all pooled idle connections (called on disconnect).
    pub fn close_idle(&self) {
        let workers: Vec<Arc<SftpWorker>> = self.idle.lock().drain(..).collect();
        for w in workers {
            let _ = w.raw.close_session();
        }
    }
}

pub struct PooledWorker<'a> {
    pool: &'a ConnectionPool,
    worker: Option<Arc<SftpWorker>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
    broken: bool,
}

impl<'a> PooledWorker<'a> {
    pub fn get(&self) -> &Arc<SftpWorker> {
        self.worker.as_ref().expect("worker present")
    }

    /// Mark this connection as broken so it is discarded rather than returned to the pool.
    pub fn mark_broken(&mut self) {
        self.broken = true;
    }
}

impl<'a> Drop for PooledWorker<'a> {
    fn drop(&mut self) {
        if let Some(w) = self.worker.take() {
            if !self.broken && !w.should_recycle() {
                self.pool.return_worker(w);
            } else {
                let _ = w.raw.close_session();
            }
        }
    }
}
