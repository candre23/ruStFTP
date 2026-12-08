use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Saved server connection profile (passwords are stored in the OS keyring, never in JSON).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionProfile {
    pub name: String,
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    #[serde(default = "default_start_path")]
    pub start_path: String,
    #[serde(default)]
    pub local_path: String,
    #[serde(default)]
    pub key_file: String,
    #[serde(default)]
    pub known_hosts: String,
    /// Pinned OpenSSH public key line (`<algo> <base64>`), set on first-use trust.
    #[serde(default)]
    pub host_keys: String,
}

fn default_port() -> u16 {
    22
}

fn default_start_path() -> String {
    "/".to_string()
}

impl Default for ConnectionProfile {
    fn default() -> Self {
        Self {
            name: String::new(),
            host: String::new(),
            port: 22,
            user: String::new(),
            start_path: "/".to_string(),
            local_path: String::new(),
            key_file: String::new(),
            known_hosts: String::new(),
            host_keys: String::new(),
        }
    }
}

/// Runtime credentials used when opening SSH connections.
#[derive(Debug, Clone)]
pub struct AuthCredentials {
    pub password: Option<String>,
    pub key_file: Option<PathBuf>,
    pub key_passphrase: Option<String>,
}

/// Host key information returned by probing an SSH server prior to authentication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostKeyProbe {
    pub host: String,
    pub port: u16,
    /// OpenSSH format: `<key-type> <base64>`
    pub public_key: String,
    /// `SHA256:<base64>` fingerprint
    pub fingerprint: String,
}

/// A single entry in a remote directory listing or recursive scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteEntry {
    /// Name of the file or directory (basename).
    pub name: String,
    /// Full remote POSIX path (normalized).
    pub path: String,
    /// Path relative to the scanned root (populated during recursive scans).
    #[serde(default)]
    pub rel_path: String,
    pub is_dir: bool,
    pub size: u64,
    /// Unix timestamp in seconds (UTC), if available.
    pub mtime: Option<i64>,
}

/// Aggregate folder statistics (for Properties dialog or CLI `stat`).
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct FolderStats {
    pub files: u64,
    pub folders: u64,
    pub total_bytes: u64,
}

/// How to handle destination files that already exist.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConflictPolicy {
    SkipExisting,
    #[default]
    OverwriteIfSizeDiffers,
    OverwriteAll,
}

impl std::fmt::Display for ConflictPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SkipExisting => write!(f, "Skip existing files"),
            Self::OverwriteIfSizeDiffers => write!(f, "Overwrite only when sizes differ"),
            Self::OverwriteAll => write!(f, "Overwrite all existing files"),
        }
    }
}

/// Application theme preference.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

/// Engine and UI settings persisted on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppSettings {
    /// Total unified worker slots shared across whole files and multi-part chunks.
    #[serde(default = "default_max_slots")]
    pub max_slots: usize,
    /// Files at or above this size (in MiB) are split into dynamic chunks.
    #[serde(default = "default_multipart_threshold_mb")]
    pub multipart_threshold_mb: u64,
    /// Size of each dynamic chunk (in MiB) for multi-part transfers.
    #[serde(default = "default_chunk_size_mb")]
    pub chunk_size_mb: u64,
    /// Number of in-flight SFTP read/write packets pipelined per slot.
    #[serde(default = "default_pipeline_depth")]
    pub pipeline_depth: usize,
    /// Size of each SFTP read/write packet (in KiB).
    #[serde(default = "default_packet_size_kb")]
    pub packet_size_kb: usize,
    /// Allow multi-part SFTP uploads (requires server random-write support).
    #[serde(default)]
    pub multipart_upload: bool,
    /// Use SSH shell acceleration (fast scan, quick delete) when available.
    #[serde(default = "default_true")]
    pub ssh_acceleration: bool,
    /// Default conflict resolution policy.
    #[serde(default)]
    pub default_conflict_policy: ConflictPolicy,
    /// UI theme.
    #[serde(default)]
    pub theme: ThemeMode,
}

fn default_max_slots() -> usize {
    8
}
fn default_multipart_threshold_mb() -> u64 {
    32
}
fn default_chunk_size_mb() -> u64 {
    16
}
fn default_pipeline_depth() -> usize {
    32
}
fn default_packet_size_kb() -> usize {
    128
}
fn default_true() -> bool {
    true
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            max_slots: default_max_slots(),
            multipart_threshold_mb: default_multipart_threshold_mb(),
            chunk_size_mb: default_chunk_size_mb(),
            pipeline_depth: default_pipeline_depth(),
            packet_size_kb: default_packet_size_kb(),
            multipart_upload: false,
            ssh_acceleration: true,
            default_conflict_policy: ConflictPolicy::OverwriteIfSizeDiffers,
            theme: ThemeMode::Light,
        }
    }
}

impl AppSettings {
    pub fn clamp(&mut self) {
        self.max_slots = self.max_slots.clamp(1, 32);
        self.multipart_threshold_mb = self.multipart_threshold_mb.clamp(1, 102_400);
        self.chunk_size_mb = self.chunk_size_mb.clamp(1, 512);
        self.pipeline_depth = self.pipeline_depth.clamp(1, 128);
        self.packet_size_kb = self.packet_size_kb.clamp(16, 256);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferDirection {
    Download,
    Upload,
}

pub type JobId = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobStatus {
    Scanning,
    Queued,
    Running,
    Paused,
    Complete,
    Cancelled,
    Failed(String),
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Complete | Self::Cancelled | Self::Failed(_))
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Scanning | Self::Queued | Self::Running)
    }

    pub fn label(&self) -> String {
        match self {
            Self::Scanning => "Scanning...".to_string(),
            Self::Queued => "Queued".to_string(),
            Self::Running => "Running".to_string(),
            Self::Paused => "Paused".to_string(),
            Self::Complete => "Complete".to_string(),
            Self::Cancelled => "Cancelled".to_string(),
            Self::Failed(e) => format!("Failed: {e}"),
        }
    }
}

/// Live snapshot of a single queued/running/completed transfer job.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSnapshot {
    pub id: JobId,
    pub name: String,
    pub direction: TransferDirection,
    pub is_dir: bool,
    pub remote_path: String,
    pub local_path: PathBuf,
    pub policy: ConflictPolicy,
    pub status: JobStatus,
    pub total_bytes: u64,
    pub completed_bytes: u64,
    pub total_files: u64,
    pub completed_files: u64,
    pub skipped_files: u64,
    pub active_slots: usize,
    pub speed_bps: f64,
    pub eta_seconds: Option<f64>,
    pub percent: f32,
}

/// Live aggregate telemetry for the whole transfer engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EngineSnapshot {
    pub jobs: Vec<JobSnapshot>,
    pub total_download_bps: f64,
    pub total_upload_bps: f64,
    pub queue_completed_bytes: u64,
    pub queue_total_bytes: u64,
    pub queue_eta_seconds: Option<f64>,
    pub active_slots: usize,
    pub max_slots: usize,
    pub ssh_accel_active: bool,
}
