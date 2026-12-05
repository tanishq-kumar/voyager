//! Thread-safe native connection circuit breaker, failure counters, cooldown timers, and backend routing.
//!
//! Provides [`CircuitRouter`], an atomic and contention-free routing coordinator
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
        code: ErrorCode::UnsupportedFeature,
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
        pattern: "does not exist",
        code: ErrorCode::UnknownNodeLabel,
    },
    SemanticPattern {
        pattern: "violates unique constraint",
        code: ErrorCode::PropertyTypeMismatch,
    },
    SemanticPattern {
        pattern: "violates not-null constraint",
        code: ErrorCode::PropertyTypeMismatch,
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
        code: ErrorCode::PropertyTypeMismatch,
    },
    SemanticPattern {
        pattern: "mandatory constraint violation",
        code: ErrorCode::PropertyTypeMismatch,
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

/// Checks if an error message represents a query syntax, semantic, or constraint error.
///
/// In graph databases and web services, semantic query errors must never trip
/// the circuit breaker or degrade the connection backend, as the failure is
/// specific to the query text rather than the network transport.
pub fn is_semantic_error(error_msg: &str) -> bool {
    find_semantic_pattern(error_msg).is_some() || is_read_only_rejection(None, error_msg)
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

    if has_any_class(mro_names, CONNECTION_ERROR_CLASSES)
        || sqlstate.is_some_and(|code| code == "3D000" || code.starts_with("08"))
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
    find_semantic_pattern(&probe)
        .map(|sp| sp.code)
        .unwrap_or(ErrorCode::ExecutionError)
}

/// Configuration settings for [`CircuitRouter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

/// Telemetry snapshot of circuit breaker metrics and current state.
#[derive(Debug, Clone, Serialize, Deserialize)]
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
