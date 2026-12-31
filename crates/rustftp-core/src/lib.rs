pub mod accel;
pub mod error;
pub mod path;
pub mod resume;
pub mod scheduler;
pub mod ssh;
pub mod storage;
pub mod types;

pub use error::{Error, Result};
pub use path::{
    fmt_bytes, format_eta, join_remote, normalize_remote, parent_remote, sanitize_component,
    sanitize_rel_path, TargetOs,
};
pub use scheduler::{ConflictCheckResult, TransferEngine, TransferRequest};
pub use ssh::probe_host_key;
pub use types::{
    AppSettings, AuthCredentials, ConflictPolicy, ConnectionProfile, EngineSnapshot, FolderStats,
    HostKeyProbe, JobId, JobSnapshot, JobStatus, RemoteEntry, ThemeMode, TransferDirection,
};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
