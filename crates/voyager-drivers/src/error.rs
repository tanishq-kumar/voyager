//! Network, protocol, and connection pool error types for Voyager OGM.

use thiserror::Error;

/// Result alias for network and connection operations.
pub type Result<T> = std::result::Result<T, NetError>;

/// Represents errors that can occur during network transport, connection pooling, and protocol parsing.
#[derive(Debug, Error)]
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
                } else if crate::circuit::extract_sqlstate(msg).is_some()
                    || crate::circuit::is_falkor_syntax_error(msg)
                {
                    crate::circuit::classify_native_database_message(msg)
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
            Self::ExecutionError(msg) => crate::circuit::classify_native_database_message(msg),
            Self::IoError(_) => voyager_ogm::ErrorCode::IoError,
            Self::CoreError(e) => e.code(),
            Self::ArrowError(_) => voyager_ogm::ErrorCode::ArrowError,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_error_codes_match_the_bridge_transient_sqlstates() {
        let timeout = NetError::ExecutionError(
            "ERROR: canceling statement due to statement timeout (SQLSTATE 57014)".to_string(),
        );
        assert_eq!(timeout.code(), voyager_ogm::ErrorCode::Timeout);
        assert_eq!(
            crate::circuit::classify_net_error(&timeout),
            crate::circuit::ErrorClassification::Transient
        );

        let connection = NetError::ProtocolError("connection failure (SQLSTATE 08006)".to_string());
        assert_eq!(connection.code(), voyager_ogm::ErrorCode::ConnectionFailed);

        let transaction =
            NetError::ExecutionError("current transaction is aborted (SQLSTATE 25P02)".to_string());
        assert_eq!(transaction.code(), voyager_ogm::ErrorCode::TransactionError);

        let falkor = NetError::ExecutionError(
            "Invalid input 'RETRUN': expected end of input, errCtx: RETRUN 1, pos 0".to_string(),
        );
        assert_eq!(falkor.code(), voyager_ogm::ErrorCode::InvalidClause);
        assert!(falkor.code().is_semantic());
    }

    #[test]
    fn protocol_errors_without_sqlstate_keep_the_protocol_code() {
        let error = NetError::ProtocolError("Unexpected PostgreSQL message".to_string());
        assert_eq!(error.code(), voyager_ogm::ErrorCode::ProtocolError);
    }
}
