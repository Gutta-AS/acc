//! Error types for `acc-sync`.

use thiserror::Error;

/// Result alias for `acc-sync`.
pub type Result<T> = std::result::Result<T, SyncError>;

/// Errors produced by the sync store, snapshot restore, or host sync driver.
#[derive(Debug, Error)]
pub enum SyncError {
    #[error("unsupported sync snapshot version {found} (expected {expected})")]
    UnsupportedSnapshotVersion { found: u32, expected: u32 },

    #[error("unknown host {0:?}")]
    UnknownHost(String),

    #[error("unknown session {session_id:?} on host {host_id:?}")]
    UnknownSession { host_id: String, session_id: String },

    #[error("host sync error: {0}")]
    Host(String),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
}
