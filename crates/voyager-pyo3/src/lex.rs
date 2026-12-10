//! Task-shaped lexical helpers for the Python bridges.
//!
//! Every helper performs its scan and rewrite in Rust over [`voyager_lex`] and
//! returns only the final text plus the metadata Python needs, so the bridge
//! never builds a Python token object and never re-implements PostgreSQL
//! lexical rules in a regular expression. The core below is plain Rust; only the
//! `#[pyfunction]` wrappers convert failures into Python exceptions.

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

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(rewrite_pg_placeholders, module)?)?;
    module.add_function(wrap_pyfunction!(ensure_pg_statement_terminated, module)?)?;
    module.add_function(wrap_pyfunction!(pg_has_multiple_statements, module)?)?;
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
}
