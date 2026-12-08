use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("SSH error: {0}")]
    Ssh(String),

    #[error("SFTP error: {0}")]
    Sftp(String),

    #[error("Host key mismatch for {host}:{port} (expected pinned key, got {got_fingerprint})")]
    HostKeyMismatch {
        host: String,
        port: u16,
        got_fingerprint: String,
    },

    #[error("Host key not trusted for {host}:{port}: {fingerprint}")]
    HostKeyUntrusted {
        host: String,
        port: u16,
        public_key: String,
        fingerprint: String,
    },

    #[error("Authentication failed: {0}")]
    AuthFailed(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("Serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("Keyring error: {0}")]
    Keyring(String),

    #[error("Invalid path: {0}")]
    InvalidPath(String),

    #[error("Transfer cancelled")]
    Cancelled,

    #[error("Transfer paused")]
    Paused,

    #[error("Not connected")]
    NotConnected,

    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, Error>;
