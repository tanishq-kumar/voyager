//! Interactive multi-engine REPL (`voyager shell`).
//!
//! The statement/command processor ([`ShellSession`]) is independent of the
//! terminal front end, so tests drive it with plain lines and inspect the
//! returned text. [`run_shell`] adds the reedline editor, history, completion
//! and syntax highlighting on top of that processor.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::io::{self, IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use clap::ValueEnum as _;
use nu_ansi_term::{Color, Style};
use reedline::{
    ColumnarMenu, Completer, EditCommand, EditMode, Editor, Emacs, FileBackedHistory, Highlighter,
    History, HistoryItem, HistoryItemId, HistorySessionId, KeyCode, KeyModifiers, Menu,
    MenuBuilder, MenuEvent, MenuSettings, MouseClickMode, Painter, Prompt, PromptEditMode,
    PromptHistorySearch, Reedline, ReedlineEvent, ReedlineMenu, ReedlineRawEvent, SearchDirection,
    SearchQuery, Signal, Span, StyledText, Suggestion, ValidationResult, Validator,
    default_emacs_keybindings,
};
use serde_json::{Map, Value};
use voyager_drivers::introspect::{GraphSchema, IntrospectOptions};
use voyager_drivers::{
    CancelHandle, ConnectOptions, ExecuteOptions, NativeClient, NativeTransaction, NetError,
    ParamValue, ParsedUri, PoolConfig,
};
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Token, TokenKind, split_statements};
use voyager_ogm::governance::GovernanceTarget;
use voyager_ogm::spec::SpecCompileOptions;

use crate::Failure;
use crate::exec_cmd::{
    ActiveCancelGuard, PostConnectServerInfo, QueryFormat, ResolvedConnection, ResolvedInput,
    RowSink, ShellArgs, cell_text, connect_database, connection_uses_age,
    enforce_analyze_governance_with, enforce_raw_governance_with, engine_product, explain_plan,
    governance_target_with_engine, io_failure, net_failure, net_failure_with_statement,
    parse_duration, plan_rows, query_format_output, read_only_server_enforced,
    render_buffered_rows, resolve_connection, resolve_post_connect_spec_engine, usage_error,
    write_sink,
};
#[cfg(test)]
use crate::exec_cmd::{enforce_analyze_governance, enforce_raw_governance};
use crate::output::{OutputWriter, StyleRole, sanitize_terminal_text, write_stderr_line};

/// Entities sampled per label or relationship type when the shell loads its
/// schema for completion. Small enough to stay fast on large graphs while
/// still discovering unindexed property keys.
const SHELL_SCHEMA_SAMPLE_SIZE: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MetaGroup {
    Schema,
    Query,
    Transactions,
    Output,
    Session,
}

impl MetaGroup {
    const ALL: [Self; 5] = [
        Self::Schema,
        Self::Query,
        Self::Transactions,
        Self::Output,
        Self::Session,
    ];

    const fn heading(self) -> &'static str {
        match self {
            Self::Schema => "Schema",
            Self::Query => "Query",
            Self::Transactions => "Transactions",
            Self::Output => "Output",
            Self::Session => "Session",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExpandedMode {
    Off,
    On,
    Auto,
}

impl ExpandedMode {
    fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Auto => "auto",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct MetaCommand {
    name: &'static str,
    usage: &'static str,
    description: &'static str,
    arguments: &'static str,
    aliases: &'static [&'static str],
    group: MetaGroup,
}

const META_COMMANDS: &[MetaCommand] = &[
    MetaCommand {
        name: ":schema",
        usage: ":schema",
        description: "Print the cached live schema",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":labels",
        usage: ":labels",
        description: "List node labels",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":rels",
        usage: ":rels",
        description: "List relationship types",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":indexes",
        usage: ":indexes",
        description: "List catalog indexes",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":profile",
        usage: ":profile",
        description: "Show the active connection and settings",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Session,
    },
    MetaCommand {
        name: ":format",
        usage: ":format [table|json|jsonl|csv]",
        description: "Show or set the result format",
        arguments: "Optional: table, json, jsonl or csv (case-insensitive); omit to show the current format.",
        aliases: &[],
        group: MetaGroup::Output,
    },
    MetaCommand {
        name: ":params",
        usage: ":params [<json>|clear]",
        description: "Show, set or clear query parameters",
        arguments: "Optional: a JSON object to set parameters, or `clear` to clear them; omit to show the current parameters.",
        aliases: &[],
        group: MetaGroup::Query,
    },
    MetaCommand {
        name: ":begin",
        usage: ":begin",
        description: "Open an explicit transaction (FalkorDB over Bolt refuses)",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Transactions,
    },
    MetaCommand {
        name: ":commit",
        usage: ":commit",
        description: "Commit the open transaction",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Transactions,
    },
    MetaCommand {
        name: ":rollback",
        usage: ":rollback",
        description: "Roll back the open transaction",
        arguments: "No arguments.",
        aliases: &[],
        group: MetaGroup::Transactions,
    },
    MetaCommand {
        name: ":compile",
        usage: ":compile <file|json>",
        description: "Compile a Query Spec document to the current dialect using detected engine guards",
        arguments: "A Query Spec JSON file path or inline Query Spec JSON.",
        aliases: &[],
        group: MetaGroup::Query,
    },
    MetaCommand {
        name: ":explain",
        usage: ":explain [--analyze] [query]",
        description: "Explain the query (the last statement by default)",
        arguments: "Optional `--analyze` runs PROFILE or EXPLAIN ANALYZE under the same governance as `explain`; the query defaults to the last statement.",
        aliases: &[],
        group: MetaGroup::Query,
    },
    MetaCommand {
        name: ":timing",
        usage: ":timing [on|off]",
        description: "Show or toggle per-query timing",
        arguments: "Optional on or off (also true/false/1/0, case-insensitive); omit to show the current setting.",
        aliases: &[],
        group: MetaGroup::Output,
    },
    MetaCommand {
        name: ":datatypes",
        usage: ":datatypes [on|off]",
        description: "Show or toggle the datatype row in interactive tables",
        arguments: "Optional on or off (also true/false/1/0, case-insensitive); omit to show the current setting.",
        aliases: &[],
        group: MetaGroup::Output,
    },
    MetaCommand {
        name: ":limit",
        usage: ":limit [<n>|0]",
        description: "Show or set the row cap (0 disables it)",
        arguments: "Optional non-negative row cap; 0 disables the cap; omit to show the current limit.",
        aliases: &[],
        group: MetaGroup::Query,
    },
    MetaCommand {
        name: ":auto-refresh",
        usage: ":auto-refresh [on|off]",
        description: "Show or toggle automatic schema refresh",
        arguments: "Optional on or off (also true/false/1/0, case-insensitive); omit to show the current setting.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":export",
        usage: ":export <file>",
        description: "Write the last result atomically to a file",
        arguments: "Destination file path; the last result is written atomically.",
        aliases: &[],
        group: MetaGroup::Output,
    },
    MetaCommand {
        name: ":refresh",
        usage: ":refresh",
        description: "Refresh schema autocomplete with bounded sampling",
        arguments: "No arguments. Reads catalog labels, constraints and indexes, then samples at most 100 entities per label or relationship type for property keys and endpoints: one sampling query per label and two per relationship type, each with LIMIT 100, run sequentially on connect and on :refresh.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":help",
        usage: ":help [command]",
        description: "Show this help or details for one command",
        arguments: "Optional meta-command name, with or without the leading `:`.",
        aliases: &[],
        group: MetaGroup::Session,
    },
    MetaCommand {
        name: ":quit",
        usage: ":quit",
        description: "Leave the shell (rolls back an open transaction)",
        arguments: "No arguments.",
        aliases: &[":q", ":exit"],
        group: MetaGroup::Session,
    },
    MetaCommand {
        name: ":describe",
        usage: ":describe <label|:REL_TYPE>",
        description: "Describe one label or relationship type from the cached schema",
        arguments: "A node label, or a relationship type prefixed with a colon. Reads only the cached schema without querying the graph; the cached schema samples at most 100 entities per label or relationship type with one sampling query per label and two per relationship type, each with LIMIT 100, run sequentially on connect and on :refresh, and property types show `?` and relationship endpoints are empty when it has no observation for them.",
        aliases: &[],
        group: MetaGroup::Schema,
    },
    MetaCommand {
        name: ":expanded",
        usage: ":expanded [auto|on|off]",
        description: "Show or toggle the expanded vertical record view",
        arguments: "Optional auto, on or off (also true/false/1/0, case-insensitive); omit to show the current setting. The default is off; auto uses records only when the table does not fit the terminal width. Applies only to interactive colour table output; zero rows keep the normal header table, a label and type that do not fit put the value on the next line, and each record shows datatypes when they are on.",
        aliases: &[],
        group: MetaGroup::Output,
    },
    MetaCommand {
        name: ":history",
        usage: ":history [text|N]",
        description: "List numbered history entries or matching entries",
        arguments: "Optional text to match in history entries (case-insensitive), or a non-negative integer N for the last N distinct entries; omit to list every entry. Each distinct statement is listed once at its latest position. Read-only: it never changes the history and is not recorded.",
        aliases: &[],
        group: MetaGroup::Session,
    },
    MetaCommand {
        name: ":rerun",
        usage: ":rerun <N>",
        description: "Load a history entry into the prompt for editing",
        arguments: "One absolute history position N; loads the entry at that chronological position into the prompt without executing it, restoring multiline entries with their newlines. Positions hidden by `:history` dedupe also load, and `:rerun` itself is not recorded.",
        aliases: &[],
        group: MetaGroup::Session,
    },
];

fn meta_command(name: &str) -> Option<&'static MetaCommand> {
    META_COMMANDS
        .iter()
        .find(|command| command.name == name || command.aliases.contains(&name))
}

mod help;
mod hinter;
mod render;

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "shell_diff_tests.rs"]
mod shell_diff_tests;

/// Runs the interactive shell command.
pub(crate) async fn run_shell(
    args: ShellArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(usage_error(
            "requires an interactive terminal (stdin and stdout must be a TTY); use `voyager exec` for piped or scripted queries",
        )
        .with_command("shell"));
    }
    let resolved = resolve_connection("shell", &args.connection, &args.guardrails, env_file, out)?;
    let _timeout = args.timeout.as_deref().map(parse_duration).transpose()?;
    let mut session =
        crate::exec_cmd::run_with_cancel("shell", ShellSession::connect(resolved, &args, out))
            .await?;
    let banner = session.banner_text();
    emit_dim_stderr(out, &banner);
    crate::exec_cmd::set_shell_active(true);
    let result = session.run_repl().await;
    session.shutdown().await;
    crate::exec_cmd::set_shell_active(false);
    result
}

/// What a submitted line produced.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ShellReply {
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) stderr_dim: String,
    pub(crate) quit: bool,
    pub(crate) prefill: Option<String>,
}

impl ShellReply {
    fn stdout(mut self, text: impl Into<String>) -> Self {
        self.stdout.push_str(&text.into());
        self
    }

    fn stderr(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            if !self.stderr.is_empty() && !self.stderr.ends_with('\n') {
                self.stderr.push('\n');
            }
            self.stderr.push_str(&text);
        }
        self
    }

    fn dim_line(mut self, text: impl Into<String>) -> Self {
        let text = text.into();
        if !text.is_empty() {
            if !self.stderr_dim.is_empty() && !self.stderr_dim.ends_with('\n') {
                self.stderr_dim.push('\n');
            }
            self.stderr_dim.push_str(&text);
        }
        self
    }

    fn error(error: &Failure) -> Self {
        Self::default().stderr(format_shell_failure(error))
    }

    fn prefill(mut self, text: impl Into<String>) -> Self {
        self.prefill = Some(text.into());
        self
    }
}

fn message_has_caret_block(message: &str) -> bool {
    message.lines().skip(1).any(|line| {
        let trimmed = line.trim();
        !trimmed.is_empty()
            && trimmed.ends_with('^')
            && trimmed
                .chars()
                .all(|ch| ch == '^' || ch == '|' || ch.is_ascii_digit() || ch.is_whitespace())
    })
}

/// Formats a shell failure without the redundant `shell:` prefix and without
/// a second caret block when the server message already carries one.
fn format_shell_failure(error: &Failure) -> String {
    let mut text = error.format_text_with_default_command("shell");
    if let Some(rest) = text.strip_prefix("error: shell: ") {
        text = format!("error: {rest}");
    }
    if message_has_caret_block(&error.message)
        && let (Some(statement), Some(position)) = (&error.statement, &error.position)
    {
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
        let block = format!(
            "\n  {line} | {line_text}\n    | {}^",
            " ".repeat(column.saturating_sub(1))
        );
        if let Some(index) = text.rfind(&block) {
            text.replace_range(index..index + block.len(), "");
        }
    }
    text
}

struct LastResult {
    columns: Vec<String>,
    rows: Vec<Vec<voyager_drivers::ResultValue>>,
    column_hints: Vec<voyager_drivers::value::ColumnHint>,
    statement: String,
}

/// Pure multiline statement buffer driven by the shared dialect lexer.
pub(crate) struct StatementBuffer {
    lines: Vec<String>,
    dialect: DialectConfig,
}

impl StatementBuffer {
    fn new(dialect: DialectConfig) -> Self {
        Self {
            lines: Vec::new(),
            dialect,
        }
    }

    fn set_dialect(&mut self, dialect: DialectConfig) {
        self.dialect = dialect;
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    fn clear(&mut self) {
        self.lines.clear();
    }

    /// Appends one line and returns the complete statement when the line
    /// terminates it. `None` means the statement continues on the next line.
    pub(crate) fn push(&mut self, line: &str) -> Option<String> {
        if self.lines.is_empty() && line.trim().is_empty() {
            return None;
        }
        self.lines.push(line.to_string());
        let joined = self.lines.join("\n");
        if !statement_terminated(&joined, self.dialect) {
            return None;
        }
        let count = statement_count(&joined, self.dialect);
        self.lines.clear();
        if count == 0 {
            return None;
        }
        let statement = strip_terminator(&joined, self.dialect);
        let statement = statement.trim().to_string();
        if statement.is_empty() {
            None
        } else {
            Some(statement)
        }
    }
}

/// Decides whether the editor buffer is a complete submission.
///
/// Empty input and meta-commands submit immediately; statements submit once
/// the shared dialect lexer sees a terminator outside strings and comments.
pub(crate) struct StatementValidator {
    dialect: Arc<RwLock<DialectConfig>>,
}

impl StatementValidator {
    fn new(dialect: Arc<RwLock<DialectConfig>>) -> Self {
        Self { dialect }
    }
}

impl Validator for StatementValidator {
    fn validate(&self, line: &str) -> ValidationResult {
        if line.trim().is_empty() || parse_command(line).is_some() {
            return ValidationResult::Complete;
        }
        let dialect = *self
            .dialect
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if statement_terminated(line, dialect) {
            ValidationResult::Complete
        } else {
            ValidationResult::Incomplete
        }
    }
}

/// Chooses the lexical preset for a resolved shell connection.
///
/// The protocol decides the family: a PostgreSQL or AGE connection always uses
/// the SQL preset with the server-reported `standard_conforming_strings`, and a
/// DuckDB connection always uses its SQL preset, whatever `--dialect` says.
/// `iso_gql`/`gql` only selects ISO GQL on a Bolt connection, where the server
/// can execute it.
///
/// On Bolt the product reported by the handshake wins when it names Neo4j,
/// Memgraph or FalkorDB; otherwise an explicit `memgraph`/`falkordb`/`falkor`
/// dialect is used, `iso_gql`/`gql` selects ISO GQL on Bolt, and a generic
/// `cypher` or unknown dialect falls back to Neo4j.
fn shell_dialect(
    connection: &ResolvedConnection,
    server_product: Option<&str>,
    standard_conforming_strings: bool,
) -> DialectConfig {
    shell_dialect_for(
        connection.parsed.protocol,
        &connection.cfg.effective.dialect,
        connection_uses_age(connection),
        server_product,
        standard_conforming_strings,
    )
}

fn shell_dialect_for(
    protocol: voyager_drivers::DatabaseProtocol,
    dialect: &str,
    age: bool,
    server_product: Option<&str>,
    standard_conforming_strings: bool,
) -> DialectConfig {
    use voyager_drivers::DatabaseProtocol;

    let dialect = dialect.trim().to_ascii_lowercase();
    match protocol {
        DatabaseProtocol::Postgres => {
            if age {
                DialectConfig::sql_postgres_age(standard_conforming_strings)
            } else {
                DialectConfig::sql_postgres(standard_conforming_strings)
            }
        }
        DatabaseProtocol::DuckDb => {
            // The shell cannot open embedded DuckDB today: the native client
            // rejects `duckdb://`, so these arms are unit-tested only.
            if matches!(dialect.as_str(), "duck_pgq" | "duckpgq") {
                DialectConfig::SQL_DUCKPGQ
            } else {
                DialectConfig::SQL_DUCKDB
            }
        }
        DatabaseProtocol::Redis => DialectConfig::CYPHER_FALKORDB,
        DatabaseProtocol::Bolt => {
            let product = server_product.map(str::to_ascii_lowercase);
            if product
                .as_deref()
                .is_some_and(|value| value.contains("falkor"))
            {
                return DialectConfig::CYPHER_FALKORDB;
            }
            if product
                .as_deref()
                .is_some_and(|value| value.contains("memgraph"))
            {
                return DialectConfig::CYPHER_MEMGRAPH;
            }
            if product
                .as_deref()
                .is_some_and(|value| value.contains("neo4j"))
            {
                return DialectConfig::CYPHER_NEO4J;
            }
            if matches!(dialect.as_str(), "iso_gql" | "gql") {
                return DialectConfig::ISO_GQL;
            }
            match dialect.as_str() {
                "memgraph" => DialectConfig::CYPHER_MEMGRAPH,
                "falkordb" | "falkor" => DialectConfig::CYPHER_FALKORDB,
                _ => DialectConfig::CYPHER_NEO4J,
            }
        }
        _ => DialectConfig::CYPHER_NEO4J,
    }
}

/// The interactive shell is a single-user session: keep exactly one physical
/// connection alive so the server-reported settings read from it stay valid.
fn shell_pool_config() -> PoolConfig {
    PoolConfig::new()
        .with_max_size(1)
        .with_idle_timeout(None)
        .with_max_lifetime(None)
}

/// Whether a failure may have replaced the physical connection, in which case
/// the server-reported session settings must be read again.
fn is_connection_level_error(error: &NetError) -> bool {
    matches!(
        error,
        NetError::ConnectionFailed(_)
            | NetError::Closed(_)
            | NetError::IoError(_)
            | NetError::ProtocolError(_)
            | NetError::TlsError(_)
    )
}

/// A short label for the lexical rules the shell is using.
fn lexer_label(dialect: DialectConfig) -> &'static str {
    if dialect == DialectConfig::SQL_POSTGRES {
        "postgresql (standard_conforming_strings on)"
    } else if dialect == DialectConfig::SQL_POSTGRES_SCS_OFF {
        "postgresql (standard_conforming_strings off)"
    } else if dialect == DialectConfig::sql_postgres_age(true) {
        "apache age (standard_conforming_strings on)"
    } else if dialect == DialectConfig::sql_postgres_age(false) {
        "apache age (standard_conforming_strings off)"
    } else if dialect == DialectConfig::SQL_DUCKDB {
        "duckdb"
    } else if dialect == DialectConfig::CYPHER_FALKORDB {
        "falkordb"
    } else if dialect == DialectConfig::ISO_GQL {
        "iso_gql"
    } else {
        // Memgraph is lexically identical to Neo4j, so both report the shared preset.
        "cypher"
    }
}

/// Returns the first non-trivia identifier token, which is a statement keyword.
fn first_statement_keyword(text: &str, dialect: DialectConfig) -> Option<String> {
    Lexer::new(text, dialect)
        .find(|token| !token.is_trivia())
        .filter(|token| token.kind == TokenKind::Ident)
        .map(|token| token.text(text).to_ascii_uppercase())
}

/// Whether a successfully executed statement can change the session's
/// `standard_conforming_strings` value and the shell must re-read it.
fn should_reload_standard_conforming_strings(text: &str, dialect: DialectConfig) -> bool {
    if matches!(
        first_statement_keyword(text, dialect).as_deref(),
        Some("SET" | "RESET" | "COMMIT" | "ROLLBACK" | "ABORT" | "END" | "DISCARD")
    ) {
        return true;
    }
    Lexer::new(text, dialect).any(|token| {
        token.kind == TokenKind::Ident && token.text(text).eq_ignore_ascii_case("set_config")
    })
}

/// Reads the `standard_conforming_strings` value from a `SHOW` result.
fn standard_conforming_strings_from_result(result: &voyager_drivers::QueryResult) -> Option<bool> {
    let rows = result.result_rows.as_ref()?;
    let text = cell_text(rows.first()?.first()?, "")
        .trim()
        .to_ascii_lowercase();
    match text.as_str() {
        "off" => Some(false),
        "on" => Some(true),
        _ => None,
    }
}

async fn read_client_standard_conforming_strings(client: &NativeClient) -> Option<bool> {
    let params = HashMap::new();
    let result = client
        .execute_rows("SHOW standard_conforming_strings", &params)
        .await
        .ok()?;
    standard_conforming_strings_from_result(&result)
}

/// Returns the last non-trivia token, which decides whether the buffer is complete.
fn last_significant_token(text: &str, dialect: DialectConfig) -> Option<Token> {
    Lexer::new(text, dialect)
        .filter(|token| !token.is_trivia())
        .last()
}

/// Returns whether the last significant token outside strings/comments is `;`.
pub(crate) fn statement_terminated(text: &str, dialect: DialectConfig) -> bool {
    last_significant_token(text, dialect).is_some_and(|token| token.kind == TokenKind::Semicolon)
}

/// Removes the terminator semicolon from a complete statement, keeping any
/// trailing comment or whitespace.
pub(crate) fn strip_terminator(text: &str, dialect: DialectConfig) -> String {
    let Some(token) = last_significant_token(text, dialect) else {
        return text.to_string();
    };
    if token.kind != TokenKind::Semicolon {
        return text.to_string();
    }
    let span = token.span.as_range();
    let mut result = String::with_capacity(text.len().saturating_sub(span.len()));
    result.push_str(&text[..span.start]);
    result.push_str(&text[span.end..]);
    result
}

/// Counts statements separated by top-level semicolons outside strings/comments.
fn statement_count(text: &str, dialect: DialectConfig) -> usize {
    split_statements(text, dialect)
        .filter(|statement| statement.has_code)
        .count()
}

fn multiple_statement_error(statement: &str, count: usize) -> Failure {
    Failure::new(
        voyager_ogm::ErrorCode::ExecutionError,
        format!(
            "multiple statements in one submission are not supported ({count} top-level statements); submit one statement at a time"
        ),
    )
    .with_command("shell")
    .with_statement(statement.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ShellCommand {
    Schema,
    Labels,
    Rels,
    Indexes,
    Describe(String),
    Profile,
    Format(Option<String>),
    Params(Option<String>),
    Begin,
    Commit,
    Rollback,
    Compile(String),
    Explain { analyze: bool, query: String },
    Timing(Option<String>),
    Datatypes(Option<String>),
    Expanded(Option<String>),
    History(Option<String>),
    Rerun(String),
    Limit(Option<String>),
    AutoRefresh(Option<String>),
    Export(String),
    Refresh,
    Help(Option<String>),
    Quit,
    Usage(String),
    Unknown(String),
}

fn no_argument(name: &str, rest: &str, command: ShellCommand) -> ShellCommand {
    if rest.is_empty() {
        command
    } else {
        ShellCommand::Usage(format!("{name} does not take arguments; got `{rest}`"))
    }
}

/// Parses one meta-command line without touching a database.
fn parse_command(line: &str) -> Option<ShellCommand> {
    let line = line.trim();
    if !line.starts_with(':') {
        return None;
    }
    let (name, rest) = match line.split_once(char::is_whitespace) {
        Some((name, rest)) => (name, rest.trim()),
        None => (line, ""),
    };
    let canonical = meta_command(name).map(|command| command.name);
    let command = match canonical {
        Some(":schema") => no_argument(name, rest, ShellCommand::Schema),
        Some(":labels") => no_argument(name, rest, ShellCommand::Labels),
        Some(":rels") => no_argument(name, rest, ShellCommand::Rels),
        Some(":indexes") => no_argument(name, rest, ShellCommand::Indexes),
        Some(":describe") => ShellCommand::Describe(rest.to_string()),
        Some(":profile") => no_argument(name, rest, ShellCommand::Profile),
        Some(":format") => ShellCommand::Format(nonempty(rest)),
        Some(":params") => ShellCommand::Params(nonempty(rest)),
        Some(":begin") => no_argument(name, rest, ShellCommand::Begin),
        Some(":commit") => no_argument(name, rest, ShellCommand::Commit),
        Some(":rollback") => no_argument(name, rest, ShellCommand::Rollback),
        Some(":compile") => ShellCommand::Compile(rest.to_string()),
        Some(":explain") => {
            let (first, remaining) = match rest.split_once(char::is_whitespace) {
                Some((first, remaining)) => (first, remaining.trim()),
                None => (rest, ""),
            };
            if first == "--analyze" {
                ShellCommand::Explain {
                    analyze: true,
                    query: remaining.to_string(),
                }
            } else {
                ShellCommand::Explain {
                    analyze: false,
                    query: rest.to_string(),
                }
            }
        }
        Some(":timing") => ShellCommand::Timing(nonempty(rest)),
        Some(":datatypes") => ShellCommand::Datatypes(nonempty(rest)),
        Some(":expanded") => ShellCommand::Expanded(nonempty(rest)),
        Some(":history") => ShellCommand::History(nonempty(rest)),
        Some(":rerun") => ShellCommand::Rerun(rest.to_string()),
        Some(":limit") => ShellCommand::Limit(nonempty(rest)),
        Some(":auto-refresh") => ShellCommand::AutoRefresh(nonempty(rest)),
        Some(":export") => ShellCommand::Export(rest.to_string()),
        Some(":refresh") => no_argument(name, rest, ShellCommand::Refresh),
        Some(":help") => {
            let parts = rest.split_whitespace().collect::<Vec<_>>();
            match parts.as_slice() {
                [] => ShellCommand::Help(None),
                [target] => ShellCommand::Help(Some((*target).to_string())),
                _ => ShellCommand::Usage(format!(
                    ":help expects at most one command name; got `{rest}`"
                )),
            }
        }
        Some(":quit") => no_argument(name, rest, ShellCommand::Quit),
        _ => ShellCommand::Unknown(name.to_string()),
    };
    Some(command)
}

fn nonempty(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        None
    } else {
        Some(text.to_string())
    }
}

fn parse_toggle_arg(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

fn parse_expanded_arg(value: &str) -> Option<ExpandedMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(ExpandedMode::Auto),
        "on" | "true" | "1" => Some(ExpandedMode::On),
        "off" | "false" | "0" => Some(ExpandedMode::Off),
        _ => None,
    }
}

/// Completion candidates derived from catalog introspection and its bounded
/// property sample.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CompletionData {
    pub(crate) labels: Vec<String>,
    pub(crate) relationship_types: Vec<String>,
    pub(crate) properties: Vec<String>,
    pub(crate) label_properties: BTreeMap<String, Vec<String>>,
    pub(crate) meta_commands: Vec<String>,
    pub(crate) params: Vec<String>,
    pub(crate) keywords: Vec<String>,
}

impl CompletionData {
    fn from_schema(schema: &GraphSchema) -> Self {
        let mut labels = BTreeSet::new();
        let mut relationships = BTreeSet::new();
        let mut properties = BTreeSet::new();
        let mut label_properties: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for node in &schema.nodes {
            labels.extend(node.labels.iter().cloned());
            labels.insert(node.name.clone());
            properties.extend(node.properties.keys().cloned());
            for label in node.labels.iter().chain(std::iter::once(&node.name)) {
                if label.is_empty() {
                    continue;
                }
                label_properties
                    .entry(label.clone())
                    .or_default()
                    .extend(node.properties.keys().cloned());
            }
        }
        for relationship in &schema.relationships {
            relationships.insert(relationship.type_name.clone());
            relationships.insert(relationship.name.clone());
            properties.extend(relationship.properties.keys().cloned());
        }
        for constraint in &schema.constraints {
            properties.extend(constraint.properties.iter().cloned());
        }
        for index in &schema.indexes {
            properties.extend(index.properties.iter().cloned());
        }
        Self {
            labels: labels.into_iter().collect(),
            relationship_types: relationships.into_iter().collect(),
            properties: properties.into_iter().collect(),
            label_properties: label_properties
                .into_iter()
                .map(|(label, properties)| (label, properties.into_iter().collect()))
                .collect(),
            meta_commands: META_COMMANDS
                .iter()
                .map(|command| command.name.to_string())
                .collect(),
            params: Vec::new(),
            keywords: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn meta_matches(&self, prefix: &str) -> Vec<String> {
        let prefix = prefix.to_ascii_lowercase();
        self.meta_commands
            .iter()
            .filter(|candidate| candidate.to_ascii_lowercase().starts_with(&prefix))
            .cloned()
            .collect()
    }

    #[cfg(test)]
    pub(crate) fn schema_matches(&self, prefix: &str) -> Vec<String> {
        if prefix.is_empty() {
            return Vec::new();
        }
        let prefix = prefix.to_ascii_lowercase();
        let mut seen = BTreeSet::new();
        for candidate in self
            .labels
            .iter()
            .chain(self.relationship_types.iter())
            .chain(self.properties.iter())
        {
            if candidate.to_ascii_lowercase().starts_with(&prefix) {
                seen.insert(candidate.clone());
            }
        }
        seen.into_iter().collect()
    }
}

fn meta_arg_options(name: &str) -> &'static [&'static str] {
    match name {
        ":format" => &["table", "json", "jsonl", "csv"],
        ":timing" | ":auto-refresh" | ":datatypes" => &["on", "off"],
        ":expanded" => &["auto", "on", "off"],
        _ => &[],
    }
}

fn meta_name_match_count(trimmed: &str) -> usize {
    META_COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(trimmed))
        .count()
}

pub(super) fn is_meta_line(line: &str) -> bool {
    !line.contains('\n') && line.trim_start().starts_with(':')
}

fn meta_line_has_suggestions(line: &str, data: &CompletionData) -> bool {
    if !is_meta_line(line) {
        return false;
    }
    let trimmed = line.trim_start();
    if trimmed.contains(char::is_whitespace) {
        meta_arg_has_suggestions(trimmed, data)
    } else {
        meta_name_match_count(trimmed) > 0
    }
}

fn help_arg_matches(prefix: &str) -> impl Iterator<Item = &'static MetaCommand> {
    let prefix = prefix.to_ascii_lowercase();
    META_COMMANDS.iter().filter(move |command| {
        let raw = command.name.to_ascii_lowercase();
        let bare = raw.trim_start_matches(':');
        raw.starts_with(&prefix) || bare.starts_with(&prefix)
    })
}

/// Splits a single-token meta argument, returning the token and its byte offset.
fn meta_arg_token(rest_trimmed: &str) -> Option<(&str, usize)> {
    if rest_trimmed.is_empty()
        || rest_trimmed
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
        || rest_trimmed.split_whitespace().count() > 1
    {
        return None;
    }
    Some(match rest_trimmed.rsplit_once(char::is_whitespace) {
        Some((_, last)) => (last, rest_trimmed.len() - last.len()),
        None => (rest_trimmed, 0),
    })
}

fn meta_arg_has_suggestions(trimmed: &str, data: &CompletionData) -> bool {
    let Some((name, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    let Some(command) = meta_command(name) else {
        return false;
    };
    let rest_trimmed = rest.trim_start();
    if command.name == ":help" {
        if rest_trimmed.is_empty() {
            return true;
        }
        let Some((token, _)) = meta_arg_token(rest_trimmed) else {
            return false;
        };
        return help_arg_matches(token).next().is_some();
    }
    if command.name == ":describe" {
        if rest_trimmed.is_empty() {
            return true;
        }
        let Some((token, _)) = meta_arg_token(rest_trimmed) else {
            return false;
        };
        return describe_arg_has_suggestions(token, data);
    }
    let options = meta_arg_options(command.name);
    if options.is_empty() {
        return false;
    }
    if rest_trimmed.is_empty() {
        return true;
    }
    let Some((token, _)) = meta_arg_token(rest_trimmed) else {
        return false;
    };
    let prefix = token.to_ascii_lowercase();
    options.iter().any(|option| {
        let lower = option.to_ascii_lowercase();
        lower.starts_with(&prefix)
    })
}

/// Returns the dimmed inline hint remainder for the best meta-command match.
pub(super) fn meta_command_hint(line: &str) -> Option<String> {
    if line.contains('\n') {
        return None;
    }
    let trimmed = line.trim_start();
    if !trimmed.starts_with(':') || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let mut matches = META_COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(trimmed) && command.name.len() > trimmed.len());
    let command = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(command.name[trimmed.len()..].to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompletionKind {
    Labels,
    RelationshipTypes,
    Properties,
    Params,
    Keywords,
}

struct CompletionContext {
    start: usize,
    prefix: String,
    kind: CompletionKind,
    preferred_labels: Vec<String>,
}

fn token_ident_text(token: Token, line: &str) -> Option<String> {
    match token.kind {
        TokenKind::Ident => Some(token.text(line).to_string()),
        TokenKind::QuotedIdent => {
            let raw = token.text(line);
            let (delim, inner) = if let Some(inner) = raw
                .strip_prefix('`')
                .and_then(|text| text.strip_suffix('`'))
            {
                ('`', inner)
            } else {
                let inner = raw
                    .strip_prefix('"')
                    .and_then(|text| text.strip_suffix('"'))?;
                ('"', inner)
            };
            Some(inner.replace(&format!("{delim}{delim}"), &delim.to_string()))
        }
        _ => None,
    }
}

/// Finds the positive labels bound to the variable before the dot in the
/// current statement, for example `n:Person` in `MATCH (n:Person) RETURN n.`.
/// Label expressions (`n:A|B`, `n:(A|B)`, `n:A&B`, `n:A:B`) contribute their
/// positive labels; negated labels are ignored and an alias or an expression
/// this parser does not understand falls back to the global property list.
fn property_scope_labels(line: &str, tokens: &[Token], boundary: usize) -> Vec<String> {
    let mut statement = tokens
        .iter()
        .copied()
        .filter(|token| !token.is_trivia() && token.span.as_range().end <= boundary)
        .collect::<Vec<_>>();
    if let Some(last_semicolon) = statement
        .iter()
        .rposition(|token| token.kind == TokenKind::Semicolon)
    {
        statement.drain(..=last_semicolon);
    }
    let Some(dot_index) = statement
        .iter()
        .rposition(|token| token.kind == TokenKind::Dot)
    else {
        return Vec::new();
    };
    if dot_index == 0 || dot_index + 1 != statement.len() {
        return Vec::new();
    }
    let Some(variable) = token_ident_text(statement[dot_index - 1], line) else {
        return Vec::new();
    };
    let before_dot = &statement[..dot_index - 1];
    if has_variable_alias(line, before_dot, &variable) {
        return Vec::new();
    }
    let mut enclosing = Vec::with_capacity(before_dot.len());
    let mut stack: Vec<(TokenKind, usize)> = Vec::new();
    for (index, token) in before_dot.iter().enumerate() {
        enclosing.push(stack.last().copied());
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                stack.push((token.kind, index));
            }
            TokenKind::RParen
                if stack
                    .last()
                    .is_some_and(|(kind, _)| *kind == TokenKind::LParen) =>
            {
                stack.pop();
            }
            TokenKind::RBracket
                if stack
                    .last()
                    .is_some_and(|(kind, _)| *kind == TokenKind::LBracket) =>
            {
                stack.pop();
            }
            TokenKind::RBrace
                if stack
                    .last()
                    .is_some_and(|(kind, _)| *kind == TokenKind::LBrace) =>
            {
                stack.pop();
            }
            _ => {}
        }
    }
    let mut labels = Vec::new();
    let mut index = 0usize;
    while index + 2 < before_dot.len() {
        if token_ident_text(before_dot[index], line).as_deref() == Some(variable.as_str())
            && before_dot[index + 1].kind == TokenKind::Colon
        {
            let inside_map = enclosing[index].is_some_and(|(kind, _)| kind == TokenKind::LBrace);
            if inside_map {
                index += 1;
                continue;
            }
            let negated = is_keyword_at(line, before_dot, index as isize - 1, "NOT")
                || enclosing[index].is_some_and(|(kind, open)| {
                    kind == TokenKind::LParen
                        && is_keyword_at(line, before_dot, open as isize - 1, "NOT")
                });
            let mut cursor = index + 2;
            if parse_label_expression(line, before_dot, &mut cursor, negated, &mut labels).is_none()
                || leaves_label_expression_operator(before_dot.get(cursor).copied())
            {
                return Vec::new();
            }
            index = cursor;
            continue;
        }
        index += 1;
    }
    labels
}

fn is_keyword_at(line: &str, tokens: &[Token], index: isize, keyword: &str) -> bool {
    if index < 0 {
        return false;
    }
    tokens.get(index as usize).is_some_and(|token| {
        token.kind == TokenKind::Ident && token.text(line).eq_ignore_ascii_case(keyword)
    })
}

fn has_variable_alias(line: &str, tokens: &[Token], variable: &str) -> bool {
    tokens.windows(2).any(|pair| {
        pair[0].kind == TokenKind::Ident
            && pair[0].text(line).eq_ignore_ascii_case("AS")
            && token_ident_text(pair[1], line).as_deref() == Some(variable)
    })
}

fn leaves_label_expression_operator(token: Option<Token>) -> bool {
    token.is_some_and(|token| {
        matches!(
            token.kind,
            TokenKind::Pipe
                | TokenKind::PipePipe
                | TokenKind::Amp
                | TokenKind::AmpAmp
                | TokenKind::Colon
                | TokenKind::ColonColon
                | TokenKind::Bang
        )
    })
}

fn parse_label_expression(
    line: &str,
    tokens: &[Token],
    cursor: &mut usize,
    negated: bool,
    labels: &mut Vec<String>,
) -> Option<()> {
    parse_label_term(line, tokens, cursor, negated, labels)?;
    while tokens
        .get(*cursor)
        .is_some_and(|token| token.kind == TokenKind::Pipe)
    {
        *cursor += 1;
        if tokens
            .get(*cursor)
            .is_some_and(|token| token.kind == TokenKind::Colon)
        {
            *cursor += 1;
        }
        parse_label_term(line, tokens, cursor, negated, labels)?;
    }
    Some(())
}

fn parse_label_term(
    line: &str,
    tokens: &[Token],
    cursor: &mut usize,
    negated: bool,
    labels: &mut Vec<String>,
) -> Option<()> {
    parse_label_factor(line, tokens, cursor, negated, labels)?;
    while tokens
        .get(*cursor)
        .is_some_and(|token| matches!(token.kind, TokenKind::Amp | TokenKind::Colon))
    {
        *cursor += 1;
        parse_label_factor(line, tokens, cursor, negated, labels)?;
    }
    Some(())
}

fn parse_label_factor(
    line: &str,
    tokens: &[Token],
    cursor: &mut usize,
    negated: bool,
    labels: &mut Vec<String>,
) -> Option<()> {
    let token = *tokens.get(*cursor)?;
    match token.kind {
        TokenKind::Bang => {
            *cursor += 1;
            parse_label_factor(line, tokens, cursor, !negated, labels)
        }
        TokenKind::LParen => {
            *cursor += 1;
            parse_label_expression(line, tokens, cursor, negated, labels)?;
            if tokens
                .get(*cursor)
                .is_some_and(|token| token.kind == TokenKind::RParen)
            {
                *cursor += 1;
                Some(())
            } else {
                None
            }
        }
        _ => {
            let label = token_ident_text(token, line)?;
            *cursor += 1;
            if !negated {
                labels.push(label);
            }
            Some(())
        }
    }
}

fn clamp_boundary(line: &str, pos: usize) -> usize {
    let mut pos = pos.min(line.len());
    while pos > 0 && !line.is_char_boundary(pos) {
        pos -= 1;
    }
    pos
}

fn is_non_code_token(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::StringLit
            | TokenKind::EscapeStringLit
            | TokenKind::UnicodeStringLit
            | TokenKind::BitStringLit
            | TokenKind::HexStringLit
            | TokenKind::NationalStringLit
            | TokenKind::DollarStringLit { .. }
            | TokenKind::QuotedIdent
            | TokenKind::LineComment
            | TokenKind::BlockComment { .. }
            | TokenKind::Error(_)
    )
}

fn enclosing_bracket(tokens: &[Token]) -> Option<TokenKind> {
    let mut stack = Vec::new();
    for token in tokens {
        match token.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => stack.push(token.kind),
            TokenKind::RParen if stack.last() == Some(&TokenKind::LParen) => {
                stack.pop();
            }
            TokenKind::RBracket if stack.last() == Some(&TokenKind::LBracket) => {
                stack.pop();
            }
            TokenKind::RBrace if stack.last() == Some(&TokenKind::LBrace) => {
                stack.pop();
            }
            _ => {}
        }
    }
    stack.last().copied()
}

fn query_completion_context(
    line: &str,
    pos: usize,
    dialect: DialectConfig,
) -> Option<CompletionContext> {
    let tokens = Lexer::new(line, dialect).collect::<Vec<_>>();
    for token in &tokens {
        let span = token.span.as_range();
        if span.start < pos
            && pos <= span.end
            && (is_non_code_token(token.kind)
                || matches!(
                    token.kind,
                    TokenKind::PositionalParam | TokenKind::AgeParamPlaceholder
                ))
        {
            return None;
        }
    }

    let word = tokens.iter().find_map(|token| {
        let span = token.span.as_range();
        match token.kind {
            TokenKind::Ident if (span.start < pos && pos <= span.end) || span.start == pos => {
                Some((span.start, CompletionKind::Keywords))
            }
            TokenKind::NamedParam | TokenKind::Dollar if span.start < pos && pos <= span.end => {
                Some((span.start, CompletionKind::Params))
            }
            _ => None,
        }
    });
    let boundary = word.map(|(start, _)| start).unwrap_or(pos);
    let previous = tokens
        .iter()
        .copied()
        .filter(|token| {
            let span = token.span.as_range();
            !token.is_trivia() && span.start < boundary && span.end <= boundary
        })
        .collect::<Vec<_>>();

    let (start, kind) = if let Some((start, kind)) = word {
        if kind == CompletionKind::Params {
            (start, CompletionKind::Params)
        } else if previous
            .last()
            .is_some_and(|token| token.kind == TokenKind::Colon)
        {
            let before_colon = &previous[..previous.len() - 1];
            let kind = match enclosing_bracket(before_colon) {
                Some(TokenKind::LParen) => CompletionKind::Labels,
                Some(TokenKind::LBracket) => CompletionKind::RelationshipTypes,
                _ => CompletionKind::Keywords,
            };
            (start, kind)
        } else if previous
            .last()
            .is_some_and(|token| token.kind == TokenKind::Dot)
        {
            (start, CompletionKind::Properties)
        } else {
            (start, CompletionKind::Keywords)
        }
    } else if previous
        .last()
        .is_some_and(|token| token.kind == TokenKind::Colon)
    {
        let before_colon = &previous[..previous.len() - 1];
        let kind = match enclosing_bracket(before_colon) {
            Some(TokenKind::LParen) => CompletionKind::Labels,
            Some(TokenKind::LBracket) => CompletionKind::RelationshipTypes,
            _ => CompletionKind::Keywords,
        };
        (pos, kind)
    } else if previous
        .last()
        .is_some_and(|token| token.kind == TokenKind::Dot)
    {
        (pos, CompletionKind::Properties)
    } else {
        (pos, CompletionKind::Keywords)
    };
    let prefix = if kind == CompletionKind::Params {
        line[start..pos]
            .strip_prefix('$')
            .unwrap_or(&line[start..pos])
            .to_string()
    } else {
        line[start..pos].to_string()
    };
    let preferred_labels = if kind == CompletionKind::Properties {
        property_scope_labels(line, &tokens, boundary)
    } else {
        Vec::new()
    };
    Some(CompletionContext {
        start,
        prefix,
        kind,
        preferred_labels,
    })
}

struct ShellCompleter {
    data: Arc<RwLock<CompletionData>>,
    dialect: Arc<RwLock<DialectConfig>>,
}

impl ShellCompleter {
    fn new(data: Arc<RwLock<CompletionData>>, dialect: Arc<RwLock<DialectConfig>>) -> Self {
        Self { data, dialect }
    }
}

fn complete_meta(before: &str, pos: usize, data: &CompletionData) -> Vec<Suggestion> {
    let trimmed = before.trim_start();
    let lead = before.len() - trimmed.len();
    if let Some((name, rest)) = trimmed.split_once(char::is_whitespace) {
        let Some(command) = meta_command(name) else {
            return Vec::new();
        };
        let rest_offset = trimmed.len() - rest.len();
        let rest_trimmed = rest.trim_start();
        let arg_offset = rest_offset + (rest.len() - rest_trimmed.len());
        if command.name == ":help" {
            if rest_trimmed.is_empty() {
                let start = lead + arg_offset;
                return help_arg_matches("")
                    .map(|command| Suggestion {
                        value: command.name.to_string(),
                        description: Some(command.description.to_string()),
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    })
                    .collect();
            }
            let Some((token, token_offset)) = meta_arg_token(rest_trimmed) else {
                return Vec::new();
            };
            let start = lead + arg_offset + token_offset;
            return help_arg_matches(token)
                .map(|command| Suggestion {
                    value: command.name.to_string(),
                    description: Some(command.description.to_string()),
                    span: Span::new(start, pos),
                    ..Suggestion::default()
                })
                .collect();
        }
        if command.name == ":describe" {
            let matches_prefix = |candidate: &str, prefix: &str| {
                let lower = candidate.to_ascii_lowercase();
                lower.starts_with(prefix)
            };
            if rest_trimmed.is_empty() {
                let start = lead + arg_offset;
                let mut suggestions = Vec::new();
                for label in &data.labels {
                    suggestions.push(Suggestion {
                        value: label.clone(),
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    });
                }
                for rel_type in &data.relationship_types {
                    suggestions.push(Suggestion {
                        value: format!(":{rel_type}"),
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    });
                }
                return suggestions;
            }
            let Some((token, token_offset)) = meta_arg_token(rest_trimmed) else {
                return Vec::new();
            };
            let start = lead + arg_offset + token_offset;
            let prefix = token.to_ascii_lowercase();
            let mut suggestions = Vec::new();
            for label in &data.labels {
                if matches_prefix(label, &prefix) {
                    suggestions.push(Suggestion {
                        value: label.clone(),
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    });
                }
            }
            for rel_type in &data.relationship_types {
                let value = format!(":{rel_type}");
                if matches_prefix(&value, &prefix) {
                    suggestions.push(Suggestion {
                        value,
                        span: Span::new(start, pos),
                        ..Suggestion::default()
                    });
                }
            }
            return suggestions;
        }
        let options = meta_arg_options(command.name);
        if options.is_empty() {
            return Vec::new();
        }
        if rest_trimmed.is_empty() {
            let start = lead + arg_offset;
            return options
                .iter()
                .map(|option| Suggestion {
                    value: (*option).to_string(),
                    span: Span::new(start, pos),
                    ..Suggestion::default()
                })
                .collect();
        }
        let Some((token, token_offset)) = meta_arg_token(rest_trimmed) else {
            return Vec::new();
        };
        let start = lead + arg_offset + token_offset;
        let prefix = token.to_ascii_lowercase();
        return options
            .iter()
            .filter(|option| {
                let lower = option.to_ascii_lowercase();
                lower.starts_with(&prefix)
            })
            .map(|option| Suggestion {
                value: (*option).to_string(),
                span: Span::new(start, pos),
                ..Suggestion::default()
            })
            .collect();
    }
    META_COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(trimmed))
        .map(|command| Suggestion {
            value: command.name.to_string(),
            description: Some(command.description.to_string()),
            span: Span::new(lead, pos),
            append_whitespace: command.name != trimmed,
            ..Suggestion::default()
        })
        .collect()
}

impl Completer for ShellCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let pos = clamp_boundary(line, pos);
        let data = self
            .data
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = &line[..pos];
        if !before.contains('\n') {
            let trimmed = before.trim_start();
            if trimmed.starts_with(':') {
                return complete_meta(before, pos, &data);
            }
        }
        let dialect = *self
            .dialect
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(context) = query_completion_context(line, pos, dialect) else {
            return Vec::new();
        };
        let prefix = context.prefix.to_ascii_lowercase();
        let starts = |candidate: &str| candidate.to_ascii_lowercase().starts_with(&prefix);
        let mut suggestions = Vec::new();
        let mut push = |value: String, description: Option<String>, append_whitespace: bool| {
            suggestions.push(Suggestion {
                value,
                description,
                span: Span::new(context.start, pos),
                append_whitespace,
                ..Suggestion::default()
            });
        };
        match context.kind {
            CompletionKind::Labels => {
                for candidate in data.labels.iter().filter(|c| starts(c)) {
                    push(candidate.clone(), None, false);
                }
            }
            CompletionKind::RelationshipTypes => {
                for candidate in data.relationship_types.iter().filter(|c| starts(c)) {
                    push(candidate.clone(), None, false);
                }
            }
            CompletionKind::Properties => {
                let scoped = if context.preferred_labels.is_empty() {
                    None
                } else {
                    let mut scoped = BTreeSet::new();
                    for label in &context.preferred_labels {
                        if let Some(properties) = data.label_properties.get(label) {
                            scoped.extend(properties.iter().cloned());
                        }
                    }
                    (!scoped.is_empty()).then(|| scoped.into_iter().collect::<Vec<_>>())
                };
                if let Some(scoped) = scoped {
                    for candidate in scoped.iter().filter(|c| starts(c)) {
                        push(candidate.clone(), None, false);
                    }
                } else {
                    for candidate in data.properties.iter().filter(|c| starts(c)) {
                        push(candidate.clone(), None, false);
                    }
                }
            }
            CompletionKind::Params => {
                for candidate in data.params.iter().filter(|candidate| {
                    voyager_lex::pg_params::is_parameter_name(candidate) && starts(candidate)
                }) {
                    push(format!("${candidate}"), None, false);
                }
            }
            CompletionKind::Keywords => {
                for candidate in data.keywords.iter().filter(|c| starts(c)) {
                    push(candidate.clone(), None, true);
                }
            }
        }
        suggestions
    }
}

const COMPLETION_MENU: &str = "completion_menu";
const OFFER_MENU: &str = "offer_completion_menu";
const SOFT_MENU: &str = "refresh_completion_menu";

fn continues_completion_token(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn edit_inserts_non_token_char(commands: &[EditCommand]) -> bool {
    commands.iter().any(|command| match command {
        EditCommand::InsertChar(ch) => !continues_completion_token(*ch),
        EditCommand::InsertString(text) => text.chars().any(|ch| !continues_completion_token(ch)),
        _ => false,
    })
}

#[derive(Debug, Default)]
struct SimLine {
    chars: Vec<char>,
    cursor: usize,
}

impl SimLine {
    fn from_line(line: &str, cursor: usize) -> Self {
        let chars = line.chars().collect::<Vec<_>>();
        let cursor = cursor.min(chars.len());
        Self { chars, cursor }
    }

    fn text(&self) -> String {
        self.chars.iter().collect()
    }

    fn insert(&mut self, ch: char) {
        self.chars.insert(self.cursor, ch);
        self.cursor += 1;
    }

    fn apply(&mut self, command: &EditCommand) -> bool {
        match command {
            EditCommand::InsertChar(ch) => self.insert(*ch),
            EditCommand::InsertString(text) => {
                for ch in text.chars() {
                    self.insert(ch);
                }
            }
            EditCommand::Backspace => {
                if self.cursor > 0 {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
            }
            EditCommand::BackspaceWord => {
                while self.cursor > 0 && self.chars[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
                while self.cursor > 0 && !self.chars[self.cursor - 1].is_whitespace() {
                    self.cursor -= 1;
                    self.chars.remove(self.cursor);
                }
            }
            EditCommand::Delete => {
                if self.cursor < self.chars.len() {
                    self.chars.remove(self.cursor);
                }
            }
            EditCommand::DeleteWord => {
                while self.cursor < self.chars.len() && self.chars[self.cursor].is_whitespace() {
                    self.chars.remove(self.cursor);
                }
                while self.cursor < self.chars.len() && !self.chars[self.cursor].is_whitespace() {
                    self.chars.remove(self.cursor);
                }
            }
            EditCommand::MoveLeft { .. } => {
                self.cursor = self.cursor.saturating_sub(1);
            }
            EditCommand::MoveRight { .. } => {
                self.cursor = (self.cursor + 1).min(self.chars.len());
            }
            EditCommand::MoveToStart { .. } | EditCommand::MoveToLineStart { .. } => {
                self.cursor = 0;
            }
            EditCommand::MoveToEnd { .. } | EditCommand::MoveToLineEnd { .. } => {
                self.cursor = self.chars.len();
            }
            _ => return false,
        }
        true
    }
}

#[derive(Debug, Default)]
struct LineTracker {
    line: String,
    cursor: usize,
    pending: Option<SimLine>,
    active_menu: Option<&'static str>,
    menu_selection_moved: bool,
}

impl LineTracker {
    fn current_line(&self) -> String {
        self.pending
            .as_ref()
            .map(SimLine::text)
            .unwrap_or_else(|| self.line.clone())
    }

    fn take_sim(&mut self) -> SimLine {
        self.pending
            .take()
            .unwrap_or_else(|| SimLine::from_line(&self.line, self.cursor))
    }

    fn set_line(&mut self, line: &str, cursor: usize) {
        if self.line != line {
            self.line.clear();
            self.line.push_str(line);
            self.menu_selection_moved = false;
        }
        self.cursor = cursor;
        self.pending = None;
    }

    fn set_menu_active(&mut self, name: &'static str, active: bool) {
        if active {
            if self.active_menu != Some(name) {
                self.menu_selection_moved = false;
            }
            self.active_menu = Some(name);
        } else if self.active_menu == Some(name) {
            self.active_menu = None;
            self.menu_selection_moved = false;
        }
    }
}

fn query_line_accepts_menu_selection(active_menu: Option<&str>) -> bool {
    active_menu == Some(COMPLETION_MENU)
}

fn is_tab_menu_request(event: &ReedlineEvent) -> bool {
    matches!(
        event,
        ReedlineEvent::UntilFound(events)
            if events.iter().any(|event| matches!(
                event,
                ReedlineEvent::Menu(name) if name == COMPLETION_MENU
            ))
    )
}

fn apply_event_to_line(sim: &mut SimLine, event: &ReedlineEvent) -> bool {
    match event {
        ReedlineEvent::Edit(commands) => commands.iter().all(|command| sim.apply(command)),
        ReedlineEvent::Multiple(events) => {
            events.iter().all(|event| apply_event_to_line(sim, event))
        }
        ReedlineEvent::Right => {
            sim.cursor = (sim.cursor + 1).min(sim.chars.len());
            true
        }
        ReedlineEvent::Left => {
            sim.cursor = sim.cursor.saturating_sub(1);
            true
        }
        ReedlineEvent::ToStart => {
            sim.cursor = 0;
            true
        }
        ReedlineEvent::ToEnd => {
            sim.cursor = sim.chars.len();
            true
        }
        ReedlineEvent::HistoryHintComplete => {
            let text = sim.text();
            if is_meta_line(&text) && sim.cursor == sim.chars.len() {
                if let Some(hint) = meta_command_hint(&text) {
                    for ch in hint.chars() {
                        sim.insert(ch);
                    }
                }
                true
            } else {
                false
            }
        }
        ReedlineEvent::Esc
        | ReedlineEvent::Repaint
        | ReedlineEvent::None
        | ReedlineEvent::Menu(_)
        | ReedlineEvent::MenuNext
        | ReedlineEvent::MenuPrevious => true,
        _ => false,
    }
}

fn command_valid_without_argument(command: &ShellCommand) -> bool {
    match command {
        ShellCommand::Schema
        | ShellCommand::Labels
        | ShellCommand::Rels
        | ShellCommand::Indexes
        | ShellCommand::Profile
        | ShellCommand::Begin
        | ShellCommand::Commit
        | ShellCommand::Rollback
        | ShellCommand::Refresh
        | ShellCommand::Quit => true,
        ShellCommand::Format(argument)
        | ShellCommand::Params(argument)
        | ShellCommand::Timing(argument)
        | ShellCommand::Datatypes(argument)
        | ShellCommand::Expanded(argument)
        | ShellCommand::History(argument)
        | ShellCommand::Limit(argument)
        | ShellCommand::AutoRefresh(argument)
        | ShellCommand::Help(argument) => argument.is_none(),
        ShellCommand::Explain { analyze, query } => !analyze && query.is_empty(),
        ShellCommand::Compile(argument)
        | ShellCommand::Export(argument)
        | ShellCommand::Describe(argument)
        | ShellCommand::Rerun(argument) => !argument.trim().is_empty(),
        ShellCommand::Usage(_) | ShellCommand::Unknown(_) => false,
    }
}

fn meta_line_has_empty_argument(line: &str) -> bool {
    if !is_meta_line(line) {
        return false;
    }
    let trimmed = line.trim_start();
    let Some((name, rest)) = trimmed.split_once(char::is_whitespace) else {
        return false;
    };
    meta_command(name).is_some() && rest.trim().is_empty()
}

fn meta_line_hides_menu_selection(line: &str) -> bool {
    if !meta_line_has_empty_argument(line) {
        return false;
    }
    parse_command(line)
        .as_ref()
        .is_some_and(command_valid_without_argument)
}

fn describe_arg_is_exact(target: &str, data: &CompletionData) -> bool {
    if let Some(rel_type) = target.strip_prefix(':') {
        !rel_type.is_empty()
            && data
                .relationship_types
                .iter()
                .any(|candidate| candidate == rel_type)
    } else {
        data.labels.iter().any(|candidate| candidate == target)
    }
}

fn describe_arg_has_suggestions(target: &str, data: &CompletionData) -> bool {
    let prefix = target.to_ascii_lowercase();
    data.labels
        .iter()
        .any(|candidate| candidate.to_ascii_lowercase().starts_with(&prefix))
        || data.relationship_types.iter().any(|rel_type| {
            format!(":{rel_type}")
                .to_ascii_lowercase()
                .starts_with(&prefix)
        })
}

fn meta_line_submits_complete(line: &str, selection_moved: bool, data: &CompletionData) -> bool {
    if !is_meta_line(line) || selection_moved {
        return false;
    }
    if meta_line_has_empty_argument(line) {
        return parse_command(line)
            .as_ref()
            .is_some_and(command_valid_without_argument);
    }
    if line.ends_with(char::is_whitespace) {
        return false;
    }
    match parse_command(line) {
        None | Some(ShellCommand::Unknown(_)) | Some(ShellCommand::Usage(_)) => false,
        Some(ShellCommand::Format(Some(value))) => format_from_name(&value).is_some(),
        Some(ShellCommand::Timing(Some(value)))
        | Some(ShellCommand::AutoRefresh(Some(value)))
        | Some(ShellCommand::Datatypes(Some(value))) => parse_toggle_arg(&value).is_some(),
        Some(ShellCommand::Expanded(Some(value))) => parse_expanded_arg(&value).is_some(),
        Some(ShellCommand::Help(Some(target))) => {
            let normalized = if target.starts_with(':') {
                target
            } else {
                format!(":{target}")
            };
            meta_command(&normalized).is_some()
        }
        Some(ShellCommand::Describe(argument)) => {
            let argument = argument.trim();
            argument.is_empty()
                || describe_arg_is_exact(argument, data)
                || !describe_arg_has_suggestions(argument, data)
        }
        Some(_) => true,
    }
}

struct ShellEditMode {
    inner: Emacs,
    tracker: Arc<Mutex<LineTracker>>,
    completion: Arc<RwLock<CompletionData>>,
}

impl EditMode for ShellEditMode {
    fn parse_event(&mut self, event: ReedlineRawEvent) -> ReedlineEvent {
        let parsed = self.inner.parse_event(event);
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let line_before = tracker.current_line();
        let meta_before = is_meta_line(&line_before);
        if matches!(parsed, ReedlineEvent::Enter) {
            let meta = is_meta_line(&line_before);
            let menu_selection = tracker.active_menu.is_some();
            let selection_moved = menu_selection && tracker.menu_selection_moved;
            let submit = if meta {
                let data = self
                    .completion
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                meta_line_submits_complete(&line_before, selection_moved, &data)
            } else {
                false
            };
            tracker.pending = None;
            if submit {
                return ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Submit]);
            }
            if meta && menu_selection {
                return ReedlineEvent::Multiple(vec![
                    parsed,
                    ReedlineEvent::Menu(SOFT_MENU.to_string()),
                ]);
            }
            if meta || query_line_accepts_menu_selection(tracker.active_menu) {
                return parsed;
            }
            return ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Enter]);
        }
        if !meta_before
            && is_tab_menu_request(&parsed)
            && tracker
                .active_menu
                .is_some_and(|name| name != COMPLETION_MENU)
        {
            tracker.pending = None;
            return ReedlineEvent::Multiple(vec![
                ReedlineEvent::Esc,
                ReedlineEvent::Menu(COMPLETION_MENU.to_string()),
            ]);
        }
        if meta_before && is_tab_menu_request(&parsed) {
            tracker.pending = None;
            let trimmed = line_before.trim_start();
            let opens_arguments =
                !trimmed.contains(char::is_whitespace) && meta_command(trimmed).is_some() && {
                    let data = self
                        .completion
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    meta_line_has_suggestions(&format!("{trimmed} "), &data)
                };
            if opens_arguments {
                return ReedlineEvent::Multiple(vec![
                    ReedlineEvent::Esc,
                    ReedlineEvent::Edit(vec![EditCommand::InsertChar(' ')]),
                    ReedlineEvent::Menu(SOFT_MENU.to_string()),
                ]);
            }
            return ReedlineEvent::Multiple(vec![
                parsed,
                ReedlineEvent::Menu(SOFT_MENU.to_string()),
            ]);
        }
        let mut sim = tracker.take_sim();
        let after_line = if apply_event_to_line(&mut sim, &parsed) {
            let line = sim.text();
            if line != line_before {
                tracker.menu_selection_moved = false;
            }
            tracker.pending = Some(sim);
            line
        } else {
            tracker.pending = None;
            line_before.clone()
        };
        let soft = meta_before || is_meta_line(&after_line);
        let closes_query_menu = !soft
            && matches!(&parsed, ReedlineEvent::Edit(commands) if edit_inserts_non_token_char(commands));
        match parsed {
            ReedlineEvent::Edit(commands) if closes_query_menu => {
                ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Edit(commands)])
            }
            ReedlineEvent::Edit(commands) if soft => ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(commands),
                ReedlineEvent::Menu(SOFT_MENU.to_string()),
            ]),
            other => other,
        }
    }

    fn edit_mode(&self) -> PromptEditMode {
        self.inner.edit_mode()
    }
}

struct CompletionMenu {
    inner: ColumnarMenu,
    name: &'static str,
    soft: bool,
    auto_accept_on_activate: bool,
    visible: bool,
    selection_style_hidden: bool,
    skip_quick_enter: Cell<bool>,
    tracker: Arc<Mutex<LineTracker>>,
    completion: Arc<RwLock<CompletionData>>,
}

impl CompletionMenu {
    fn new(
        tracker: Arc<Mutex<LineTracker>>,
        completion: Arc<RwLock<CompletionData>>,
        name: &'static str,
        soft: bool,
        auto_accept_on_activate: bool,
    ) -> Self {
        Self {
            inner: ColumnarMenu::default().with_name(name),
            name,
            soft,
            auto_accept_on_activate,
            visible: false,
            selection_style_hidden: false,
            skip_quick_enter: Cell::new(false),
            tracker,
            completion,
        }
    }

    fn sync_menu_state(&mut self) {
        let active = self.visible && self.inner.is_active();
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_menu_active(self.name, active);
    }

    fn set_selection_style_hidden(&mut self, hidden: bool) {
        if self.selection_style_hidden == hidden {
            return;
        }
        self.selection_style_hidden = hidden;
        let menu = std::mem::take(&mut self.inner);
        self.inner = if hidden {
            menu.with_selected_text_style(Style::default())
                .with_selected_match_text_style(Style::default().underline())
        } else {
            menu.with_selected_text_style(Color::Green.bold().reverse())
                .with_selected_match_text_style(Color::Green.bold().reverse().underline())
        };
    }

    fn sync_selection_style(&mut self, line: &str) {
        let hidden = {
            let tracker = self
                .tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            !tracker.menu_selection_moved && meta_line_hides_menu_selection(line)
        };
        self.set_selection_style_hidden(hidden);
    }

    fn apply_visibility(&mut self, line: &str) {
        let has_values = !self.inner.get_values().is_empty();
        self.visible = has_values && (!self.soft || is_meta_line(line));
        self.sync_menu_state();
        self.sync_selection_style(line);
    }

    fn current_line(&self) -> String {
        self.tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .line
            .clone()
    }
}

impl Menu for CompletionMenu {
    fn settings(&self) -> &MenuSettings {
        self.inner.settings()
    }

    fn indicator(&self) -> &str {
        if !self.visible {
            return "> ";
        }
        let line = self.current_line();
        if is_meta_line(&line) {
            let data = self
                .completion
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if meta_line_has_suggestions(&line, &data) {
                "| "
            } else {
                "> "
            }
        } else if self.soft {
            "> "
        } else {
            "| "
        }
    }

    fn is_active(&self) -> bool {
        self.visible && self.inner.is_active()
    }

    fn menu_event(&mut self, event: MenuEvent) {
        let resets_selection = matches!(event, MenuEvent::Activate(_) | MenuEvent::Deactivate);
        let moves_selection = matches!(
            event,
            MenuEvent::NextElement
                | MenuEvent::PreviousElement
                | MenuEvent::MoveUp
                | MenuEvent::MoveDown
                | MenuEvent::MoveLeft
                | MenuEvent::MoveRight
                | MenuEvent::NextPage
                | MenuEvent::PreviousPage
        );
        match &event {
            MenuEvent::Activate(_) if !self.auto_accept_on_activate => {
                self.skip_quick_enter.set(true);
                self.inner.menu_event(event);
            }
            MenuEvent::Deactivate => {
                self.visible = false;
                self.skip_quick_enter.set(false);
                self.inner.menu_event(MenuEvent::Deactivate);
            }
            _ => self.inner.menu_event(event),
        }
        let active = self.visible && self.inner.is_active();
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if resets_selection {
            tracker.menu_selection_moved = false;
        } else if moves_selection && active {
            tracker.menu_selection_moved = true;
        }
        tracker.set_menu_active(self.name, active);
    }

    fn can_quick_complete(&self) -> bool {
        self.inner.can_quick_complete()
    }

    fn can_partially_complete(
        &mut self,
        values_updated: bool,
        editor: &mut Editor,
        completer: &mut dyn Completer,
    ) -> bool {
        self.inner
            .can_partially_complete(values_updated, editor, completer)
    }

    fn update_values(&mut self, editor: &mut Editor, completer: &mut dyn Completer) {
        self.inner.update_values(editor, completer);
        let line = editor.get_buffer().to_string();
        self.apply_visibility(&line);
    }

    fn update_working_details(
        &mut self,
        editor: &mut Editor,
        completer: &mut dyn Completer,
        painter: &Painter,
    ) {
        self.inner
            .update_working_details(editor, completer, painter);
        let line = editor.get_buffer().to_string();
        self.apply_visibility(&line);
    }

    fn replace_in_buffer(&self, editor: &mut Editor) {
        self.inner.replace_in_buffer(editor);
        let line = editor.get_buffer().to_string();
        let cursor = editor.line_buffer().insertion_point();
        let chars = line[..clamp_boundary(&line, cursor)].chars().count();
        let mut tracker = self
            .tracker
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tracker.set_line(&line, chars);
    }

    fn menu_required_lines(&self, terminal_columns: u16) -> u16 {
        if self.inner.get_values().is_empty() {
            0
        } else {
            self.inner.menu_required_lines(terminal_columns)
        }
    }

    fn menu_string(&self, available_lines: u16, use_ansi_coloring: bool) -> String {
        if self.inner.get_values().is_empty() {
            String::new()
        } else {
            self.inner.menu_string(available_lines, use_ansi_coloring)
        }
    }

    fn min_rows(&self) -> u16 {
        self.inner.min_rows()
    }

    fn get_values(&self) -> &[Suggestion] {
        if self.skip_quick_enter.replace(false) {
            return &[];
        }
        self.inner.get_values()
    }

    fn set_cursor_pos(&mut self, pos: (u16, u16)) {
        self.inner.set_cursor_pos(pos);
    }
}

/// Cypher and SQL keywords highlighted by the interactive editor.
pub(crate) fn keywords_for(
    dialect: &str,
    protocol: voyager_drivers::DatabaseProtocol,
) -> Vec<String> {
    let mut words = [
        "MATCH", "OPTIONAL", "WHERE", "RETURN", "WITH", "UNWIND", "CREATE", "MERGE", "DELETE",
        "DETACH", "SET", "REMOVE", "ORDER", "BY", "SKIP", "LIMIT", "UNION", "ALL", "DISTINCT",
        "AS", "AND", "OR", "NOT", "IN", "IS", "NULL", "TRUE", "FALSE", "CALL", "YIELD", "EXISTS",
        "CASE", "WHEN", "THEN", "ELSE", "END", "FOREACH", "SHORTEST", "PROFILE", "EXPLAIN",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<Vec<_>>();
    let sql = matches!(protocol, voyager_drivers::DatabaseProtocol::Postgres)
        || matches!(
            dialect.to_ascii_lowercase().as_str(),
            "age" | "sql_pgq" | "duck_pgq" | "duckpgq"
        );
    if sql {
        for word in [
            "SELECT",
            "FROM",
            "JOIN",
            "LEFT",
            "RIGHT",
            "FULL",
            "OUTER",
            "INNER",
            "ON",
            "GROUP",
            "HAVING",
            "INSERT",
            "INTO",
            "VALUES",
            "UPDATE",
            "DROP",
            "TABLE",
            "PROPERTY",
            "GRAPH",
            "VERTEX",
            "EDGE",
            "COLUMNS",
            "GRAPH_TABLE",
            "EXPLAIN",
            "ANALYZE",
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "PRIMARY",
            "KEY",
            "INDEX",
            "CREATE",
        ] {
            words.push(word.to_string());
        }
    }
    words
}

struct KeywordHighlighter {
    keywords: BTreeSet<String>,
    dialect: Arc<RwLock<DialectConfig>>,
    tracker: Option<Arc<Mutex<LineTracker>>>,
}

impl KeywordHighlighter {
    fn new(keywords: Vec<String>, dialect: Arc<RwLock<DialectConfig>>) -> Self {
        Self {
            keywords: keywords
                .into_iter()
                .map(|word| word.to_ascii_uppercase())
                .collect(),
            dialect,
            tracker: None,
        }
    }

    fn with_tracker(
        keywords: Vec<String>,
        dialect: Arc<RwLock<DialectConfig>>,
        tracker: Arc<Mutex<LineTracker>>,
    ) -> Self {
        let mut highlighter = Self::new(keywords, dialect);
        highlighter.tracker = Some(tracker);
        highlighter
    }
}

impl Highlighter for KeywordHighlighter {
    fn highlight(&self, line: &str, cursor: usize) -> StyledText {
        if let Some(tracker) = &self.tracker {
            let mut tracker = tracker
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let clamped = clamp_boundary(line, cursor);
            let chars = line[..clamped].chars().count();
            tracker.set_line(line, chars);
        }
        let keyword = Style::new().bold().fg(Color::Cyan);
        let string = Style::new().fg(Color::Green);
        let comment = Style::new().fg(Color::DarkGray);
        let plain = Style::new();
        let mut styled = StyledText::new();
        let dialect = *self
            .dialect
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for token in Lexer::new(line, dialect) {
            let text = token.text(line).to_string();
            let style = match token.kind {
                TokenKind::Ident if self.keywords.contains(&text.to_ascii_uppercase()) => keyword,
                TokenKind::StringLit
                | TokenKind::EscapeStringLit
                | TokenKind::UnicodeStringLit
                | TokenKind::BitStringLit
                | TokenKind::HexStringLit
                | TokenKind::NationalStringLit
                | TokenKind::DollarStringLit { .. }
                | TokenKind::QuotedIdent => string,
                TokenKind::LineComment | TokenKind::BlockComment { .. } => comment,
                TokenKind::Error(kind) => match kind {
                    LexErrorKind::UnterminatedString
                    | LexErrorKind::UnterminatedQuotedIdent
                    | LexErrorKind::UnterminatedDollarQuote => string,
                    LexErrorKind::UnterminatedBlockComment => comment,
                    _ => plain,
                },
                _ => plain,
            };
            styled.push((style, text));
        }
        styled
    }
}

fn shell_engine_name(
    protocol: voyager_drivers::DatabaseProtocol,
    age: bool,
    info: Option<&voyager_drivers::ServerInfo>,
) -> &'static str {
    if protocol == voyager_drivers::DatabaseProtocol::Bolt && !age {
        if let Some(product) = info.and_then(|info| info.product.as_deref()) {
            let product = product.to_ascii_lowercase();
            if product.contains("neo4j") {
                return "neo4j";
            }
            if product.contains("memgraph") {
                return "memgraph";
            }
            if product.contains("falkor") {
                return "falkordb";
            }
            if product.contains("age") {
                return "age";
            }
            if product.contains("postgres") {
                return "postgres";
            }
            if product.contains("duckdb") {
                return "duckdb";
            }
        }
        return "bolt";
    }
    match engine_product(protocol, age, info) {
        "postgresql" => "postgres",
        other => other,
    }
}

fn format_prompt_label(profile: &str, engine: &str, tx_open: bool, read_only: bool) -> String {
    let mut label = format!("voyager[{profile}:{engine}]");
    if tx_open {
        label.push_str("[*]");
    }
    if read_only {
        label.push_str("[ro]");
    }
    label
}

const SCHEMA_UNAVAILABLE_WARNING: &str =
    "schema introspection is not supported by this engine; automatic schema refresh is off";
const SCHEMA_MISSING_GRAPH_HINT: &str = "pass ?graph=<name> or --graph-name";

fn plural_count(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

fn banner_text(
    quiet: bool,
    version: &str,
    engine: &str,
    server_version: Option<&str>,
    module_version: Option<&str>,
    schema: Option<(usize, usize, usize)>,
    schema_hint: Option<&str>,
) -> Option<String> {
    if quiet {
        return None;
    }
    let server = server_version.unwrap_or("unknown");
    let engine_part = match (engine, module_version.filter(|value| !value.is_empty())) {
        ("falkordb", Some(module)) => match server_version.filter(|value| !value.is_empty()) {
            Some(server) => format!("falkordb {module} (server {server})"),
            None => format!("falkordb {module} | server unknown"),
        },
        _ => format!("{engine} | server {server}"),
    };
    let schema_line = match schema {
        Some((labels, relationship_types, properties)) => format!(
            "voyager: {}, {}, {} | type :help for commands\n",
            plural_count(labels, "label", "labels"),
            plural_count(
                relationship_types,
                "relationship type",
                "relationship types"
            ),
            plural_count(properties, "property key", "property keys"),
        ),
        None => match schema_hint {
            Some(hint) => format!("voyager: schema: n/a ({hint}) | type :help for commands\n"),
            None => "voyager: schema: n/a | type :help for commands\n".to_string(),
        },
    };
    Some(format!("voyager {version} | {engine_part}\n{schema_line}"))
}

struct ShellPrompt {
    label: String,
}

impl Prompt for ShellPrompt {
    fn render_prompt_left(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed(&self.label)
    }

    fn render_prompt_right(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("")
    }

    fn render_prompt_indicator(&self, _prompt_mode: PromptEditMode) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("> ")
    }

    fn render_prompt_multiline_indicator(&self) -> std::borrow::Cow<'_, str> {
        let padding = unicode_width::UnicodeWidthStr::width(self.label.as_str());
        std::borrow::Cow::Owned(format!("{}... ", " ".repeat(padding)))
    }

    fn render_prompt_history_search_indicator(
        &self,
        history_search: PromptHistorySearch,
    ) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Owned(format!("(history: {}) ", history_search.term))
    }
}

const CREDENTIAL_KEYS: [&str; 18] = [
    "password",
    "password_env",
    "passwd",
    "passwd_env",
    "pwd",
    "pwd_env",
    "secret",
    "secret_env",
    "credential",
    "credentials",
    "api_key",
    "api_key_env",
    "apikey",
    "apikey_env",
    "access_token",
    "auth_token",
    "private_key",
    "token",
];

fn has_credential_assignment(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    for marker in CREDENTIAL_KEYS {
        let mut start = 0usize;
        while let Some(relative) = lower[start..].find(marker) {
            let index = start + relative;
            let before = lower[..index].chars().next_back();
            let boundary = before.is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
            let after = &lower[index + marker.len()..];
            let standalone = after
                .chars()
                .next()
                .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
            if boundary && standalone {
                let rest = after
                    .strip_prefix('"')
                    .or_else(|| after.strip_prefix('\''))
                    .unwrap_or(after)
                    .trim_start();
                if rest.starts_with(':') || rest.starts_with('=') {
                    return true;
                }
            }
            start = index + marker.len();
        }
    }
    false
}

/// Whether a line may be written to the history file.
///
/// URIs with userinfo, credential-key assignments and secret-looking `:params`
/// keys are deliberately never recorded. The heuristic looks for a key followed
/// by `:` or `=`, so ordinary queries that merely contain a word such as
/// "password" are still kept.
pub(crate) fn should_record_history(line: &str) -> bool {
    let line = line.trim();
    if line.is_empty() {
        return false;
    }
    if matches!(
        line.split_whitespace().next().unwrap_or(""),
        ":quit" | ":q" | ":exit" | ":history" | ":rerun"
    ) {
        return false;
    }
    if let Some(scheme) = line.find("://") {
        let authority = line[scheme + 3..]
            .split(['/', '?', '#', ' ', '\n'])
            .next()
            .unwrap_or("");
        if authority.contains('@') {
            return false;
        }
    }
    if line.starts_with(":params") {
        let lower = line.to_ascii_lowercase();
        for marker in [
            "token",
            "secret",
            "key",
            "auth",
            "pass",
            "pwd",
            "credential",
            "private",
        ] {
            if lower.contains(marker) {
                return false;
            }
        }
    }
    !has_credential_assignment(line)
}

/// Wraps a file-backed history and rejects credential-looking entries.
struct FilteredHistory {
    inner: FileBackedHistory,
}

impl History for FilteredHistory {
    fn save(&mut self, h: HistoryItem) -> reedline::Result<HistoryItem> {
        if !should_record_history(&h.command_line) {
            return Ok(h);
        }
        self.inner.save(h)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.inner.load(id)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.inner.count(query)
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.inner.search(query)
    }

    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> reedline::Result<()> {
        self.inner.update(id, updater)
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.inner.clear()
    }

    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        self.inner.delete(h)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.inner.sync()
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.inner.session()
    }
}

/// Shared handle used by both the line editor and the `:history` command.
#[derive(Clone)]
struct SharedHistory {
    inner: Arc<Mutex<FilteredHistory>>,
}

impl SharedHistory {
    fn new(inner: FilteredHistory) -> Self {
        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    fn in_memory() -> Self {
        Self::new(FilteredHistory {
            inner: FileBackedHistory::new(1000).unwrap_or_else(|_| FileBackedHistory::default()),
        })
    }

    fn entries_chronological(&self) -> reedline::Result<Vec<String>> {
        let history = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(history
            .search(SearchQuery::everything(SearchDirection::Forward, None))?
            .into_iter()
            .map(|item| item.command_line)
            .collect())
    }
}

impl History for SharedHistory {
    fn save(&mut self, h: HistoryItem) -> reedline::Result<HistoryItem> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save(h)
    }

    fn load(&self, id: HistoryItemId) -> reedline::Result<HistoryItem> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .load(id)
    }

    fn count(&self, query: SearchQuery) -> reedline::Result<i64> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .count(query)
    }

    fn search(&self, query: SearchQuery) -> reedline::Result<Vec<HistoryItem>> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .search(query)
    }

    fn update(
        &mut self,
        id: HistoryItemId,
        updater: &dyn Fn(HistoryItem) -> HistoryItem,
    ) -> reedline::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .update(id, updater)
    }

    fn clear(&mut self) -> reedline::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear()
    }

    fn delete(&mut self, h: HistoryItemId) -> reedline::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .delete(h)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sync()
    }

    fn session(&self) -> Option<HistorySessionId> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .session()
    }
}

fn shell_data_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
        let text = xdg.to_string_lossy();
        if !text.trim().is_empty() {
            return Some(PathBuf::from(text.trim()));
        }
    }
    #[cfg(windows)]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            let text = appdata.to_string_lossy();
            if !text.trim().is_empty() {
                return Some(PathBuf::from(text.trim()));
            }
        }
    }
    std::env::var_os("HOME")
        .filter(|home| !home.to_string_lossy().trim().is_empty())
        .map(|home| PathBuf::from(home).join(".local").join("share"))
}

fn history_key(profile: Option<&str>, parsed: &ParsedUri, project_root: Option<&Path>) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match project_root {
        Some(root) => {
            let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
            root.to_string_lossy().hash(&mut hasher);
        }
        None => {
            voyager_drivers::redact::redact_uri_credentials(&parsed.raw).hash(&mut hasher);
        }
    }
    let root_hash = hasher.finish();
    let profile = profile
        .map(|profile| {
            profile
                .chars()
                .map(|ch| {
                    if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_') {
                        ch
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        })
        .filter(|profile| !profile.is_empty())
        .unwrap_or_else(|| "default".to_string());
    format!("{profile}-{root_hash:016x}")
}

fn history_path(base: &Path, key: &str) -> PathBuf {
    base.join("voyager").join(format!("history-{key}.txt"))
}

fn create_history(path: &Path) -> io::Result<FileBackedHistory> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let history = FileBackedHistory::with_file(1000, path.to_path_buf())
        .map_err(|error| io::Error::other(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(history)
}

/// Interactive shell state and the testable command/statement processor.
pub(crate) struct ShellSession {
    resolved: ResolvedConnection,
    client: NativeClient,
    server_info: Option<voyager_drivers::ServerInfo>,
    server_info_error: Option<String>,
    tx: Option<NativeTransaction<Box<dyn voyager_drivers::AsyncConnection>>>,
    format: QueryFormat,
    limit: Option<u64>,
    timeout: Option<Duration>,
    timing: bool,
    datatypes: bool,
    expanded: ExpandedMode,
    auto_refresh: bool,
    auto_refresh_hint_shown: bool,
    pending_auto_refresh: bool,
    params: HashMap<String, ParamValue>,
    schema: Option<GraphSchema>,
    schema_unavailable: Option<String>,
    schema_unavailable_code: Option<voyager_ogm::ErrorCode>,
    schema_unavailable_hint: Option<&'static str>,
    completion: Arc<RwLock<CompletionData>>,
    last_result: Option<LastResult>,
    history: SharedHistory,
    buffer: StatementBuffer,
    dialect: DialectConfig,
    shared_dialect: Arc<RwLock<DialectConfig>>,
    out: OutputWriter,
}

impl ShellSession {
    async fn connect(
        resolved: ResolvedConnection,
        args: &ShellArgs,
        out: &OutputWriter,
    ) -> Result<Self, Failure> {
        let client = NativeClient::new_with_options(
            &resolved.parsed.raw,
            Some(shell_pool_config()),
            ConnectOptions::new()
                .with_age(connection_uses_age(&resolved))
                .with_database(connect_database(&resolved))
                .with_read_only(resolved.read_only),
        )
        .map_err(|error| net_failure("shell", error))?;
        client
            .pool()
            .warm_up()
            .await
            .map_err(|error| net_failure("shell", error))?;
        client
            .ping()
            .await
            .map_err(|error| net_failure("shell", error))?;
        let (server_info, server_info_error) = match client.server_info().await {
            Ok(info) => (Some(info), None),
            Err(error) => (None, Some(error.to_string())),
        };
        let server_product = server_info.as_ref().and_then(|info| info.product.clone());
        let standard_conforming_strings =
            if resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::Postgres {
                read_client_standard_conforming_strings(&client)
                    .await
                    .unwrap_or(true)
            } else {
                true
            };
        let timeout = args.timeout.as_deref().map(parse_duration).transpose()?;
        let limit = match args.limit {
            Some(0) => None,
            Some(limit) => Some(limit),
            None => (resolved.cfg.effective.limit != 0).then_some(resolved.cfg.effective.limit),
        };
        let dialect = shell_dialect(
            &resolved,
            server_product.as_deref(),
            standard_conforming_strings,
        );
        let shared_dialect = Arc::new(RwLock::new(dialect));
        let auto_refresh = args
            .auto_refresh_override()
            .unwrap_or(resolved.cfg.shell.auto_refresh);
        let datatypes = resolved.cfg.shell.datatypes;
        let auto_refresh_requested = auto_refresh;
        let initial_completion = CompletionData {
            meta_commands: META_COMMANDS
                .iter()
                .map(|command| command.name.to_string())
                .collect(),
            keywords: keywords_for(&resolved.cfg.effective.dialect, resolved.parsed.protocol),
            ..CompletionData::default()
        };
        let format = args.initial_format();
        let mut session_out = out.clone();
        session_out.set_format(query_format_output(format));
        let mut session = Self {
            resolved,
            client,
            server_info,
            server_info_error,
            tx: None,
            format,
            limit,
            timeout,
            timing: false,
            datatypes,
            expanded: ExpandedMode::Off,
            auto_refresh,
            auto_refresh_hint_shown: false,
            pending_auto_refresh: false,
            params: HashMap::new(),
            schema: None,
            schema_unavailable: None,
            schema_unavailable_code: None,
            schema_unavailable_hint: None,
            completion: Arc::new(RwLock::new(initial_completion)),
            last_result: None,
            history: SharedHistory::in_memory(),
            buffer: StatementBuffer::new(dialect),
            dialect,
            shared_dialect,
            out: session_out,
        };
        if let Err(error) = session.refresh_schema().await {
            session.warn_startup_refresh_failure(auto_refresh_requested, &error);
        }
        Ok(session)
    }

    fn schema_unavailable_warning(&self) -> &str {
        self.schema_unavailable_hint
            .unwrap_or(SCHEMA_UNAVAILABLE_WARNING)
    }

    fn warn_startup_refresh_failure(&self, auto_refresh_requested: bool, error: &Failure) {
        if self.schema_unavailable.is_some() {
            if auto_refresh_requested {
                self.out.warn(self.schema_unavailable_warning());
            }
        } else {
            self.out.warn(&error.message);
        }
    }

    fn dialect(&self) -> DialectConfig {
        self.dialect
    }

    fn shell_standard_conforming_strings(&self) -> bool {
        if self.resolved.parsed.protocol != voyager_drivers::DatabaseProtocol::Postgres {
            return true;
        }
        self.dialect != DialectConfig::SQL_POSTGRES_SCS_OFF
            && self.dialect != DialectConfig::sql_postgres_age(false)
    }

    fn shell_governance_target(&self) -> GovernanceTarget {
        let scs = self.shell_standard_conforming_strings();
        governance_target_with_engine(
            &self.resolved,
            self.server_info
                .as_ref()
                .and_then(|info| info.product.as_deref()),
            scs,
        )
    }

    fn shell_read_only_server_enforced(&self) -> bool {
        let target = self.shell_governance_target();
        if target == GovernanceTarget::CypherBoltAmbiguous {
            false
        } else {
            read_only_server_enforced(&self.resolved, target)
        }
    }

    fn set_dialect(&mut self, dialect: DialectConfig) {
        self.dialect = dialect;
        self.buffer.set_dialect(dialect);
        *self
            .shared_dialect
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = dialect;
    }

    async fn read_standard_conforming_strings(&mut self) -> Option<bool> {
        let params = HashMap::new();
        let cancel = CancelHandle::new();
        let _active = ActiveCancelGuard::install(cancel.clone());
        let mut options = ExecuteOptions::default().with_cancel(cancel);
        if let Some(timeout) = self.timeout {
            options = options.with_timeout(timeout);
        }
        let result = if let Some(tx) = self.tx.as_mut() {
            tx.execute_rows_with_options("SHOW standard_conforming_strings", &params, &options)
                .await
        } else {
            self.client
                .execute_rows_with_options("SHOW standard_conforming_strings", &params, &options)
                .await
        };
        standard_conforming_strings_from_result(&result.ok()?)
    }

    /// Re-reads the server value after a statement that can change it. A failed
    /// `SHOW` falls back to the PostgreSQL default (`on`) without failing the
    /// user's statement, and no other protocol needs the round-trip.
    async fn reload_standard_conforming_strings(&mut self) {
        if self.resolved.parsed.protocol != voyager_drivers::DatabaseProtocol::Postgres {
            return;
        }
        let standard_conforming_strings = self
            .read_standard_conforming_strings()
            .await
            .unwrap_or(true);
        let dialect = shell_dialect(&self.resolved, None, standard_conforming_strings);
        self.set_dialect(dialect);
    }

    async fn shutdown(&mut self) {
        if let Some(mut tx) = self.tx.take() {
            let _ = tx.rollback().await;
        }
        self.client.close().await;
    }

    fn engine_name(&self) -> &'static str {
        shell_engine_name(
            self.resolved.parsed.protocol,
            connection_uses_age(&self.resolved),
            self.server_info.as_ref(),
        )
    }

    fn prompt_label(&self) -> String {
        let profile = self
            .resolved
            .cfg
            .effective
            .profile
            .as_deref()
            .unwrap_or("default");
        format_prompt_label(
            profile,
            self.engine_name(),
            self.tx.is_some(),
            self.resolved.read_only,
        )
    }

    pub(crate) fn banner_text(&self) -> String {
        let completion = self
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let server_info = self.server_info.as_ref();
        let server_version = server_info.and_then(|info| {
            info.version
                .as_deref()
                .or(info.agent.as_deref())
                .filter(|version| !version.is_empty())
        });
        let module_version = server_info.and_then(|info| {
            info.module_version
                .as_deref()
                .filter(|version| !version.is_empty())
        });
        let schema = self.schema_unavailable.is_none().then_some((
            completion.labels.len(),
            completion.relationship_types.len(),
            completion.properties.len(),
        ));
        banner_text(
            self.out.settings().quiet,
            env!("CARGO_PKG_VERSION"),
            self.engine_name(),
            server_version,
            module_version,
            schema,
            self.schema_unavailable_hint,
        )
        .unwrap_or_default()
    }

    async fn run_repl(&mut self) -> Result<(), Failure> {
        let terminal_protocols = terminal_protocols_supported(std::env::var_os("TERM").as_deref());
        let mut keybindings = default_emacs_keybindings();
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu(COMPLETION_MENU.to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Char(':'),
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Edit(vec![reedline::EditCommand::InsertChar(':')]),
                ReedlineEvent::Menu(OFFER_MENU.to_string()),
            ]),
        );
        for modifiers in [KeyModifiers::NONE, KeyModifiers::SHIFT] {
            keybindings.add_binding(
                modifiers,
                KeyCode::Char('$'),
                ReedlineEvent::Multiple(vec![
                    ReedlineEvent::Edit(vec![reedline::EditCommand::InsertChar('$')]),
                    ReedlineEvent::Menu(OFFER_MENU.to_string()),
                ]),
            );
        }
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Left,
            ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Left]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Right,
            ReedlineEvent::Multiple(vec![
                ReedlineEvent::Esc,
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Menu(SOFT_MENU.to_string()),
                ReedlineEvent::Right,
            ]),
        );
        for (modifiers, code) in [
            (KeyModifiers::NONE, KeyCode::End),
            (KeyModifiers::CONTROL, KeyCode::Char('e')),
        ] {
            keybindings.add_binding(
                modifiers,
                code,
                ReedlineEvent::Multiple(vec![
                    ReedlineEvent::Esc,
                    ReedlineEvent::HistoryHintComplete,
                    ReedlineEvent::Menu(SOFT_MENU.to_string()),
                    ReedlineEvent::Edit(vec![EditCommand::MoveToLineEnd { select: false }]),
                ]),
            );
        }
        let tracker = Arc::new(Mutex::new(LineTracker::default()));
        let keywords = keywords_for(
            &self.resolved.cfg.effective.dialect,
            self.resolved.parsed.protocol,
        );
        let edit_mode = ShellEditMode {
            inner: Emacs::new(keybindings),
            tracker: tracker.clone(),
            completion: self.completion.clone(),
        };
        let mut editor = Reedline::create()
            .with_completer(Box::new(ShellCompleter::new(
                self.completion.clone(),
                self.shared_dialect.clone(),
            )))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                CompletionMenu::new(
                    tracker.clone(),
                    self.completion.clone(),
                    COMPLETION_MENU,
                    false,
                    true,
                ),
            )))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                CompletionMenu::new(
                    tracker.clone(),
                    self.completion.clone(),
                    OFFER_MENU,
                    false,
                    false,
                ),
            )))
            .with_menu(ReedlineMenu::EngineCompleter(Box::new(
                CompletionMenu::new(
                    tracker.clone(),
                    self.completion.clone(),
                    SOFT_MENU,
                    true,
                    false,
                ),
            )))
            .with_edit_mode(Box::new(edit_mode))
            .with_quick_completions(true)
            .with_highlighter(Box::new(KeywordHighlighter::with_tracker(
                keywords,
                self.shared_dialect.clone(),
                tracker.clone(),
            )))
            .with_hinter(Box::new(hinter::HistoryHinter::new()))
            .with_validator(Box::new(StatementValidator::new(
                self.shared_dialect.clone(),
            )))
            .use_bracketed_paste(terminal_protocols)
            .with_mouse_click(if terminal_protocols {
                MouseClickMode::EnabledWithOsc133
            } else {
                MouseClickMode::Disabled
            })
            .with_ansi_colors(ansi_enabled(&self.out));
        let history_path = shell_data_dir().map(|base| {
            history_path(
                &base,
                &history_key(
                    self.resolved.cfg.effective.profile.as_deref(),
                    &self.resolved.parsed,
                    self.resolved.cfg.project_root.as_deref(),
                ),
            )
        });
        if let Some(path) = &history_path {
            match create_history(path) {
                Ok(history) => {
                    self.history = SharedHistory::new(FilteredHistory { inner: history });
                }
                Err(error) => {
                    self.out.warn(&format!(
                        "cannot open shell history {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        editor = editor.with_history(Box::new(self.history.clone()));
        loop {
            let prompt = ShellPrompt {
                label: self.prompt_label(),
            };
            match editor.read_line(&prompt) {
                Ok(Signal::Success(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let reply = self.submit_line(&line).await;
                    let quit = reply.quit;
                    self.emit(&reply);
                    if let Some(text) = reply.prefill {
                        editor.run_edit_commands(&[
                            EditCommand::Clear,
                            EditCommand::InsertString(text),
                        ]);
                    }
                    if quit {
                        break;
                    }
                }
                Ok(Signal::CtrlC) => {
                    self.buffer.clear();
                    clear_terminal_below();
                    self.emit(&ShellReply::default().stderr("input cleared"));
                }
                Ok(Signal::CtrlD) => {
                    let reply = self.quit_reply();
                    self.emit(&reply);
                    break;
                }
                Ok(_) => {}
                Err(error) => {
                    return Err(Failure::new(
                        voyager_ogm::ErrorCode::IoError,
                        format!("cannot read terminal input: {error}"),
                    )
                    .with_command("shell"));
                }
            }
        }
        Ok(())
    }

    fn emit(&self, reply: &ShellReply) {
        if !reply.stdout.is_empty() {
            self.out.stdout_str(&reply.stdout);
        }
        for line in reply.stderr.lines() {
            self.out.err_line(line);
        }
        if !self.out.settings().quiet {
            emit_dim_stderr(self.out(), &reply.stderr_dim);
        }
    }

    /// Drives one input line through the processor (used by the REPL and tests).
    pub(crate) async fn submit_line(&mut self, line: &str) -> ShellReply {
        let trimmed = line.trim();
        if self.buffer.is_empty() {
            if let Some(command) = parse_command(line) {
                return self.run_command(command).await;
            }
            if trimmed.starts_with(':') {
                return ShellReply::error(&usage_error(format!(
                    "unknown meta-command `{trimmed}`; type :help for the list"
                )));
            }
        }
        match self.buffer.push(line) {
            Some(statement) => self.execute_and_render(&statement).await,
            None => ShellReply::default(),
        }
    }

    async fn run_command(&mut self, command: ShellCommand) -> ShellReply {
        match command {
            ShellCommand::Schema => match self.ensure_schema().await {
                Ok(schema) => ShellReply::default().stdout(crate::render_schema_text(schema)),
                Err(error) => ShellReply::error(&error),
            },
            ShellCommand::Labels => match self.ensure_schema().await {
                Ok(schema) => {
                    ShellReply::default().stdout(list_lines(schema.nodes.iter().flat_map(|node| {
                        let mut labels = node.labels.clone();
                        if !labels.contains(&node.name) {
                            labels.push(node.name.clone());
                        }
                        labels
                    })))
                }
                Err(error) => ShellReply::error(&error),
            },
            ShellCommand::Rels => match self.ensure_schema().await {
                Ok(schema) => ShellReply::default().stdout(list_lines(
                    schema
                        .relationships
                        .iter()
                        .map(|relationship| relationship.type_name.clone()),
                )),
                Err(error) => ShellReply::error(&error),
            },
            ShellCommand::Indexes => match self.ensure_schema().await {
                Ok(schema) => {
                    let lines = schema
                        .indexes
                        .iter()
                        .map(|index| {
                            format!(
                                "{:?} {} ({}) {}",
                                index.entity,
                                index.labels_or_types.join(", "),
                                index.properties.join(", "),
                                index.index_type
                            )
                        })
                        .collect::<Vec<_>>();
                    ShellReply::default().stdout(list_lines(lines))
                }
                Err(error) => ShellReply::error(&error),
            },
            ShellCommand::Describe(target) => self.describe_command(&target).await,
            ShellCommand::Profile => ShellReply::default().stdout(self.profile_text()),
            ShellCommand::Format(format) => match format {
                None => {
                    ShellReply::default().stdout(format!("format: {}\n", format_name(self.format)))
                }
                Some(format) => match format_from_name(&format) {
                    Some(format) => {
                        self.set_format(format);
                        ShellReply::default()
                            .stdout(format!("format: {}\n", format_name(self.format)))
                    }
                    None => {
                        ShellReply::error(&usage_error("format must be table, json, jsonl or csv"))
                    }
                },
            },
            ShellCommand::Params(text) => self.params_command(text),
            ShellCommand::Begin => self.begin_transaction().await,
            ShellCommand::Commit => self.commit_transaction().await,
            ShellCommand::Rollback => self.rollback_transaction().await,
            ShellCommand::Compile(input) => self.compile_command(&input),
            ShellCommand::Explain { analyze, query } => self.explain_command(analyze, &query).await,
            ShellCommand::Timing(value) => {
                match value.as_deref() {
                    None => {}
                    Some(value) => match parse_toggle_arg(value) {
                        Some(desired) => self.timing = desired,
                        None => {
                            return ShellReply::error(&usage_error(format!(
                                "timing expects on or off, not `{value}`"
                            )));
                        }
                    },
                }
                ShellReply::default().stdout(format!(
                    "timing: {}\n",
                    if self.timing { "on" } else { "off" }
                ))
            }
            ShellCommand::Datatypes(value) => {
                match value.as_deref() {
                    None => {}
                    Some(value) => match parse_toggle_arg(value) {
                        Some(desired) => self.datatypes = desired,
                        None => {
                            return ShellReply::error(&usage_error(format!(
                                "datatypes expects on or off, not `{value}`"
                            )));
                        }
                    },
                }
                ShellReply::default().stdout(format!(
                    "datatypes: {}\n",
                    if self.datatypes { "on" } else { "off" }
                ))
            }
            ShellCommand::Expanded(value) => {
                match value.as_deref() {
                    None => {}
                    Some(value) => match parse_expanded_arg(value) {
                        Some(desired) => self.expanded = desired,
                        None => {
                            return ShellReply::error(&usage_error(format!(
                                "expanded expects auto, on or off, not `{value}`"
                            )));
                        }
                    },
                }
                ShellReply::default().stdout(format!("expanded: {}\n", self.expanded.name()))
            }
            ShellCommand::History(argument) => self.history_command(argument),
            ShellCommand::Rerun(argument) => self.rerun_command(&argument),
            ShellCommand::AutoRefresh(value) => {
                let desired = match value.as_deref() {
                    None => None,
                    Some(value) => match parse_toggle_arg(value) {
                        Some(desired) => Some(desired),
                        None => {
                            return ShellReply::error(&usage_error(format!(
                                "auto-refresh expects on or off, not `{value}`"
                            )));
                        }
                    },
                };
                if desired == Some(true) && self.schema_unavailable.is_some() {
                    self.auto_refresh = false;
                    self.pending_auto_refresh = false;
                    let warning = self.schema_unavailable_warning().to_string();
                    let mut reply = ShellReply::default().stdout("auto-refresh: off\n");
                    if !self.out.settings().quiet {
                        reply = reply.stderr(format!("warning: {warning}"));
                    }
                    return reply;
                }
                if let Some(desired) = desired {
                    self.auto_refresh = desired;
                    if !desired {
                        self.pending_auto_refresh = false;
                    }
                }
                ShellReply::default().stdout(format!(
                    "auto-refresh: {}\n",
                    if self.auto_refresh { "on" } else { "off" }
                ))
            }
            ShellCommand::Limit(value) => match value {
                None => ShellReply::default().stdout(format!(
                    "limit: {}\n",
                    self.limit
                        .map(|limit| limit.to_string())
                        .unwrap_or_else(|| "unlimited".to_string())
                )),
                Some(value) => match value.parse::<u64>() {
                    Ok(0) => {
                        self.limit = None;
                        ShellReply::default().stdout("limit: unlimited\n")
                    }
                    Ok(limit) => {
                        self.limit = Some(limit);
                        ShellReply::default().stdout(format!("limit: {limit}\n"))
                    }
                    Err(_) => ShellReply::error(&usage_error(format!(
                        "limit expects a non-negative integer, not `{value}`"
                    ))),
                },
            },
            ShellCommand::Export(path) => self.export_result(&path),
            ShellCommand::Refresh => match self.refresh_schema().await {
                Ok(()) => {
                    let data = self
                        .completion
                        .read()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    ShellReply::default().stdout(format!(
                        "schema: {} labels, {} relationship types, {} property keys\n",
                        data.labels.len(),
                        data.relationship_types.len(),
                        data.properties.len()
                    ))
                }
                Err(error) => ShellReply::error(&error),
            },
            ShellCommand::Help(target) => {
                let width = render::terminal_width();
                match target {
                    None => ShellReply::default().stdout(help::render_help(&self.out, width)),
                    Some(target) => match help::render_command_help(&self.out, width, &target) {
                        Ok(text) => ShellReply::default().stdout(text),
                        Err(message) => ShellReply::error(&usage_error(message)),
                    },
                }
            }
            ShellCommand::Quit => self.quit_reply(),
            ShellCommand::Usage(message) => ShellReply::error(&usage_error(message)),
            ShellCommand::Unknown(name) => ShellReply::error(&usage_error(format!(
                "unknown meta-command `{name}`; type :help for the list"
            ))),
        }
    }

    fn quit_reply(&mut self) -> ShellReply {
        let mut reply = ShellReply {
            quit: true,
            ..ShellReply::default()
        };
        if self.tx.is_some() {
            reply.stderr = "warning: rolling back the open transaction\n".to_string();
        }
        reply
    }

    fn profile_text(&self) -> String {
        let cfg = &self.resolved.cfg;
        let uri = cfg
            .effective
            .uri
            .as_deref()
            .map(voyager_drivers::redact::redact_uri_credentials)
            .unwrap_or_else(|| "<none>".to_string());
        let mut text = String::new();
        text.push_str(&format!(
            "profile: {}\n",
            cfg.effective.profile.as_deref().unwrap_or("default")
        ));
        text.push_str(&format!(
            "engine: {} ({} dialect)\n",
            self.engine_name(),
            cfg.effective.dialect
        ));
        text.push_str(&format!("lexer: {}\n", lexer_label(self.dialect)));
        text.push_str(&format!("uri: {uri}\n"));
        if let Some(database) = &cfg.effective.database {
            text.push_str(&format!("database: {database}\n"));
        }
        if let Some(graph) = &cfg.effective.graph_name {
            text.push_str(&format!("graph: {graph}\n"));
        }
        text.push_str(&format!("read_only: {}\n", self.resolved.read_only));
        text.push_str(&format!("protected: {}\n", cfg.effective.protected));
        text.push_str(&format!("format: {}\n", format_name(self.format)));
        text.push_str(&format!(
            "auto-refresh: {}\n",
            if self.auto_refresh { "on" } else { "off" }
        ));
        text.push_str(&format!(
            "datatypes: {}\n",
            if self.datatypes { "on" } else { "off" }
        ));
        text.push_str(&format!(
            "limit: {}\n",
            self.limit
                .map(|limit| limit.to_string())
                .unwrap_or_else(|| "unlimited".to_string())
        ));
        text.push_str(&format!(
            "timeout: {}\n",
            self.timeout
                .map(|timeout| format!("{}ms", timeout.as_millis()))
                .unwrap_or_else(|| "none".to_string())
        ));
        text.push_str(&format!(
            "transaction: {}\n",
            if self.tx.is_some() { "open" } else { "none" }
        ));
        text
    }

    fn history_entries(&self) -> Result<Vec<String>, Failure> {
        self.history.entries_chronological().map_err(|error| {
            Failure::new(
                voyager_ogm::ErrorCode::IoError,
                format!("cannot read shell history: {error}"),
            )
            .with_command("shell")
        })
    }

    fn history_command(&self, argument: Option<String>) -> ShellReply {
        let entries = match self.history_entries() {
            Ok(entries) => entries,
            Err(error) => return ShellReply::error(&error),
        };
        let mut latest: HashMap<&str, usize> = HashMap::new();
        for (index, entry) in entries.iter().enumerate() {
            latest.insert(entry.as_str(), index);
        }
        let mut distinct: Vec<(usize, &String)> = latest
            .into_values()
            .map(|index| (index, &entries[index]))
            .collect();
        distinct.sort_unstable_by_key(|(index, _)| *index);
        let selected: Vec<(usize, &String)> = match argument.as_deref() {
            None => distinct,
            Some(selector) => match selector.parse::<usize>() {
                Ok(limit) => {
                    let skip = distinct.len().saturating_sub(limit);
                    distinct.into_iter().skip(skip).collect()
                }
                Err(_) => {
                    let needle = selector.to_lowercase();
                    distinct
                        .into_iter()
                        .filter(|(_, entry)| entry.to_lowercase().contains(&needle))
                        .collect()
                }
            },
        };
        let mut out = String::new();
        for (index, entry) in selected {
            let _ = writeln!(
                out,
                "{}: {}",
                index + 1,
                sanitize_terminal_text(entry, true)
            );
        }
        ShellReply::default().stdout(out)
    }

    fn rerun_command(&self, argument: &str) -> ShellReply {
        let argument = argument.trim();
        if argument.is_empty() {
            return ShellReply::error(&usage_error(
                "rerun expects one history entry number; type :history for the numbers",
            ));
        }
        let number = match argument.parse::<usize>() {
            Ok(number) if number > 0 => number,
            _ => {
                return ShellReply::error(&usage_error(format!(
                    "rerun expects a positive history entry number, not `{argument}`"
                )));
            }
        };
        let entries = match self.history_entries() {
            Ok(entries) => entries,
            Err(error) => return ShellReply::error(&error),
        };
        let Some(entry) = number.checked_sub(1).and_then(|index| entries.get(index)) else {
            let available = if entries.is_empty() {
                "history has no entries".to_string()
            } else {
                format!("1..={}", entries.len())
            };
            return ShellReply::error(&usage_error(format!(
                "history entry {number} is out of range ({available}); type :history for the numbers"
            )));
        };
        ShellReply::default().prefill(entry.clone())
    }

    fn params_command(&mut self, text: Option<String>) -> ShellReply {
        let Some(text) = text else {
            let mut map = Map::new();
            for (key, value) in &self.params {
                map.insert(key.clone(), value.to_json_value());
            }
            let rendered = serde_json::to_string_pretty(&Value::Object(map))
                .unwrap_or_else(|_| "{}".to_string());
            return ShellReply::default().stdout(format!("params: {rendered}\n"));
        };
        if text.eq_ignore_ascii_case("clear") || text == "{}" {
            self.params.clear();
            self.sync_param_completion();
            return ShellReply::default().stdout("params: cleared\n");
        }
        let value: Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(error) => {
                return ShellReply::error(&usage_error(format!(
                    "params expects a JSON object: {error}"
                )));
            }
        };
        let Value::Object(map) = value else {
            return ShellReply::error(&usage_error("params expects a JSON object"));
        };
        self.params = map
            .into_iter()
            .map(|(name, value)| (name, ParamValue::Json(value)))
            .collect();
        self.sync_param_completion();
        ShellReply::default().stdout(format!("params: {} key(s)\n", self.params.len()))
    }

    fn sync_param_completion(&self) {
        let mut names = self
            .params
            .keys()
            .filter(|name| voyager_lex::pg_params::is_parameter_name(name))
            .cloned()
            .collect::<Vec<_>>();
        names.sort();
        if let Ok(mut data) = self.completion.write() {
            data.params = names;
        }
    }

    async fn begin_transaction(&mut self) -> ShellReply {
        if self.tx.is_some() {
            return ShellReply::error(&usage_error("a transaction is already open"));
        }
        let cancel = CancelHandle::new();
        let _active = ActiveCancelGuard::install(cancel.clone());
        let mut options = ExecuteOptions::default().with_cancel(cancel);
        if let Some(timeout) = self.timeout {
            options = options.with_timeout(timeout);
        }
        if self.resolved.read_only {
            options = options.with_read_only(true);
        }
        match self.client.begin_transaction_with_options(&options).await {
            Ok(tx) => {
                self.tx = Some(tx);
                self.pending_auto_refresh = false;
                self.reload_standard_conforming_strings().await;
                ShellReply::default().stdout("transaction: open\n")
            }
            Err(error) => {
                let connection_level = is_connection_level_error(&error);
                let reply = ShellReply::error(&net_failure("shell", error));
                if connection_level {
                    self.reload_standard_conforming_strings().await;
                }
                reply
            }
        }
    }

    async fn commit_transaction(&mut self) -> ShellReply {
        let Some(tx) = self.tx.as_mut() else {
            return ShellReply::error(&usage_error("no open transaction"));
        };
        match tx.commit().await {
            Ok(summary) => {
                let reply_text = format!(
                    "transaction: committed ({} nodes created, {} relationships created)\n",
                    summary.nodes_created, summary.relationships_created
                );
                self.tx = None;
                self.reload_standard_conforming_strings().await;
                let pending = self.pending_auto_refresh;
                self.pending_auto_refresh = false;
                let mut reply = ShellReply::default().stdout(reply_text);
                if pending && self.auto_refresh {
                    let quiet = self.out.settings().quiet;
                    let outcome = self.auto_refresh_after_change().await;
                    reply = match outcome {
                        AutoRefreshOutcome::Changed(line) => {
                            if quiet {
                                reply
                            } else {
                                reply.dim_line(line)
                            }
                        }
                        AutoRefreshOutcome::Failed(message) => {
                            if quiet {
                                reply
                            } else {
                                reply.stderr(format!("warning: {message}"))
                            }
                        }
                        AutoRefreshOutcome::Unchanged => reply,
                    };
                }
                reply
            }
            Err(error) => {
                let failure = net_failure("shell", error);
                let rolled_back = tx.rollback().await.is_ok();
                self.tx = None;
                self.pending_auto_refresh = false;
                self.reload_standard_conforming_strings().await;
                ShellReply::error(&failure).stderr(if rolled_back {
                    "transaction: discarded and rolled back after the failed commit"
                } else {
                    "transaction: discarded after the failed commit; rollback was not confirmed"
                })
            }
        }
    }

    async fn rollback_transaction(&mut self) -> ShellReply {
        let Some(mut tx) = self.tx.take() else {
            return ShellReply::error(&usage_error("no open transaction"));
        };
        self.pending_auto_refresh = false;
        match tx.rollback().await {
            Ok(()) => {
                self.reload_standard_conforming_strings().await;
                ShellReply::default().stdout("transaction: rolled back\n")
            }
            Err(error) => {
                let reply = ShellReply::error(&net_failure("shell", error));
                self.reload_standard_conforming_strings().await;
                reply
            }
        }
    }

    async fn auto_refresh_after_change(&mut self) -> AutoRefreshOutcome {
        let before = self
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        match self.refresh_schema().await {
            Ok(()) => {
                let after = self
                    .completion
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                if before != after {
                    AutoRefreshOutcome::Changed(format!(
                        "schema refreshed: {} labels, {} relationship types, {} property keys",
                        after.labels.len(),
                        after.relationship_types.len(),
                        after.properties.len()
                    ))
                } else {
                    AutoRefreshOutcome::Unchanged
                }
            }
            Err(error) => {
                if self.schema_unavailable.is_some() {
                    AutoRefreshOutcome::Failed(self.schema_unavailable_warning().to_string())
                } else {
                    AutoRefreshOutcome::Failed(format!("auto-refresh failed: {}", error.message))
                }
            }
        }
    }

    fn compile_command(&self, input: &str) -> ShellReply {
        let input = input.trim();
        if input.is_empty() {
            return ShellReply::error(&usage_error(
                "compile expects a Query Spec file path or inline JSON",
            ));
        }
        let text = if Path::new(input).is_file() {
            match fs::read_to_string(input) {
                Ok(text) => text,
                Err(error) => {
                    return ShellReply::error(&Failure::new(
                        voyager_ogm::ErrorCode::InvalidPath,
                        format!("cannot read Query Spec {input}: {error}"),
                    ));
                }
            }
        } else {
            input.to_string()
        };
        let parsed = match crate::parse_spec_input(&text) {
            Ok(parsed) => parsed,
            Err(error) => return ShellReply::error(&error),
        };
        if let Err(error) = self
            .resolved
            .cfg
            .effective
            .dialect
            .parse::<voyager_ogm::Dialect>()
        {
            return ShellReply::error(
                &Failure::new(voyager_ogm::ErrorCode::InvalidInput, error.to_string())
                    .with_command("shell"),
            );
        }
        let detected = match resolve_post_connect_spec_engine(
            "shell",
            &self.resolved,
            &parsed,
            None,
            None,
            PostConnectServerInfo {
                info: self.server_info.as_ref(),
                error: self.server_info_error.as_deref(),
            },
        ) {
            Ok(detected) => detected,
            Err(failure) => return ShellReply::error(&failure),
        };
        let (engine, engine_version) = match detected {
            Some((engine, version)) => (Some(engine), version),
            None => (None, None),
        };
        let options = SpecCompileOptions::new()
            .with_graph_name(self.resolved.cfg.effective.graph_name.clone())
            .with_optimize(self.resolved.cfg.effective.optimize)
            .with_optimization_level(self.resolved.cfg.effective.optimization_level.clone())
            .with_use_cache(false)
            .with_engine(engine)
            .with_engine_version(engine_version);
        match voyager_ogm::spec::compile(
            &parsed.spec,
            &self.resolved.cfg.effective.dialect,
            &options,
        ) {
            Ok(result) => {
                let mut reply =
                    ShellReply::default().stdout(format!("{}\n", result.compiled.statement));
                for warning in result.warnings {
                    reply = reply.stderr(format!("warning: {warning}"));
                }
                reply
            }
            Err(error) => ShellReply::error(&Failure::invalid_with_hint(
                &error,
                parsed.missing_version_and_envelope,
            )),
        }
    }

    async fn explain_command(&mut self, analyze: bool, query: &str) -> ShellReply {
        let statement = if query.trim().is_empty() {
            match &self.last_result {
                Some(result) => result.statement.clone(),
                None => {
                    return ShellReply::error(&usage_error(
                        "explain expects a query or a previous statement",
                    ));
                }
            }
        } else {
            query.trim().to_string()
        };
        let input = ResolvedInput {
            statement,
            params: self.params.clone(),
            compiled: None,
        };
        if let Err(error) = enforce_analyze_governance_with(
            &self.resolved,
            "shell",
            &input,
            analyze,
            self.shell_governance_target(),
            self.shell_read_only_server_enforced(),
        ) {
            return ShellReply::error(&error);
        }
        let cancel = CancelHandle::new();
        let _active = ActiveCancelGuard::install(cancel.clone());
        let mut options = ExecuteOptions::default().with_cancel(cancel);
        if let Some(timeout) = self.timeout {
            options = options.with_timeout(timeout);
        }
        if self.resolved.read_only {
            options = options.with_read_only(true);
        }
        match explain_plan(&self.resolved, &input, analyze, &options).await {
            Ok(result) => {
                let lines = plan_rows(&result.plan);
                ShellReply::default().stdout(line_list(lines))
            }
            Err(error) => ShellReply::error(&error),
        }
    }

    async fn execute_and_render(&mut self, statement: &str) -> ShellReply {
        let count = statement_count(statement, self.dialect);
        if count > 1 {
            return ShellReply::error(&multiple_statement_error(statement, count));
        }
        if let Err(error) = enforce_raw_governance_with(
            &self.resolved,
            "shell",
            statement,
            self.shell_governance_target(),
            self.shell_read_only_server_enforced(),
        ) {
            return ShellReply::error(&error);
        }
        let started = Instant::now();
        let params = self.params.clone();
        let cancel = CancelHandle::new();
        let _active = ActiveCancelGuard::install(cancel.clone());
        let mut options = ExecuteOptions::default().with_cancel(cancel);
        if let Some(timeout) = self.timeout {
            options = options.with_timeout(timeout);
        }
        if self.resolved.read_only {
            options = options.with_read_only(true);
        }
        let result = if let Some(tx) = self.tx.as_mut() {
            tx.execute_rows_with_options(statement, &params, &options)
                .await
        } else {
            self.client
                .execute_rows_with_options(statement, &params, &options)
                .await
        };
        let result = match result {
            Ok(result) => result,
            Err(error) => {
                let connection_level = is_connection_level_error(&error);
                let reply =
                    ShellReply::error(&net_failure_with_statement("shell", error, statement));
                if connection_level {
                    self.reload_standard_conforming_strings().await;
                }
                return reply;
            }
        };
        let server_time_reported = result.server_time_reported();
        let summary = result.summary.clone();
        let column_hints = result.column_hints.clone();
        let columns = result.columns.clone();
        let rows = result
            .result_rows
            .map(|rows| std::sync::Arc::try_unwrap(rows).unwrap_or_else(|rows| (*rows).clone()))
            .unwrap_or_default();
        let mut last_result = LastResult {
            columns,
            rows,
            column_hints,
            statement: statement.to_string(),
        };
        let rendered =
            if self.format == QueryFormat::Table && render::interactive_table_enabled(self.out()) {
                render_shell_table_with_options(
                    self.out(),
                    &last_result.columns,
                    &last_result.rows,
                    &last_result.column_hints,
                    ShellTableOptions {
                        datatypes: self.datatypes,
                        expanded: self.expanded,
                    },
                    self.limit,
                    render::terminal_width(),
                )
            } else {
                render_buffered_rows(
                    &last_result.columns,
                    &last_result.rows,
                    self.format,
                    self.limit,
                    self.out(),
                )
                .text
            };
        self.out.clear_warnings();
        let mut reply = ShellReply::default().stdout(rendered);
        if let Some(max_rows) = self.limit.and_then(|limit| usize::try_from(limit).ok()) {
            last_result.rows.truncate(max_rows);
        }
        let row_count = last_result.rows.len();
        if self.format == QueryFormat::Table {
            if !self.out.settings().quiet {
                let timing_ms = self
                    .timing
                    .then(|| started.elapsed().as_secs_f64() * 1000.0);
                let footer = format_footer(row_count, &summary, timing_ms, server_time_reported);
                let styled = self.out.style_stdout(StyleRole::Dim, &footer);
                reply = reply.stdout(format!("{styled}\n"));
            }
        } else if self.timing {
            reply = reply.stderr(format!(
                "time: {:.3} ms",
                started.elapsed().as_secs_f64() * 1000.0
            ));
        }
        self.last_result = Some(last_result);
        if should_reload_standard_conforming_strings(statement, self.dialect()) {
            self.reload_standard_conforming_strings().await;
        }
        let schema_changed = statement_may_change_schema(
            statement,
            self.dialect(),
            self.resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::Postgres,
        ) || summary_changes_schema(&summary);
        if schema_changed {
            if self.auto_refresh {
                if self.tx.is_some() {
                    self.pending_auto_refresh = true;
                } else {
                    let quiet = self.out.settings().quiet;
                    let outcome = self.auto_refresh_after_change().await;
                    reply = match outcome {
                        AutoRefreshOutcome::Changed(line) => {
                            if quiet {
                                reply
                            } else {
                                reply.dim_line(line)
                            }
                        }
                        AutoRefreshOutcome::Failed(message) => {
                            if quiet {
                                reply
                            } else {
                                reply.stderr(format!("warning: {message}"))
                            }
                        }
                        AutoRefreshOutcome::Unchanged => reply,
                    };
                }
            } else if !self.auto_refresh_hint_shown && self.schema_unavailable.is_none() {
                self.auto_refresh_hint_shown = true;
                if !self.out.settings().quiet {
                    reply = reply.dim_line(
                        "hint: schema may have changed; run :refresh or enable :auto-refresh (or pass --auto-refresh)",
                    );
                }
            }
        }
        reply
    }

    fn out(&self) -> &OutputWriter {
        &self.out
    }

    fn set_format(&mut self, format: QueryFormat) {
        self.format = format;
        self.out.set_format(query_format_output(format));
    }

    async fn describe_command(&mut self, target: &str) -> ShellReply {
        let target = target.trim();
        if target.is_empty() {
            return ShellReply::error(&usage_error(":describe expects a label or :REL_TYPE"));
        }
        let (is_relationship, name) = match target.strip_prefix(':') {
            Some(name) => (true, name.trim()),
            None => (false, target),
        };
        if name.is_empty() {
            return ShellReply::error(&usage_error(
                ":describe expects a relationship type after `:`",
            ));
        }
        let schema = match self.ensure_schema().await {
            Ok(schema) => schema.clone(),
            Err(error) => {
                if self.schema_unavailable.is_some() {
                    let code = self.schema_unavailable_code.unwrap_or(error.error_code);
                    let message = if code == voyager_ogm::ErrorCode::UnsupportedFeature {
                        ":describe is unavailable: schema introspection is not supported by this engine"
                            .to_string()
                    } else {
                        format!(
                            ":describe is unavailable: {}",
                            self.schema_unavailable.as_deref().unwrap_or(&error.message)
                        )
                    };
                    return ShellReply::error(&Failure::new(code, message).with_command("shell"));
                }
                return ShellReply::error(&error);
            }
        };
        let rendered = if is_relationship {
            render::describe_relationship(&schema, name)
        } else {
            render::describe_label(&schema, name)
        };
        match rendered {
            Some(text) => ShellReply::default().stdout(text),
            None if is_relationship => ShellReply::error(&usage_error(format!(
                "unknown relationship type `:{name}`; type :rels to list relationship types"
            ))),
            None => ShellReply::error(&usage_error(format!(
                "unknown label `{name}`; type :labels to list labels"
            ))),
        }
    }

    async fn ensure_schema(&mut self) -> Result<&GraphSchema, Failure> {
        if self.schema.is_none() {
            self.refresh_schema().await?;
        }
        self.schema
            .as_ref()
            .ok_or_else(|| usage_error("schema is unavailable").with_command("shell"))
    }

    fn note_schema_failure(&mut self, error: &Failure) {
        let hint = match error.error_code {
            voyager_ogm::ErrorCode::UnsupportedFeature => Some(None),
            voyager_ogm::ErrorCode::InvalidUri if error.message.contains("?graph=") => {
                Some(Some(SCHEMA_MISSING_GRAPH_HINT))
            }
            _ => None,
        };
        if let Some(hint) = hint {
            self.schema_unavailable = Some(error.message.clone());
            self.schema_unavailable_code = Some(error.error_code);
            self.schema_unavailable_hint = hint;
            self.auto_refresh = false;
            self.pending_auto_refresh = false;
        }
    }

    async fn refresh_schema(&mut self) -> Result<(), Failure> {
        if let Some(message) = &self.schema_unavailable {
            let code = self
                .schema_unavailable_code
                .unwrap_or(voyager_ogm::ErrorCode::UnsupportedFeature);
            return Err(Failure::new(code, message.clone()).with_command("shell"));
        }
        let schema = match voyager_drivers::introspect::introspect(
            &self.resolved.parsed,
            &IntrospectOptions::new().with_sample_size(SHELL_SCHEMA_SAMPLE_SIZE),
        )
        .await
        {
            Ok(schema) => schema,
            Err(error) => {
                let failure = Failure::new(
                    error.code(),
                    format!(
                        "cannot introspect schema: {}",
                        voyager_drivers::introspect::describe_error(&error)
                    ),
                )
                .with_command("shell");
                self.note_schema_failure(&failure);
                return Err(failure);
            }
        };
        let previous = self
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let mut data = CompletionData::from_schema(&schema);
        data.keywords = previous.keywords;
        data.params = previous.params;
        *self
            .completion
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = data;
        self.schema = Some(schema);
        Ok(())
    }

    fn export_result(&self, path: &str) -> ShellReply {
        let path = path.trim();
        if path.is_empty() {
            return ShellReply::error(&usage_error("export expects a file path"));
        }
        let Some(result) = &self.last_result else {
            return ShellReply::error(&usage_error("no previous result to export"));
        };
        self.out.clear_warnings();
        let text = if self.format == QueryFormat::Table {
            let headers = result
                .columns
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>();
            let rows = result
                .rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| cell_text(value, "NULL"))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            self.out().render_table_plain(&headers, &rows)
        } else {
            render_buffered_rows(&result.columns, &result.rows, self.format, None, self.out()).text
        };
        let mut sink = match RowSink::new_for("shell", Some(Path::new(path))) {
            Ok(sink) => sink,
            Err(error) => {
                return ShellReply::error(&io_failure("shell", Some(Path::new(path)), error));
            }
        };
        if let Err(error) = write_sink(&mut sink, &text) {
            return ShellReply::error(&error);
        }
        if let Err(error) = sink.commit() {
            return ShellReply::error(&io_failure("shell", Some(Path::new(path)), error));
        }
        ShellReply::default().stdout(format!("exported {} row(s) to {path}\n", result.rows.len()))
    }
}

enum AutoRefreshOutcome {
    Unchanged,
    Changed(String),
    Failed(String),
}

fn tokens_may_change_schema(text: &str, dialect: DialectConfig) -> bool {
    if first_statement_keyword(text, dialect).as_deref() == Some("EXPLAIN") {
        return false;
    }
    let tokens = Lexer::new(text, dialect)
        .filter(|token| !token.is_trivia())
        .collect::<Vec<_>>();
    tokens.iter().enumerate().any(|(index, token)| {
        if token.kind != TokenKind::Ident {
            return false;
        }
        if !matches!(
            token.text(text).to_ascii_uppercase().as_str(),
            "CREATE" | "MERGE" | "DROP" | "ALTER"
        ) {
            return false;
        }
        let previous = index.checked_sub(1).map(|previous| tokens[previous]);
        let next = tokens.get(index + 1);
        if previous.is_some_and(|previous| {
            matches!(previous.kind, TokenKind::Dot | TokenKind::Colon)
                || (previous.kind == TokenKind::Ident
                    && previous.text(text).eq_ignore_ascii_case("AS"))
        }) {
            return false;
        }
        if next.is_some_and(|next| next.kind == TokenKind::Colon) {
            return false;
        }
        true
    })
}

fn statement_may_change_schema(text: &str, dialect: DialectConfig, postgres: bool) -> bool {
    if first_statement_keyword(text, dialect).as_deref() == Some("EXPLAIN") {
        return false;
    }
    if tokens_may_change_schema(text, dialect) {
        return true;
    }
    if postgres {
        let tokens = Lexer::new(text, dialect)
            .filter(|token| !token.is_trivia())
            .collect::<Vec<_>>();
        for body in voyager_lex::pg_params::age_cypher_bodies(text, &tokens) {
            if tokens_may_change_schema(body, DialectConfig::CYPHER_AGE_BODY) {
                return true;
            }
        }
    }
    false
}

fn summary_changes_schema(summary: &voyager_drivers::QuerySummary) -> bool {
    summary.labels_added > 0
        || summary.indexes_added > 0
        || summary.constraints_added > 0
        || summary.nodes_created > 0
        || summary.relationships_created > 0
}

fn format_footer(
    rows: usize,
    summary: &voyager_drivers::QuerySummary,
    timing_ms: Option<f64>,
    server_time_reported: bool,
) -> String {
    let mut parts = vec![if rows == 1 {
        "1 row".to_string()
    } else {
        format!("{rows} rows")
    }];
    for (label, count) in [
        ("nodes created", summary.nodes_created),
        ("relationships created", summary.relationships_created),
        ("properties set", summary.properties_set),
        ("labels added", summary.labels_added),
        ("labels removed", summary.labels_removed),
        ("nodes deleted", summary.nodes_deleted),
        ("relationships deleted", summary.relationships_deleted),
        ("indexes added", summary.indexes_added),
        ("constraints added", summary.constraints_added),
    ] {
        if count > 0 {
            parts.push(format!("{label}: {count}"));
        }
    }
    if let Some(timing) = timing_ms {
        if server_time_reported {
            let server = if summary.execution_time_ms > 0 {
                format!("{} ms", summary.execution_time_ms)
            } else {
                "<1 ms".to_string()
            };
            parts.push(format!("time: {timing:.3} ms (server: {server})"));
        } else {
            parts.push(format!("time: {timing:.3} ms"));
        }
    }
    parts.join(" | ")
}

fn clear_terminal_below() {
    let mut out = io::stdout().lock();
    let _ = out.write_all(b"\x1b[J");
    let _ = out.flush();
}

fn emit_dim_stderr(out: &OutputWriter, text: &str) {
    for line in text.lines() {
        let safe = sanitize_terminal_text(line, false);
        let styled = out.style_stderr(StyleRole::Dim, &safe);
        write_stderr_line(out.settings().stderr_color, &styled);
    }
}

fn ansi_enabled(out: &OutputWriter) -> bool {
    out.settings().stdout_color
}

/// TERM `dumb` and an unset TERM do not understand bracketed paste or OSC 133
/// click markers, so the editor leaves both disabled there.
fn terminal_protocols_supported(term: Option<&std::ffi::OsStr>) -> bool {
    term.is_some_and(|term| {
        let term = term.to_string_lossy();
        !term.is_empty() && !term.eq_ignore_ascii_case("dumb")
    })
}

fn list_lines<I>(items: I) -> String
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    let mut lines = items.into_iter().map(Into::into).collect::<Vec<_>>();
    lines.sort();
    lines.dedup();
    joined_lines(lines)
}

/// Preserves order and duplicates, for ordered text such as an engine query plan.
fn line_list<I>(items: I) -> String
where
    I: IntoIterator,
    I::Item: Into<String>,
{
    joined_lines(items.into_iter().map(Into::into).collect::<Vec<_>>())
}

fn joined_lines(lines: Vec<String>) -> String {
    let mut text = lines.join("\n");
    if !text.is_empty() {
        text.push('\n');
    }
    text
}

fn format_name(format: QueryFormat) -> &'static str {
    match format {
        QueryFormat::Table => "table",
        QueryFormat::Json => "json",
        QueryFormat::Jsonl => "jsonl",
        QueryFormat::Csv => "csv",
    }
}

fn format_from_name(name: &str) -> Option<QueryFormat> {
    QueryFormat::from_str(name.trim(), true)
        .ok()
        .or_else(|| match name.trim() {
            "table" => Some(QueryFormat::Table),
            "json" => Some(QueryFormat::Json),
            "jsonl" => Some(QueryFormat::Jsonl),
            "csv" => Some(QueryFormat::Csv),
            _ => None,
        })
}

#[derive(Debug, Clone, Copy)]
struct ShellTableOptions {
    datatypes: bool,
    expanded: ExpandedMode,
}

#[cfg(test)]
fn render_shell_table(
    out: &OutputWriter,
    columns: &[String],
    rows: &[Vec<voyager_drivers::ResultValue>],
    column_hints: &[voyager_drivers::value::ColumnHint],
    datatypes: bool,
    cap: Option<u64>,
    width: usize,
) -> String {
    render_shell_table_with_options(
        out,
        columns,
        rows,
        column_hints,
        ShellTableOptions {
            datatypes,
            expanded: ExpandedMode::Off,
        },
        cap,
        width,
    )
}

fn render_shell_table_with_options(
    out: &OutputWriter,
    columns: &[String],
    rows: &[Vec<voyager_drivers::ResultValue>],
    column_hints: &[voyager_drivers::value::ColumnHint],
    options: ShellTableOptions,
    cap: Option<u64>,
    width: usize,
) -> String {
    let datatypes = options.datatypes;
    let mut seen = BTreeSet::new();
    let mut renamed = false;
    for column in columns {
        if !seen.insert(column.as_str()) {
            renamed = true;
        }
    }
    if renamed {
        out.warn("duplicate column names were disambiguated with numeric suffixes in JSON output");
    }
    let max_rows = cap.and_then(|cap| usize::try_from(cap).ok());
    let truncated_limit = max_rows.is_some_and(|max| rows.len() > max);
    let emitted = match max_rows {
        Some(max) => rows.iter().take(max).collect::<Vec<_>>(),
        None => rows.iter().collect::<Vec<_>>(),
    };
    let headers = columns.iter().map(String::as_str).collect::<Vec<_>>();
    let cells = emitted
        .iter()
        .map(|row| row.iter().map(render::interactive_cell).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let types = datatypes.then(|| render::derive_column_types(columns.len(), rows, column_hints));
    let render_normal = || {
        if let Some(types) = &types {
            render::render_interactive_table_with_types(out, &headers, types, &cells, width)
        } else {
            render::render_interactive_table(out, &headers, &cells, width)
        }
    };
    let rendered = match options.expanded {
        ExpandedMode::Off => render_normal().text,
        ExpandedMode::On if !emitted.is_empty() => {
            render::render_expanded_records(out, &headers, types.as_deref(), &cells, width)
        }
        ExpandedMode::On => render_normal().text,
        ExpandedMode::Auto => {
            let normal = render_normal();
            if !emitted.is_empty() && normal.truncated {
                render::render_expanded_records(out, &headers, types.as_deref(), &cells, width)
            } else {
                normal.text
            }
        }
    };
    if truncated_limit {
        out.warn_coded(
            "ROW_LIMIT_REACHED",
            &format!(
                "output truncated at {} rows; use :limit 0 to read every row",
                emitted.len()
            ),
        );
    }
    rendered
}
