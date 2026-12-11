//! Shared PostgreSQL and Apache AGE placeholder rules and user-facing messages.
//!
//! The native driver and the Python bridge both validate raw statement text
//! against the server's placeholder rules. Keeping the name check, the JSON-cast
//! detection, and the refusal messages here means one lane cannot accept a name
//! or describe an error differently from another.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::{DialectConfig, LexErrorKind, Lexer, Token, TokenKind};

/// Returns whether `name` is a placeholder-shaped parameter name.
///
/// PostgreSQL and Apache AGE accept Unicode letters and digits in unquoted
/// identifiers, so `$hé` is a valid placeholder on those servers. Digit-first or
/// punctuated names are rejected when a statement references them instead of
/// being left unbound in SQL that the server then rejects.
pub fn is_parameter_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first == '_' || first.is_alphabetic()) && chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}

/// Returns the shipped message for a positional placeholder bound from a named map.
pub fn positional_placeholder_message(text: &str) -> String {
    format!(
        "the statement references the positional placeholder {text} but parameters were supplied as a named map; use $name placeholders with this map, or bind values positionally"
    )
}

/// Returns the shipped message for a parameter name the target servers reject.
pub fn invalid_parameter_name_message(name: &str) -> String {
    format!(
        "invalid parameter name {name:?}: parameter names must start with a letter or underscore and contain only letters, digits, and underscores; use ASCII [A-Za-z_][A-Za-z0-9_]* for portability across PostgreSQL, Apache AGE, FalkorDB, and DuckDB"
    )
}

/// Returns the shipped message for a `$name` placeholder absent from the map.
pub fn missing_placeholder_message(name: &str) -> String {
    format!(
        "the statement references ${name}, which is not present in the parameter map; supply a value for every referenced $name placeholder"
    )
}

/// Returns the shipped description of an unterminated construct.
pub fn unterminated_construct(kind: LexErrorKind) -> &'static str {
    match kind {
        LexErrorKind::UnterminatedString => "string literal",
        LexErrorKind::UnterminatedQuotedIdent => "quoted identifier",
        LexErrorKind::UnterminatedBlockComment => "block comment",
        LexErrorKind::UnterminatedDollarQuote => "dollar-quoted string",
        _ => "string, quoted identifier, comment, or dollar-quoted string",
    }
}

/// Builds the fail-closed message for a statement that ends inside a token.
pub fn unterminated_message(kind: LexErrorKind, offset: u32) -> String {
    format!(
        "unterminated {} in query text at byte offset {offset} (syntax error); the statement is refused before it is sent because it cannot be classified safely",
        unterminated_construct(kind)
    )
}

/// Returns the first lexical-error token's kind and opening byte offset.
///
/// The native driver and the Python bridge check this before any placeholder or
/// Apache AGE validation, so input that is both unterminated and references a
/// placeholder reports the unterminated token on both lanes.
pub fn first_lexical_error(tokens: &[Token]) -> Option<(LexErrorKind, u32)> {
    tokens.iter().find_map(|token| match token.kind {
        TokenKind::Error(kind) => Some((kind, token.span.start)),
        _ => None,
    })
}

/// Returns whether the placeholder at `index` is followed by a `json`/`jsonb` cast.
///
/// `tokens` must be the non-trivia tokens of `source`. PostgreSQL ignores
/// comments and whitespace between the placeholder, `::`, and the type name, so
/// `$v /* c */ :: jsonb` is a JSON cast; a byte scan would miss it.
pub fn placeholder_forces_json(tokens: &[Token], index: usize, source: &str) -> bool {
    if tokens.get(index + 1).map(|token| token.kind) != Some(TokenKind::ColonColon) {
        return false;
    }
    let Some(first) = tokens.get(index + 2) else {
        return false;
    };
    if first.kind != TokenKind::Ident {
        return false;
    }
    let mut last = first.text(source);
    if tokens.get(index + 3).map(|token| token.kind) == Some(TokenKind::Dot) {
        let Some(second) = tokens.get(index + 4) else {
            return false;
        };
        if second.kind != TokenKind::Ident {
            return false;
        }
        last = second.text(source);
    }
    last.eq_ignore_ascii_case("json") || last.eq_ignore_ascii_case("jsonb")
}

/// Returns the identifier text with an optional `U&` prefix removed.
fn quoted_ident_body(text: &str) -> &str {
    text.strip_prefix("U&")
        .or_else(|| text.strip_prefix("u&"))
        .unwrap_or(text)
}

/// Returns whether `token` names the `ag_catalog` schema.
///
/// Unquoted names fold to lowercase, so `AG_CATALOG` matches. A quoted
/// identifier only matches the exact lowercase spelling, because PostgreSQL
/// treats `"AG_CATALOG"` as a different schema.
fn is_ag_catalog(token: Token, statement: &str) -> bool {
    match token.kind {
        TokenKind::Ident => token.text(statement).eq_ignore_ascii_case("ag_catalog"),
        TokenKind::QuotedIdent => quoted_ident_body(token.text(statement)) == "\"ag_catalog\"",
        _ => false,
    }
}

/// Returns whether `token` is an unquoted `cypher` or the quoted `"cypher"`.
fn is_cypher_function(token: Token, statement: &str) -> bool {
    match token.kind {
        TokenKind::Ident => token.text(statement).eq_ignore_ascii_case("cypher"),
        TokenKind::QuotedIdent => quoted_ident_body(token.text(statement)) == "\"cypher\"",
        _ => false,
    }
}

/// Shape of the Apache AGE calls found in a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgeCallShape {
    /// The statement contains a supported bare or `ag_catalog`-qualified `cypher(...)` call.
    pub age_call: bool,
    /// Number of outer `%s` placeholders in the statement.
    pub placeholders: usize,
    /// The statement contains a `cypher(...)` call through another schema, which
    /// Voyager cannot treat as Apache AGE.
    pub unsupported_call: bool,
}

/// Returns the Apache AGE call shape detected from the non-trivia `tokens`.
///
/// `tokens` must be the non-trivia tokens of `statement`. A bare `cypher(`,
/// `ag_catalog.cypher(`, and a quoted `"ag_catalog".cypher(` are supported. A
/// `cypher(` call qualified by any other schema (or a quoted function name
/// qualified by another schema) is reported as `unsupported_call` so callers can
/// refuse it before an outer `%s` is left unbound. A quoted `"cypher"` without
/// a qualifier is the same function and is accepted.
#[must_use]
pub fn age_call_shape(tokens: &[Token], statement: &str) -> AgeCallShape {
    let mut shape = AgeCallShape {
        age_call: false,
        placeholders: 0,
        unsupported_call: false,
    };
    for (index, token) in tokens.iter().enumerate() {
        if token.kind == TokenKind::AgeParamPlaceholder {
            shape.placeholders += 1;
            continue;
        }
        if token.kind != TokenKind::LParen || index == 0 {
            continue;
        }
        let function = tokens[index - 1];
        if !is_cypher_function(function, statement) {
            continue;
        }
        let qualified = index >= 2 && tokens[index - 2].kind == TokenKind::Dot;
        let supported_qualifier =
            qualified && index >= 3 && is_ag_catalog(tokens[index - 3], statement);
        if qualified && !supported_qualifier {
            shape.unsupported_call = true;
        } else {
            shape.age_call = true;
        }
    }
    shape
}

/// A placeholder that cannot be bound from the supplied parameter map.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaceholderProblem {
    /// The statement uses a positional placeholder but a named map was supplied.
    Positional(String),
    /// A referenced parameter name is not a valid identifier.
    InvalidName(String),
    /// A referenced parameter name is absent from the map.
    Missing(String),
    /// An Apache AGE statement references a named placeholder outside its Cypher body.
    AgeNamed(String),
}

impl PlaceholderProblem {
    /// Returns the shipped message for this problem.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::Positional(text) => positional_placeholder_message(text),
            Self::InvalidName(name) => invalid_parameter_name_message(name),
            Self::Missing(name) => missing_placeholder_message(name),
            Self::AgeNamed(name) => age_named_placeholder_message(name),
        }
    }
}

/// Returns the shipped message for a `$name` outside an Apache AGE Cypher body.
#[must_use]
pub fn age_named_placeholder_message(name: &str) -> String {
    format!(
        "the Apache AGE statement references ${name} outside its dollar-quoted cypher(...) body, but AGE binds one parameter map through the outer %s placeholder; move ${name} inside the Cypher body and read it from that map"
    )
}

/// Returns the shipped message for a `cypher(...)` call qualified by another schema.
#[must_use]
pub fn unsupported_age_call_message() -> String {
    "the statement calls cypher(...) through a schema other than ag_catalog; Apache AGE statements must call cypher(...) directly or as ag_catalog.cypher(...); the outer %s cannot be bound for another schema".to_string()
}

/// Returns the `$name` text of a named placeholder token.
fn named_placeholder_text(token: Token, statement: &str) -> &str {
    let name_start = token.span.start as usize + 1;
    &statement[name_start..token.span.end as usize]
}

/// Returns the first placeholder problem in an Apache AGE statement.
///
/// AGE binds one parameter map through the outer `%s`, so a named placeholder
/// outside the dollar-quoted Cypher body cannot be bound even when the map
/// contains its name. A missing name still reports the missing-map message so the
/// refusal matches the named-placeholder path.
pub fn first_age_placeholder_problem<F, E>(
    tokens: &[Token],
    statement: &str,
    is_bound: F,
) -> Result<Option<PlaceholderProblem>, E>
where
    F: Fn(&str) -> Result<bool, E>,
{
    for token in tokens {
        match token.kind {
            TokenKind::PositionalParam => {
                return Ok(Some(PlaceholderProblem::Positional(
                    token.text(statement).to_string(),
                )));
            }
            TokenKind::NamedParam => {
                let name = named_placeholder_text(*token, statement);
                if !is_parameter_name(name) {
                    return Ok(Some(PlaceholderProblem::InvalidName(name.to_string())));
                }
                if !is_bound(name)? {
                    return Ok(Some(PlaceholderProblem::Missing(name.to_string())));
                }
                return Ok(Some(PlaceholderProblem::AgeNamed(name.to_string())));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Returns the dollar-quoted Cypher body of each supported `cypher(...)` call.
///
/// A supported call is a bare `cypher(`, an `ag_catalog.cypher(` call, or a
/// quoted `"cypher"(` call; a call qualified by another schema is not Apache
/// AGE and yields no body. Only the second argument is returned, and only when
/// it is a `$$ ... $$` or `$tag$ ... $tag$` dollar-quoted string, so a body
/// written as a single-quoted string is not included.
#[must_use]
pub fn age_cypher_bodies<'a>(statement: &'a str, tokens: &[Token]) -> Vec<&'a str> {
    if !age_call_shape(tokens, statement).age_call {
        return Vec::new();
    }
    let mut bodies = Vec::new();
    for (index, token) in tokens.iter().enumerate() {
        if !is_cypher_function(*token, statement) {
            continue;
        }
        if tokens.get(index + 1).map(|next| next.kind) != Some(TokenKind::LParen) {
            continue;
        }
        let mut depth = 0usize;
        let mut after_first_comma = false;
        for argument in &tokens[index + 2..] {
            match argument.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                TokenKind::Comma if depth == 0 => {
                    if after_first_comma {
                        break;
                    }
                    after_first_comma = true;
                }
                TokenKind::DollarStringLit { tag_len } if depth == 0 && after_first_comma => {
                    let text = argument.text(statement);
                    let tag = tag_len as usize;
                    if tag * 2 <= text.len() {
                        bodies.push(&text[tag..text.len() - tag]);
                    }
                    break;
                }
                _ => {}
            }
        }
    }
    bodies
}

/// Returns the body parameter name without its `$` or backtick delimiters.
fn body_parameter_name(token: Token, body: &str) -> &str {
    let text = token.text(body);
    let name = text.strip_prefix('$').unwrap_or(text);
    match name
        .strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
    {
        Some(unquoted) => unquoted,
        None => name,
    }
}

/// Returns the first placeholder problem inside the AGE `cypher(...)` bodies.
///
/// AGE binds the agtype parameter map through the outer `%s`, so a `$name`
/// referenced inside the dollar-quoted body that is absent from the map is sent
/// as an incomplete map instead of being refused. Names inside string literals,
/// quoted identifiers, and comments are not parameters. Only `$$` and
/// `$tag$` bodies are checked; a single-quoted body is not.
pub fn first_age_body_placeholder_problem<F, E>(
    tokens: &[Token],
    statement: &str,
    is_bound: F,
) -> Result<Option<PlaceholderProblem>, E>
where
    F: Fn(&str) -> Result<bool, E>,
{
    for body in age_cypher_bodies(statement, tokens) {
        let body_tokens: Vec<Token> = Lexer::new(body, DialectConfig::CYPHER_AGE_BODY)
            .non_trivia()
            .collect();
        for token in body_tokens {
            if token.kind != TokenKind::NamedParam {
                continue;
            }
            let name = body_parameter_name(token, body);
            if !is_parameter_name(name) {
                return Ok(Some(PlaceholderProblem::InvalidName(name.to_string())));
            }
            if !is_bound(name)? {
                return Ok(Some(PlaceholderProblem::Missing(name.to_string())));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use crate::{DialectConfig, Lexer};

    use super::*;

    #[test]
    fn accepts_unicode_parameter_names_and_rejects_punctuation() {
        for name in ["x", "_x", "hé", "x1", "_"] {
            assert!(is_parameter_name(name), "{name}");
        }
        for name in ["", "1x", "a-b", "a.b", "$x", "€"] {
            assert!(!is_parameter_name(name), "{name}");
        }
    }

    #[test]
    fn messages_keep_their_shipped_wording() {
        assert!(positional_placeholder_message("$1").contains("positional placeholder $1"));
        assert!(invalid_parameter_name_message("€").contains("invalid parameter name \"€\""));
        assert!(missing_placeholder_message("p").contains("references $p"));
        assert_eq!(
            unterminated_construct(LexErrorKind::UnterminatedString),
            "string literal"
        );
        assert!(
            unterminated_message(LexErrorKind::UnterminatedString, 7).contains("byte offset 7")
        );
    }

    #[test]
    fn first_lexical_error_names_the_unterminated_construct() {
        let source = "SELECT $missing::int AS v, 'x";
        assert_eq!(
            first_lexical_error(&age_tokens(source)),
            Some((
                LexErrorKind::UnterminatedString,
                source.rfind('\'').expect("quote") as u32
            ))
        );
        assert_eq!(first_lexical_error(&age_tokens("SELECT 1")), None);
    }

    #[test]
    fn json_casts_skip_comments_and_whitespace() {
        let source = "SELECT $v /* c */ :: jsonb AS a, $w :: pg_catalog.json AS b, $x::int AS c";
        let tokens: alloc::vec::Vec<Token> =
            Lexer::new(source, DialectConfig::sql_postgres_age(true))
                .non_trivia()
                .collect();
        let placeholders: alloc::vec::Vec<usize> = tokens
            .iter()
            .enumerate()
            .filter(|(_, token)| token.kind == TokenKind::NamedParam)
            .map(|(index, _)| index)
            .collect();
        assert_eq!(placeholders.len(), 3);
        assert!(placeholder_forces_json(&tokens, placeholders[0], source));
        assert!(placeholder_forces_json(&tokens, placeholders[1], source));
        assert!(!placeholder_forces_json(&tokens, placeholders[2], source));
    }

    fn age_tokens(source: &str) -> alloc::vec::Vec<Token> {
        Lexer::new(source, DialectConfig::sql_postgres_age(true))
            .non_trivia()
            .collect()
    }

    fn age_problem(tokens: &[Token], source: &str, bound: &[&str]) -> Option<PlaceholderProblem> {
        first_age_placeholder_problem(tokens, source, |name| {
            Ok::<bool, core::convert::Infallible>(bound.contains(&name))
        })
        .expect("infallible lookup")
    }

    #[test]
    fn age_call_shape_shares_supported_and_foreign_spellings() {
        for source in [
            "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM ag_catalog.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM AG_CATALOG.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"ag_catalog\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM u&\"ag_catalog\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"cypher\"('g', $$ RETURN 1 $$, %s) AS (v agtype)",
        ] {
            let shape = age_call_shape(&age_tokens(source), source);
            assert!(shape.age_call, "{source}");
            assert_eq!(shape.placeholders, 1, "{source}");
            assert!(!shape.unsupported_call, "{source}");
        }

        for source in [
            "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"other_schema\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
            "SELECT * FROM \"AG_CATALOG\".cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
        ] {
            let shape = age_call_shape(&age_tokens(source), source);
            assert!(!shape.age_call, "{source}");
            assert!(shape.unsupported_call, "{source}");
        }

        let plain = "SELECT 'cypher(' AS s, 100 % 2 AS v";
        let shape = age_call_shape(&age_tokens(plain), plain);
        assert!(!shape.age_call);
        assert!(!shape.unsupported_call);
    }

    #[test]
    fn age_placeholder_problems_cover_positional_invalid_missing_and_outside_body() {
        let positional = "SELECT $1::int AS v";
        assert_eq!(
            age_problem(&age_tokens(positional), positional, &[]),
            Some(PlaceholderProblem::Positional("$1".to_string()))
        );

        let invalid = "SELECT $€::int AS v";
        assert_eq!(
            age_problem(&age_tokens(invalid), invalid, &["€"]),
            Some(PlaceholderProblem::InvalidName("€".to_string()))
        );

        let age = "SELECT * FROM cypher('g', $$ RETURN $p $$, %s) AS (v agtype) WHERE $p = 1";
        assert_eq!(
            age_problem(&age_tokens(age), age, &["p"]),
            Some(PlaceholderProblem::AgeNamed("p".to_string()))
        );
        let age_missing =
            "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype) WHERE $missing = 1";
        assert_eq!(
            age_problem(&age_tokens(age_missing), age_missing, &[]),
            Some(PlaceholderProblem::Missing("missing".to_string()))
        );
        let age_body_only = "SELECT * FROM cypher('g', $$ RETURN $p $$, %s) AS (v agtype)";
        assert_eq!(
            age_problem(&age_tokens(age_body_only), age_body_only, &[]),
            None
        );
    }

    fn age_body_problem(source: &str, bound: &[&str]) -> Option<PlaceholderProblem> {
        first_age_body_placeholder_problem(&age_tokens(source), source, |name| {
            Ok::<bool, core::convert::Infallible>(bound.contains(&name))
        })
        .expect("infallible lookup")
    }

    #[test]
    fn age_body_accepts_bound_names_in_lists_and_backticks() {
        let source = "SELECT * FROM cypher('g', $$ MATCH (n) WHERE n.a IN [$a, $b] RETURN $`p` $$, %s) AS (v agtype)";
        assert_eq!(age_body_problem(source, &["a", "b", "p"]), None);
        assert_eq!(
            age_body_problem(source, &["a", "p"]),
            Some(PlaceholderProblem::Missing("b".to_string()))
        );
    }

    #[test]
    fn age_body_ignores_names_in_strings_comments_and_quoted_identifiers() {
        let source = "SELECT * FROM cypher('g', $$ MATCH (n) \
            WHERE n.a = '$missing' AND n.b = \"$missing\" AND n.`$missing` = 1 \
            RETURN n /* $missing */ // $missing\n $$, %s) AS (v agtype)";
        assert_eq!(age_body_problem(source, &[]), None);
    }

    #[test]
    fn age_body_checks_every_tagged_and_repeated_body() {
        let tagged = "SELECT * FROM cypher('g', $tag$ RETURN $a $tag$, %s) AS (v agtype)";
        assert_eq!(age_body_problem(tagged, &["a"]), None);

        let two = "SELECT * FROM cypher('g', $$ RETURN $a $$, %s) AS (v agtype), \
                   cypher('g', $$ RETURN $b $$, %s) AS (w agtype)";
        assert_eq!(
            age_body_problem(two, &["a"]),
            Some(PlaceholderProblem::Missing("b".to_string()))
        );
    }

    #[test]
    fn age_body_reports_missing_pagination_names() {
        let source = "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n SKIP $off LIMIT $lim $$, %s) AS (v agtype)";
        assert_eq!(age_body_problem(source, &["off", "lim"]), None);
        assert_eq!(
            age_body_problem(source, &["lim"]),
            Some(PlaceholderProblem::Missing("off".to_string()))
        );
    }

    #[test]
    fn age_body_rejects_names_that_are_not_identifiers() {
        for (source, name) in [
            (
                "SELECT * FROM cypher('g', $$ RETURN $1 $$, %s) AS (v agtype)",
                "1",
            ),
            (
                "SELECT * FROM cypher('g', $$ RETURN $€ $$, %s) AS (v agtype)",
                "€",
            ),
        ] {
            assert_eq!(
                age_body_problem(source, &[]),
                Some(PlaceholderProblem::InvalidName(name.to_string()))
            );
        }
    }

    #[test]
    fn age_body_check_ignores_unrelated_and_single_quoted_statements() {
        assert_eq!(age_body_problem("SELECT 1", &[]), None);
        assert_eq!(
            age_body_problem(
                "SELECT * FROM cypher('g', $$ RETURN 1 $$, %s) AS (v agtype)",
                &[]
            ),
            None
        );
        // Only dollar-quoted bodies are checked; a single-quoted body is not.
        assert_eq!(
            age_body_problem(
                "SELECT * FROM cypher('g', 'RETURN $missing', %s) AS (v agtype)",
                &[]
            ),
            None
        );
    }
}
