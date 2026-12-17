//! Interactive multi-engine REPL (`voyager shell`).
//!
//! The statement/command processor ([`ShellSession`]) is independent of the
//! terminal front end, so tests drive it with plain lines and inspect the
//! returned text. [`run_shell`] adds the reedline editor, history, completion
//! and syntax highlighting on top of that processor.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::io::{self, IsTerminal as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use clap::ValueEnum as _;
use nu_ansi_term::{Color, Style};
use reedline::{
    ColumnarMenu, Completer, DefaultHinter, Emacs, FileBackedHistory, Highlighter, History,
    HistoryItem, HistoryItemId, HistorySessionId, KeyCode, KeyModifiers, MenuBuilder,
    MouseClickMode, Prompt, PromptEditMode, PromptHistorySearch, Reedline, ReedlineEvent,
    ReedlineMenu, SearchQuery, Signal, Span, StyledText, Suggestion, ValidationResult, Validator,
    default_emacs_keybindings,
};
use serde_json::{Map, Value};
use voyager_drivers::introspect::{GraphSchema, IntrospectOptions};
use voyager_drivers::{
    CancelHandle, ConnectOptions, ExecuteOptions, NativeClient, NativeTransaction, NetError,
    ParamValue, ParsedUri, PoolConfig,
};
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Token, TokenKind, split_statements};
use voyager_ogm::spec::SpecCompileOptions;

use crate::Failure;
use crate::exec_cmd::{
    ActiveCancelGuard, PostConnectServerInfo, QueryFormat, ResolvedConnection, ResolvedInput,
    RowSink, ShellArgs, cell_text, connect_database, connection_uses_age,
    enforce_analyze_governance, enforce_raw_governance, engine_label, explain_plan, io_failure,
    net_failure, net_failure_with_statement, parse_duration, plan_rows, render_buffered_rows,
    resolve_connection, resolve_post_connect_spec_engine, usage_error, write_sink,
};
use crate::output::OutputWriter;

const META_COMMANDS: [&str; 18] = [
    ":schema",
    ":labels",
    ":rels",
    ":indexes",
    ":profile",
    ":format",
    ":params",
    ":begin",
    ":commit",
    ":rollback",
    ":compile",
    ":explain",
    ":timing",
    ":limit",
    ":export",
    ":refresh",
    ":help",
    ":quit",
];

const HELP_TEXT: &str = "\
Meta-commands:
  :schema                 print the cached live schema
  :labels                 list node labels
  :rels                   list relationship types
  :indexes                list catalog indexes
  :profile                show the active connection and settings
  :format [table|json|jsonl|csv]
                          show or set the result format
  :params [<json>|clear]  show, set or clear query parameters
  :begin                  open an explicit transaction (FalkorDB over Bolt refuses)
  :commit                 commit the open transaction
  :rollback               roll back the open transaction
  :compile <file|json>    compile a Query Spec document to the current dialect using detected engine guards
  :explain [--analyze] [query]
                          explain the query (the last statement by default)
  :timing [on|off]        show or toggle per-query timing
  :limit [<n>|0]          show or set the row cap (0 disables it)
  :export <file>          write the last result atomically to a file
  :refresh                refresh schema autocomplete without scanning data
  :help                   show this help
  :quit                   leave the shell (rolls back an open transaction)

A statement is submitted when a line ends with `;` outside strings and comments;
otherwise the editor keeps it open as one multiline buffer with a `...`
continuation prompt, and earlier lines stay editable (Up/Down move between its
lines and recall history only from its first or last line). On terminals that support
bracketed paste (TERM set and not `dumb`), multiline paste is inserted as text
and only runs when you submit it; otherwise a pasted newline is submitted as
Enter. Copy and paste use the terminal's own shortcuts. Ctrl-C cancels a running
query or clears the whole current input. Ctrl-D exits on an empty prompt and
deletes the character under the cursor when text remains; because an unfinished
statement stays in the editor, press Ctrl-C to discard it, then Ctrl-D. Bracketed
paste and click-to-cursor markers are emitted only when TERM is set and not
`dumb`.";

#[cfg(test)]
#[path = "shell_tests.rs"]
mod tests;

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
    let mut session =
        crate::exec_cmd::run_with_cancel("shell", ShellSession::connect(resolved, &args, out))
            .await?;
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
    pub(crate) quit: bool,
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

    fn error(error: &Failure) -> Self {
        Self::default().stderr(error.format_text_with_default_command("shell"))
    }
}

struct LastResult {
    columns: Vec<String>,
    rows: Vec<Vec<voyager_drivers::ResultValue>>,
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
/// On Bolt, an explicit `memgraph`/`falkordb`/`falkor` dialect wins. The shell
/// cannot tell an inferred `cypher` dialect from an explicit one (the resolved
/// config does not record the source), so a generic `cypher` uses the product
/// reported by the Bolt handshake and otherwise falls back to Neo4j.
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
            if matches!(dialect.as_str(), "iso_gql" | "gql") {
                return DialectConfig::ISO_GQL;
            }
            match dialect.as_str() {
                "memgraph" => DialectConfig::CYPHER_MEMGRAPH,
                "falkordb" | "falkor" => DialectConfig::CYPHER_FALKORDB,
                "cypher" => match server_product {
                    Some(product) if product.to_ascii_lowercase().contains("memgraph") => {
                        DialectConfig::CYPHER_MEMGRAPH
                    }
                    Some(product) if product.to_ascii_lowercase().contains("falkordb") => {
                        DialectConfig::CYPHER_FALKORDB
                    }
                    _ => DialectConfig::CYPHER_NEO4J,
                },
                _ => DialectConfig::CYPHER_NEO4J,
            }
        }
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
    Profile,
    Format(Option<String>),
    Params(Option<String>),
    Begin,
    Commit,
    Rollback,
    Compile(String),
    Explain { analyze: bool, query: String },
    Timing(Option<String>),
    Limit(Option<String>),
    Export(String),
    Refresh,
    Help,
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
    let command = match name {
        ":schema" => no_argument(name, rest, ShellCommand::Schema),
        ":labels" => no_argument(name, rest, ShellCommand::Labels),
        ":rels" => no_argument(name, rest, ShellCommand::Rels),
        ":indexes" => no_argument(name, rest, ShellCommand::Indexes),
        ":profile" => no_argument(name, rest, ShellCommand::Profile),
        ":format" => ShellCommand::Format(nonempty(rest)),
        ":params" => ShellCommand::Params(nonempty(rest)),
        ":begin" => no_argument(name, rest, ShellCommand::Begin),
        ":commit" => no_argument(name, rest, ShellCommand::Commit),
        ":rollback" => no_argument(name, rest, ShellCommand::Rollback),
        ":compile" => ShellCommand::Compile(rest.to_string()),
        ":explain" => {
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
        ":timing" => ShellCommand::Timing(nonempty(rest)),
        ":limit" => ShellCommand::Limit(nonempty(rest)),
        ":export" => ShellCommand::Export(rest.to_string()),
        ":refresh" => no_argument(name, rest, ShellCommand::Refresh),
        ":help" => no_argument(name, rest, ShellCommand::Help),
        ":quit" | ":q" => no_argument(name, rest, ShellCommand::Quit),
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

/// Completion candidates derived from catalog introspection (no data scan).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct CompletionData {
    pub(crate) labels: Vec<String>,
    pub(crate) relationship_types: Vec<String>,
    pub(crate) properties: Vec<String>,
    pub(crate) meta_commands: Vec<String>,
}

impl CompletionData {
    fn from_schema(schema: &GraphSchema) -> Self {
        let mut labels = BTreeSet::new();
        let mut relationships = BTreeSet::new();
        let mut properties = BTreeSet::new();
        for node in &schema.nodes {
            labels.extend(node.labels.iter().cloned());
            labels.insert(node.name.clone());
            properties.extend(node.properties.keys().cloned());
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
            meta_commands: META_COMMANDS
                .iter()
                .map(|command| (*command).to_string())
                .collect(),
        }
    }

    pub(crate) fn meta_matches(&self, prefix: &str) -> Vec<String> {
        let prefix = prefix.to_ascii_lowercase();
        self.meta_commands
            .iter()
            .filter(|candidate| candidate.to_ascii_lowercase().starts_with(&prefix))
            .cloned()
            .collect()
    }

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

/// Returns the start of the identifier token under the cursor.
///
/// `None` means the cursor is inside (or at the end of) a token where query
/// completions must not appear: a string, quoted identifier, dollar quote or
/// comment. A cursor in whitespace or punctuation also has no word to complete.
fn completion_word_start(line: &str, pos: usize, dialect: DialectConfig) -> Option<usize> {
    let pos = pos.min(line.len());
    for token in Lexer::new(line, dialect) {
        let span = token.span.as_range();
        if span.start >= pos {
            return if span.start == pos && token.kind == TokenKind::Ident {
                Some(span.start)
            } else {
                None
            };
        }
        if span.end >= pos {
            return if token.kind == TokenKind::Ident {
                Some(span.start)
            } else {
                None
            };
        }
    }
    None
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

impl Completer for ShellCompleter {
    fn complete(&mut self, line: &str, pos: usize) -> Vec<Suggestion> {
        let pos = pos.min(line.len());
        let data = self
            .data
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = &line[..pos];
        let trimmed = before.trim_start();
        let meta = trimmed.starts_with(':') && !trimmed.contains(char::is_whitespace);
        let (start, candidates) = if meta {
            (
                before.len().saturating_sub(trimmed.len()),
                data.meta_matches(trimmed),
            )
        } else {
            let dialect = *self
                .dialect
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(start) = completion_word_start(line, pos, dialect) else {
                return Vec::new();
            };
            if start >= pos {
                return Vec::new();
            }
            (start, data.schema_matches(&line[start..pos]))
        };
        candidates
            .into_iter()
            .map(|candidate| Suggestion {
                value: candidate,
                span: Span::new(start, pos),
                append_whitespace: meta,
                ..Suggestion::default()
            })
            .collect()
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
            "age" | "sql_pgq" | "duck_pgq"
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
}

impl KeywordHighlighter {
    fn new(keywords: Vec<String>, dialect: Arc<RwLock<DialectConfig>>) -> Self {
        Self {
            keywords: keywords
                .into_iter()
                .map(|word| word.to_ascii_uppercase())
                .collect(),
            dialect,
        }
    }
}

impl Highlighter for KeywordHighlighter {
    fn highlight(&self, line: &str, _cursor: usize) -> StyledText {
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
        ":quit" | ":q" | ":exit"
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
    params: HashMap<String, ParamValue>,
    schema: Option<GraphSchema>,
    completion: Arc<RwLock<CompletionData>>,
    last_result: Option<LastResult>,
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
            ConnectOptions {
                age: connection_uses_age(&resolved),
                database: connect_database(&resolved),
                read_only: resolved.read_only,
                ..ConnectOptions::default()
            },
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
        let (server_info, server_info_error) = if matches!(
            resolved.parsed.protocol,
            voyager_drivers::DatabaseProtocol::Bolt | voyager_drivers::DatabaseProtocol::Redis
        ) {
            match client.server_info().await {
                Ok(info) => (Some(info), None),
                Err(error) => (None, Some(error.to_string())),
            }
        } else {
            (None, None)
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
            None => Some(resolved.cfg.effective.limit),
        };
        let dialect = shell_dialect(
            &resolved,
            server_product.as_deref(),
            standard_conforming_strings,
        );
        let shared_dialect = Arc::new(RwLock::new(dialect));
        let mut session = Self {
            resolved,
            client,
            server_info,
            server_info_error,
            tx: None,
            format: args.initial_format(),
            limit,
            timeout,
            timing: false,
            params: HashMap::new(),
            schema: None,
            completion: Arc::new(RwLock::new(CompletionData::default())),
            last_result: None,
            buffer: StatementBuffer::new(dialect),
            dialect,
            shared_dialect,
            out: out.clone(),
        };
        if let Err(error) = session.refresh_schema().await {
            session.out.warn(&error.message);
        }
        Ok(session)
    }

    fn dialect(&self) -> DialectConfig {
        self.dialect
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

    fn prompt_label(&self) -> String {
        let profile = self
            .resolved
            .cfg
            .effective
            .profile
            .as_deref()
            .unwrap_or("default");
        format!(
            "voyager[{}:{}]",
            profile,
            engine_label(self.resolved.parsed.protocol)
        )
    }

    async fn run_repl(&mut self) -> Result<(), Failure> {
        let terminal_protocols = terminal_protocols_supported(std::env::var_os("TERM").as_deref());
        let mut keybindings = default_emacs_keybindings();
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Tab,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::Menu("completion_menu".to_string()),
                ReedlineEvent::MenuNext,
            ]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Left,
            ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Left]),
        );
        keybindings.add_binding(
            KeyModifiers::NONE,
            KeyCode::Right,
            ReedlineEvent::UntilFound(vec![
                ReedlineEvent::HistoryHintComplete,
                ReedlineEvent::Multiple(vec![ReedlineEvent::Esc, ReedlineEvent::Right]),
            ]),
        );
        let completion_menu = Box::new(ColumnarMenu::default().with_name("completion_menu"));
        let mut editor = Reedline::create()
            .with_completer(Box::new(ShellCompleter::new(
                self.completion.clone(),
                self.shared_dialect.clone(),
            )))
            .with_menu(ReedlineMenu::EngineCompleter(completion_menu))
            .with_edit_mode(Box::new(Emacs::new(keybindings)))
            .with_quick_completions(true)
            .with_highlighter(Box::new(KeywordHighlighter::new(
                keywords_for(
                    &self.resolved.cfg.effective.dialect,
                    self.resolved.parsed.protocol,
                ),
                self.shared_dialect.clone(),
            )))
            .with_hinter(Box::new(
                DefaultHinter::default()
                    .with_min_chars(2)
                    .with_style(Style::new().dimmed()),
            ))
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
                    editor = editor.with_history(Box::new(FilteredHistory { inner: history }));
                }
                Err(error) => {
                    self.out.warn(&format!(
                        "cannot open shell history {}: {error}",
                        path.display()
                    ));
                }
            }
        }
        let prompt = ShellPrompt {
            label: self.prompt_label(),
        };
        loop {
            match editor.read_line(&prompt) {
                Ok(Signal::Success(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let reply = self.submit_line(&line).await;
                    let quit = reply.quit;
                    self.emit(&reply);
                    if quit {
                        break;
                    }
                }
                Ok(Signal::CtrlC) => {
                    self.buffer.clear();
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
            ShellCommand::Profile => ShellReply::default().stdout(self.profile_text()),
            ShellCommand::Format(format) => match format {
                None => {
                    ShellReply::default().stdout(format!("format: {}\n", format_name(self.format)))
                }
                Some(format) => match format_from_name(&format) {
                    Some(format) => {
                        self.format = format;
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
                    Some("on") | Some("true") | Some("1") => self.timing = true,
                    Some("off") | Some("false") | Some("0") => self.timing = false,
                    Some(other) => {
                        return ShellReply::error(&usage_error(format!(
                            "timing expects on or off, not `{other}`"
                        )));
                    }
                }
                ShellReply::default().stdout(format!(
                    "timing: {}\n",
                    if self.timing { "on" } else { "off" }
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
            ShellCommand::Help => ShellReply::default().stdout(format!("{HELP_TEXT}\n")),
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
            engine_label(self.resolved.parsed.protocol),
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
        ShellReply::default().stdout(format!("params: {} key(s)\n", self.params.len()))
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
                self.tx = None;
                self.reload_standard_conforming_strings().await;
                ShellReply::default().stdout(format!(
                    "transaction: committed ({} nodes created, {} relationships created)\n",
                    summary.nodes_created, summary.relationships_created
                ))
            }
            Err(error) => {
                let failure = net_failure("shell", error);
                let rolled_back = tx.rollback().await.is_ok();
                self.tx = None;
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
        let options = SpecCompileOptions {
            graph_name: self.resolved.cfg.effective.graph_name.clone(),
            optimize: self.resolved.cfg.effective.optimize,
            optimization_level: self.resolved.cfg.effective.optimization_level.clone(),
            use_cache: false,
            engine,
            engine_version,
        };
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
        if let Err(error) = enforce_analyze_governance(&self.resolved, "shell", &input, analyze) {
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
                ShellReply::default().stdout(list_lines(lines))
            }
            Err(error) => ShellReply::error(&error),
        }
    }

    async fn execute_and_render(&mut self, statement: &str) -> ShellReply {
        let count = statement_count(statement, self.dialect);
        if count > 1 {
            return ShellReply::error(&multiple_statement_error(statement, count));
        }
        if let Err(error) = enforce_raw_governance(&self.resolved, "shell", statement) {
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
        let columns = result.columns.clone();
        let rows = result
            .result_rows
            .map(|rows| std::sync::Arc::try_unwrap(rows).unwrap_or_else(|rows| (*rows).clone()))
            .unwrap_or_default();
        self.out.clear_warnings();
        let rendered = render_buffered_rows(&columns, &rows, self.format, self.limit, self.out());
        let mut reply = ShellReply::default().stdout(rendered.text);
        if self.timing {
            reply = reply.stderr(format!(
                "time: {:.3} ms",
                started.elapsed().as_secs_f64() * 1000.0
            ));
        }
        let mut stored_rows = rows;
        if let Some(max_rows) = self.limit.and_then(|limit| usize::try_from(limit).ok()) {
            stored_rows.truncate(max_rows);
        }
        self.last_result = Some(LastResult {
            columns,
            rows: stored_rows,
            statement: statement.to_string(),
        });
        if should_reload_standard_conforming_strings(statement, self.dialect()) {
            self.reload_standard_conforming_strings().await;
        }
        reply
    }

    fn out(&self) -> &OutputWriter {
        &self.out
    }

    async fn ensure_schema(&mut self) -> Result<&GraphSchema, Failure> {
        if self.schema.is_none() {
            self.refresh_schema().await?;
        }
        self.schema
            .as_ref()
            .ok_or_else(|| usage_error("schema is unavailable").with_command("shell"))
    }

    async fn refresh_schema(&mut self) -> Result<(), Failure> {
        let schema = voyager_drivers::introspect::introspect(
            &self.resolved.parsed,
            &IntrospectOptions { sample_size: 0 },
        )
        .await
        .map_err(|error| {
            Failure::new(
                error.code(),
                format!(
                    "cannot introspect schema: {}",
                    voyager_drivers::introspect::describe_error(&error)
                ),
            )
            .with_command("shell")
        })?;
        let data = CompletionData::from_schema(&schema);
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
