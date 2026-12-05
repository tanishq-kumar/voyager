//! Network, protocol, and connection pool error types for Voyager OGM.

use thiserror::Error;

/// Result alias for network and connection operations.
pub type Result<T> = std::result::Result<T, NetError>;

/// Structured database error details carried by [`NetError::DatabaseError`].
///
/// The statement is the query that failed, with credentials redacted by the
/// caller. Positions are optional because not every engine reports them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DatabaseErrorDetails {
    /// Human-readable error message, including the engine-native status code.
    pub message: String,
    /// Statement that failed, when the driver knows it.
    pub statement: Option<String>,
    /// Suggested fix from the engine or Voyager, when available.
    pub hint: Option<String>,
    /// Source position of the error in the statement, when available.
    pub position: Option<crate::engine::NotificationPosition>,
}

impl std::fmt::Display for DatabaseErrorDetails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl DatabaseErrorDetails {
    /// Creates details from a complete message, with no statement, hint or position yet.
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            ..Self::default()
        }
    }

    /// Attaches the failing statement and fills any missing line/column values from it.
    pub fn with_statement(mut self, statement: impl Into<String>) -> Self {
        let statement = statement.into();
        self.statement = Some(statement);
        self.fill_line_column();
        self
    }

    /// Attaches a hint suggested by the engine or Voyager.
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Attaches a raw source position and fills line/column from the statement when possible.
    pub fn with_position(mut self, position: crate::engine::NotificationPosition) -> Self {
        self.position = Some(position);
        self.fill_line_column();
        self
    }

    /// Computes 1-based line and column values when only a 0-based offset is known.
    pub fn fill_line_column(&mut self) {
        let (Some(statement), Some(position)) = (self.statement.as_deref(), self.position.as_mut())
        else {
            return;
        };
        let Some(offset) = position.offset else {
            return;
        };
        let char_offset = usize::try_from(offset).unwrap_or(usize::MAX);
        let byte_offset = statement
            .char_indices()
            .nth(char_offset)
            .map(|(index, _)| index)
            .unwrap_or(statement.len());
        let before = &statement[..byte_offset];
        position.line = Some(before.chars().filter(|&c| c == '\n').count() as u64 + 1);
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        position.column = Some(before[line_start..].chars().count() as u64 + 1);
    }
}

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

    /// Database execution error carrying the failing statement, hint and source position.
    #[error("{0}")]
    DatabaseError(Box<DatabaseErrorDetails>),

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

fn number_after(haystack: &str, needle: &str) -> Option<u64> {
    let start = haystack.find(needle)? + needle.len();
    let digits: String = haystack[start..]
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Extracts a source position from engine error text when structured metadata is absent.
///
/// Recognizes Neo4j `(line 1, column 11 (offset: 10))`, Memgraph `line 1 position 11`,
/// and FalkorDB `pos 9` suffixes. Offsets are stored 0-based; line and column are 1-based.
pub fn position_from_error_message(message: &str) -> Option<crate::engine::NotificationPosition> {
    let line = number_after(message, "line ");
    let column = number_after(message, "column ").or_else(|| number_after(message, "position "));
    let offset = number_after(message, "(offset: ")
        .or_else(|| number_after(message, "offset: "))
        .or_else(|| number_after(message, "pos "));
    if offset.is_none() && line.is_none() && column.is_none() {
        return None;
    }
    Some(crate::engine::NotificationPosition {
        offset,
        line,
        column,
    })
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
            Self::DatabaseError(details) => {
                if let Some(sp) = crate::circuit::find_semantic_pattern(&details.message) {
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

    /// Returns structured statement, hint and position details for database errors.
    pub fn database_details(&self) -> Option<&DatabaseErrorDetails> {
        match self {
            Self::DatabaseError(details) => Some(details),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_column_uses_character_offsets_for_unicode_statements() {
        let details = DatabaseErrorDetails::new("syntax error")
            .with_statement("MATCH (é) RETRUN n")
            .with_position(crate::engine::NotificationPosition {
                offset: Some(11),
                line: None,
                column: None,
            });
        let position = details.position.expect("position");
        assert_eq!(position.line, Some(1));
        assert_eq!(position.column, Some(12));
    }
}
