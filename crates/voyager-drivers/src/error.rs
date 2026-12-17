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
    ///
    /// Values already reported by the server are never overwritten; only missing
    /// line or column fields are filled from the offset.
    pub fn fill_line_column(&mut self) {
        let (Some(statement), Some(position)) = (self.statement.as_deref(), self.position.as_mut())
        else {
            return;
        };
        if position.line.is_some() && position.column.is_some() {
            return;
        }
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
        if position.line.is_none() {
            position.line = Some(before.chars().filter(|&c| c == '\n').count() as u64 + 1);
        }
        if position.column.is_none() {
            let line_start = before.rfind('\n').map_or(0, |index| index + 1);
            position.column = Some(before[line_start..].chars().count() as u64 + 1);
        }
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

    /// The target engine does not support the requested operation.
    #[error("{0}")]
    UnsupportedFeature(String),

    /// Write or schema-mutating operation rejected in read-only mode.
    #[error("Read-only violation: {0}")]
    ReadOnlyViolation(String),

    /// PostgreSQL or Apache AGE query text ends inside a string, quoted identifier, comment, or
    /// dollar-quoted string, so the driver cannot classify it for COPY or read-only guardrails.
    #[error("Unterminated query text: {0}")]
    UnterminatedQueryText(String),

    /// A parameter map key is not a placeholder-shaped identifier.
    #[error("Invalid parameter name: {0}")]
    InvalidParameterName(String),

    /// Target PostgreSQL server lacks SQL/PGQ property graph support.
    #[error("{message}")]
    PostgresPgqUnavailable {
        /// Actionable guidance naming supported alternatives.
        message: String,
        /// PostgreSQL server version reported by the probe, when known.
        server_version: Option<String>,
    },
}

fn leading_number(text: &str) -> Option<(u64, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    if end == 0 {
        return None;
    }
    let number = text[..end].parse().ok()?;
    Some((number, &text[end..]))
}

fn trailing_punctuation_only(text: &str) -> bool {
    text.chars().all(|c| c == ')' || c.is_whitespace())
}

fn parse_neo4j_position(text: &str) -> Option<crate::engine::NotificationPosition> {
    let rest = text.strip_prefix("line ")?;
    let (line, rest) = leading_number(rest)?;
    let rest = rest
        .strip_prefix(", column ")
        .or_else(|| rest.strip_prefix(", position "))?;
    let (column, rest) = leading_number(rest)?;
    let (offset, rest) = if let Some(rest) = rest.strip_prefix(" (offset: ") {
        let (offset, rest) = leading_number(rest)?;
        let rest = rest.strip_prefix(')')?;
        (Some(offset), rest)
    } else {
        (None, rest)
    };
    if !trailing_punctuation_only(rest) {
        return None;
    }
    Some(crate::engine::NotificationPosition {
        offset,
        line: Some(line),
        column: Some(column),
    })
}

fn parse_line_position(text: &str) -> Option<crate::engine::NotificationPosition> {
    let rest = text.strip_prefix("line ")?;
    let (line, rest) = leading_number(rest)?;
    let rest = rest.strip_prefix(", ").unwrap_or(rest);
    let rest = rest
        .strip_prefix("position ")
        .or_else(|| rest.strip_prefix("column "))?;
    let (column, rest) = leading_number(rest)?;
    if !trailing_punctuation_only(rest) {
        return None;
    }
    Some(crate::engine::NotificationPosition {
        offset: None,
        line: Some(line),
        column: Some(column),
    })
}

fn parse_falkordb_position(text: &str) -> Option<crate::engine::NotificationPosition> {
    let rest = text.strip_prefix("pos ")?;
    let (offset, rest) = leading_number(rest)?;
    if !trailing_punctuation_only(rest) {
        return None;
    }
    Some(crate::engine::NotificationPosition {
        offset: Some(offset),
        line: None,
        column: None,
    })
}

fn parse_line_position_prefix(text: &str) -> Option<crate::engine::NotificationPosition> {
    let rest = text.strip_prefix("line ")?;
    let (line, rest) = leading_number(rest)?;
    let rest = rest.trim_start();
    let rest = rest.strip_prefix(", ").unwrap_or(rest);
    let rest = rest
        .strip_prefix("position ")
        .or_else(|| rest.strip_prefix("column "))?;
    let (column, _rest) = leading_number(rest)?;
    Some(crate::engine::NotificationPosition {
        offset: None,
        line: Some(line),
        column: Some(column),
    })
}

fn find_neo4j_suffix(message: &str) -> Option<crate::engine::NotificationPosition> {
    let mut search = message;
    while let Some(start) = search.rfind("(line ") {
        let line = &search[start + 1..];
        let line = line.split('\n').next().unwrap_or(line);
        if let Some(position) = parse_neo4j_position(line) {
            return Some(position);
        }
        search = &search[..start];
    }
    None
}

/// Extracts a source position from the trailing position suffix of engine error text.
///
/// Recognizes Neo4j `(line 1, column 11 (offset: 10))`, Memgraph `line 1 position 11`,
/// and FalkorDB `pos 9` suffixes. Only complete server-provided suffix shapes are
/// parsed, never arbitrary text echoed from the failing statement. Memgraph's
/// server-provided `Error on line N position C` prefix is also accepted. Offsets are
/// stored as reported; line and column are 1-based.
pub fn position_from_error_message(message: &str) -> Option<crate::engine::NotificationPosition> {
    if let Some(position) = find_neo4j_suffix(message) {
        return Some(position);
    }
    let tail = message.rsplit('\n').next().unwrap_or(message).trim_end();
    if let Some(start) = tail.rfind("line ") {
        if let Some(position) = parse_line_position(&tail[start..]) {
            return Some(position);
        }
    }
    if let Some(start) = tail.rfind("pos ") {
        if let Some(position) = parse_falkordb_position(&tail[start..]) {
            return Some(position);
        }
    }
    let first_line = message.split('\n').next().unwrap_or(message);
    if let Some((_, rest)) = first_line.split_once("Error on line ") {
        return parse_line_position_prefix(&format!("line {rest}"));
    }
    parse_line_position_prefix(first_line)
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
                } else if let Some(code) = crate::circuit::find_semantic_code(msg) {
                    code
                } else {
                    voyager_ogm::ErrorCode::ProtocolError
                }
            }
            Self::TlsError(_) => voyager_ogm::ErrorCode::TlsError,
            Self::Closed(_) => voyager_ogm::ErrorCode::Closed,
            Self::InvalidUri(_) => voyager_ogm::ErrorCode::InvalidUri,
            Self::TransactionError(_) => voyager_ogm::ErrorCode::TransactionError,
            Self::SchemaError(_) => voyager_ogm::ErrorCode::SchemaError,
            Self::ExecutionError(msg) => crate::circuit::classify_native_database_message(msg),
            Self::DatabaseError(details) => {
                crate::circuit::classify_native_database_message(&details.message)
            }
            Self::IoError(_) => voyager_ogm::ErrorCode::IoError,
            Self::CoreError(e) => e.code(),
            Self::ArrowError(_) => voyager_ogm::ErrorCode::ArrowError,
            Self::Cancelled(_) => voyager_ogm::ErrorCode::Cancelled,
            Self::UnsupportedOption(_) => voyager_ogm::ErrorCode::UnsupportedOption,
            Self::UnsupportedFeature(_) => voyager_ogm::ErrorCode::UnsupportedFeature,
            Self::ReadOnlyViolation(_) => voyager_ogm::ErrorCode::ReadOnlyViolation,
            Self::UnterminatedQueryText(_) => voyager_ogm::ErrorCode::UnterminatedQueryText,
            Self::InvalidParameterName(_) => voyager_ogm::ErrorCode::InvalidInput,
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

    #[test]
    fn server_line_and_column_are_never_overwritten_from_an_offset() {
        let details = DatabaseErrorDetails::new("syntax error")
            .with_statement("MATCH (n) RETRUN n")
            .with_position(crate::engine::NotificationPosition {
                offset: Some(10),
                line: Some(7),
                column: Some(3),
            });
        let position = details.position.expect("position");
        assert_eq!(position.line, Some(7));
        assert_eq!(position.column, Some(3));
        assert_eq!(position.offset, Some(10));
    }

    #[test]
    fn position_parser_reads_only_the_trailing_suffix() {
        let echoed = "MATCH (n) WHERE n.note = '(line 9, column 9 (offset: 99))' RETRUN n\n";
        assert_eq!(position_from_error_message(echoed), None);

        let neo4j = "Invalid input 'R' in \"RETRUN n\"\n(line 1, column 11 (offset: 10))";
        let position = position_from_error_message(neo4j).expect("neo4j suffix");
        assert_eq!(position.line, Some(1));
        assert_eq!(position.column, Some(11));
        assert_eq!(position.offset, Some(10));

        let falkordb = "err at pos 9";
        let position = position_from_error_message(falkordb).expect("falkordb suffix");
        assert_eq!(position.offset, Some(9));
        assert_eq!(position.line, None);

        let memgraph =
            "Error on line 1 position 11. The underlying parsing error is mismatched input";
        let position = position_from_error_message(memgraph).expect("memgraph prefix");
        assert_eq!(position.line, Some(1));
        assert_eq!(position.column, Some(11));
    }

    #[test]
    fn database_error_code_uses_sqlstate_and_neo4j_status() {
        let sqlstate = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "ERROR: syntax error (SQLSTATE 42601)",
        )));
        assert_eq!(sqlstate.code(), voyager_ogm::ErrorCode::InvalidClause);
        assert!(sqlstate.code().is_semantic());

        let constraint = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "ERROR: duplicate key value violates unique constraint (SQLSTATE 23505)",
        )));
        assert_eq!(constraint.code(), voyager_ogm::ErrorCode::UniqueViolation);
        assert!(constraint.code().is_semantic());
        assert_eq!(
            crate::circuit::classify_net_error(&constraint),
            crate::circuit::ErrorClassification::Semantic
        );

        let neo4j = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "Neo.ClientError.Statement.SyntaxError: Invalid input 'R'",
        )));
        assert_eq!(neo4j.code(), voyager_ogm::ErrorCode::InvalidClause);
    }

    #[test]
    fn database_error_code_matches_the_bridge_transient_sqlstates() {
        let timeout = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "ERROR: canceling statement due to statement timeout (SQLSTATE 57014)",
        )));
        assert_eq!(timeout.code(), voyager_ogm::ErrorCode::Timeout);
        assert_eq!(
            crate::circuit::classify_net_error(&timeout),
            crate::circuit::ErrorClassification::Transient
        );

        let connection = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "connection failure (SQLSTATE 08006)",
        )));
        assert_eq!(connection.code(), voyager_ogm::ErrorCode::ConnectionFailed);

        let transaction = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "current transaction is aborted (SQLSTATE 25P02)",
        )));
        assert_eq!(transaction.code(), voyager_ogm::ErrorCode::TransactionError);

        let falkor = NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(
            "Invalid input 'RETRUN': expected end of input, errCtx: RETRUN 1, pos 0",
        )));
        assert_eq!(falkor.code(), voyager_ogm::ErrorCode::InvalidClause);
        assert!(falkor.code().is_semantic());
    }
}
