//! Thread-safe native connection circuit breaker, failure counters, cooldown timers, and backend routing.
//!
//! Provides [`CircuitRouter`], a thread-safe mutex-synchronized routing coordinator
//! that manages failover transitions between high-throughput native Rust engine
//! and fallback database bridges across concurrent threads and Tokio tasks.
//!
//! # State Machine
//! - [`CircuitState::Closed`]: Normal operation. All requests route to [`BackendRoute::Native`].
//!   Transient failures increment the failure counter; when `consecutive_failures >= failure_threshold`,
//!   the circuit trips to [`CircuitState::Open`].
//! - [`CircuitState::Open`]: Degradation state. Requests route to [`BackendRoute::Fallback`].
//!   Once the configured cooldown duration elapses, the circuit automatically transitions to [`CircuitState::HalfOpen`].
//! - [`CircuitState::HalfOpen`]: Trial recovery state. A single probe request routes to [`BackendRoute::Probe`].
//!   If the probe succeeds, the circuit returns to [`CircuitState::Closed`].
//!   If the probe fails with a transient error, the circuit immediately resets back to [`CircuitState::Open`].
//!
//! # Error Classification
//! Query syntax errors, schema constraint violations, missing parameters, and type errors are
//! classified as [`ErrorClassification::Semantic`]. Semantic errors never trip the circuit breaker,
//! as they are query-specific defects that would fail identically across all drivers. Only transport
//! timeouts, broken sockets, and pool exhaustion are classified as [`ErrorClassification::Transient`].

use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::error::NetError;
use voyager_ogm::ErrorCode;

/// Operational lifecycle state of a [`CircuitRouter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CircuitState {
    /// Normal operation: requests are routed to the primary native engine.
    Closed,
    /// Degradation state: primary engine tripped, requests routed to fallback bridge.
    Open,
    /// Trial recovery state: cooldown elapsed, trial probe permitted to test primary engine liveness.
    HalfOpen,
}

impl CircuitState {
    /// Returns the string representation of the state ("closed", "open", "half_open").
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Closed => "closed",
            Self::Open => "open",
            Self::HalfOpen => "half_open",
        }
    }

    /// Returns `true` if the state is [`CircuitState::Closed`].
    pub fn is_closed(&self) -> bool {
        matches!(self, Self::Closed)
    }

    /// Returns `true` if the state is [`CircuitState::Open`].
    pub fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }

    /// Returns `true` if the state is [`CircuitState::HalfOpen`].
    pub fn is_half_open(&self) -> bool {
        matches!(self, Self::HalfOpen)
    }
}

impl std::fmt::Display for CircuitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Execution destination determined by the [`CircuitRouter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BackendRoute {
    /// Route execution to high-throughput native Rust engine.
    Native,
    /// Route execution to fallback driver/bridge.
    Fallback,
    /// Single trial probe execution on native engine in `HalfOpen` state.
    Probe,
}

impl BackendRoute {
    /// Returns the string representation of the route ("native", "fallback", "probe").
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Native => "native",
            Self::Fallback => "fallback",
            Self::Probe => "probe",
        }
    }

    /// Returns `true` if routing to the native engine or probing.
    pub fn should_route_native(&self) -> bool {
        matches!(self, Self::Native | Self::Probe)
    }

    /// Returns `true` if routing to the fallback bridge.
    pub fn is_fallback(&self) -> bool {
        matches!(self, Self::Fallback)
    }
}

impl std::fmt::Display for BackendRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Classification of execution errors for circuit-breaker accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum ErrorClassification {
    /// Query syntax, semantic, type, or constraint error. Never trips the circuit breaker.
    Semantic,
    /// Network timeout, socket disconnect, pool exhaustion, or I/O failure. Counts towards circuit trip.
    Transient,
}

impl ErrorClassification {
    /// Returns the string representation ("semantic" or "transient").
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Semantic => "semantic",
            Self::Transient => "transient",
        }
    }

    /// Returns `true` if the error is semantic.
    pub fn is_semantic(&self) -> bool {
        matches!(self, Self::Semantic)
    }

    /// Returns `true` if the error is transient.
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Transient)
    }
}

impl std::fmt::Display for ErrorClassification {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Tagged semantic pattern mapping a known query defect substring to an explicit [`ErrorCode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemanticPattern {
    /// Substring pattern to match against error messages (case-insensitive).
    pub pattern: &'static str,
    /// Explicit machine-readable error code.
    pub code: ErrorCode,
}

/// Structured status pattern lookup table for semantic query errors.
pub const SEMANTIC_PATTERNS: &[SemanticPattern] = &[
    SemanticPattern {
        pattern: "syntaxerror",
        code: ErrorCode::InvalidClause,
    },
    SemanticPattern {
        pattern: "syntax error",
        code: ErrorCode::InvalidClause,
    },
    SemanticPattern {
        pattern: "mismatched input",
        code: ErrorCode::InvalidClause,
    },
    SemanticPattern {
        pattern: "semanticerror",
        code: ErrorCode::InvalidSpec,
    },
    SemanticPattern {
        pattern: "constraintvalidationfailed",
        code: ErrorCode::PropertyTypeMismatch,
    },
    SemanticPattern {
        pattern: "parametermissing",
        code: ErrorCode::MissingField,
    },
    SemanticPattern {
        pattern: "typeerror",
        code: ErrorCode::PropertyTypeMismatch,
    },
    SemanticPattern {
        pattern: "entitynotfound",
        code: ErrorCode::UnknownNodeLabel,
    },
    SemanticPattern {
        pattern: "unknown function",
        code: ErrorCode::UnknownFunction,
    },
    SemanticPattern {
        pattern: "invalid input",
        code: ErrorCode::InvalidSpec,
    },
    SemanticPattern {
        pattern: "already exists",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "violates unique constraint",
        code: ErrorCode::UniqueViolation,
    },
    SemanticPattern {
        pattern: "duplicate key",
        code: ErrorCode::UniqueViolation,
    },
    SemanticPattern {
        pattern: "violates not-null constraint",
        code: ErrorCode::NotNullViolation,
    },
    SemanticPattern {
        pattern: "violates foreign key constraint",
        code: ErrorCode::IncompatibleEndpoints,
    },
    SemanticPattern {
        pattern: "already indexed",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "no such index",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "constraint already exists",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "no such constraint",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "missing supporting exact-match index",
        code: ErrorCode::SchemaError,
    },
    SemanticPattern {
        pattern: "unique constraint violation",
        code: ErrorCode::UniqueViolation,
    },
    SemanticPattern {
        pattern: "mandatory constraint violation",
        code: ErrorCode::NotNullViolation,
    },
    SemanticPattern {
        pattern: "writing in read access mode not allowed",
        code: ErrorCode::ReadOnlyViolation,
    },
    SemanticPattern {
        pattern: "accessor type read and query type write are misaligned",
        code: ErrorCode::ReadOnlyViolation,
    },
    SemanticPattern {
        pattern: "graph.ro_query is to be executed only on read-only queries",
        code: ErrorCode::ReadOnlyViolation,
    },
    SemanticPattern {
        pattern: "database is opened in read-only mode",
        code: ErrorCode::ReadOnlyViolation,
    },
    SemanticPattern {
        pattern: "database is in read-only mode",
        code: ErrorCode::ReadOnlyViolation,
    },
    SemanticPattern {
        pattern: "which is attached in read-only mode",
        code: ErrorCode::ReadOnlyViolation,
    },
];

/// Finds the first matching semantic pattern in an error message.
pub fn find_semantic_pattern(error_msg: &str) -> Option<&'static SemanticPattern> {
    let lower = error_msg.to_lowercase();
    SEMANTIC_PATTERNS
        .iter()
        .find(|sp| lower.contains(sp.pattern))
}

/// Maps a PostgreSQL-family SQLSTATE to the registered [`ErrorCode`] for that failure.
///
/// SQLSTATE is authoritative when present; callers only fall back to message
/// keywords for engines that do not report a diagnostic code.
pub fn error_code_for_sqlstate(sqlstate: &str) -> Option<ErrorCode> {
    let code = sqlstate.trim().to_ascii_uppercase();
    match code.as_str() {
        // undefined_table: missing relation/table, which the registry describes as a
        // missing label/relation/entity.
        "42P01" => Some(ErrorCode::UnknownNodeLabel),
        // undefined_column: missing property/column.
        "42703" => Some(ErrorCode::UnknownProperty),
        // invalid_catalog_name: missing database.
        "3D000" => Some(ErrorCode::UnknownDatabase),
        // undefined_function: missing server-side function.
        "42883" => Some(ErrorCode::UnknownFunction),
        // unique_violation.
        "23505" => Some(ErrorCode::UniqueViolation),
        // foreign_key_violation: incompatible relation endpoints.
        "23503" => Some(ErrorCode::IncompatibleEndpoints),
        // not_null_violation.
        "23502" => Some(ErrorCode::NotNullViolation),
        // invalid_text_representation: a value cannot be parsed as its declared type.
        "22P02" => Some(ErrorCode::PropertyTypeMismatch),
        // invalid_schema_name: the graph or schema namespace does not exist.
        "3F000" => Some(ErrorCode::UnknownGraph),
        // undefined_object: a constraint, index, type, or role does not exist.
        "42704" => Some(ErrorCode::SchemaError),
        _ => None,
    }
}

/// Maps a Neo4j/Memgraph Bolt status code to the registered [`ErrorCode`] for that status.
pub fn error_code_for_neo4j_status(status: &str) -> Option<ErrorCode> {
    let status = status.trim().to_ascii_lowercase();
    match status.as_str() {
        "neo.clienterror.statement.syntaxerror" => Some(ErrorCode::InvalidClause),
        "neo.clienterror.statement.semanticerror" => Some(ErrorCode::InvalidSpec),
        "neo.clienterror.statement.parametermissing" => Some(ErrorCode::MissingField),
        "neo.clienterror.statement.typeerror" => Some(ErrorCode::PropertyTypeMismatch),
        "neo.clienterror.schema.entitynotfound" => Some(ErrorCode::UnknownNodeLabel),
        "neo.clienterror.schema.constraintvalidationfailed" => {
            Some(ErrorCode::PropertyTypeMismatch)
        }
        "neo.clienterror.database.databasenotfound" => Some(ErrorCode::UnknownDatabase),
        _ => None,
    }
}

fn first_neo4j_status(message: &str) -> Option<&str> {
    let mut search = message;
    while let Some(idx) = search.find("Neo.") {
        let candidate = &search[idx..];
        let end = candidate
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_'))
            .unwrap_or(candidate.len());
        let token = candidate[..end].trim_end_matches('.');
        if error_code_for_neo4j_status(token).is_some() {
            return Some(token);
        }
        search = &search[idx + 4..];
    }
    None
}

/// Extracts the SQLSTATE from the parenthesized suffix that the PostgreSQL
/// diagnostic formatter appends to a server error.
///
/// Only the last `(SQLSTATE XXXXX)` occurrence is used. Value text echoed in the
/// primary message (for example an invalid integer literal that itself contains
/// `SQLSTATE 23505`) therefore cannot override the code the server actually
/// reported, while an appended connection detail after the suffix is tolerated.
pub fn extract_sqlstate(message: &str) -> Option<&str> {
    let (_, tail) = message.rsplit_once("(SQLSTATE ")?;
    let end = tail.find(')')?;
    let code = &tail[..end];
    if code.len() == 5
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    {
        Some(code)
    } else {
        None
    }
}

fn is_unique_violation_message(lower: &str) -> bool {
    lower.contains("violates unique constraint")
        || lower.contains("unique constraint violation")
        || lower.contains("unique violation")
        || lower.contains("already exists with label")
        || lower.contains("already exists with relationship")
}

fn missing_object_code(lower: &str) -> Option<ErrorCode> {
    let mentions_missing = lower.contains("does not exist")
        || lower.contains("doesn't exist")
        || lower.contains("undefined table")
        || lower.contains("undefined column")
        || lower.contains("undefined database")
        || lower.contains("undefined function")
        || lower.contains("no such table")
        || lower.contains("no such column");
    if !mentions_missing {
        return None;
    }
    if lower.contains("property graph") {
        // SQL/PGQ property graph (PostgreSQL SQL/PGQ, experimental) or a graph namespace.
        Some(ErrorCode::UnknownGraph)
    } else if lower.contains("column ")
        || lower.contains("property ")
        || lower.contains("no such column")
        || lower.contains("undefined column")
    {
        Some(ErrorCode::UnknownProperty)
    } else if lower.contains("database ")
        || lower.contains("no such database")
        || lower.contains("undefined database")
    {
        Some(ErrorCode::UnknownDatabase)
    } else if lower.contains("function ")
        || lower.contains("procedure ")
        || lower.contains("undefined function")
    {
        Some(ErrorCode::UnknownFunction)
    } else if lower.contains("graph ") || lower.contains("schema ") {
        Some(ErrorCode::UnknownGraph)
    } else if lower.contains("relation ")
        || lower.contains("table ")
        || lower.contains("label ")
        || lower.contains("node ")
        || lower.contains("no such table")
        || lower.contains("undefined table")
    {
        Some(ErrorCode::UnknownNodeLabel)
    } else {
        // A missing object we cannot name precisely is still a deterministic
        // schema error, never a transient transport failure.
        Some(ErrorCode::SchemaError)
    }
}

/// Classifies an error message onto a registered [`ErrorCode`], preferring an
/// embedded SQLSTATE or Neo4j status code over message keywords.
pub fn find_semantic_code(error_msg: &str) -> Option<ErrorCode> {
    if let Some(sqlstate) = extract_sqlstate(error_msg)
        && let Some(code) = error_code_for_sqlstate(sqlstate)
    {
        return Some(code);
    }

    let lower = error_msg.to_lowercase();
    // FalkorDB prefixes parser failures with `Invalid input` and includes an
    // `errCtx: ..., pos N` suffix. They are Cypher syntax errors, not Query
    // Spec failures, so classify them with the other engines' syntax errors.
    if lower.contains("errctx")
        && (lower.contains("invalid input")
            || lower.contains("syntax error")
            || lower.contains("unexpected token"))
    {
        return Some(ErrorCode::InvalidClause);
    }
    if is_unique_violation_message(&lower) {
        return Some(ErrorCode::UniqueViolation);
    }
    if let Some(status) = first_neo4j_status(error_msg)
        && let Some(code) = error_code_for_neo4j_status(status)
    {
        return Some(code);
    }
    if let Some(code) = missing_object_code(&lower) {
        return Some(code);
    }
    find_semantic_pattern(error_msg).map(|sp| sp.code)
}

/// Classifies a database error message reported by a native driver, using the
/// same SQLSTATE-first rules as [`classify_driver_exception`].
///
/// This keeps transient SQLSTATEs such as `57014` (statement timeout) and
/// `08xxx` (connection failures) aligned with the bridge classifier instead of
/// falling back to `EXECUTION_ERROR`.
pub fn classify_native_database_message(message: &str) -> ErrorCode {
    classify_driver_exception(&[], message, extract_sqlstate(message), None)
}

/// Checks if an error message represents a query syntax, semantic, or constraint error.
///
/// In graph databases and web services, semantic query errors must never trip
/// the circuit breaker or degrade the connection backend, as the failure is
/// specific to the query text rather than the network transport.
pub fn is_semantic_error(error_msg: &str) -> bool {
    find_semantic_code(error_msg).is_some() || is_read_only_rejection(None, error_msg)
}

/// Classifies an error message as either [`ErrorClassification::Semantic`] or [`ErrorClassification::Transient`].
pub fn classify_error(error_msg: &str) -> ErrorClassification {
    if is_semantic_error(error_msg) {
        ErrorClassification::Semantic
    } else {
        ErrorClassification::Transient
    }
}

/// Classifies a [`NetError`] as either [`ErrorClassification::Semantic`] or [`ErrorClassification::Transient`].
pub fn classify_net_error(err: &NetError) -> ErrorClassification {
    if err.code().is_semantic() {
        ErrorClassification::Semantic
    } else {
        ErrorClassification::Transient
    }
}

const TIMEOUT_ERROR_CLASSES: &[&str] = &[
    "Timeout",
    "TimeoutError",
    "QueryCanceled",
    "ConnectionTimeout",
    "CancellationTimeout",
    "TransactionTimeout",
    "IdleInTransactionSessionTimeout",
    "IdleSessionTimeout",
];

const DEADLOCK_SERIALIZATION_CLASSES: &[&str] = &[
    "DeadlockDetected",
    "SerializationFailure",
    "TransactionRollback",
];

const TRANSACTION_ERROR_CLASSES: &[&str] = &[
    "TransactionError",
    "VoyagerTransactionError",
    "InFailedSqlTransaction",
    "ActiveSqlTransaction",
    "NoActiveSqlTransaction",
    "InvalidTransactionState",
    "InvalidTransactionInitiation",
    "InvalidTransactionTermination",
];

const CONNECTION_ERROR_CLASSES: &[&str] = &[
    "ServiceUnavailable",
    "SessionExpired",
    "ConnectionError",
    "ConnectionException",
    "ConnectionFailure",
    "ConnectionDoesNotExist",
    "SqlclientUnableToEstablishSqlconnection",
    "SqlserverRejectedEstablishmentOfSqlconnection",
    "CannotConnectNow",
    "AdminShutdown",
    "CrashShutdown",
    "InvalidCatalogName",
];

const TRANSACTION_ERROR_MARKERS: &[&str] = &[
    "transaction is aborted",
    "current transaction is aborted",
    "inactive transaction",
    "cannot commit",
    "cannot rollback",
    "already committed",
    "already rolled back",
    "active stream is open",
];

const CONNECTION_ERROR_MARKERS: &[&str] = &[
    "connection refused",
    "could not connect",
    "couldn't connect",
    "failed to establish connection",
    "connection failed",
    "server closed the connection",
    "name or service not known",
    "connection to server at",
    "could not translate host name",
    "cannot resolve host",
    "fatal: role ",
    "fatal: database ",
    "broken pipe",
    "connection reset",
    "network is unreachable",
    "no route to host",
];

fn has_any_class(mro_names: &[&str], targets: &[&str]) -> bool {
    mro_names.iter().any(|name| targets.contains(name))
}

/// Returns `true` if a server code (SQLSTATE or Bolt status) or error message is the
/// exact read-only rejection reported by a supported engine.
///
/// Only the known engine signals are recognised; an unrelated error that merely
/// mentions "read-only" is not classified as a read-only rejection.
pub fn is_read_only_rejection(code: Option<&str>, msg: &str) -> bool {
    if let Some(code_str) = code {
        let trimmed = code_str.trim();
        if trimmed == "25006"
            || trimmed.eq_ignore_ascii_case("Neo.ClientError.Statement.AccessMode")
        {
            return true;
        }
        if trimmed.eq_ignore_ascii_case("Memgraph.ClientError.MemgraphError.MemgraphError")
            && msg
                .to_ascii_lowercase()
                .contains("accessor type read and query type write are misaligned")
        {
            return true;
        }
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("writing in read access mode not allowed")
        || lower.contains("accessor type read and query type write are misaligned")
        || lower.contains("graph.ro_query is to be executed only on read-only queries")
        || lower.contains("database is opened in read-only mode")
        || lower.contains("database is in read-only mode")
        || lower.contains("which is attached in read-only mode")
        || lower.contains("attempt to write a readonly database")
}

/// Classifies an external driver exception (by class MRO names, message, native
/// diagnostic code / SQLSTATE, and optional `code` attribute) onto a registered
/// [`ErrorCode`].
///
/// Follows priority tiers: authentication, pool exhaustion, timeout, TLS,
/// deadlock/serialization (mapped to `EXECUTION_ERROR`), transaction state,
/// connection failures, semantic query errors, and generic execution fallback.
pub fn classify_driver_exception(
    mro_names: &[&str],
    message: &str,
    native_code: Option<&str>,
    exc_code: Option<&str>,
) -> ErrorCode {
    let msg = message.to_lowercase();
    let sqlstate = native_code
        .filter(|code| code.len() == 5)
        .map(str::to_ascii_uppercase);
    let sqlstate = sqlstate.as_deref();

    if has_any_class(mro_names, &["AuthError", "AuthenticationError"])
        || sqlstate.is_some_and(|code| code.starts_with("28"))
        || msg.contains("authentication failed")
        || msg.contains("unauthorized")
        || msg.contains("wrongpass")
    {
        return ErrorCode::AuthenticationFailed;
    }

    if has_any_class(mro_names, &["PoolTimeout"]) || msg.contains("pool exhausted") {
        return ErrorCode::PoolExhausted;
    }

    if has_any_class(mro_names, TIMEOUT_ERROR_CLASSES)
        || sqlstate == Some("57014")
        || msg.contains("timed out")
        || msg.contains("query canceled")
        || msg.contains("query cancelled")
        || msg.contains("statement timeout")
    {
        return ErrorCode::Timeout;
    }

    if has_any_class(mro_names, &["SSLError"])
        || msg.contains("ssl error")
        || msg.contains("ssl syscall")
        || msg.contains("certificate verify failed")
        || ((msg.contains("tls") || msg.contains("ssl"))
            && (msg.contains("handshake") || msg.contains("certificate")))
    {
        return ErrorCode::TlsError;
    }

    if has_any_class(mro_names, DEADLOCK_SERIALIZATION_CLASSES)
        || matches!(sqlstate, Some("40001" | "40P01"))
        || msg.contains("deadlock detected")
        || msg.contains("could not serialize access")
    {
        return ErrorCode::ExecutionError;
    }

    if sqlstate == Some("25006")
        || has_any_class(mro_names, &["ReadOnlySqlTransaction"])
        || is_read_only_rejection(exc_code.or(sqlstate), &msg)
    {
        return ErrorCode::ReadOnlyViolation;
    }

    if has_any_class(mro_names, TRANSACTION_ERROR_CLASSES)
        || sqlstate.is_some_and(|code| code.starts_with("25"))
        || TRANSACTION_ERROR_MARKERS
            .iter()
            .any(|marker| msg.contains(marker))
    {
        return ErrorCode::TransactionError;
    }

    // Prefer an explicit SQLSTATE or Bolt status code over message keywords.
    let code_hint = exc_code
        .or(native_code)
        .map(str::trim)
        .filter(|code| !code.is_empty());
    // Neo4j's generic constraint-validation status is ambiguous: its unique
    // "already exists with label" message refines it before the status mapping.
    if code_hint.is_some_and(|code| {
        code.eq_ignore_ascii_case("Neo.ClientError.Schema.ConstraintValidationFailed")
    }) && is_unique_violation_message(&msg)
    {
        return ErrorCode::UniqueViolation;
    }
    if let Some(status) = code_hint
        && let Some(code) = error_code_for_neo4j_status(status)
    {
        return code;
    }
    if let Some(code) = sqlstate.and_then(error_code_for_sqlstate) {
        return code;
    }
    if is_unique_violation_message(&msg) {
        return ErrorCode::UniqueViolation;
    }

    if has_any_class(mro_names, CONNECTION_ERROR_CLASSES)
        || sqlstate.is_some_and(|code| code.starts_with("08"))
        || CONNECTION_ERROR_MARKERS
            .iter()
            .any(|marker| msg.contains(marker))
    {
        return ErrorCode::ConnectionFailed;
    }

    let type_name = mro_names.first().copied().unwrap_or("");
    let probe = match exc_code.filter(|code| !code.is_empty()) {
        Some(code) => format!("{code} {type_name} {message}"),
        None => format!("{type_name} {message}"),
    };
    find_semantic_code(&probe).unwrap_or(ErrorCode::ExecutionError)
}

/// Configuration settings for [`CircuitRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CircuitConfig {
    /// Number of consecutive transient failures required to trip the circuit to `Open`.
    pub failure_threshold: u32,
    /// Duration before an `Open` circuit transitions to `HalfOpen` to allow a trial probe.
    pub cooldown_duration: Duration,
    /// Number of consecutive successful probes in `HalfOpen` required to restore `Closed` state.
    pub success_threshold: u32,
}

impl Default for CircuitConfig {
    fn default() -> Self {
        Self {
            failure_threshold: 1,
            cooldown_duration: Duration::from_secs(30),
            success_threshold: 1,
        }
    }
}

impl CircuitConfig {
    /// Creates a new configuration with the specified threshold and cooldown duration.
    pub fn new(failure_threshold: u32, cooldown_duration: Duration) -> Self {
        Self {
            failure_threshold: failure_threshold.max(1),
            cooldown_duration,
            success_threshold: 1,
        }
    }

    /// Sets the number of successful probes required in `HalfOpen` to close the circuit.
    pub fn with_success_threshold(mut self, threshold: u32) -> Self {
        self.success_threshold = threshold.max(1);
        self
    }

    /// Sets the consecutive failure threshold before tripping to `Open`.
    pub fn with_failure_threshold(mut self, threshold: u32) -> Self {
        self.failure_threshold = threshold.max(1);
        self
    }

    /// Sets the cooldown duration before transitioning from `Open` to `HalfOpen`.
    pub fn with_cooldown_duration(mut self, duration: Duration) -> Self {
        self.cooldown_duration = duration;
        self
    }
}

/// Telemetry snapshot of circuit breaker metrics and current state.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CircuitSnapshot {
    /// Active state of the circuit breaker.
    pub state: CircuitState,
    /// Number of consecutive transient failures.
    pub consecutive_failures: u32,
    /// Number of consecutive successful probes in HalfOpen.
    pub consecutive_successes: u32,
    /// Configured failure threshold.
    pub failure_threshold: u32,
    /// Configured cooldown duration in seconds.
    pub cooldown_seconds: f64,
    /// Remaining cooldown duration in seconds if currently Open, or `None`.
    pub remaining_cooldown_seconds: Option<f64>,
}

#[derive(Debug)]
struct CircuitInner {
    state: CircuitState,
    consecutive_failures: u32,
    consecutive_successes: u32,
    opened_at: Option<Instant>,
    /// When the current half-open probe was handed out. A probe whose caller never reports
    /// back (cancelled, or ended by a non-transient error) expires after one cooldown period,
    /// so a lost probe cannot pin the circuit to the fallback backend.
    probe_started_at: Option<Instant>,
    config: CircuitConfig,
}

impl CircuitInner {
    fn new(config: CircuitConfig) -> Self {
        Self {
            state: CircuitState::Closed,
            consecutive_failures: 0,
            consecutive_successes: 0,
            opened_at: None,
            probe_started_at: None,
            config,
        }
    }

    fn probe_claimed(&self, now: Instant) -> bool {
        self.probe_started_at
            .is_some_and(|started| now.duration_since(started) < self.config.cooldown_duration)
    }

    fn check_and_update_state(&mut self, now: Instant) {
        if self.state == CircuitState::Open
            && let Some(opened_at) = self.opened_at
            && now.duration_since(opened_at) >= self.config.cooldown_duration
        {
            self.state = CircuitState::HalfOpen;
            self.consecutive_successes = 0;
            self.probe_started_at = None;
        }
    }
}

/// Thread-safe connection circuit breaker and backend routing coordinator.
///
/// Manages state transitions between `Closed`, `Open`, and `HalfOpen` across
/// concurrent threads and Tokio tasks without GIL contention.
#[derive(Debug, Clone)]
pub struct CircuitRouter {
    inner: Arc<Mutex<CircuitInner>>,
}

impl Default for CircuitRouter {
    fn default() -> Self {
        Self::new(CircuitConfig::default())
    }
}

impl CircuitRouter {
    /// Creates a new `CircuitRouter` with the provided configuration.
    pub fn new(config: CircuitConfig) -> Self {
        Self {
            inner: Arc::new(Mutex::new(CircuitInner::new(config))),
        }
    }

    /// Returns the current state of the circuit breaker, updating `Open` to `HalfOpen`
    /// if the cooldown duration has elapsed.
    pub fn state(&self) -> CircuitState {
        let mut inner = self.inner.lock();
        inner.check_and_update_state(Instant::now());
        inner.state
    }

    /// Determines the routing destination for an incoming query.
    pub fn route(&self) -> BackendRoute {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        inner.check_and_update_state(now);
        match inner.state {
            CircuitState::Closed => BackendRoute::Native,
            CircuitState::Open => BackendRoute::Fallback,
            CircuitState::HalfOpen => {
                if inner.probe_claimed(now) {
                    BackendRoute::Fallback
                } else {
                    inner.probe_started_at = Some(now);
                    BackendRoute::Probe
                }
            }
        }
    }

    /// Returns `true` if the cooldown has elapsed and a trial probe should be executed.
    pub fn should_probe(&self) -> bool {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        inner.check_and_update_state(now);
        inner.state == CircuitState::HalfOpen && !inner.probe_claimed(now)
    }

    /// Returns `true` if the query should be routed to the native engine (either normal or probe).
    pub fn should_route_native(&self) -> bool {
        self.route().should_route_native()
    }

    /// Records a successful query execution.
    ///
    /// Resets consecutive failure counters in `Closed` state, or increments successful probes
    /// in `HalfOpen` state until the threshold is satisfied to restore `Closed`.
    pub fn record_success(&self) {
        let mut inner = self.inner.lock();
        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures = 0;
            }
            CircuitState::HalfOpen => {
                inner.probe_started_at = None;
                inner.consecutive_successes += 1;
                if inner.consecutive_successes >= inner.config.success_threshold {
                    inner.state = CircuitState::Closed;
                    inner.consecutive_failures = 0;
                    inner.consecutive_successes = 0;
                    inner.opened_at = None;
                }
            }
            CircuitState::Open => {
                // In-flight queries completing after the circuit has already tripped
                // to Open must not bypass the cooldown duration or HalfOpen probe discipline.
            }
        }
    }

    /// Records a query failure.
    ///
    /// If `is_transient` is `true`, increments failure counters and trips to `Open`
    /// if the threshold is met, or immediately trips if in `HalfOpen` trial state.
    /// If `is_transient` is `false` (semantic error), the failure is ignored.
    pub fn record_failure(&self, is_transient: bool) {
        if !is_transient {
            return;
        }

        let mut inner = self.inner.lock();
        inner.check_and_update_state(Instant::now());
        match inner.state {
            CircuitState::Closed => {
                inner.consecutive_failures += 1;
                if inner.consecutive_failures >= inner.config.failure_threshold {
                    inner.state = CircuitState::Open;
                    inner.opened_at = Some(Instant::now());
                    inner.consecutive_successes = 0;
                    inner.probe_started_at = None;
                }
            }
            CircuitState::HalfOpen => {
                inner.state = CircuitState::Open;
                inner.consecutive_failures += 1;
                inner.opened_at = Some(Instant::now());
                inner.consecutive_successes = 0;
                inner.probe_started_at = None;
            }
            CircuitState::Open => {
                inner.consecutive_failures += 1;
                inner.opened_at = Some(Instant::now());
            }
        }
    }

    /// Classifies an error message and records it, returning `true` if counted as a transient failure.
    pub fn record_error(&self, error_msg: &str) -> bool {
        let is_transient = classify_error(error_msg).is_transient();
        self.record_failure(is_transient);
        is_transient
    }

    /// Classifies a [`NetError`] and records it, returning `true` if counted as a transient failure.
    pub fn record_net_error(&self, err: &NetError) -> bool {
        let is_transient = classify_net_error(err).is_transient();
        self.record_failure(is_transient);
        is_transient
    }

    /// Manually trips the circuit breaker to `Open` with an immediate cooldown start.
    pub fn trip(&self) {
        let mut inner = self.inner.lock();
        inner.state = CircuitState::Open;
        inner.opened_at = Some(Instant::now());
        inner.consecutive_successes = 0;
        inner.consecutive_failures += 1;
        inner.probe_started_at = None;
    }

    /// Manually resets the circuit breaker to `Closed`, clearing all counters and cooldowns.
    pub fn reset(&self) {
        let mut inner = self.inner.lock();
        inner.state = CircuitState::Closed;
        inner.consecutive_failures = 0;
        inner.consecutive_successes = 0;
        inner.opened_at = None;
        inner.probe_started_at = None;
    }

    /// Returns the current count of consecutive transient failures.
    pub fn consecutive_failures(&self) -> u32 {
        self.inner.lock().consecutive_failures
    }

    /// Returns the current count of consecutive successful probes.
    pub fn consecutive_successes(&self) -> u32 {
        self.inner.lock().consecutive_successes
    }

    /// Returns the configured failure threshold.
    pub fn failure_threshold(&self) -> u32 {
        self.inner.lock().config.failure_threshold
    }

    /// Returns the configured cooldown duration.
    pub fn cooldown_duration(&self) -> Duration {
        self.inner.lock().config.cooldown_duration
    }

    /// Returns the configured cooldown duration in seconds as `f64`.
    pub fn cooldown_seconds(&self) -> f64 {
        self.cooldown_duration().as_secs_f64()
    }

    /// Returns remaining cooldown duration if `Open`, or `None` if `Closed` or cooldown elapsed.
    pub fn remaining_cooldown(&self) -> Option<Duration> {
        let inner = self.inner.lock();
        if inner.state == CircuitState::Open
            && let Some(opened_at) = inner.opened_at
        {
            let elapsed = Instant::now().duration_since(opened_at);
            if elapsed < inner.config.cooldown_duration {
                return Some(inner.config.cooldown_duration - elapsed);
            }
        }
        None
    }

    /// Returns an immutable telemetry snapshot of the circuit router's status.
    pub fn snapshot(&self) -> CircuitSnapshot {
        let inner = self.inner.lock();
        let remaining_cooldown = if inner.state == CircuitState::Open
            && let Some(opened_at) = inner.opened_at
        {
            let elapsed = Instant::now().duration_since(opened_at);
            if elapsed < inner.config.cooldown_duration {
                Some((inner.config.cooldown_duration - elapsed).as_secs_f64())
            } else {
                None
            }
        } else {
            None
        };

        CircuitSnapshot {
            state: inner.state,
            consecutive_failures: inner.consecutive_failures,
            consecutive_successes: inner.consecutive_successes,
            failure_threshold: inner.config.failure_threshold,
            cooldown_seconds: inner.config.cooldown_duration.as_secs_f64(),
            remaining_cooldown_seconds: remaining_cooldown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_initial_state_is_closed_and_routes_native() {
        let router = CircuitRouter::default();
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.route(), BackendRoute::Native);
        assert!(router.should_route_native());
        assert!(!router.should_probe());
        assert_eq!(router.consecutive_failures(), 0);
    }

    #[test]
    fn test_transient_failure_trips_to_open() {
        let config = CircuitConfig::new(2, Duration::from_secs(10));
        let router = CircuitRouter::new(config);

        // First failure: threshold 2 not yet met
        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.route(), BackendRoute::Native);
        assert_eq!(router.consecutive_failures(), 1);

        // Second failure: trips to Open
        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);
        assert_eq!(router.route(), BackendRoute::Fallback);
        assert!(!router.should_route_native());
        assert_eq!(router.consecutive_failures(), 2);
    }

    #[test]
    fn test_semantic_error_never_trips_circuit() {
        let config = CircuitConfig::new(1, Duration::from_secs(10));
        let router = CircuitRouter::new(config);

        // Semantic error ignored
        router.record_failure(false);
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.consecutive_failures(), 0);

        let counted = router.record_error("Neo.ClientError.Statement.SyntaxError: Invalid token");
        assert!(!counted);
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.consecutive_failures(), 0);

        let counted2 = router.record_error("duplicate key value violates unique constraint");
        assert!(!counted2);
        assert_eq!(router.state(), CircuitState::Closed);
    }

    #[test]
    fn test_cooldown_transition_to_half_open_and_probe_recovery() {
        let config = CircuitConfig::new(1, Duration::from_millis(20));
        let router = CircuitRouter::new(config);

        // Trip to open
        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);
        assert_eq!(router.route(), BackendRoute::Fallback);

        // Wait for cooldown to expire
        std::thread::sleep(Duration::from_millis(35));

        // State transitions to HalfOpen; only one concurrent caller gets Probe
        assert_eq!(router.state(), CircuitState::HalfOpen);
        assert!(router.should_probe());
        assert_eq!(router.route(), BackendRoute::Probe);
        assert!(!router.should_probe());
        assert_eq!(router.route(), BackendRoute::Fallback);
        assert!(!router.should_route_native());

        // Probe succeeds -> restored to Closed
        router.record_success();
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.route(), BackendRoute::Native);
        assert_eq!(router.consecutive_failures(), 0);
    }

    #[test]
    fn test_half_open_probe_failure_immediately_reopens() {
        let config = CircuitConfig::new(1, Duration::from_millis(20));
        let router = CircuitRouter::new(config);

        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);

        std::thread::sleep(Duration::from_millis(35));
        assert_eq!(router.state(), CircuitState::HalfOpen);

        // Probe fails with transient error
        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);
        assert_eq!(router.route(), BackendRoute::Fallback);
    }

    #[test]
    fn test_manual_trip_and_reset() {
        let router = CircuitRouter::default();
        router.trip();
        assert_eq!(router.state(), CircuitState::Open);
        assert_eq!(router.route(), BackendRoute::Fallback);

        router.reset();
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.route(), BackendRoute::Native);
        assert_eq!(router.consecutive_failures(), 0);
    }

    #[test]
    fn test_error_classification_heuristics() {
        assert!(is_semantic_error("Neo.ClientError.Statement.SyntaxError"));
        assert!(is_semantic_error("syntax error at or near 'WHERE'"));
        assert!(is_semantic_error(
            "ConstraintValidationFailed: Already exists"
        ));
        assert!(is_semantic_error("ParameterMissing: missing param $id"));
        assert!(is_semantic_error("TypeError: expected integer"));
        assert!(is_semantic_error("EntityNotFound: Node not found"));
        assert!(is_semantic_error("column c.name does not exist"));
        assert!(is_semantic_error(
            "Error on line 1 position 11. The underlying parsing error is mismatched input 'RETRUN'"
        ));
        assert_eq!(
            find_semantic_code("Function 'zz_missing' doesn't exist."),
            Some(ErrorCode::UnknownFunction)
        );

        assert!(!is_semantic_error("Connection reset by peer"));
        assert!(!is_semantic_error("Timed out waiting for connection"));
        assert!(!is_semantic_error("Broken pipe"));
        assert!(!is_semantic_error("Connection refused"));
        assert!(!is_semantic_error("PoolExhausted"));
    }

    #[test]
    fn test_concurrent_access() {
        let router = CircuitRouter::new(CircuitConfig::new(100, Duration::from_millis(50)));
        let mut handles = Vec::new();

        for i in 0..10 {
            let r = router.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..100 {
                    if i % 2 == 0 {
                        r.record_failure(true);
                    } else {
                        r.record_success();
                    }
                    let _ = r.route();
                    let _ = r.state();
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
    }

    #[test]
    fn test_record_success_while_open_is_noop() {
        let config = CircuitConfig::new(1, Duration::from_millis(50));
        let router = CircuitRouter::new(config);

        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);

        // In-flight success while Open must not close the circuit or bypass probe discipline
        router.record_success();
        assert_eq!(router.state(), CircuitState::Open);
        assert_eq!(router.route(), BackendRoute::Fallback);

        let snap = router.snapshot();
        assert_eq!(snap.state, CircuitState::Open);
        assert!(snap.remaining_cooldown_seconds.is_some());
        assert!(snap.remaining_cooldown_seconds.unwrap() > 0.0);
    }

    #[test]
    fn test_half_open_allows_only_single_probe_in_flight() {
        let config = CircuitConfig::new(1, Duration::from_millis(15)).with_success_threshold(2);
        let router = CircuitRouter::new(config);

        router.record_failure(true);
        assert_eq!(router.state(), CircuitState::Open);

        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(router.state(), CircuitState::HalfOpen);

        // Concurrent callers: only the first receives Probe; others stay on Fallback.
        assert_eq!(router.route(), BackendRoute::Probe);
        assert_eq!(router.route(), BackendRoute::Fallback);
        assert_eq!(router.route(), BackendRoute::Fallback);

        // First probe succeeds (threshold=2 -> stays HalfOpen, clears the probe claim).
        router.record_success();
        assert_eq!(router.state(), CircuitState::HalfOpen);
        assert_eq!(router.route(), BackendRoute::Probe);
        assert_eq!(router.route(), BackendRoute::Fallback);

        // Second probe succeeds -> transitions to Closed.
        router.record_success();
        assert_eq!(router.state(), CircuitState::Closed);
        assert_eq!(router.route(), BackendRoute::Native);
    }

    #[test]
    fn test_half_open_probe_claim_expires_when_caller_never_reports() {
        let config = CircuitConfig::new(1, Duration::from_millis(15));
        let router = CircuitRouter::new(config);

        router.record_failure(true);
        std::thread::sleep(Duration::from_millis(25));
        assert_eq!(router.state(), CircuitState::HalfOpen);

        // The probe caller is lost (cancelled, or ended by a non-transient error).
        assert_eq!(router.route(), BackendRoute::Probe);
        assert_eq!(router.route(), BackendRoute::Fallback);

        // After one cooldown period the claim expires and a new probe is handed out.
        std::thread::sleep(Duration::from_millis(25));
        assert!(router.should_probe());
        assert_eq!(router.route(), BackendRoute::Probe);
    }

    #[test]
    fn test_classify_driver_exception_priority_and_semantic_patterns() {
        assert_eq!(
            classify_driver_exception(&["AuthError", "Exception"], "denied", None, None),
            ErrorCode::AuthenticationFailed
        );
        assert_eq!(
            classify_driver_exception(&["ProgrammingError"], "failed", Some("28P01"), None),
            ErrorCode::AuthenticationFailed
        );
        assert_eq!(
            classify_driver_exception(&["PoolTimeout"], "timeout waiting", None, None),
            ErrorCode::PoolExhausted
        );
        assert_eq!(
            classify_driver_exception(&["TimeoutError"], "timed out", None, None),
            ErrorCode::Timeout
        );
        assert_eq!(
            classify_driver_exception(&["QueryCanceled"], "canceled", Some("57014"), None),
            ErrorCode::Timeout
        );
        assert_eq!(
            classify_driver_exception(&["SSLError"], "handshake failed", None, None),
            ErrorCode::TlsError
        );
        // Deadlock/serialization falls into ExecutionError even if subclassed weirdly.
        assert_eq!(
            classify_driver_exception(
                &["DeadlockDetected"],
                "deadlock detected",
                Some("40P01"),
                None
            ),
            ErrorCode::ExecutionError
        );
        assert_eq!(
            classify_driver_exception(
                &["InFailedSqlTransaction"],
                "current transaction is aborted",
                Some("25P02"),
                None
            ),
            ErrorCode::TransactionError
        );
        assert_eq!(
            classify_driver_exception(
                &["ServiceUnavailable"],
                "connection refused",
                Some("08006"),
                None
            ),
            ErrorCode::ConnectionFailed
        );
        assert_eq!(
            classify_driver_exception(
                &["CypherSyntaxError"],
                "Invalid syntax near RETURN",
                Some("Neo.ClientError.Statement.SyntaxError"),
                Some("Neo.ClientError.Statement.SyntaxError"),
            ),
            ErrorCode::InvalidClause
        );
        assert_eq!(
            classify_driver_exception(&["RuntimeError"], "opaque driver failure", None, None),
            ErrorCode::ExecutionError
        );
        assert_eq!(
            classify_driver_exception(
                &["ReadOnlySqlTransaction", "InternalError"],
                "cannot execute CREATE TABLE in a read-only transaction",
                Some("25006"),
                None
            ),
            ErrorCode::ReadOnlyViolation
        );
        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "Writing in read access mode not allowed",
                Some("Neo.ClientError.Statement.AccessMode"),
                Some("Neo.ClientError.Statement.AccessMode"),
            ),
            ErrorCode::ReadOnlyViolation
        );
        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "Accessor type READ and query type WRITE are misaligned!",
                Some("Memgraph.ClientError.MemgraphError.MemgraphError"),
                Some("Memgraph.ClientError.MemgraphError.MemgraphError"),
            ),
            ErrorCode::ReadOnlyViolation
        );
        assert_eq!(
            classify_driver_exception(
                &["ResponseError"],
                "graph.RO_QUERY is to be executed only on read-only queries",
                None,
                None,
            ),
            ErrorCode::ReadOnlyViolation
        );
    }

    #[test]
    fn test_sqlstate_codes_precede_message_keywords() {
        let cases = [
            ("42P01", ErrorCode::UnknownNodeLabel),
            ("42703", ErrorCode::UnknownProperty),
            ("3D000", ErrorCode::UnknownDatabase),
            ("42883", ErrorCode::UnknownFunction),
            ("23505", ErrorCode::UniqueViolation),
            ("23503", ErrorCode::IncompatibleEndpoints),
            ("23502", ErrorCode::NotNullViolation),
            ("22P02", ErrorCode::PropertyTypeMismatch),
            ("3F000", ErrorCode::UnknownGraph),
            ("42704", ErrorCode::SchemaError),
        ];

        for (sqlstate, expected) in cases {
            let message = format!("ERROR: opaque server failure (SQLSTATE {sqlstate})");
            assert_eq!(
                classify_driver_exception(&["ProgrammingError"], &message, None, None),
                expected,
                "message-only SQLSTATE {sqlstate}"
            );
            assert_eq!(
                classify_driver_exception(&["ProgrammingError"], "opaque", Some(sqlstate), None),
                expected,
                "native_code SQLSTATE {sqlstate}"
            );
            assert_eq!(
                NetError::ExecutionError(message).code(),
                expected,
                "NetError SQLSTATE {sqlstate}"
            );
        }
    }

    #[test]
    fn native_database_message_matches_bridge_sqlstate_classification() {
        assert_eq!(
            classify_native_database_message(
                "ERROR: canceling statement due to statement timeout (SQLSTATE 57014)"
            ),
            ErrorCode::Timeout
        );
        assert_eq!(find_semantic_code("timed out (SQLSTATE 57014)"), None);
        assert!(!is_semantic_error("timed out (SQLSTATE 57014)"));

        for (message, expected) in [
            (
                "connection failure (SQLSTATE 08006)",
                ErrorCode::ConnectionFailed,
            ),
            (
                "current transaction is aborted (SQLSTATE 25P02)",
                ErrorCode::TransactionError,
            ),
            (
                "deadlock detected (SQLSTATE 40P01)",
                ErrorCode::ExecutionError,
            ),
            (
                "password authentication failed for user (SQLSTATE 28P01)",
                ErrorCode::AuthenticationFailed,
            ),
            (
                "Invalid input 'RETRUN': expected end of input, errCtx: RETRUN 1, pos 0",
                ErrorCode::InvalidClause,
            ),
        ] {
            assert_eq!(
                classify_native_database_message(message),
                expected,
                "{message}"
            );
        }
    }

    #[test]
    fn test_sqlstate_keyword_fallbacks_are_narrow() {
        let cases = [
            (
                "column \"missing\" does not exist",
                ErrorCode::UnknownProperty,
            ),
            (
                "relation \"missing\" does not exist",
                ErrorCode::UnknownNodeLabel,
            ),
            (
                "database \"missing\" does not exist",
                ErrorCode::UnknownDatabase,
            ),
            (
                "function missing() does not exist",
                ErrorCode::UnknownFunction,
            ),
            (
                "duplicate key value violates unique constraint \"uq_email\"",
                ErrorCode::UniqueViolation,
            ),
            ("violates not-null constraint", ErrorCode::NotNullViolation),
            (
                "violates foreign key constraint",
                ErrorCode::IncompatibleEndpoints,
            ),
        ];

        for (message, expected) in cases {
            assert_eq!(
                classify_driver_exception(&["ProgrammingError"], message, None, None),
                expected,
                "fallback for {message}"
            );
            assert_eq!(find_semantic_code(message), Some(expected));
            assert!(is_semantic_error(message));
        }

        let unique = "duplicate key value violates unique constraint \"uq_email\"";
        assert_ne!(
            classify_driver_exception(&["ProgrammingError"], unique, Some("23505"), None),
            ErrorCode::PropertyTypeMismatch
        );

        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "opaque failure",
                Some("Neo.ClientError.Statement.SyntaxError"),
                Some("Neo.ClientError.Statement.SyntaxError"),
            ),
            ErrorCode::InvalidClause
        );
        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "Node(1) already exists with label `Person` and property `email`",
                Some("Neo.ClientError.Schema.ConstraintValidationFailed"),
                Some("Neo.ClientError.Schema.ConstraintValidationFailed"),
            ),
            ErrorCode::UniqueViolation
        );
        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "opaque failure",
                Some("Neo.ClientError.Database.DatabaseNotFound"),
                Some("Neo.ClientError.Database.DatabaseNotFound"),
            ),
            ErrorCode::UnknownDatabase
        );
    }

    #[test]
    fn test_extract_sqlstate_ignores_echoed_values() {
        // Values echoed by the server can themselves contain "SQLSTATE " text.
        let cases = [
            (
                "ERROR: invalid input syntax for type integer: \"SQLSTATE 23505: x\" (SQLSTATE 22P02)",
                "22P02",
            ),
            (
                "ERROR: invalid input syntax for type integer: \"SQLSTATE 23505 \" (SQLSTATE 22P02)",
                "22P02",
            ),
            (
                "ERROR: invalid input syntax for type integer: \"SQLSTATE 3D000, x\" (SQLSTATE 22P02)",
                "22P02",
            ),
            // A later value echo must not beat the trailing code either.
            (
                "ERROR: opaque value \"(SQLSTATE 23505)\" (SQLSTATE 42703)",
                "42703",
            ),
        ];

        for (message, expected) in cases {
            assert_eq!(extract_sqlstate(message), Some(expected), "{message}");
            let code = find_semantic_code(message).expect("a semantic code");
            assert_eq!(
                code,
                error_code_for_sqlstate(expected).unwrap(),
                "{message}"
            );
        }

        let echoed = "ERROR: opaque \"SQLSTATE 23505: x\" (SQLSTATE 22P02)";
        assert_eq!(
            classify_driver_exception(&["ProgrammingError"], echoed, None, None),
            ErrorCode::PropertyTypeMismatch
        );
        assert_eq!(
            find_semantic_code(echoed),
            Some(ErrorCode::PropertyTypeMismatch)
        );

        // Bare, non-parenthesized mentions are not driver diagnostics.
        assert_eq!(extract_sqlstate("value SQLSTATE 23505 was rejected"), None);
        assert_eq!(extract_sqlstate("value (SQLSTATE 23505 was rejected"), None);
        // A connection detail appended after the driver suffix is tolerated.
        assert_eq!(
            extract_sqlstate("ERROR: missing (SQLSTATE 3D000) after the plaintext attempt failed"),
            Some("3D000")
        );
    }

    #[test]
    fn test_missing_objects_stay_semantic() {
        let cases = [
            (
                "ERROR: graph \"missing\" does not exist (SQLSTATE 3F000)",
                ErrorCode::UnknownGraph,
            ),
            (
                "ERROR: constraint \"missing\" does not exist (SQLSTATE 42704)",
                ErrorCode::SchemaError,
            ),
            (
                "ERROR: widget \"missing\" does not exist",
                ErrorCode::SchemaError,
            ),
            (
                "ERROR: property graph 'missing' does not exist (SQLSTATE 3F000)",
                ErrorCode::UnknownGraph,
            ),
        ];

        for (message, expected) in cases {
            assert_eq!(
                classify_driver_exception(&["ProgrammingError"], message, None, None),
                expected,
                "{message}"
            );
            assert_eq!(find_semantic_code(message), Some(expected), "{message}");
            assert_eq!(classify_error(message), ErrorClassification::Semantic);
            assert!(is_semantic_error(message));
            assert_eq!(
                classify_net_error(&NetError::ProtocolError(message.to_string())),
                ErrorClassification::Semantic,
                "{message}"
            );
            assert_eq!(
                classify_net_error(&NetError::ExecutionError(message.to_string())),
                ErrorClassification::Semantic,
                "{message}"
            );
            assert_eq!(
                NetError::ExecutionError(message.to_string()).code(),
                expected,
                "{message}"
            );
        }

        // A precise noun still wins over the generic schema fallback.
        assert_eq!(
            find_semantic_code("widget \"x\" does not exist; column \"y\" does not exist"),
            Some(ErrorCode::UnknownProperty)
        );
        // A missing property graph is never reported as a missing property.
        assert_ne!(
            find_semantic_code("property graph 'g' does not exist"),
            Some(ErrorCode::UnknownProperty)
        );
    }

    #[test]
    fn test_sqlstate_beats_unique_message_keyword() {
        assert_eq!(
            classify_driver_exception(
                &["ProgrammingError"],
                "duplicate key value violates unique constraint",
                Some("23502"),
                None,
            ),
            ErrorCode::NotNullViolation
        );
        // The Neo4j constraint-validation refinement still runs before the status mapping.
        assert_eq!(
            classify_driver_exception(
                &["ClientError"],
                "Node(1) already exists with label `Person`",
                Some("Neo.ClientError.Schema.ConstraintValidationFailed"),
                None,
            ),
            ErrorCode::UniqueViolation
        );
    }

    #[test]
    fn test_is_read_only_rejection_requires_exact_engine_signals() {
        assert!(is_read_only_rejection(Some("25006"), "anything"));
        assert!(is_read_only_rejection(
            Some("Neo.ClientError.Statement.AccessMode"),
            "Writing in read access mode not allowed"
        ));
        assert!(is_read_only_rejection(
            Some("Memgraph.ClientError.MemgraphError.MemgraphError"),
            "Accessor type READ and query type WRITE are misaligned!"
        ));
        assert!(is_read_only_rejection(
            None,
            "graph.RO_QUERY is to be executed only on read-only queries"
        ));
        assert!(is_read_only_rejection(
            None,
            "database is opened in read-only mode"
        ));

        // Negative cases: unrelated errors that merely mention read-only wording.
        assert!(!is_read_only_rejection(None, "syntax error near read-only"));
        assert!(!is_read_only_rejection(
            Some("42501"),
            "permission denied for relation read_only"
        ));
        assert!(!is_read_only_rejection(
            None,
            "session is read-only because maintenance is in progress"
        ));
        assert!(!is_read_only_rejection(
            None,
            "cannot execute statement of type SELECT in a read-only session"
        ));
        assert!(!is_read_only_rejection(
            Some("Memgraph.ClientError.MemgraphError.MemgraphError"),
            "some unrelated Memgraph error"
        ));
        assert!(!is_read_only_rejection(None, "relation does not exist"));
        assert!(!is_read_only_rejection(
            None,
            "current transaction is aborted"
        ));
    }
}
