//! Network, protocol, and connection pool error types for Voyager OGM.

use thiserror::Error;

/// Result alias for network and connection operations.
pub type Result<T> = std::result::Result<T, NetError>;

/// Represents errors that can occur during network transport, connection pooling, and protocol parsing.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NetError {
    /// Failed to establish a physical socket connection to the target database host.
    #[error("{0}")]
    ConnectionFailed(String),

    /// Database rejected the authentication credentials.
    #[error("Authentication failed: {0}")]
    AuthenticationFailed(String),

    /// Connection pool is exhausted and the acquire timeout elapsed.
    #[error("Connection pool exhausted: {0}")]
    PoolExhausted(String),

    /// An asynchronous network socket operation timed out.
    #[error("Network operation timed out: {0}")]
    Timeout(String),

    /// A protocol framing or serialization error occurred.
    #[error("Protocol error: {0}")]
    ProtocolError(String),

    /// A TLS handshake or certificate validation error occurred.
    #[error("TLS negotiation failed: {0}")]
    TlsError(String),

    /// The connection or pool was closed while an operation was in progress.
    #[error("Connection closed: {0}")]
    Closed(String),

    /// Invalid or malformed connection URI string.
    #[error("Invalid connection URI: {0}")]
    InvalidUri(String),

    /// Transaction state error (e.g. committing an already committed transaction).
    #[error("Transaction error: {0}")]
    TransactionError(String),

    /// Schema, DDL, or constraint operation failed on the target engine.
    #[error("Schema error: {0}")]
    SchemaError(String),

    /// Query or command execution error returned by the database engine.
    #[error("Execution error: {0}")]
    ExecutionError(String),

    /// Underlying I/O error from network sockets.
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),

    /// Voyager Core AST compiler or emitter error.
    #[error("Core compiler error: {0}")]
    CoreError(#[from] voyager_ogm::Error),

    /// Apache Arrow record batch or schema serialization error.
    #[error("Arrow serialization error: {0}")]
    ArrowError(#[from] arrow_schema::ArrowError),

    /// In-flight operation cancelled via [`crate::CancelHandle`].
    #[error("Operation cancelled: {0}")]
    Cancelled(String),

    /// Caller passed an execution option unsupported by the target backend.
    #[error("Unsupported option: {0}")]
    UnsupportedOption(String),

    /// Write or schema-mutating operation rejected in read-only mode.
    #[error("Read-only violation: {0}")]
    ReadOnlyViolation(String),

    /// Target PostgreSQL server lacks SQL/PGQ property graph support.
    #[error("{message}")]
    PostgresPgqUnavailable {
        /// Actionable guidance naming supported alternatives.
        message: String,
        /// PostgreSQL server version reported by the probe, when known.
        server_version: Option<String>,
    },
}

impl NetError {
    /// Returns the machine-readable diagnostic error code for this network or protocol error.
    pub fn code(&self) -> voyager_ogm::ErrorCode {
        match self {
            Self::ConnectionFailed(_) => voyager_ogm::ErrorCode::ConnectionFailed,
            Self::AuthenticationFailed(_) => voyager_ogm::ErrorCode::AuthenticationFailed,
            Self::PoolExhausted(_) => voyager_ogm::ErrorCode::PoolExhausted,
            Self::Timeout(_) => voyager_ogm::ErrorCode::Timeout,
            Self::ProtocolError(msg) => {
                if msg.contains("exceeds available buffer") {
                    voyager_ogm::ErrorCode::ClaimedSizeExceedsBuffer
                } else if let Some(sp) = crate::circuit::find_semantic_pattern(msg) {
                    sp.code
                } else {
                    voyager_ogm::ErrorCode::ProtocolError
                }
            }
            Self::TlsError(_) => voyager_ogm::ErrorCode::TlsError,
            Self::Closed(_) => voyager_ogm::ErrorCode::Closed,
            Self::InvalidUri(_) => voyager_ogm::ErrorCode::InvalidUri,
            Self::TransactionError(_) => voyager_ogm::ErrorCode::TransactionError,
            Self::SchemaError(_) => voyager_ogm::ErrorCode::SchemaError,
            Self::ExecutionError(msg) => {
                if let Some(sp) = crate::circuit::find_semantic_pattern(msg) {
                    sp.code
                } else {
                    voyager_ogm::ErrorCode::ExecutionError
                }
            }
            Self::IoError(_) => voyager_ogm::ErrorCode::IoError,
            Self::CoreError(e) => e.code(),
            Self::ArrowError(_) => voyager_ogm::ErrorCode::ArrowError,
            Self::Cancelled(_) => voyager_ogm::ErrorCode::Cancelled,
            Self::UnsupportedOption(_) => voyager_ogm::ErrorCode::UnsupportedOption,
            Self::ReadOnlyViolation(_) => voyager_ogm::ErrorCode::ReadOnlyViolation,
            Self::PostgresPgqUnavailable { .. } => voyager_ogm::ErrorCode::PostgresPgqUnavailable,
        }
    }
}
