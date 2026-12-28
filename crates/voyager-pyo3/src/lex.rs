//! Task-shaped lexical helpers for the Python bridges.
//!
//! Every helper performs its scan and rewrite in Rust over [`voyager_lex`] and
//! returns only the final text plus the metadata Python needs, so the bridge
//! never builds a Python token object and never re-implements PostgreSQL
//! lexical rules in a regular expression. The core below is plain Rust; only the
//! `#[pyfunction]` wrappers convert failures into Python exceptions.

use std::collections::BTreeSet;

use pyo3::prelude::*;
use pyo3::types::PyAny;
use voyager_drivers::NetError;
use voyager_lex::{
    DialectConfig, LexErrorKind, Lexer, Token, TokenKind, pg_params, split_statements,
};

use crate::errors::bridge_net_err_to_py;

/// Rewritten statement shape: `(mode, statement, bound)`.
type RewrittenPlaceholders = (String, String, Vec<(String, bool)>);

/// A statement refusal detected while rewriting a PostgreSQL statement.
#[derive(Debug)]
enum PlaceholderIssue {
    /// The statement ends inside a token and cannot be scanned safely.
    Unterminated(LexErrorKind, u32),
    /// The statement uses a positional placeholder but a named map was supplied.
    Positional(String),
    /// A referenced `$name` is not a valid parameter name.
    InvalidName(String),
    /// A referenced `$name` has no entry in the supplied map.
    Missing(String),
    /// An Apache AGE statement references a `$name` outside its Cypher body.
    AgeNamed(String),
    /// A `cypher(...)` call is qualified by a schema other than `ag_catalog`.
    UnsupportedAgeCall,
    /// A refusal carried as its shipped message, including future problem kinds.
    InvalidParameter(String),
}

impl From<pg_params::PlaceholderProblem> for PlaceholderIssue {
    fn from(problem: pg_params::PlaceholderProblem) -> Self {
        match problem {
            pg_params::PlaceholderProblem::Positional(text) => Self::Positional(text),
            pg_params::PlaceholderProblem::InvalidName(name) => Self::InvalidName(name),
            pg_params::PlaceholderProblem::Missing(name) => Self::Missing(name),
            pg_params::PlaceholderProblem::AgeNamed(name) => Self::AgeNamed(name),
            other => Self::InvalidParameter(other.message()),
        }
    }
}

impl PlaceholderIssue {
    /// Returns the driver error carrying this refusal.
    ///
    /// The native driver uses the same variants, so the bridge surfaces the same
    /// error code, exception class, and message prefix as a native call.
    fn net_error(&self) -> NetError {
        match self {
            Self::Unterminated(kind, offset) => {
                NetError::UnterminatedQueryText(pg_params::unterminated_message(*kind, *offset))
            }
            Self::Positional(text) => {
                NetError::InvalidParameterName(pg_params::positional_placeholder_message(text))
            }
            Self::InvalidName(name) => {
                NetError::InvalidParameterName(pg_params::invalid_parameter_name_message(name))
            }
            Self::Missing(name) => {
                NetError::InvalidParameterName(pg_params::missing_placeholder_message(name))
            }
            Self::AgeNamed(name) => {
                NetError::InvalidParameterName(pg_params::age_named_placeholder_message(name))
            }
            Self::UnsupportedAgeCall => {
                NetError::InvalidParameterName(pg_params::unsupported_age_call_message())
            }
            Self::InvalidParameter(message) => NetError::InvalidParameterName(message.clone()),
        }
    }
}

/// A refusal or a parameter-name lookup failure from the pure rewrite core.
#[derive(Debug)]
enum PlaceholderError<E> {
    /// The statement was refused before any I/O.
    Issue(PlaceholderIssue),
    /// The caller's name-lookup callback failed.
    Lookup(E),
}

/// Returns the first lexical error token, if the statement ends inside a token.
fn first_error(tokens: &[Token]) -> Option<PlaceholderIssue> {
    pg_params::first_lexical_error(tokens)
        .map(|(kind, offset)| PlaceholderIssue::Unterminated(kind, offset))
}

/// Doubles every `%` in `text` and appends the result to `out`.
fn push_escaped_percent(text: &str, out: &mut String) {
    for ch in text.chars() {
        if ch == '%' {
            out.push_str("%%");
        } else {
            out.push(ch);
        }
    }
}

/// Doubles every `%` outside an AGE `%s` placeholder.
fn escape_age_percents(statement: &str, tokens: &[Token]) -> String {
    let mut out = String::with_capacity(statement.len());
    let mut copied = 0usize;
    for token in tokens {
        if token.kind == TokenKind::AgeParamPlaceholder {
            push_escaped_percent(&statement[copied..token.span.start as usize], &mut out);
            out.push_str("%s");
            copied = token.span.end as usize;
        }
    }
    push_escaped_percent(&statement[copied..], &mut out);
    out
}

/// Rewrites a PostgreSQL statement and reports the bound placeholder order.
///
/// Returns `(mode, statement, bound)`, where `mode` is `"none"`, `"age"`, or
/// `"named"` and `bound` lists `(name, force_json)` in placeholder order for
/// named placeholders. `is_bound` reports whether a referenced name has a value;
/// its error type stays out of the lexer so the core needs no Python types.
fn rewrite_pg_placeholders_core<F, E>(
    statement: &str,
    standard_conforming_strings: bool,
    is_bound: F,
) -> Result<RewrittenPlaceholders, PlaceholderError<E>>
where
    F: Fn(&str) -> Result<bool, E>,
{
    let tokens: Vec<Token> = Lexer::new(
        statement,
        DialectConfig::sql_postgres_age(standard_conforming_strings),
    )
    .non_trivia()
    .collect();
    if let Some(issue) = first_error(&tokens) {
        return Err(PlaceholderError::Issue(issue));
    }
    let shape = pg_params::age_call_shape(&tokens, statement);
    if shape.age_call && shape.placeholders > 0 {
        let problem = pg_params::first_age_placeholder_problem(&tokens, statement, |name| {
            is_bound(name).map_err(PlaceholderError::Lookup)
        })?;
        if let Some(problem) = problem {
            return Err(PlaceholderError::Issue(problem.into()));
        }
        return Ok((
            "age".to_string(),
            escape_age_percents(statement, &tokens),
            Vec::new(),
        ));
    }
    if shape.unsupported_call && shape.placeholders > 0 {
        return Err(PlaceholderError::Issue(
            PlaceholderIssue::UnsupportedAgeCall,
        ));
    }

    let mut out = String::with_capacity(statement.len());
    let mut copied = 0usize;
    let mut bound: Vec<(String, bool)> = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::PositionalParam => {
                return Err(PlaceholderError::Issue(PlaceholderIssue::Positional(
                    token.text(statement).to_string(),
                )));
            }
            TokenKind::NamedParam => {
                let name_start = token.span.start as usize + 1;
                let name = &statement[name_start..token.span.end as usize];
                if !pg_params::is_parameter_name(name) {
                    return Err(PlaceholderError::Issue(PlaceholderIssue::InvalidName(
                        name.to_string(),
                    )));
                }
                if !is_bound(name).map_err(PlaceholderError::Lookup)? {
                    return Err(PlaceholderError::Issue(PlaceholderIssue::Missing(
                        name.to_string(),
                    )));
                }
                let force_json = pg_params::placeholder_forces_json(&tokens, index, statement);
                push_escaped_percent(&statement[copied..token.span.start as usize], &mut out);
                out.push_str("%s");
                copied = token.span.end as usize;
                bound.push((name.to_string(), force_json));
            }
            _ => {}
        }
    }
    if bound.is_empty() {
        return Ok(("none".to_string(), statement.to_string(), Vec::new()));
    }
    push_escaped_percent(&statement[copied..], &mut out);
    Ok(("named".to_string(), out, bound))
}

/// Converts a core refusal into the Python exception the bridge raises.
fn issue_to_py_err(issue: PlaceholderIssue, engine: &str) -> PyErr {
    bridge_net_err_to_py(issue.net_error(), engine)
}

/// Lexes `statement` and returns the first unterminated construct, if any.
fn unterminated_issue(
    statement: &str,
    standard_conforming_strings: bool,
) -> Option<PlaceholderIssue> {
    let tokens: Vec<Token> = Lexer::new(
        statement,
        DialectConfig::sql_postgres(standard_conforming_strings),
    )
    .non_trivia()
    .collect();
    first_error(&tokens)
}

/// Rewrites PostgreSQL placeholders and reports AGE calls and bound names.
///
/// ``mode`` is ``"none"`` when no placeholder binds, ``"age"`` for an Apache AGE
/// statement whose single outer ``%s`` carries the parameter map, and
/// ``"named"`` for ``$name`` placeholders rewritten to ``%s``. The returned bound
/// list holds ``(name, force_json)`` in placeholder order, where ``force_json``
/// says the placeholder is cast to ``json`` or ``jsonb``. Literal, quoted,
/// dollar-quoted, and commented text is never rewritten. An unterminated token
/// raises ``VoyagerError`` with ``UNTERMINATED_QUERY_TEXT``, and a positional
/// ``$1``, an invalid name, or a referenced name missing from ``param_names``
/// raises ``VoyagerError`` with ``INVALID_INPUT``, exactly like the native driver;
/// validation runs even when ``param_names`` is empty. ``engine`` labels
/// ``context["engine"]`` on the raised error (``"age"`` on an Apache AGE session).
#[pyfunction]
#[pyo3(signature = (statement, param_names, standard_conforming_strings = true, engine = "postgres"))]
fn rewrite_pg_placeholders(
    statement: &str,
    param_names: &Bound<'_, PyAny>,
    standard_conforming_strings: bool,
    engine: &str,
) -> PyResult<RewrittenPlaceholders> {
    match rewrite_pg_placeholders_core(statement, standard_conforming_strings, |name| {
        param_names.contains(name)
    }) {
        Ok(result) => Ok(result),
        Err(PlaceholderError::Issue(issue)) => Err(issue_to_py_err(issue, engine)),
        Err(PlaceholderError::Lookup(err)) => Err(err),
    }
}

/// Raises the native unterminated-query-text error for `statement`, if it has one.
///
/// The psycopg2 read-only guard calls this before its multi-statement check so an
/// input it cannot classify reports ``UNTERMINATED_QUERY_TEXT`` instead of a
/// misleading read-only violation. The exception class, code, and message are
/// the native driver's.
#[pyfunction]
#[pyo3(signature = (statement, standard_conforming_strings = true, engine = "postgres"))]
fn ensure_pg_statement_terminated(
    statement: &str,
    standard_conforming_strings: bool,
    engine: &str,
) -> PyResult<()> {
    match unterminated_issue(statement, standard_conforming_strings) {
        Some(issue) => Err(issue_to_py_err(issue, engine)),
        None => Ok(()),
    }
}

/// Returns whether a PostgreSQL statement contains more than one command.
///
/// Semicolons inside strings, quoted identifiers, dollar quotes, and comments do
/// not count. Unterminated input fails closed with ``true``; call
/// :func:`ensure_pg_statement_terminated` first to report the real reason.
#[pyfunction]
#[pyo3(signature = (statement, standard_conforming_strings = true))]
fn pg_has_multiple_statements(statement: &str, standard_conforming_strings: bool) -> bool {
    let mut code_statements = 0usize;
    for segment in split_statements(
        statement,
        DialectConfig::sql_postgres(standard_conforming_strings),
    ) {
        if segment.has_error {
            return true;
        }
        if segment.has_code {
            code_statements += 1;
            if code_statements > 1 {
                return true;
            }
        }
    }
    false
}

/// Statement properties the DuckDB bridge routes on, from one lexical pass.
///
/// ``param_spans`` holds ``(start, end, param_start, param_end, name, kind)``
/// character offsets. ``kind`` is ``"plain"`` for an ordinary ``$name`` or
/// ``$1`` token, or ``"any"``/``"all"`` for a whole ``= ANY($name)`` or
/// ``<> ALL($name)`` membership expression. For a plain span all four offsets
/// delimit the placeholder; a membership span starts at the whitespace before
/// the operator so the bridge can splice the replacement like the old regular
/// expression did, while ``param_start``/``param_end`` still delimit the
/// placeholder itself.
#[pyclass(name = "DuckDbStatementInfo", frozen, from_py_object)]
#[derive(Clone, Debug)]
pub struct PyDuckDbStatementInfo {
    /// Whether the statement contains more than one top-level command.
    #[pyo3(get)]
    has_multiple_statements: bool,
    /// Whether the statement uses DuckPGQ property-graph constructs.
    #[pyo3(get)]
    needs_duckpgq: bool,
    /// Whether the statement creates or drops a property graph.
    #[pyo3(get)]
    property_graph_ddl: bool,
    /// Whether the statement contains a ``GRAPH_TABLE`` clause.
    #[pyo3(get)]
    has_graph_table: bool,
    /// Whether the statement needs a registered DuckDB relation or multi-statement execution.
    #[pyo3(get)]
    needs_relation: bool,
    /// Whether the statement is a read that can be replayed safely.
    #[pyo3(get)]
    is_replayable_read: bool,
    /// Names of parameters that must be bound as JSON text.
    #[pyo3(get)]
    json_param_names: Vec<String>,
    /// Placeholder spans as ``(start, end, param_start, param_end, name, kind)`` offsets.
    #[pyo3(get)]
    param_spans: Vec<(usize, usize, usize, usize, String, String)>,
}

/// A placeholder span found in a DuckDB statement, in byte offsets.
#[derive(Clone, Debug)]
struct DuckDbParamSpan {
    start: usize,
    end: usize,
    param_start: usize,
    param_end: usize,
    name: String,
    kind: &'static str,
}

fn ident_is(token: Token, statement: &str, keyword: &str) -> bool {
    token.kind == TokenKind::Ident && token.text(statement).eq_ignore_ascii_case(keyword)
}

fn is_read_start(token: Token, statement: &str) -> bool {
    [
        "SELECT",
        "WITH",
        "VALUES",
        "SHOW",
        "DESCRIBE",
        "SUMMARIZE",
        "PRAGMA",
        "EXPLAIN",
    ]
    .iter()
    .any(|keyword| ident_is(token, statement, keyword))
}

fn is_dml_start(token: Token, statement: &str) -> bool {
    ["INSERT", "UPDATE", "DELETE", "MERGE"]
        .iter()
        .any(|keyword| ident_is(token, statement, keyword))
}

/// Returns the parameter name carried by ``token`` without the leading ``$``.
fn parameter_name(token: Token, statement: &str) -> &str {
    let text = token.text(statement);
    let name = text.strip_prefix('$').unwrap_or(text);
    match name
        .strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
    {
        Some(unquoted) => unquoted,
        None => name,
    }
}

/// Returns whether the token immediately before ``index`` ends in a comparison byte.
///
/// The removed membership rewrite used ``(?<![<>=!])`` before the operator, so
/// ``>= ANY($ids)`` and friends must keep their binding semantics.
fn preceded_by_comparison(tokens: &[Token], index: usize, statement: &str) -> bool {
    let Some(previous) = index.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    previous
        .text(statement)
        .as_bytes()
        .last()
        .is_some_and(|byte| matches!(byte, b'<' | b'>' | b'=' | b'!'))
}

/// Collects ``SKIP``/``OFFSET``/``LIMIT $name`` bindings from non-trivia tokens.
fn collect_pagination_names(tokens: &[Token], statement: &str, names: &mut BTreeSet<String>) {
    for (index, token) in tokens.iter().enumerate() {
        if token.kind != TokenKind::Ident {
            continue;
        }
        let text = token.text(statement);
        if !["SKIP", "OFFSET", "LIMIT"]
            .iter()
            .any(|keyword| text.eq_ignore_ascii_case(keyword))
        {
            continue;
        }
        let Some(next) = tokens.get(index + 1) else {
            continue;
        };
        if next.kind == TokenKind::NamedParam {
            names.insert(parameter_name(*next, statement).to_string());
        }
    }
}

/// Maps a Python dialect name onto the lexical preset used for pagination scanning.
///
/// Unknown names fall back to the openCypher preset so a caller cannot silently
/// skip validation.
fn pagination_dialect(name: &str) -> DialectConfig {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return DialectConfig::CYPHER_NEO4J;
    }
    match lower.as_str() {
        "age" | "apache_age" | "postgres_age" | "postgres-age" => {
            return DialectConfig::SQL_POSTGRES;
        }
        "duckdb" | "duck_pgq" | "duckpgq" => return DialectConfig::SQL_DUCKDB,
        "falkordb" => return DialectConfig::CYPHER_FALKORDB,
        "memgraph" => return DialectConfig::CYPHER_MEMGRAPH,
        "gql" | "iso_gql" => return DialectConfig::ISO_GQL,
        "cypher" | "neo4j" | "relate" => return DialectConfig::CYPHER_NEO4J,
        "postgres" | "postgresql" | "sql" | "pgq" | "sql_pgq" | "sql-postgres" => {
            return DialectConfig::SQL_POSTGRES;
        }
        _ => {}
    }
    if lower.contains("age") {
        DialectConfig::SQL_POSTGRES
    } else if lower.contains("duck") {
        DialectConfig::SQL_DUCKDB
    } else if lower.contains("falkor") {
        DialectConfig::CYPHER_FALKORDB
    } else if lower.contains("memgraph") {
        DialectConfig::CYPHER_MEMGRAPH
    } else if lower.contains("gql") {
        DialectConfig::ISO_GQL
    } else if lower.contains("sql") || lower.contains("pgq") || lower.contains("postgres") {
        DialectConfig::SQL_POSTGRES
    } else {
        DialectConfig::CYPHER_NEO4J
    }
}

/// Converts sorted byte offsets to Python string (code point) offsets in one pass.
struct CharCursor<'a> {
    source: &'a str,
    byte: usize,
    character: usize,
}

impl<'a> CharCursor<'a> {
    fn new(source: &'a str) -> Self {
        Self {
            source,
            byte: 0,
            character: 0,
        }
    }

    fn at(&mut self, byte: usize) -> usize {
        while self.byte < byte {
            let Some(ch) = self.source[self.byte..].chars().next() else {
                break;
            };
            self.byte += ch.len_utf8();
            self.character += 1;
        }
        self.character
    }
}

/// Analyses a DuckDB statement in one lexical pass.
fn analyze_duckdb_statement(statement: &str) -> Result<PyDuckDbStatementInfo, PlaceholderIssue> {
    let tokens: Vec<Token> = Lexer::new(statement, DialectConfig::SQL_DUCKDB)
        .non_trivia()
        .collect();
    if let Some((kind, offset)) = pg_params::first_lexical_error(&tokens) {
        return Err(PlaceholderIssue::Unterminated(kind, offset));
    }

    let first = tokens.first().copied();
    let read_start = first.is_some_and(|token| is_read_start(token, statement));
    let dml_start = first.is_some_and(|token| is_dml_start(token, statement));

    let mut has_graph_table = false;
    let mut property_graph = false;
    let mut property_graph_ddl = false;
    let mut relation_keyword = false;
    let mut dml_anywhere = false;
    let mut returning = false;
    let mut volatile_read = false;
    let mut json_names = BTreeSet::new();
    let mut spans: Vec<DuckDbParamSpan> = Vec::new();
    let mut statement_count = 0usize;
    let mut current_has_code = false;

    for (index, token) in tokens.iter().enumerate() {
        match token.kind {
            TokenKind::Semicolon => {
                if current_has_code {
                    statement_count += 1;
                    current_has_code = false;
                }
                continue;
            }
            _ => current_has_code = true,
        }

        if ident_is(*token, statement, "GRAPH_TABLE") {
            has_graph_table = true;
            relation_keyword = true;
        } else if ident_is(*token, statement, "PROPERTY")
            && tokens
                .get(index + 1)
                .is_some_and(|next| ident_is(*next, statement, "GRAPH"))
        {
            property_graph = true;
            relation_keyword = true;
            let starts_with_verb = index == 1
                && ["CREATE", "ALTER", "DROP"]
                    .iter()
                    .any(|keyword| ident_is(tokens[0], statement, keyword));
            let starts_with_create_or_replace = index == 3
                && ident_is(tokens[0], statement, "CREATE")
                && ident_is(tokens[1], statement, "OR")
                && ident_is(tokens[2], statement, "REPLACE");
            if starts_with_verb || starts_with_create_or_replace {
                property_graph_ddl = true;
            }
        } else if ["INTERVAL", "TIMETZ", "UNION", "JSON"]
            .iter()
            .any(|keyword| ident_is(*token, statement, keyword))
        {
            relation_keyword = true;
        } else if ["INSERT", "UPDATE", "DELETE", "MERGE"]
            .iter()
            .any(|keyword| ident_is(*token, statement, keyword))
        {
            dml_anywhere = true;
        } else if ident_is(*token, statement, "RETURNING") {
            returning = true;
        } else if [
            "nextval",
            "currval",
            "lastval",
            "random",
            "gen_random_uuid",
            "uuid",
        ]
        .iter()
        .any(|keyword| ident_is(*token, statement, keyword))
            && tokens
                .get(index + 1)
                .is_some_and(|next| next.kind == TokenKind::LParen)
        {
            volatile_read = true;
        }

        if token.kind == TokenKind::NamedParam {
            let name = parameter_name(*token, statement);
            if tokens.get(index + 1).map(|next| next.kind) == Some(TokenKind::ColonColon)
                && tokens
                    .get(index + 2)
                    .is_some_and(|next| ident_is(*next, statement, "JSON"))
            {
                json_names.insert(name.to_string());
            }
            if index >= 2
                && tokens[index - 1].kind == TokenKind::LParen
                && ident_is(tokens[index - 2], statement, "CAST")
                && tokens
                    .get(index + 1)
                    .is_some_and(|next| ident_is(*next, statement, "AS"))
                && tokens
                    .get(index + 2)
                    .is_some_and(|next| ident_is(*next, statement, "JSON"))
                && tokens.get(index + 3).map(|next| next.kind) == Some(TokenKind::RParen)
            {
                json_names.insert(name.to_string());
            }
        }

        let membership = if index >= 3
            && tokens[index - 1].kind == TokenKind::LParen
            && tokens.get(index + 1).map(|next| next.kind) == Some(TokenKind::RParen)
        {
            let function = tokens[index - 2];
            let operator = tokens[index - 3];
            if ident_is(function, statement, "ANY")
                && operator.kind == TokenKind::Eq
                && !preceded_by_comparison(&tokens, index - 3, statement)
            {
                Some("any")
            } else if ident_is(function, statement, "ALL")
                && operator.kind == TokenKind::LtGt
                && !preceded_by_comparison(&tokens, index - 3, statement)
            {
                Some("all")
            } else {
                None
            }
        } else {
            None
        };

        match token.kind {
            TokenKind::NamedParam | TokenKind::PositionalParam => {
                let param_start = token.span.start as usize;
                let param_end = token.span.end as usize;
                let name = parameter_name(*token, statement).to_string();
                if let Some(kind) = membership {
                    let start = index
                        .checked_sub(4)
                        .and_then(|i| tokens.get(i))
                        .map_or(param_start, |previous| previous.span.end as usize);
                    spans.push(DuckDbParamSpan {
                        start,
                        end: tokens[index + 1].span.end as usize,
                        param_start,
                        param_end,
                        name,
                        kind,
                    });
                } else {
                    spans.push(DuckDbParamSpan {
                        start: param_start,
                        end: param_end,
                        param_start,
                        param_end,
                        name,
                        kind: "plain",
                    });
                }
            }
            _ => {}
        }
    }
    if current_has_code {
        statement_count += 1;
    }
    let has_multiple_statements = statement_count > 1;
    if has_multiple_statements {
        property_graph_ddl = false;
    }

    let mut cursor = CharCursor::new(statement);
    let param_spans = spans
        .into_iter()
        .map(|span| {
            let start = cursor.at(span.start);
            let param_start = cursor.at(span.param_start);
            let param_end = cursor.at(span.param_end);
            let end = cursor.at(span.end);
            (
                start,
                end,
                param_start,
                param_end,
                span.name,
                span.kind.to_string(),
            )
        })
        .collect();

    let needs_relation = has_multiple_statements
        || relation_keyword
        || (dml_anywhere && returning)
        || (!read_start && !dml_start);

    Ok(PyDuckDbStatementInfo {
        has_multiple_statements,
        needs_duckpgq: has_graph_table || property_graph,
        property_graph_ddl,
        has_graph_table,
        needs_relation,
        is_replayable_read: read_start && !dml_anywhere && !returning && !volatile_read,
        json_param_names: json_names.into_iter().collect(),
        param_spans,
    })
}

/// Analyses a DuckDB statement for routing, JSON casts, and placeholder spans.
///
/// One non-trivia lexical pass over ``SQL_DUCKDB`` supplies every field. Text
/// inside single-quoted and dollar-quoted strings, quoted identifiers, and
/// comments is never classified as a keyword or placeholder. An unterminated
/// token raises ``VoyagerError`` with ``UNTERMINATED_QUERY_TEXT`` before the
/// statement is sent.
#[pyfunction]
fn duckdb_analyze_statement(statement: &str) -> PyResult<PyDuckDbStatementInfo> {
    analyze_duckdb_statement(statement).map_err(|issue| issue_to_py_err(issue, "duckdb"))
}

/// Returns whether a DuckDB statement contains more than one command.
///
/// Semicolons inside strings, quoted identifiers, dollar quotes, and comments do
/// not count. Unterminated input fails closed with ``true``.
#[pyfunction]
fn duckdb_has_multiple_statements(statement: &str) -> bool {
    let mut code_statements = 0usize;
    for segment in split_statements(statement, DialectConfig::SQL_DUCKDB) {
        if segment.has_error {
            return true;
        }
        if segment.has_code {
            code_statements += 1;
            if code_statements > 1 {
                return true;
            }
        }
    }
    false
}

/// Returns parameter names bound to ``SKIP``, ``OFFSET``, or ``LIMIT``.
///
/// The scan is dialect-aware, so a keyword inside a string literal, quoted
/// identifier, or comment is ignored. A supported (bare, ``"cypher"``, or
/// ``ag_catalog.``-qualified) ``cypher(...)`` call is an Apache AGE statement
/// whenever its shape appears, whatever dialect name the caller passed, so its
/// dollar-quoted body is scanned with the Apache AGE Cypher preset. A call
/// qualified by another schema is not treated as Apache AGE (the placeholder
/// rewrite refuses it when it carries placeholders). Names are deduplicated
/// and sorted.
#[pyfunction]
#[pyo3(signature = (statement, dialect = "sql_postgres"))]
fn find_pagination_parameters(statement: &str, dialect: &str) -> Vec<String> {
    let config = pagination_dialect(dialect);
    let tokens: Vec<Token> = Lexer::new(statement, config).non_trivia().collect();
    let mut names = BTreeSet::new();
    collect_pagination_names(&tokens, statement, &mut names);

    let mut bodies = pg_params::age_cypher_bodies(statement, &tokens);
    if bodies.is_empty()
        && !config.dollar_quotes
        && pg_params::age_call_shape(&tokens, statement).age_call
    {
        // The chosen preset does not treat `$$...$$` as a string (for example
        // openCypher), so re-scan with the SQL preset before deciding the body
        // has nothing to validate. A wrong dialect name must not hide it.
        let sql_tokens: Vec<Token> = Lexer::new(statement, DialectConfig::SQL_POSTGRES)
            .non_trivia()
            .collect();
        bodies = pg_params::age_cypher_bodies(statement, &sql_tokens);
    }
    for body in bodies {
        let body_tokens: Vec<Token> = Lexer::new(body, DialectConfig::CYPHER_AGE_BODY)
            .non_trivia()
            .collect();
        collect_pagination_names(&body_tokens, body, &mut names);
    }
    names.into_iter().collect()
}

/// Raises the native missing-parameter error for a `$name` referenced inside an
/// Apache AGE `cypher(...)` body.
///
/// The bridge's placeholder rewrite leaves the agtype map to AGE, so a name that
/// is absent from the map would be sent as an incomplete map instead of being
/// refused. Direct psycopg callers need the same coded `INVALID_INPUT` refusal
/// the bridge raises for a missing SQL/PGQ placeholder. Only `$$` and `$tag$`
/// dollar-quoted bodies are checked; a single-quoted body is not. Names inside
/// string literals, quoted identifiers, and comments are not parameters.
#[pyfunction]
#[pyo3(signature = (statement, param_names, standard_conforming_strings = true, engine = "age"))]
fn ensure_age_parameters_bound(
    statement: &str,
    param_names: &Bound<'_, PyAny>,
    standard_conforming_strings: bool,
    engine: &str,
) -> PyResult<()> {
    // A body cannot reference a name without a `$`; skip both lexer passes on
    // the common no-parameter path.
    if !statement.contains('$') {
        return Ok(());
    }
    let tokens: Vec<Token> = Lexer::new(
        statement,
        DialectConfig::sql_postgres_age(standard_conforming_strings),
    )
    .non_trivia()
    .collect();
    let problem = pg_params::first_age_body_placeholder_problem(&tokens, statement, |name| {
        param_names.contains(name)
    });
    match problem {
        Ok(Some(problem)) => Err(issue_to_py_err(problem.into(), engine)),
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    }
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<PyDuckDbStatementInfo>()?;
    module.add_function(wrap_pyfunction!(rewrite_pg_placeholders, module)?)?;
    module.add_function(wrap_pyfunction!(ensure_pg_statement_terminated, module)?)?;
    module.add_function(wrap_pyfunction!(pg_has_multiple_statements, module)?)?;
    module.add_function(wrap_pyfunction!(duckdb_analyze_statement, module)?)?;
    module.add_function(wrap_pyfunction!(duckdb_has_multiple_statements, module)?)?;
    module.add_function(wrap_pyfunction!(find_pagination_parameters, module)?)?;
    module.add_function(wrap_pyfunction!(ensure_age_parameters_bound, module)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use core::convert::Infallible;
    use std::collections::HashSet;

    use super::*;

    fn bound_set(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    fn rewrite(statement: &str, bound: &HashSet<String>) -> RewrittenPlaceholders {
        rewrite_pg_placeholders_core(statement, true, |name| {
            Ok::<bool, Infallible>(bound.contains(name))
        })
        .expect("rewrite should succeed")
    }

    fn rewrite_err(statement: &str, bound: &HashSet<String>) -> PlaceholderIssue {
        match rewrite_pg_placeholders_core(statement, true, |name| {
            Ok::<bool, Infallible>(bound.contains(name))
        })
        .expect_err("rewrite should fail")
        {
            PlaceholderError::Issue(issue) => issue,
            PlaceholderError::Lookup(never) => match never {},
        }
    }

    fn message(issue: &PlaceholderIssue) -> String {
        issue.net_error().to_string()
    }

    #[test]
    fn leaves_single_quoted_literals_doubled_quotes_and_escape_strings() {
        let names = bound_set(&["x"]);
        let (mode, sql, bound) = rewrite("SELECT '$x' AS s, $x::int AS v", &names);
        assert_eq!(mode, "named");
        assert_eq!(sql, "SELECT '$x' AS s, %s::int AS v");
        assert_eq!(bound, vec![("x".to_string(), false)]);

        let (_, sql, _) = rewrite("SELECT 'it''s $x' AS s, $x::int AS v", &names);
        assert_eq!(sql, "SELECT 'it''s $x' AS s, %s::int AS v");

        let (_, sql, _) = rewrite(r"SELECT E'it\'s $x' AS s, $x::int AS v", &names);
        assert_eq!(sql, r"SELECT E'it\'s $x' AS s, %s::int AS v");

        let (_, sql, _) = rewrite(r"SELECT U&'$x' AS s, $x::int AS v", &names);
        assert_eq!(sql, r"SELECT U&'$x' AS s, %s::int AS v");
    }

    #[test]
    fn leaves_dollar_quoted_strings_untouched() {
        let names = bound_set(&["x"]);
        for statement in [
            "SELECT $$ $x $$ AS s, $x::int AS v",
            "SELECT $t$ $x $t$ AS s, $x::int AS v",
            "SELECT $a$ $b$ $x $b$ $a$ AS s, $x::int AS v",
            "SELECT $é$ $x $é$ AS s, $x::int AS v",
        ] {
            let (_, sql, _) = rewrite(statement, &names);
            assert_eq!(sql, statement.replace("$x::int", "%s::int"));
        }
    }

    #[test]
    fn leaves_quoted_identifiers_comments_and_identifier_dollars_untouched() {
        let names = bound_set(&["x", "y"]);
        let (_, sql, _) = rewrite(r#"SELECT $x::int AS "$x""#, &names);
        assert_eq!(sql, r#"SELECT %s::int AS "$x""#);

        let (_, sql, _) = rewrite(r#"SELECT $x::int AS "a""$x""#, &names);
        assert_eq!(sql, r#"SELECT %s::int AS "a""$x""#);

        let (_, sql, bound) = rewrite("SELECT 1 AS x$y, $x::int AS v", &names);
        assert_eq!(sql, "SELECT 1 AS x$y, %s::int AS v");
        assert_eq!(bound, vec![("x".to_string(), false)]);

        let (_, sql, bound) = rewrite("SELECT $x::int AS v -- $x", &names);
        assert_eq!(sql, "SELECT %s::int AS v -- $x");
        assert_eq!(bound, vec![("x".to_string(), false)]);

        let (_, sql, bound) = rewrite("SELECT /* a /* $x */ $x */ $x::int AS v", &names);
        assert_eq!(sql, "SELECT /* a /* $x */ $x */ %s::int AS v");
        assert_eq!(bound, vec![("x".to_string(), false)]);
    }

    #[test]
    fn escapes_percent_before_json_cast_detection() {
        let names = bound_set(&["v", "x"]);
        let (_, sql, bound) = rewrite("SELECT 5 % 2 AS m, $v::jsonb AS j", &names);
        assert_eq!(sql, "SELECT 5 %% 2 AS m, %s::jsonb AS j");
        assert_eq!(bound, vec![("v".to_string(), true)]);

        let (_, _, bound) = rewrite("SELECT $v :: pg_catalog.json AS j", &names);
        assert_eq!(bound, vec![("v".to_string(), true)]);

        let (_, sql, bound) = rewrite("SELECT '$x::JSON' AS s, $x AS v", &names);
        assert_eq!(sql, "SELECT '$x::JSON' AS s, %s AS v");
        assert_eq!(bound, vec![("x".to_string(), false)]);
    }

    #[test]
    fn json_cast_detection_skips_comments_between_tokens() {
        let names = bound_set(&["v"]);
        for statement in [
            "SELECT $v /* c */ :: jsonb AS j",
            "SELECT $v -- c\n :: json AS j",
            "SELECT $v:: /* c */ jsonb AS j",
        ] {
            let (_, _, bound) = rewrite(statement, &names);
            assert_eq!(bound, vec![("v".to_string(), true)], "{statement}");
        }
    }

    #[test]
    fn json_cast_detection_ignores_function_call_parentheses() {
        let names = bound_set(&["a", "c", "l", "r", "n"]);
        let (_, _, bound) = rewrite(
            "SELECT array_to_json($a)::jsonb, coalesce($c)::jsonb, lower($l)::jsonb, \
             ROW($r)::jsonb, f(($n))::jsonb",
            &names,
        );
        assert_eq!(
            bound,
            vec![
                ("a".to_string(), false),
                ("c".to_string(), false),
                ("l".to_string(), false),
                ("r".to_string(), false),
                ("n".to_string(), false),
            ]
        );
    }

    #[test]
    fn keeps_literal_cypher_text_on_plain_postgres() {
        let names = bound_set(&["x"]);
        let (mode, sql, bound) = rewrite("SELECT 'cypher(' AS s, $x::int AS v", &names);
        assert_eq!(mode, "named");
        assert_eq!(sql, "SELECT 'cypher(' AS s, %s::int AS v");
        assert_eq!(bound, vec![("x".to_string(), false)]);
    }

    #[test]
    fn escapes_percent_inside_age_calls() {
        let names = bound_set(&["__v0"]);
        let statement = "SELECT * FROM cypher('g', $$ MATCH (p) WHERE p.age % $__v0 AND p.fmt = '%s' RETURN p $$, %s) AS (v agtype)";
        let (mode, sql, bound) = rewrite(statement, &names);
        assert_eq!(mode, "age");
        assert!(sql.contains("p.age %% $__v0"));
        assert!(sql.contains("'%%s'"));
        assert!(sql.ends_with(", %s) AS (v agtype)"));
        assert!(bound.is_empty());
    }

    #[test]
    fn age_detection_ignores_quoted_and_commented_cypher_text() {
        let names = bound_set(&["x"]);
        for statement in [
            "SELECT 'cypher(' AS s, $x::int AS v",
            "SELECT -- cypher(\n $x::int AS v",
            "SELECT /* cypher( */ $x::int AS v",
        ] {
            let (mode, _, _) = rewrite(statement, &names);
            assert_eq!(mode, "named");
        }
    }

    #[test]
    fn age_detection_accepts_cypher_and_quoted_ag_catalog_cypher_only() {
        let names = bound_set(&["x"]);
        for statement in [
            "SELECT * FROM cypher('g', $$ RETURN $x $$, %s) AS (v agtype)",
            "SELECT * FROM ag_catalog.cypher('g', $$ RETURN $x $$, %s) AS (v agtype)",
            "SELECT * FROM AG_CATALOG.cypher('g', $$ RETURN $x $$, %s) AS (v agtype)",
            "SELECT * FROM \"ag_catalog\".cypher('g', $$ RETURN $x $$, %s) AS (v agtype)",
            "SELECT * FROM u&\"ag_catalog\".cypher('g', $$ RETURN $x $$, %s) AS (v agtype)",
            "SELECT * FROM \"cypher\"('g', $$ RETURN $x $$, %s) AS (v agtype)",
        ] {
            let (mode, _, _) = rewrite(statement, &names);
            assert_eq!(mode, "age", "{statement}");
        }
        for statement in [
            "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"other_schema\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"AG_CATALOG\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
        ] {
            let refused = message(&rewrite_err(statement, &names));
            assert!(
                refused.contains("Invalid parameter name: the statement calls cypher(...) through a schema other than ag_catalog"),
                "{statement}: {refused}"
            );
        }
        // Without an outer `%s` there is nothing to leave unbound, so the
        // statement falls through to the normal named-placeholder path.
        let (mode, _, _) = rewrite(
            "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$) AS (v agtype)",
            &names,
        );
        assert_eq!(mode, "none");
    }

    #[test]
    fn age_statements_validate_placeholders_outside_the_cypher_body() {
        let names = bound_set(&["x"]);
        let age = "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)";

        let missing = message(&rewrite_err(&format!("{age} WHERE $missing = 1"), &names));
        assert!(
            missing.contains("Invalid parameter name: the statement references $missing"),
            "{missing}"
        );

        let outside = message(&rewrite_err(&format!("{age} WHERE $x = 1"), &names));
        assert!(
            outside.contains("outside its dollar-quoted cypher(...) body"),
            "{outside}"
        );

        let positional = message(&rewrite_err(&format!("{age} WHERE $1 = 1"), &names));
        assert!(
            positional.contains(
                "Invalid parameter name: the statement references the positional placeholder $1"
            ),
            "{positional}"
        );

        // A `$x` inside the dollar-quoted Cypher body is agtype text, not a
        // placeholder, so the same statement binds its AGE map normally.
        let (mode, _, bound) = rewrite(&age.replace("RETURN 1", "RETURN $x"), &names);
        assert_eq!(mode, "age");
        assert!(bound.is_empty());
    }

    #[test]
    fn leaf_dollar_quoting_does_not_split_non_ascii_tags() {
        let names = bound_set(&["x"]);
        let (_, sql, _) = rewrite("SELECT $é$ a;b $é$ AS s, $x::int AS v", &names);
        assert_eq!(sql, "SELECT $é$ a;b $é$ AS s, %s::int AS v");
    }

    #[test]
    fn rejects_positional_missing_and_unterminated_input() {
        let names = bound_set(&["x"]);
        let positional = message(&rewrite_err("SELECT $1::int AS v", &names));
        assert!(
            positional.contains(
                "Invalid parameter name: the statement references the positional placeholder $1"
            ),
            "{positional}"
        );

        let missing = message(&rewrite_err(
            "SELECT $missing::int AS v, $x::int AS w",
            &names,
        ));
        assert!(
            missing.contains("Invalid parameter name: the statement references $missing"),
            "{missing}"
        );

        let invalid = message(&rewrite_err("SELECT $€::int AS v", &bound_set(&["€"])));
        assert!(
            invalid.contains("Invalid parameter name: invalid parameter name"),
            "{invalid}"
        );

        let unterminated = message(&rewrite_err("SELECT 'x", &names));
        assert!(
            unterminated.contains("Unterminated query text: unterminated string literal"),
            "{unterminated}"
        );
        assert!(unterminated.contains("byte offset 7"), "{unterminated}");

        let dollar = message(&rewrite_err("SELECT $tag$ x", &names));
        assert!(
            dollar.contains("unterminated dollar-quoted string"),
            "{dollar}"
        );

        let comment = message(&rewrite_err("SELECT /* x", &names));
        assert!(comment.contains("unterminated block comment"), "{comment}");

        let age = message(&rewrite_err("SELECT cypher('g', $$ x $$, %s), 'x", &names));
        assert!(age.contains("unterminated string literal"), "{age}");

        // Unterminated text wins over a missing placeholder or an AGE
        // placeholder outside the Cypher body on both lanes.
        let combined = message(&rewrite_err("SELECT $missing::int AS v, 'x", &names));
        assert!(
            combined.contains("Unterminated query text: unterminated string literal"),
            "{combined}"
        );
        assert!(combined.contains("byte offset 27"), "{combined}");
        assert!(!combined.contains("Invalid parameter name"), "{combined}");

        let age_combined = message(&rewrite_err(
            "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) WHERE $missing = 1 AND 'x",
            &names,
        ));
        assert!(
            age_combined.contains("Unterminated query text: unterminated string literal"),
            "{age_combined}"
        );
        assert!(
            !age_combined.contains("Invalid parameter name"),
            "{age_combined}"
        );
    }

    #[test]
    fn validates_even_when_the_parameter_map_is_empty() {
        let empty = HashSet::new();
        let unterminated = message(&rewrite_err("SELECT 'x", &empty));
        assert!(
            unterminated.contains("Unterminated query text: unterminated string literal"),
            "{unterminated}"
        );
        let missing = message(&rewrite_err("SELECT $x::int AS v", &empty));
        assert!(
            missing.contains("Invalid parameter name: the statement references $x"),
            "{missing}"
        );
        let (mode, sql, bound) = rewrite("SELECT 1 AS v", &empty);
        assert_eq!(mode, "none");
        assert_eq!(sql, "SELECT 1 AS v");
        assert!(bound.is_empty());
    }

    #[test]
    fn returns_the_original_statement_when_nothing_binds() {
        let names = bound_set(&["unrelated"]);
        let (mode, sql, bound) = rewrite("SELECT '$x' AS s", &names);
        assert_eq!(mode, "none");
        assert_eq!(sql, "SELECT '$x' AS s");
        assert!(bound.is_empty());
    }

    #[test]
    fn detects_multiple_statements_lexically() {
        let single = [
            "SELECT 1",
            "SELECT ';' AS s",
            "SELECT $$a; b$$ AS s",
            "SELECT $é$ a;b $é$ AS s",
            "SELECT 1 /* outer /* inner ; */ still outer ; */",
            "SELECT 1 -- ;",
            "SELECT 1;",
            "SELECT 1; -- trailing comment",
            "SELECT namee FROM t WHERE name = 'x; y'",
            "SELECT 1 -- x\rSELECT 2",
        ];
        for statement in single {
            assert!(!pg_has_multiple_statements(statement, true), "{statement}");
        }
        let multiple = [
            "SELECT 1; SELECT 2",
            "COMMIT; INSERT INTO t VALUES (1)",
            r"SELECT '\'; INSERT INTO t VALUES (1); --'",
            r"SELECT E'\''; INSERT INTO t VALUES (1); --'",
            "SELECT $tag$a; b$tag$; SELECT 2",
            "SELECT 1; -- x\rCOMMIT; INSERT INTO t VALUES (1)",
            "SELECT 1 AS x$$; SELECT 2",
        ];
        for statement in multiple {
            assert!(pg_has_multiple_statements(statement, true), "{statement}");
        }
        assert!(!pg_has_multiple_statements(
            r"SELECT '\'; INSERT INTO t VALUES (1); --'",
            false
        ));
    }

    #[test]
    fn duckdb_analysis_ignores_literals_comments_and_identifiers() {
        let literal_graph_table =
            analyze_duckdb_statement("SELECT 'GRAPH_TABLE $x' AS s, $x AS v").expect("analysis");
        assert!(!literal_graph_table.has_graph_table);
        assert!(!literal_graph_table.needs_duckpgq);
        assert!(!literal_graph_table.property_graph_ddl);
        assert!(!literal_graph_table.needs_relation);
        assert!(literal_graph_table.is_replayable_read);

        let graph_table = analyze_duckdb_statement(
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id = $x COLUMNS (n.id))",
        )
        .expect("analysis");
        assert!(graph_table.has_graph_table);
        assert!(graph_table.needs_duckpgq);
        assert!(graph_table.needs_relation);

        for statement in [
            "SELECT 'INTERVAL' AS s",
            "SELECT 1 AS \"UNION\"",
            "SELECT 1 -- GRAPH_TABLE",
            "SELECT 1 /* PROPERTY GRAPH */",
            "SELECT $$ GRAPH_TABLE $$ AS s",
        ] {
            let info = analyze_duckdb_statement(statement).expect("analysis");
            assert!(!info.needs_duckpgq, "{statement}");
            assert!(!info.needs_relation, "{statement}");
            assert!(!info.property_graph_ddl, "{statement}");
        }
    }

    #[test]
    fn duckdb_analysis_marks_property_graph_ddl() {
        for statement in [
            "CREATE PROPERTY GRAPH g VERTEX TABLES (t)",
            "DROP PROPERTY GRAPH IF EXISTS g",
            "ALTER PROPERTY GRAPH g ADD VERTEX TABLES (t)",
            "CREATE OR REPLACE PROPERTY GRAPH g VERTEX TABLES (t)",
            "create property graph g vertex tables (t)",
            "CREATE PROPERTY GRAPH g VERTEX TABLES (t);",
            "-- lead\nCREATE PROPERTY GRAPH g VERTEX TABLES (t) -- tail",
            "CREATE /* comment */ PROPERTY GRAPH g VERTEX TABLES (t)",
        ] {
            let info = analyze_duckdb_statement(statement).expect("analysis");
            assert!(info.property_graph_ddl, "{statement}");
            assert!(info.needs_duckpgq, "{statement}");
        }
        for statement in [
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) COLUMNS (n.id))",
            "CREATE TABLE t AS SELECT 'PROPERTY GRAPH' AS label",
            "SELECT 'CREATE PROPERTY GRAPH' AS label",
            "EXPLAIN CREATE PROPERTY GRAPH g VERTEX TABLES (t)",
            "EXPLAIN DROP PROPERTY GRAPH IF EXISTS g",
            "EXPLAIN ALTER PROPERTY GRAPH g ADD VERTEX TABLES (t)",
            "PREPARE p AS CREATE PROPERTY GRAPH g VERTEX TABLES (t)",
            "DROP PROPERTY GRAPH IF EXISTS g; SELECT 1",
            "SELECT 1; DROP PROPERTY GRAPH IF EXISTS g",
            "CREATE TABLE t AS SELECT property graph FROM zz_src",
            "CREATE PROPERTY GRAPHX g VERTEX TABLES (t)",
        ] {
            let info = analyze_duckdb_statement(statement).expect("analysis");
            assert!(!info.property_graph_ddl, "{statement}");
        }
    }

    #[test]
    fn duckdb_analysis_detects_json_casts_membership_and_routing() {
        let json = analyze_duckdb_statement(
            "SELECT '$x::JSON' AS s, $x::JSON AS v, CAST($y AS JSON) AS w",
        )
        .expect("analysis");
        assert_eq!(json.json_param_names, vec!["x", "y"]);

        let any = analyze_duckdb_statement(
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id = ANY($ids) COLUMNS (n.id))",
        )
        .expect("analysis");
        assert_eq!(any.param_spans.len(), 1);
        assert_eq!(any.param_spans[0].4, "ids");
        assert_eq!(any.param_spans[0].5, "any");

        let all = analyze_duckdb_statement(
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id <> ALL($ids) COLUMNS (n.id))",
        )
        .expect("analysis");
        assert_eq!(all.param_spans[0].5, "all");

        let comparison = analyze_duckdb_statement(
            "SELECT * FROM GRAPH_TABLE (g MATCH (n:p) WHERE n.id >= ANY($ids) COLUMNS (n.id))",
        )
        .expect("analysis");
        assert_eq!(comparison.param_spans[0].5, "plain");

        assert!(
            analyze_duckdb_statement("INSERT INTO t VALUES (1) RETURNING id")
                .expect("analysis")
                .needs_relation
        );
        assert!(
            !analyze_duckdb_statement("WITH x AS (SELECT 1) UPDATE t SET a = 1")
                .expect("analysis")
                .needs_relation
        );
        assert!(
            analyze_duckdb_statement("WITH x AS (SELECT 1) UPDATE t SET a = 1 RETURNING a")
                .expect("analysis")
                .needs_relation
        );
        assert!(
            !analyze_duckdb_statement("SELECT random() AS r")
                .expect("analysis")
                .is_replayable_read
        );
    }

    #[test]
    fn duckdb_param_spans_use_character_offsets() {
        let info = analyze_duckdb_statement("SELECT '$x' AS s, $x AS v").expect("analysis");
        assert_eq!(
            info.param_spans,
            vec![(18, 20, 18, 20, "x".to_string(), "plain".to_string())]
        );

        let unicode = analyze_duckdb_statement("SELECT 'é' AS s, $x AS v").expect("analysis");
        assert_eq!(unicode.param_spans[0].0, 17);
        assert_eq!(unicode.param_spans[0].1, 19);
    }

    #[test]
    fn duckdb_multiple_statement_detection_matches_lexical_rules() {
        for statement in [
            "SELECT 1",
            "SELECT ';' AS s",
            "SELECT $$a; b$$ AS s",
            "SELECT 1 -- a;b",
            "SELECT 1 /* ; */",
            "SELECT 1;",
            "SELECT 1; -- trailing comment",
            "SELECT 1 -- x\rSELECT 2",
        ] {
            assert!(!duckdb_has_multiple_statements(statement), "{statement}");
        }
        for statement in [
            "SELECT 1; SELECT 2",
            "COMMIT; INSERT INTO t VALUES (1)",
            "SELECT 'a\\' ; SELECT 2",
            "SELECT $tag$a; b$tag$; SELECT 2",
            "SELECT 1; -- x\rCOMMIT; INSERT INTO t VALUES (1)",
        ] {
            assert!(duckdb_has_multiple_statements(statement), "{statement}");
        }
        assert!(duckdb_has_multiple_statements("SELECT 'x"));
    }

    #[test]
    fn pagination_scanning_is_dialect_aware() {
        let cypher = |statement: &str| find_pagination_parameters(statement, "cypher");
        assert_eq!(
            cypher("MATCH (p) RETURN p.name SKIP $s LIMIT $l"),
            vec!["l".to_string(), "s".to_string()]
        );
        for statement in [
            "RETURN 'LIMIT $x' AS s, $x AS v",
            "RETURN $x AS `LIMIT $x`",
            "RETURN $x AS v // LIMIT $x",
            "RETURN $x AS v /* LIMIT $x */",
        ] {
            assert!(cypher(statement).is_empty(), "{statement}");
        }

        let sql = |statement: &str| find_pagination_parameters(statement, "sql_pgq");
        for statement in [
            "SELECT 'LIMIT $x' AS s, $x::text AS v",
            "SELECT $x AS \"LIMIT $x\"",
            "SELECT $x AS v -- LIMIT $x",
            "SELECT $x AS v /* LIMIT $x */",
            "SELECT $$ LIMIT $x $$ AS s",
        ] {
            assert!(sql(statement).is_empty(), "{statement}");
        }
        assert_eq!(
            sql("SELECT 1 LIMIT $l OFFSET $o"),
            vec!["l".to_string(), "o".to_string()]
        );

        let age = |statement: &str| find_pagination_parameters(statement, "age");
        assert_eq!(
            age(
                "SELECT * FROM cypher('g', $$ MATCH (p) RETURN p.name SKIP $s LIMIT $l $$, %s) AS (n agtype)"
            ),
            vec!["l".to_string(), "s".to_string()]
        );
        assert!(age("SELECT $$ LIMIT $x $$ AS s").is_empty());

        // An AGE `cypher(...)` body is code under every dialect name. A wrong
        // or generic name must not turn the dollar-quoted body into data.
        let age_statement = "SELECT * FROM cypher('g', $$ MATCH (p) RETURN p.name SKIP $s LIMIT $l $$, %s) AS (n agtype)";
        for dialect in ["sql_pgq", "duckdb", "duckpgq"] {
            assert_eq!(
                find_pagination_parameters(age_statement, dialect),
                vec!["l".to_string(), "s".to_string()],
                "{dialect}"
            );
        }

        assert!(find_pagination_parameters("SELECT 'LIMIT $x' AS s, $x AS v", "duckdb").is_empty());
        assert_eq!(
            find_pagination_parameters("SELECT 1 LIMIT $l", "duckpgq"),
            vec!["l".to_string()]
        );
    }

    #[test]
    fn duckdb_unterminated_text_is_refused_with_the_native_message() {
        let issue = analyze_duckdb_statement("SELECT 'x").expect_err("unterminated");
        let message = message(&issue);
        assert!(message.contains("unterminated string literal"), "{message}");
        assert!(message.contains("byte offset 7"), "{message}");
    }
}
