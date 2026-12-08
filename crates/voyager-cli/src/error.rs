//! Centralized CLI exit codes, `ErrorCode -> ExitCode` mapping, and structured failure model.

use std::fmt::Write as _;
use std::ops::{Deref, DerefMut};

use serde_json::{Map, Value};
use voyager_ogm::ErrorCode;

/// Exit code for a successful command.
pub(crate) const EXIT_SUCCESS: u8 = 0;
/// Exit code for an invalid Query Spec, schema, compilation rejection, fmt check, migration check/chain, or internal error.
pub(crate) const EXIT_DATA_OR_CHECK: u8 = 1;
/// Exit code for a CLI usage, argument, dialect name, configuration, URI, credentials, or prompt error.
pub(crate) const EXIT_USAGE: u8 = 2;
/// Exit code for a database connection, runtime, execution, lock, or guardrail failure.
pub(crate) const EXIT_RUNTIME: u8 = 3;
/// Exit code for a filesystem or stream I/O or path error.
pub(crate) const EXIT_IO: u8 = 4;
/// Exit code for an unsupported dialect, engine, or feature.
pub(crate) const EXIT_UNSUPPORTED: u8 = 5;
/// Exit code for a command cancelled by Ctrl-C.
pub(crate) const EXIT_CANCELLED: u8 = 130;

/// Maps every [`ErrorCode`] variant to its canonical CLI exit code.
pub(crate) fn exit_code_for_error(code: ErrorCode) -> u8 {
    exit_code_for_error_checked(code).unwrap_or(EXIT_DATA_OR_CHECK)
}

fn exit_code_for_error_checked(code: ErrorCode) -> Option<u8> {
    match code {
        // 1: data / spec / schema / check / compiler internal errors
        ErrorCode::InvalidSpec
        | ErrorCode::InvalidClause
        | ErrorCode::MissingField
        | ErrorCode::InvalidSchema
        | ErrorCode::SchemaError
        | ErrorCode::AmbiguousModel
        | ErrorCode::UnsupportedTopologyVersion
        | ErrorCode::UnknownNodeLabel
        | ErrorCode::UnknownRelationshipType
        | ErrorCode::PropertyTypeMismatch
        | ErrorCode::UndeclaredProperty
        | ErrorCode::IncompatibleEndpoints
        | ErrorCode::MissingCoordinates
        | ErrorCode::FmtCheckFailed
        | ErrorCode::MigrationError
        | ErrorCode::MigrationChecksumMismatch
        | ErrorCode::MigrationInProgress
        | ErrorCode::MigrationCheckFailed
        | ErrorCode::InvalidNodeHandle
        | ErrorCode::AstInvariantViolation
        | ErrorCode::EmissionError
        | ErrorCode::ArrowError
        | ErrorCode::InternalError
        | ErrorCode::RecursionDepthExceeded
        | ErrorCode::ForkedProcessHandle => Some(EXIT_DATA_OR_CHECK),

        // 2: CLI usage, bad flags, unknown dialect name, config/profile, URI, credentials, prompts
        ErrorCode::InvalidInput
        | ErrorCode::ConfigError
        | ErrorCode::InvalidUri
        | ErrorCode::MissingCredentials
        | ErrorCode::UnsupportedOption
        | ErrorCode::NonInteractivePrompt
        | ErrorCode::UnterminatedQueryText
        | ErrorCode::UntrustedSchemaCommand => Some(EXIT_USAGE),

        // 3: database connection, TLS, auth, timeout, execution, lock contention, guardrails
        ErrorCode::ConnectionFailed
        | ErrorCode::AuthenticationFailed
        | ErrorCode::TlsError
        | ErrorCode::Timeout
        | ErrorCode::PoolExhausted
        | ErrorCode::Closed
        | ErrorCode::ProtocolError
        | ErrorCode::ClaimedSizeExceedsBuffer
        | ErrorCode::ExecutionError
        | ErrorCode::TransactionError
        | ErrorCode::UnknownDatabase
        | ErrorCode::UnknownGraph
        | ErrorCode::UnknownProperty
        | ErrorCode::UnknownFunction
        | ErrorCode::UniqueViolation
        | ErrorCode::NotNullViolation
        | ErrorCode::MigrationLocked
        | ErrorCode::ReadOnlyViolation
        | ErrorCode::DestructiveOperationBlocked
        | ErrorCode::MigrationGuardrailBlocked => Some(EXIT_RUNTIME),

        // 4: filesystem or stream I/O or path errors
        ErrorCode::IoError | ErrorCode::InvalidPath => Some(EXIT_IO),

        // 5: unsupported valid dialect, engine, or feature
        ErrorCode::UnsupportedDialect
        | ErrorCode::UnsupportedFeature
        | ErrorCode::ReadOnlyUnsupported
        | ErrorCode::PostgresPgqUnavailable => Some(EXIT_UNSUPPORTED),

        // 130: cancelled by Ctrl-C
        ErrorCode::Cancelled => Some(EXIT_CANCELLED),

        _ => None,
    }
}

/// Structured CLI failure carrying raw message details, diagnostic code, and exit status.
#[derive(Debug)]
pub(crate) struct FailureInner {
    pub(crate) exit_code: u8,
    pub(crate) error_code: ErrorCode,
    pub(crate) command: Option<String>,
    pub(crate) message: String,
    pub(crate) context: Map<String, Value>,
    pub(crate) statement: Option<String>,
    pub(crate) hint: Option<String>,
    pub(crate) position: Option<Value>,
    /// Keep the message multi-line but put the code after its first line (clap usage text).
    pub(crate) first_line_code: bool,
}

/// Boxed structured failure returned by CLI subcommands and helpers.
#[derive(Debug)]
pub(crate) struct Failure(Box<FailureInner>);

impl Deref for Failure {
    type Target = FailureInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Failure {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

fn strip_spec_error_prefix<'a>(message: &'a str, path: Option<&str>) -> &'a str {
    if let Some(pointer) = path.filter(|pointer| !pointer.is_empty()) {
        let prefix = format!("Invalid query spec at '{pointer}': ");
        if let Some(rest) = message.strip_prefix(&prefix) {
            return rest;
        }
    } else if let Some(rest) = message.strip_prefix("Invalid query spec at the document root: ") {
        return rest;
    }
    message
}

impl Failure {
    /// Creates a structured failure whose exit code is derived from `error_code`.
    pub(crate) fn new(error_code: ErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(FailureInner {
            exit_code: exit_code_for_error(error_code),
            error_code,
            command: None,
            message: message.into(),
            context: Map::new(),
            statement: None,
            hint: None,
            position: None,
            first_line_code: false,
        }))
    }

    /// Returns the exit code mapped from this failure's diagnostic code.
    pub(crate) fn exit_code(&self) -> u8 {
        self.0.exit_code
    }

    /// Sets the active subcommand label for text formatting and `context.command`.
    pub(crate) fn with_command(mut self, command: impl Into<String>) -> Self {
        let command = command.into();
        self.0
            .context
            .insert("command".to_string(), Value::String(command.clone()));
        self.0.command = Some(command);
        self
    }

    /// Sets the active subcommand label only when none is already attached.
    pub(crate) fn with_default_command(self, command: impl Into<String>) -> Self {
        if self.0.command.is_none() {
            self.with_command(command)
        } else {
            self
        }
    }

    /// Inserts a structured metadata entry into `context`.
    pub(crate) fn with_context(mut self, key: impl Into<String>, value: Value) -> Self {
        self.0.context.insert(key.into(), value);
        self
    }

    /// Attaches the failing query statement.
    pub(crate) fn with_statement(mut self, statement: impl Into<String>) -> Self {
        self.0.statement = Some(statement.into());
        self
    }

    /// Attaches an actionable recovery hint.
    pub(crate) fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.0.hint = Some(hint.into());
        self
    }

    /// Attaches a `{offset, line, column}` source position object.
    pub(crate) fn with_position(mut self, position: Value) -> Self {
        self.0.position = Some(position);
        self
    }

    /// Formats the failure as the canonical CLI text error line plus continuation lines.
    pub(crate) fn format_text(&self) -> String {
        self.render_text(self.0.command.as_deref())
    }

    /// Formats the failure with a fallback command label when none is attached.
    #[cfg(feature = "shell")]
    pub(crate) fn format_text_with_default_command(&self, command: &str) -> String {
        self.render_text(Some(self.0.command.as_deref().unwrap_or(command)))
    }

    fn render_text(&self, command: Option<&str>) -> String {
        let mut out = String::new();
        let code_suffix = format!(" ({})", self.0.error_code);
        let body = if self.0.first_line_code {
            let (first, rest) = self
                .0
                .message
                .split_once('\n')
                .unwrap_or((self.0.message.as_str(), ""));
            let mut body = if first.ends_with(&code_suffix) {
                first.to_string()
            } else {
                format!("{first}{code_suffix}")
            };
            if !rest.is_empty() {
                body.push('\n');
                body.push_str(rest);
            }
            body
        } else if self.0.message.ends_with(&code_suffix) {
            self.0.message.clone()
        } else {
            format!("{}{code_suffix}", self.0.message)
        };
        match command {
            Some(command) => {
                let _ = write!(out, "error: {command}: {body}");
            }
            None => {
                let _ = write!(out, "error: {body}");
            }
        }
        if let Some(statement) = &self.0.statement {
            if let Some(position) = &self.0.position {
                let line = position
                    .get("line")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let column = position
                    .get("column")
                    .and_then(Value::as_u64)
                    .unwrap_or(1)
                    .max(1) as usize;
                let line_text = statement
                    .lines()
                    .nth(line.saturating_sub(1))
                    .unwrap_or(statement);
                let _ = write!(
                    out,
                    "\n  {line} | {line_text}\n    | {}^",
                    " ".repeat(column.saturating_sub(1))
                );
            } else {
                let _ = write!(out, "\nstatement: {statement}");
            }
        }
        if let Some(hint) = &self.0.hint {
            let _ = write!(out, "\nhint: {hint}");
        }
        out
    }

    /// Serializes the failure into the canonical JSON error object (without `warnings`).
    pub(crate) fn to_json_value(&self) -> Value {
        let mut document = Map::new();
        document.insert(
            "code".to_string(),
            Value::String(self.error_code.as_str().to_string()),
        );
        document.insert("severity".to_string(), Value::String("error".to_string()));
        document.insert("message".to_string(), Value::String(self.message.clone()));
        document.insert(
            "cause_kind".to_string(),
            Value::String(self.error_code.cause_kind().to_string()),
        );
        document.insert("context".to_string(), Value::Object(self.context.clone()));
        document.insert("docs_url".to_string(), Value::Null);
        if let Some(statement) = &self.statement {
            document.insert("statement".to_string(), Value::String(statement.clone()));
        }
        if let Some(hint) = &self.hint {
            document.insert("hint".to_string(), Value::String(hint.clone()));
        }
        if let Some(position) = &self.position {
            document.insert("position".to_string(), position.clone());
        }
        Value::Object(document)
    }

    /// Builds a structured failure from a Query Spec validation or compilation error.
    pub(crate) fn invalid(error: &voyager_ogm::spec::SpecError) -> Self {
        let path = error
            .path()
            .filter(|pointer| !pointer.is_empty())
            .unwrap_or("<root>");
        let detail = strip_spec_error_prefix(error.message(), error.path());
        let mut failure = Self::new(error.code(), format!("{path}: {detail}"));
        if let Some(pointer) = error.path().filter(|pointer| !pointer.is_empty()) {
            failure = failure.with_context("path", Value::String(pointer.to_string()));
        }
        failure
    }

    /// Builds a structured spec failure with an optional envelope hint when `spec_version` is absent.
    pub(crate) fn invalid_with_hint(
        error: &voyager_ogm::spec::SpecError,
        missing_version_and_envelope: bool,
    ) -> Self {
        let mut failure = Self::invalid(error);
        if missing_version_and_envelope {
            failure = failure.with_hint(
                "pass a bare Query Spec with \"spec_version\": 1, or a spec vector envelope {\"spec\": {\"spec_version\": 1, ...}}",
            );
        }
        failure
    }

    /// Builds an `INVALID_SPEC` failure with the given message.
    pub(crate) fn invalid_spec(message: impl Into<String>) -> Self {
        Self::new(ErrorCode::InvalidSpec, message)
    }

    /// Builds a usage failure from a `clap::Error`, stripping any leading `"error: "` prefix.
    pub(crate) fn clap_usage(error: &clap::Error) -> Self {
        let rendered = error.to_string();
        let trimmed = rendered.trim();
        let message = trimmed
            .strip_prefix("error:")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let mut failure = Self::new(ErrorCode::InvalidInput, message)
            .with_context("kind", Value::String(format!("{:?}", error.kind())));
        failure.0.first_line_code = true;
        failure
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exit_code_mapping_covers_every_error_code_variant() {
        let mut seen = std::collections::HashSet::new();
        for &code in ErrorCode::ALL {
            assert!(seen.insert(code), "duplicate ErrorCode in ALL: {code:?}");
            let checked = exit_code_for_error_checked(code).unwrap_or_else(|| {
                panic!("ErrorCode::{code:?} is missing from exit_code_for_error_checked")
            });
            assert_eq!(exit_code_for_error(code), checked);
            assert!(
                matches!(
                    checked,
                    EXIT_DATA_OR_CHECK
                        | EXIT_USAGE
                        | EXIT_RUNTIME
                        | EXIT_IO
                        | EXIT_UNSUPPORTED
                        | EXIT_CANCELLED
                ),
                "unexpected exit code {checked} for {code:?}"
            );
        }
    }

    #[test]
    fn exit_code_mapping_matches_documented_classes() {
        assert_eq!(
            exit_code_for_error(ErrorCode::InvalidSpec),
            EXIT_DATA_OR_CHECK
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::FmtCheckFailed),
            EXIT_DATA_OR_CHECK
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::MigrationError),
            EXIT_DATA_OR_CHECK
        );
        assert_eq!(exit_code_for_error(ErrorCode::InvalidInput), EXIT_USAGE);
        assert_eq!(
            exit_code_for_error(ErrorCode::UnterminatedQueryText),
            EXIT_USAGE
        );
        assert_eq!(exit_code_for_error(ErrorCode::ConfigError), EXIT_USAGE);
        assert_eq!(exit_code_for_error(ErrorCode::InvalidUri), EXIT_USAGE);
        assert_eq!(
            exit_code_for_error(ErrorCode::MissingCredentials),
            EXIT_USAGE
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::UntrustedSchemaCommand),
            EXIT_USAGE
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::ConnectionFailed),
            EXIT_RUNTIME
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::ReadOnlyViolation),
            EXIT_RUNTIME
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::MigrationGuardrailBlocked),
            EXIT_RUNTIME
        );
        assert_eq!(exit_code_for_error(ErrorCode::IoError), EXIT_IO);
        assert_eq!(exit_code_for_error(ErrorCode::InvalidPath), EXIT_IO);
        assert_eq!(
            exit_code_for_error(ErrorCode::UnsupportedDialect),
            EXIT_UNSUPPORTED
        );
        assert_eq!(
            exit_code_for_error(ErrorCode::UnsupportedFeature),
            EXIT_UNSUPPORTED
        );
        assert_eq!(exit_code_for_error(ErrorCode::Cancelled), EXIT_CANCELLED);
    }

    #[test]
    fn format_text_renders_canonical_line_and_continuations() {
        let plain = Failure::new(ErrorCode::InvalidInput, "bad flag");
        assert_eq!(plain.format_text(), "error: bad flag (INVALID_INPUT)");

        let with_cmd =
            Failure::new(ErrorCode::ConnectionFailed, "refused").with_command("introspect");
        assert_eq!(
            with_cmd.format_text(),
            "error: introspect: refused (CONNECTION_FAILED)"
        );
        assert_eq!(with_cmd.to_json_value()["context"]["command"], "introspect");
        assert_eq!(with_cmd.to_json_value()["message"], "refused");

        let with_pos = Failure::new(ErrorCode::ExecutionError, "syntax error")
            .with_command("exec")
            .with_statement("MATCH (n)\nRETRUN n")
            .with_position(json!({"offset": 10, "line": 2, "column": 1}))
            .with_hint("did you mean RETURN?");
        assert_eq!(
            with_pos.format_text(),
            "error: exec: syntax error (EXECUTION_ERROR)\n  2 | RETRUN n\n    | ^\nhint: did you mean RETURN?"
        );

        let embedded_code = Failure::invalid_spec("bad root (INVALID_SPEC)");
        assert_eq!(
            embedded_code.format_text(),
            "error: bad root (INVALID_SPEC)"
        );
    }

    #[test]
    fn clap_usage_strips_the_error_prefix() {
        let mut command = clap::Command::new("voyager");
        command = command.arg(clap::Arg::new("flag").long("flag"));
        let error = command
            .try_get_matches_from(["voyager", "--bogus"])
            .unwrap_err();
        let failure = Failure::clap_usage(&error);
        assert_eq!(failure.error_code, ErrorCode::InvalidInput);
        assert_eq!(failure.exit_code(), EXIT_USAGE);
        assert!(
            !failure.message.starts_with("error:"),
            "{}",
            failure.message
        );
    }
}
