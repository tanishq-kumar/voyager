//! Unified Rust -> Python error conversion, credential redaction, and
//! diagnostic metadata attachment for `_voyager_rs`.
//!
//! Every `voyager_ogm::Error`, `voyager_drivers::NetError`, `SpecError`, and
//! `SpecExportError` crosses the PyO3 boundary through `build_py_err` so the
//! resulting Python exception always carries consistent type inheritance,
//! diagnostic `code`, `severity`, `context`, `docs_url`, `skipped`, and
//! credential redaction.

use pyo3::exceptions::{PyNotImplementedError, PyTypeError, PyUserWarning};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyList};
use voyager_ogm::ErrorCode;
use voyager_ogm::spec::export::SpecExportError;

pyo3::create_exception!(
    voyager_ogm._voyager_rs,
    VoyagerError,
    pyo3::exceptions::PyValueError
);

/// Python exception class selected for a Rust diagnostic failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PyErrorKind {
    /// `VoyagerError` (subclass of `ValueError`).
    Voyager,
    /// `VoyagerTransactionError` (subclass of `VoyagerError` and `RuntimeError`).
    Transaction,
    /// `SchemaValidationError` (subclass of `VoyagerError`) for `INVALID_SCHEMA`.
    SchemaValidation,
    /// `AmbiguousModelError` (subclass of `SchemaValidationError`) for ambiguous signatures.
    AmbiguousModel,
    /// `ReadOnlyViolation` (subclass of `VoyagerRuntimeError`) for `READ_ONLY_VIOLATION`.
    ReadOnlyViolation,
    /// `VoyagerInputValueError` (subclass of `VoyagerError` and `ValueError`) for `INVALID_INPUT`.
    InputValue,
    /// `NotImplementedError` used by schema DDL helpers for unsupported dialects/features.
    NotImplemented,
}

/// Normalised error payload built from Rust domain errors prior to `PyErr` allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConvertedError {
    pub(crate) kind: PyErrorKind,
    pub(crate) code: ErrorCode,
    pub(crate) message: String,
    pub(crate) native_code: Option<String>,
    pub(crate) backend: Option<&'static str>,
    pub(crate) path: Option<String>,
    pub(crate) reason: Option<&'static str>,
    pub(crate) warnings: Vec<String>,
    pub(crate) extra_context: Vec<(&'static str, String)>,
    pub(crate) statement: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) position: Option<voyager_drivers::NotificationPosition>,
}

fn is_connection_error_code(code: ErrorCode) -> bool {
    matches!(
        code,
        ErrorCode::InvalidUri
            | ErrorCode::ConnectionFailed
            | ErrorCode::AuthenticationFailed
            | ErrorCode::TlsError
            | ErrorCode::Timeout
            | ErrorCode::PoolExhausted
    )
}

fn redact_message(code: ErrorCode, raw_msg: &str) -> String {
    if is_connection_error_code(code) {
        voyager_drivers::redact::redact_connection_credentials(raw_msg)
    } else {
        voyager_drivers::redact::redact_uri_credentials(raw_msg)
    }
}

/// Returns `true` if `token` has the 4-segment Neo4j diagnostic status shape
/// `Neo.(ClientError|TransientError|DatabaseError).<Category>.<Title>`.
pub(crate) fn is_valid_neo4j_status_code(token: &str) -> bool {
    let mut parts = token.split('.');
    let Some("Neo") = parts.next() else {
        return false;
    };
    let Some(classification) = parts.next() else {
        return false;
    };
    if !matches!(
        classification,
        "ClientError" | "TransientError" | "DatabaseError"
    ) {
        return false;
    }
    let Some(category) = parts.next() else {
        return false;
    };
    let Some(title) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && !category.is_empty()
        && !title.is_empty()
        && category
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && title
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Extracts a database-native diagnostic code (PostgreSQL 5-character SQLSTATE
/// or Neo4j status code such as `Neo.ClientError.Statement.SyntaxError`) from an
/// error message without capturing surrounding query text or credentials.
pub(crate) fn extract_native_code(msg: &str) -> Option<&str> {
    if let Some(idx) = msg.find("(SQLSTATE ") {
        let rest = &msg[idx + "(SQLSTATE ".len()..];
        if rest.len() >= 6 {
            let code = &rest[..5];
            if rest.as_bytes()[5] == b')'
                && code
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
            {
                return Some(code);
            }
        }
    }

    let mut search = msg;
    while let Some(idx) = search.find("Neo.") {
        let candidate = &search[idx..];
        let end = candidate
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '_'))
            .unwrap_or(candidate.len());
        let token = candidate[..end].trim_end_matches('.');
        if is_valid_neo4j_status_code(token) {
            return Some(token);
        }
        search = &search[idx + 4..];
    }

    None
}

fn should_extract_native_code(err: &voyager_drivers::NetError) -> bool {
    matches!(
        err,
        voyager_drivers::NetError::ExecutionError(_)
            | voyager_drivers::NetError::DatabaseError(_)
            | voyager_drivers::NetError::ProtocolError(_)
            | voyager_drivers::NetError::AuthenticationFailed(_)
    )
}

pub(crate) fn native_code_for_net_error(
    err: &voyager_drivers::NetError,
    fallback_msg: Option<&str>,
) -> Option<String> {
    if !should_extract_native_code(err) {
        return None;
    }
    let raw = err.to_string();
    extract_native_code(&raw)
        .or_else(|| fallback_msg.and_then(extract_native_code))
        .map(str::to_string)
}

fn is_known_dialect_name(name: &str) -> bool {
    let trimmed = name.trim().trim_matches('\'');
    trimmed.parse::<voyager_ogm::Dialect>().is_ok()
        || voyager_ogm::schema::DdlDialect::parse_str(trimmed).is_some()
}

pub(crate) fn unsupported_dialect_reason(msg: &str) -> &'static str {
    if msg.starts_with("Unsupported query dialect:") {
        "unknown_dialect"
    } else if let Some((dialect_part, rest)) = msg.split_once(" does not support ") {
        if (rest.contains("Supported DDL dialects:")
            || rest.contains("relational table DDL generation"))
            && !is_known_dialect_name(dialect_part)
        {
            "unknown_dialect"
        } else {
            "unsupported_feature"
        }
    } else if msg.contains("Supported DDL dialects:") {
        "unknown_dialect"
    } else {
        "unsupported_feature"
    }
}

/// Emits a Python `UserWarning` with the given message.
pub(crate) fn emit_user_warning(py: Python<'_>, message: &str) -> PyResult<()> {
    let warnings = py.import("warnings")?;
    let user_warning = py.get_type::<PyUserWarning>();
    warnings.call_method1("warn", (message, user_warning))?;
    Ok(())
}

pub(crate) fn prepare_err(
    code: ErrorCode,
    msg: impl Into<String>,
    native_code: Option<String>,
    backend: Option<&'static str>,
    path: Option<String>,
    warnings: Vec<String>,
    not_implemented_on_unsupported: bool,
) -> ConvertedError {
    let kind = if not_implemented_on_unsupported
        && matches!(
            code,
            ErrorCode::UnsupportedDialect | ErrorCode::UnsupportedFeature
        ) {
        PyErrorKind::NotImplemented
    } else if code == ErrorCode::TransactionError {
        PyErrorKind::Transaction
    } else if code == ErrorCode::InvalidSchema {
        PyErrorKind::SchemaValidation
    } else if code == ErrorCode::ReadOnlyViolation {
        PyErrorKind::ReadOnlyViolation
    } else {
        PyErrorKind::Voyager
    };

    let raw_msg = msg.into();
    let message = redact_message(code, &raw_msg);
    let reason = if code == ErrorCode::UnsupportedDialect {
        Some(unsupported_dialect_reason(&message))
    } else {
        None
    };

    ConvertedError {
        kind,
        code,
        message,
        native_code,
        backend,
        path,
        reason,
        warnings,
        extra_context: Vec::new(),
        statement: None,
        hint: None,
        position: None,
    }
}

pub(crate) fn prepare_core_err(err: &voyager_ogm::Error) -> ConvertedError {
    let mut converted = prepare_err(
        err.code(),
        err.to_string(),
        None,
        None,
        None,
        Vec::new(),
        false,
    );
    if matches!(err, voyager_ogm::Error::AmbiguousModel { .. }) {
        converted.kind = PyErrorKind::AmbiguousModel;
    }
    converted
}

pub(crate) fn prepare_ddl_err(err: &voyager_ogm::Error) -> ConvertedError {
    let mut converted = prepare_err(
        err.code(),
        err.to_string(),
        None,
        None,
        None,
        Vec::new(),
        true,
    );
    if err.code() == ErrorCode::InvalidInput {
        converted.kind = PyErrorKind::InputValue;
    }
    converted
}

pub(crate) fn prepare_net_err_with_message(
    err: &voyager_drivers::NetError,
    msg: impl Into<String>,
) -> ConvertedError {
    let msg_str = msg.into();
    let native_code = native_code_for_net_error(err, Some(&msg_str));
    let mut converted = prepare_err(
        err.code(),
        msg_str,
        native_code,
        Some("native"),
        None,
        Vec::new(),
        false,
    );
    if let voyager_drivers::NetError::PostgresPgqUnavailable { server_version, .. } = err {
        converted
            .extra_context
            .push(("engine", "postgres".to_string()));
        if let Some(version) = server_version {
            converted
                .extra_context
                .push(("server_version", version.clone()));
        }
    }
    if let Some(details) = err.database_details() {
        converted.statement = details
            .statement
            .as_deref()
            .map(|statement| redact_message(err.code(), statement));
        converted.hint = details
            .hint
            .as_deref()
            .map(|hint| redact_message(err.code(), hint));
        converted.position = details.position.clone();
    }
    converted
}

pub(crate) fn prepare_spec_err(error: &voyager_ogm::spec::SpecError) -> ConvertedError {
    prepare_err(
        error.code(),
        error.message().to_string(),
        None,
        None,
        error.path().map(str::to_string),
        error.warnings().to_vec(),
        false,
    )
}

pub(crate) fn prepare_spec_export_err(error: SpecExportError) -> ConvertedError {
    match error {
        SpecExportError::Unsupported { construct } => prepare_err(
            ErrorCode::UnsupportedFeature,
            format!("Query Spec v1 cannot represent {construct} without changing the query"),
            None,
            None,
            None,
            Vec::new(),
            false,
        ),
        SpecExportError::Invalid(message) => prepare_err(
            ErrorCode::InvalidClause,
            message,
            None,
            None,
            None,
            Vec::new(),
            false,
        ),
    }
}

/// Single conversion boundary producing the Python exception object from a [`ConvertedError`].
pub(crate) fn build_py_err(converted: ConvertedError) -> PyErr {
    Python::attach(|py| {
        for warning in &converted.warnings {
            let _ = emit_user_warning(py, warning);
        }

        let py_err = match converted.kind {
            PyErrorKind::NotImplemented => {
                PyNotImplementedError::new_err(converted.message.clone())
            }
            PyErrorKind::Transaction => py
                .import("voyager_ogm._voyager_rs")
                .and_then(|m| m.getattr("VoyagerTransactionError"))
                .and_then(|cls| cls.call1((converted.message.as_str(),)))
                .map(PyErr::from_value)
                .unwrap_or_else(|_| VoyagerError::new_err(converted.message.clone())),
            PyErrorKind::SchemaValidation => py
                .import("voyager_ogm.errors")
                .and_then(|m| m.getattr("SchemaValidationError"))
                .and_then(|cls| cls.call1((converted.message.as_str(),)))
                .map(PyErr::from_value)
                .unwrap_or_else(|_| VoyagerError::new_err(converted.message.clone())),
            PyErrorKind::AmbiguousModel => py
                .import("voyager_ogm.errors")
                .and_then(|m| m.getattr("AmbiguousModelError"))
                .and_then(|cls| cls.call1((converted.message.as_str(),)))
                .map(PyErr::from_value)
                .unwrap_or_else(|_| VoyagerError::new_err(converted.message.clone())),
            PyErrorKind::ReadOnlyViolation => py
                .import("voyager_ogm.errors")
                .and_then(|m| m.getattr("ReadOnlyViolation"))
                .and_then(|cls| cls.call1((converted.message.as_str(),)))
                .map(PyErr::from_value)
                .unwrap_or_else(|_| VoyagerError::new_err(converted.message.clone())),
            PyErrorKind::InputValue => py
                .import("voyager_ogm.errors")
                .and_then(|m| m.getattr("VoyagerInputValueError"))
                .and_then(|cls| cls.call1((converted.message.as_str(),)))
                .map(PyErr::from_value)
                .unwrap_or_else(|_| VoyagerError::new_err(converted.message.clone())),
            PyErrorKind::Voyager => VoyagerError::new_err(converted.message.clone()),
        };

        let val = py_err.value(py);
        let _ = val.setattr("code", converted.code.as_str());
        let _ = val.setattr("severity", "error");
        let _ = val.setattr("statement", converted.statement.clone());
        let _ = val.setattr("hint", converted.hint.clone());
        match &converted.position {
            Some(position) => {
                let payload = PyDict::new(py);
                let _ = payload.set_item("offset", position.offset);
                let _ = payload.set_item("line", position.line);
                let _ = payload.set_item("column", position.column);
                let _ = val.setattr("position", payload);
            }
            None => {
                let _ = val.setattr("position", py.None());
            }
        }

        let ctx = PyDict::new(py);
        if let Some(backend) = converted.backend {
            let _ = ctx.set_item("backend", backend);
        }
        if let Some(ref native) = converted.native_code {
            let _ = ctx.set_item("native_code", native.as_str());
        }
        if let Some(ref path) = converted.path {
            let _ = val.setattr("path", path.as_str());
            let _ = ctx.set_item("path", path.as_str());
        }
        if let Some(reason) = converted.reason {
            let _ = ctx.set_item("reason", reason);
        }
        for (key, value) in &converted.extra_context {
            let _ = ctx.set_item(key, value.as_str());
        }

        let _ = val.setattr("context", ctx);
        let _ = val.setattr("docs_url", py.None());
        let _ = val.setattr("skipped", PyList::empty(py));
        py_err
    })
}

pub(crate) fn core_err_to_py(err: voyager_ogm::Error) -> PyErr {
    build_py_err(prepare_core_err(&err))
}

pub(crate) fn ddl_err_to_py(err: voyager_ogm::Error) -> PyErr {
    build_py_err(prepare_ddl_err(&err))
}

pub(crate) fn net_err_to_py(err: voyager_drivers::NetError) -> PyErr {
    let msg = err.to_string();
    build_py_err(prepare_net_err_with_message(&err, msg))
}

/// Converts a lexical refusal raised by a Python bridge helper.
///
/// The same code, exception class, and message are used as for a native call,
/// but the context names the bridge that actually raised it instead of claiming
/// the native driver did, and carries the session's engine.
pub(crate) fn bridge_net_err_to_py(err: voyager_drivers::NetError, engine: &str) -> PyErr {
    let msg = err.to_string();
    let mut converted = prepare_err(
        err.code(),
        msg,
        None,
        Some("bridge"),
        None,
        Vec::new(),
        false,
    );
    converted.extra_context.push(("engine", engine.to_string()));
    build_py_err(converted)
}

pub(crate) fn net_err_to_py_with_message(
    err: &voyager_drivers::NetError,
    msg: impl Into<String>,
) -> PyErr {
    build_py_err(prepare_net_err_with_message(err, msg))
}

pub(crate) fn spec_err_to_py(error: voyager_ogm::spec::SpecError) -> PyErr {
    build_py_err(prepare_spec_err(&error))
}

pub(crate) fn spec_export_err_to_py(error: SpecExportError) -> PyErr {
    build_py_err(prepare_spec_export_err(error))
}

pub(crate) fn make_voyager_err_with_context(
    code: ErrorCode,
    msg: impl Into<String>,
    native_code: Option<&str>,
    backend: Option<&str>,
) -> PyErr {
    let backend_static = match backend {
        Some("native") => Some("native"),
        _ => None,
    };
    build_py_err(prepare_err(
        code,
        msg,
        native_code.map(str::to_string),
        backend_static,
        None,
        Vec::new(),
        false,
    ))
}

pub(crate) fn make_voyager_err(code: ErrorCode, msg: impl Into<String>) -> PyErr {
    make_voyager_err_with_context(code, msg, None, None)
}

/// Parses an optimisation level passed from Python, rejecting unknown names.
///
/// The bindings used to fall back to `standard` for an unrecognised name, so a typo
/// silently changed the compiled statement. Unknown names now raise a coded
/// `INVALID_INPUT` error instead.
pub(crate) fn optimization_level_from_python(
    raw: &str,
) -> Result<voyager_ogm::OptimizationLevel, PyErr> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "none" => Ok(voyager_ogm::OptimizationLevel::None),
        "standard" => Ok(voyager_ogm::OptimizationLevel::Standard),
        "aggressive" => Ok(voyager_ogm::OptimizationLevel::Aggressive),
        _ => Err(make_voyager_err(
            ErrorCode::InvalidInput,
            format!(
                "invalid optimization level '{raw}'; expected 'none', 'standard' or 'aggressive'"
            ),
        )),
    }
}

pub(crate) fn make_native_transaction_err(msg: impl Into<String>) -> PyErr {
    make_voyager_err_with_context(ErrorCode::TransactionError, msg, None, Some("native"))
}

/// Builds a `VoyagerInputValueError` (`code="INVALID_INPUT"`) with URI redaction.
pub(crate) fn make_input_value_err(msg: impl Into<String>) -> PyErr {
    let message = voyager_drivers::redact::redact_uri_credentials(&msg.into());
    Python::attach(|py| {
        if let Ok(err) = py
            .import("voyager_ogm.errors")
            .and_then(|m| m.getattr("VoyagerInputValueError"))
            .and_then(|cls| cls.call1((message.as_str(),)))
            .map(PyErr::from_value)
        {
            return err;
        }
        let py_err = VoyagerError::new_err(message);
        let val = py_err.value(py);
        let _ = val.setattr("code", "INVALID_INPUT");
        let _ = val.setattr("severity", "error");
        let _ = val.setattr("context", PyDict::new(py));
        let _ = val.setattr("docs_url", py.None());
        let _ = val.setattr("skipped", PyList::empty(py));
        py_err
    })
}

/// Builds a `TypeError` for an unknown keyword argument passed as an execution option.
pub(crate) fn make_unexpected_option_err(option: &str) -> PyErr {
    PyTypeError::new_err(format!(
        "unexpected execution option '{option}'; supported options are \
         database, timeout, tx_metadata, bookmarks, cancel"
    ))
}

/// Emits coded Python driver warnings returned by `voyager_drivers`.
pub(crate) fn emit_driver_warnings(
    py: Python<'_>,
    warnings: &[voyager_drivers::DriverWarning],
) -> PyResult<()> {
    if warnings.is_empty() {
        return Ok(());
    }
    let errors_mod = py.import("voyager_ogm.errors")?;
    let emit_fn = errors_mod.getattr("emit_driver_option_ignored_warning")?;
    for warning in warnings {
        if warning.code == "DRIVER_OPTION_IGNORED" {
            let kwargs = PyDict::new(py);
            kwargs.set_item("reason", &warning.detail)?;
            emit_fn.call((&warning.option, &warning.engine), Some(&kwargs))?;
        }
    }
    Ok(())
}

/// Redacts known-scheme URI passwords and sensitive query/fragment parameters in `text`.
#[pyfunction]
pub(crate) fn redact_uri_credentials(text: &str) -> String {
    voyager_drivers::redact::redact_uri_credentials(text)
}

/// Redacts `password=...` inside space-separated libpq key/value connection strings.
#[pyfunction]
pub(crate) fn redact_libpq_dsn(text: &str) -> String {
    voyager_drivers::redact::redact_libpq_dsn(text)
}

/// Redacts both known-scheme URIs and libpq key/value DSN passwords.
#[pyfunction]
pub(crate) fn redact_connection_credentials(text: &str) -> String {
    voyager_drivers::redact::redact_connection_credentials(text)
}

/// Masks password credentials in a database URI (any scheme) or libpq DSN.
#[pyfunction]
pub(crate) fn mask_uri_password(uri: &Bound<'_, PyAny>) -> String {
    match uri.extract::<String>() {
        Ok(text) => voyager_drivers::redact::mask_uri_password(&text),
        Err(_) => uri
            .str()
            .and_then(|s| s.to_str().map(str::to_string))
            .unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_net_err_maps_codes_context_and_redacts_secrets() {
        let auth = voyager_drivers::NetError::AuthenticationFailed(
            "bolt://neo4j:s3cr3t@127.0.0.1:7687 Neo.ClientError.Security.Unauthorized".to_string(),
        );
        let converted = prepare_net_err_with_message(&auth, auth.to_string());
        assert_eq!(converted.kind, PyErrorKind::Voyager);
        assert_eq!(converted.code, ErrorCode::AuthenticationFailed);
        assert_eq!(converted.backend, Some("native"));
        assert_eq!(
            converted.native_code.as_deref(),
            Some("Neo.ClientError.Security.Unauthorized")
        );
        assert!(!converted.message.contains("s3cr3t"));
        assert!(converted.message.contains("neo4j:***@"));

        let tx = voyager_drivers::NetError::TransactionError("Transaction is not active".into());
        let tx_converted = prepare_net_err_with_message(&tx, tx.to_string());
        assert_eq!(tx_converted.kind, PyErrorKind::Transaction);
        assert_eq!(tx_converted.code, ErrorCode::TransactionError);
        assert_eq!(tx_converted.backend, Some("native"));
    }

    #[test]
    fn prepare_database_error_carries_sqlstate_for_python_classification() {
        let transient = voyager_drivers::NetError::DatabaseError(Box::new(
            voyager_drivers::DatabaseErrorDetails::new(
                "FATAL: sorry, too many clients already (SQLSTATE 53300)",
            ),
        ));
        let converted = prepare_net_err_with_message(&transient, transient.to_string());
        assert_eq!(converted.code, ErrorCode::ExecutionError);
        assert_eq!(converted.backend, Some("native"));
        assert_eq!(converted.native_code.as_deref(), Some("53300"));

        let semantic = voyager_drivers::NetError::DatabaseError(Box::new(
            voyager_drivers::DatabaseErrorDetails::new(
                "ERROR: syntax error at or near \"SELEC\" (SQLSTATE 42601)",
            ),
        ));
        let converted = prepare_net_err_with_message(&semantic, semantic.to_string());
        assert_eq!(converted.code, ErrorCode::InvalidClause);
        assert_eq!(converted.backend, Some("native"));
        assert_eq!(converted.native_code.as_deref(), Some("42601"));
    }

    #[test]
    fn prepare_pgq_unavailable_carries_engine_and_server_version_context() {
        let err = voyager_drivers::NetError::PostgresPgqUnavailable {
            message: "guidance".to_string(),
            server_version: Some("18.4".to_string()),
        };
        let converted = prepare_net_err_with_message(&err, err.to_string());
        assert_eq!(converted.code, ErrorCode::PostgresPgqUnavailable);
        assert_eq!(converted.backend, Some("native"));
        assert!(
            converted
                .extra_context
                .iter()
                .any(|(key, value)| *key == "engine" && value == "postgres")
        );
        assert!(
            converted
                .extra_context
                .iter()
                .any(|(key, value)| *key == "server_version" && value == "18.4")
        );
    }

    #[test]
    fn prepare_core_vs_ddl_error_preserves_not_implemented_split() {
        let compile_err = "mongodb".parse::<voyager_ogm::Dialect>().unwrap_err();
        let converted_compile = prepare_core_err(&compile_err);
        assert_eq!(converted_compile.kind, PyErrorKind::Voyager);
        assert_eq!(converted_compile.code, ErrorCode::UnsupportedDialect);
        assert_eq!(converted_compile.reason, Some("unknown_dialect"));

        let converted_ddl = prepare_ddl_err(&compile_err);
        assert_eq!(converted_ddl.kind, PyErrorKind::NotImplemented);
        assert_eq!(converted_ddl.code, ErrorCode::UnsupportedDialect);
        assert_eq!(converted_ddl.reason, Some("unknown_dialect"));
    }

    #[test]
    fn extract_native_code_parses_sqlstate_and_neo4j_status() {
        assert_eq!(
            extract_native_code("ERROR: relation \"foo\" does not exist (SQLSTATE 42P01)"),
            Some("42P01")
        );
        assert_eq!(
            extract_native_code("Neo.ClientError.Statement.SyntaxError: Invalid token"),
            Some("Neo.ClientError.Statement.SyntaxError")
        );
        assert_eq!(
            extract_native_code("Execution error: Neo.DatabaseError.General.UnknownError."),
            Some("Neo.DatabaseError.General.UnknownError")
        );
        assert_eq!(
            extract_native_code("Neo.TransientError.Transaction.DeadlockDetected"),
            Some("Neo.TransientError.Transaction.DeadlockDetected")
        );
        assert_eq!(
            extract_native_code("Connection refused (bolt://user:secret@host:7687)"),
            None
        );
        assert_eq!(
            extract_native_code(
                "Invalid connection URI: Malformed URI 'bolt://Neo.A.B:***@[::1': invalid IPv6 address"
            ),
            None
        );
        assert_eq!(extract_native_code("Neo.ClientError.Statement"), None);
        assert_eq!(
            extract_native_code("Neo.ClientError.Statement.SyntaxError.Extra"),
            None
        );
        assert_eq!(
            extract_native_code("Neo.OtherError.Statement.SyntaxError"),
            None
        );
    }

    #[test]
    fn net_error_native_code_allows_auth_and_excludes_invalid_uri() {
        let neo_auth = voyager_drivers::NetError::AuthenticationFailed(
            "Neo.ClientError.Security.Unauthorized: The client is unauthorized due to authentication failure."
                .to_string(),
        );
        assert_eq!(
            native_code_for_net_error(&neo_auth, None).as_deref(),
            Some("Neo.ClientError.Security.Unauthorized")
        );

        let pg_auth = voyager_drivers::NetError::AuthenticationFailed(
            "password authentication failed for user \"alice\" (SQLSTATE 28P01)".to_string(),
        );
        assert_eq!(
            native_code_for_net_error(&pg_auth, None).as_deref(),
            Some("28P01")
        );

        let bad_uri = voyager_drivers::NetError::InvalidUri(
            "Malformed URI 'bolt://Neo.ClientError.Security.Unauthorized:***@[::1'".to_string(),
        );
        assert_eq!(native_code_for_net_error(&bad_uri, None), None);

        let conn_failed = voyager_drivers::NetError::ConnectionFailed(
            "Connection refused for bolt://Neo.ClientError.Security.Unauthorized:***@127.0.0.1:7687"
                .to_string(),
        );
        assert_eq!(native_code_for_net_error(&conn_failed, None), None);
    }

    #[test]
    fn unsupported_dialect_reason_distinguishes_unknown_and_feature() {
        assert_eq!(
            unsupported_dialect_reason("Unsupported query dialect: 'mongodb'. Choose from: ..."),
            "unknown_dialect"
        );
        assert_eq!(
            unsupported_dialect_reason(
                "'bogus' does not support DDL generation. Supported DDL dialects: ..."
            ),
            "unknown_dialect"
        );
        assert_eq!(
            unsupported_dialect_reason(
                "mongodb does not support relational table DDL generation (supported: 'postgres', 'duckdb')"
            ),
            "unknown_dialect"
        );
        assert_eq!(
            unsupported_dialect_reason(
                "cypher does not support relational table DDL generation (supported: 'postgres', 'duckdb')"
            ),
            "unsupported_feature"
        );
        assert_eq!(
            unsupported_dialect_reason(
                "Apache AGE does not support Cypher 'CREATE CONSTRAINT' queries."
            ),
            "unsupported_feature"
        );
    }
}
