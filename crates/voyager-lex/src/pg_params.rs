//! Shared PostgreSQL and Apache AGE placeholder rules and user-facing messages.
//!
//! The native driver and the Python bridge both validate raw statement text
//! against the server's placeholder rules. Keeping the name check, the JSON-cast
//! detection, and the refusal messages here means one lane cannot accept a name
//! or describe an error differently from another.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::{DialectConfig, LexErrorKind, Lexer, Span, Token, TokenKind};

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

/// Options controlling how [`age_cypher_body_spans`] scans Apache AGE
/// `cypher(<graph>, $$...$$)` calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgeBodyScanOptions {
    /// Match quoted `"cypher"` function identifiers in addition to bare `cypher`.
    pub match_quoted_name: bool,
    /// Unescape doubled quotes inside `"..."`, decode `U&"..."` with optional
    /// `UESCAPE '...'`, and match quoted `"cypher"` case-insensitively.
    pub match_uescape: bool,
    /// Require the statement to contain a bare or `ag_catalog`-qualified
    /// `cypher(...)` call rather than only another schema qualifier.
    pub require_supported_qualifier: bool,
    /// Collect every `DollarStringLit` token in the second argument rather than
    /// stopping at the first one.
    pub all_dollar_parts: bool,
}

impl AgeBodyScanOptions {
    /// Creates default scan options matching bare `cypher(...)` calls and
    /// returning every dollar-quoted part in the second argument.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            match_quoted_name: false,
            match_uescape: false,
            require_supported_qualifier: false,
            all_dollar_parts: true,
        }
    }

    /// Sets [`Self::match_quoted_name`].
    #[must_use]
    pub const fn with_match_quoted_name(mut self, value: bool) -> Self {
        self.match_quoted_name = value;
        self
    }

    /// Sets [`Self::match_uescape`].
    #[must_use]
    pub const fn with_match_uescape(mut self, value: bool) -> Self {
        self.match_uescape = value;
        self
    }

    /// Sets [`Self::require_supported_qualifier`].
    #[must_use]
    pub const fn with_require_supported_qualifier(mut self, value: bool) -> Self {
        self.require_supported_qualifier = value;
        self
    }

    /// Sets [`Self::all_dollar_parts`].
    #[must_use]
    pub const fn with_all_dollar_parts(mut self, value: bool) -> Self {
        self.all_dollar_parts = value;
        self
    }
}

impl Default for AgeBodyScanOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// Byte span and metadata for one dollar-quoted `cypher(...)` second-argument
/// body token found by [`age_cypher_body_spans`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct AgeCypherBodySpan {
    /// Byte span of the `DollarStringLit` token in the source SQL text.
    pub span: Span,
    /// Byte length of the `$tag$` delimiter on each side of the token.
    pub tag_len: u32,
    /// `true` when the `cypher` function name token was a [`TokenKind::QuotedIdent`].
    pub quoted_name: bool,
}

impl AgeCypherBodySpan {
    /// Creates an [`AgeCypherBodySpan`] from a body token `span`, its `$tag$`
    /// delimiter length `tag_len`, and whether the `cypher` name was quoted.
    #[must_use]
    pub const fn new(span: Span, tag_len: u32, quoted_name: bool) -> Self {
        Self {
            span,
            tag_len,
            quoted_name,
        }
    }
}

fn take_hex_escape(
    chars: &mut core::iter::Peekable<core::str::Chars<'_>>,
    first: Option<u32>,
    total: usize,
) -> Option<char> {
    let mut value = first.unwrap_or(0);
    let mut taken = usize::from(first.is_some());
    while taken < total {
        let digit = chars.peek().and_then(|c| c.to_digit(16))?;
        value = (value << 4) | digit;
        chars.next();
        taken += 1;
    }
    char::from_u32(value)
}

fn decode_escape_string(inner: &str) -> String {
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            unescaped.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'r' | 't' | 'b' | 'f') => unescaped.push(' '),
            Some('x') => {
                let mut val = 0u8;
                let mut count = 0;
                while count < 2 {
                    if let Some(&d) = chars.peek()
                        && let Some(digit) = d.to_digit(16)
                    {
                        val = (val << 4) | (digit as u8);
                        chars.next();
                        count += 1;
                    } else {
                        break;
                    }
                }
                if count > 0 && val.is_ascii() {
                    unescaped.push(val as char);
                } else {
                    unescaped.push(' ');
                }
            }
            Some('u') => match take_hex_escape(&mut chars, None, 4) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some('U') => match take_hex_escape(&mut chars, None, 8) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some(c @ '0'..='7') => {
                let mut val = c.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    if let Some(&d) = chars.peek()
                        && matches!(d, '0'..='7')
                    {
                        val = (val << 3) | d.to_digit(8).unwrap_or(0);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(ch) = char::from_u32(val) {
                    unescaped.push(ch);
                }
            }
            Some(other) => unescaped.push(other),
            None => break,
        }
    }
    unescaped
}

fn uescape_clause_len(tokens: &[Token], index: usize, src: &str) -> usize {
    let Some(kw) = tokens.get(index) else {
        return 0;
    };
    if kw.kind != TokenKind::Ident || !kw.text(src).eq_ignore_ascii_case("UESCAPE") {
        return 0;
    }
    match tokens.get(index + 1).map(|t| t.kind) {
        Some(
            TokenKind::StringLit | TokenKind::EscapeStringLit | TokenKind::DollarStringLit { .. },
        ) => 2,
        _ => 0,
    }
}

fn decoded_uescape_char(tokens: &[Token], index: usize, src: &str) -> Option<char> {
    let lit = tokens.get(index)?;
    let raw = lit.text(src);
    let decoded = match lit.kind {
        TokenKind::StringLit => {
            let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
            decode_escape_string(inner)
        }
        TokenKind::EscapeStringLit => {
            let inner = raw
                .strip_prefix("E'")
                .or_else(|| raw.strip_prefix("e'"))?
                .strip_suffix('\'')?;
            decode_escape_string(inner)
        }
        TokenKind::DollarStringLit { tag_len } => {
            let tag_bytes = tag_len as usize;
            raw.get(tag_bytes..raw.len().saturating_sub(tag_bytes))?
                .to_string()
        }
        _ => return None,
    };
    let mut chars = decoded.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

fn following_unicode_escape_char(tokens: &[Token], index: usize, src: &str) -> char {
    if uescape_clause_len(tokens, index, src) == 0 {
        return '\\';
    }
    decoded_uescape_char(tokens, index + 1, src).unwrap_or('\\')
}

fn decode_unicode_escaped(inner: &str, escape: char) -> String {
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != escape {
            unescaped.push(ch);
            continue;
        }
        match chars.next() {
            Some(c) if c == escape => unescaped.push(escape),
            Some('+') => match take_hex_escape(&mut chars, None, 6) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some(c) if c.is_ascii_hexdigit() => {
                let first = c.to_digit(16).unwrap_or(0);
                match take_hex_escape(&mut chars, Some(first), 4) {
                    Some(decoded) => unescaped.push(decoded),
                    None => unescaped.push(' '),
                }
            }
            Some(_) => unescaped.push(' '),
            None => break,
        }
    }
    unescaped
}

fn unicode_quoted_ident_body(raw: &str) -> Option<&str> {
    let rest = raw.strip_prefix("U&").or_else(|| raw.strip_prefix("u&"))?;
    rest.strip_prefix('"')?.strip_suffix('"')
}

/// Decodes a quoted identifier at `index`, including PostgreSQL `U&"..."`
/// escapes with an optional following `UESCAPE` clause and `\+XXXXXX`
/// escapes, and returns the decoded name and the number of tokens consumed.
///
/// Non-`U&` quoted identifiers are returned with doubled quotes collapsed.
#[must_use]
pub fn decode_quoted_ident(tokens: &[Token], index: usize, src: &str) -> Option<(String, usize)> {
    let tok = *tokens.get(index)?;
    if tok.kind != TokenKind::QuotedIdent {
        return None;
    }
    let raw = tok.text(src);
    if let Some(body) = unicode_quoted_ident_body(raw) {
        let escape = following_unicode_escape_char(tokens, index + 1, src);
        let consumed = 1 + uescape_clause_len(tokens, index + 1, src);
        Some((decode_unicode_escaped(body, escape), consumed))
    } else {
        let body = raw.strip_prefix('"')?.strip_suffix('"')?;
        Some((body.replace("\"\"", "\""), 1))
    }
}

fn matches_cypher_call_name(
    tokens: &[Token],
    index: usize,
    src: &str,
    opts: AgeBodyScanOptions,
) -> Option<(usize, bool)> {
    let tok = tokens[index];
    match tok.kind {
        TokenKind::Ident => {
            if tok.text(src).eq_ignore_ascii_case("cypher") {
                Some((index + 1, false))
            } else {
                None
            }
        }
        TokenKind::QuotedIdent if opts.match_quoted_name => {
            let text = tok.text(src);
            if opts.match_uescape {
                let matches = match unicode_quoted_ident_body(text) {
                    Some(body) => decode_unicode_escaped(
                        body,
                        following_unicode_escape_char(tokens, index + 1, src),
                    )
                    .eq_ignore_ascii_case("cypher"),
                    None => text
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .is_some_and(|inner| {
                            inner.replace("\"\"", "\"").eq_ignore_ascii_case("cypher")
                        }),
                };
                if !matches {
                    return None;
                }
                let mut open = index + 1;
                if unicode_quoted_ident_body(text).is_some() {
                    open += uescape_clause_len(tokens, open, src);
                }
                Some((open, true))
            } else if is_cypher_function(tok, src) {
                Some((index + 1, true))
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Returns the dollar-quoted second-argument body spans of Apache AGE `cypher(...)` calls.
#[must_use]
pub fn age_cypher_body_spans(
    tokens: &[Token],
    src: &str,
    opts: AgeBodyScanOptions,
) -> Vec<AgeCypherBodySpan> {
    if opts.require_supported_qualifier && !age_call_shape(tokens, src).age_call {
        return Vec::new();
    }
    let mut spans = Vec::new();
    for index in 0..tokens.len() {
        let Some((open, quoted_name)) = matches_cypher_call_name(tokens, index, src, opts) else {
            continue;
        };
        if tokens.get(open).map(|t| t.kind) != Some(TokenKind::LParen) {
            continue;
        }
        if !opts.all_dollar_parts {
            let mut depth = 0usize;
            let mut after_first_comma = false;
            for argument in &tokens[open + 1..] {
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
                        spans.push(AgeCypherBodySpan {
                            span: argument.span,
                            tag_len,
                            quoted_name,
                        });
                        break;
                    }
                    _ => {}
                }
            }
            continue;
        }

        let mut cur = open + 1;
        let mut depth = 1usize;
        let mut argument = 0usize;
        let mut arg_start = cur;
        let mut second_range = None;
        while cur < tokens.len() {
            match tokens[cur].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        if argument == 1 && arg_start < cur {
                            second_range = Some((arg_start, cur));
                        }
                        break;
                    }
                }
                TokenKind::Comma if depth == 1 => {
                    if argument == 1 {
                        if arg_start < cur {
                            second_range = Some((arg_start, cur));
                        }
                        break;
                    }
                    argument += 1;
                    arg_start = cur + 1;
                }
                _ => {}
            }
            cur += 1;
        }
        if let Some((start_idx, end_idx)) = second_range {
            for arg_tok in &tokens[start_idx..end_idx] {
                if let TokenKind::DollarStringLit { tag_len } = arg_tok.kind {
                    spans.push(AgeCypherBodySpan {
                        span: arg_tok.span,
                        tag_len,
                        quoted_name,
                    });
                }
            }
        }
    }
    spans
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
    let opts = AgeBodyScanOptions::new()
        .with_match_quoted_name(true)
        .with_require_supported_qualifier(true)
        .with_all_dollar_parts(false);
    age_cypher_body_spans(tokens, statement, opts)
        .into_iter()
        .filter_map(|entry| {
            let text = &statement[entry.span.start as usize..entry.span.end as usize];
            let tag = entry.tag_len as usize;
            (tag * 2 <= text.len()).then(|| &text[tag..text.len() - tag])
        })
        .collect()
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

    #[test]
    fn age_cypher_body_spans_pins_caller_presets() {
        // 1. Bare/topology preset: bare `cypher` only, all dollar parts.
        let concat = "SELECT * FROM cypher('g', $$ RETURN 1 $$ || $$ RETURN 2 $$) AS (v agtype)";
        let concat_toks = age_tokens(concat);
        let bare_spans = age_cypher_body_spans(&concat_toks, concat, AgeBodyScanOptions::new());
        assert_eq!(bare_spans.len(), 2);
        assert!(!bare_spans[0].quoted_name);

        // 2. pg_params preset: `"cypher"` lowercase + qualifier check + first dollar part only.
        let pg_opts = AgeBodyScanOptions::new()
            .with_match_quoted_name(true)
            .with_require_supported_qualifier(true)
            .with_all_dollar_parts(false);
        assert_eq!(
            age_cypher_body_spans(&concat_toks, concat, pg_opts).len(),
            1
        );
        let foreign = "SELECT * FROM other_schema.cypher('g', $$ RETURN 1 $$) AS (v agtype)";
        let foreign_toks = age_tokens(foreign);
        assert!(age_cypher_body_spans(&foreign_toks, foreign, pg_opts).is_empty());
        let upper_quoted = "SELECT * FROM \"CYPHER\"('g', $$ RETURN 1 $$) AS (v agtype)";
        let upper_toks = age_tokens(upper_quoted);
        assert!(age_cypher_body_spans(&upper_toks, upper_quoted, pg_opts).is_empty());

        // 3. Migrations safety preset: `"CYPHER"` and `U&"..." UESCAPE` + all dollar parts.
        let mig_opts = AgeBodyScanOptions::new()
            .with_match_quoted_name(true)
            .with_match_uescape(true);
        let upper_spans = age_cypher_body_spans(&upper_toks, upper_quoted, mig_opts);
        assert_eq!(upper_spans.len(), 1);
        assert!(upper_spans[0].quoted_name);

        let uesc =
            "SELECT * FROM U&\"cyph!0065r\" UESCAPE '!' ('g', $$ DROP TABLE t $$) AS (v agtype)";
        let uesc_toks = age_tokens(uesc);
        let uesc_spans = age_cypher_body_spans(&uesc_toks, uesc, mig_opts);
        assert_eq!(uesc_spans.len(), 1);
        assert!(uesc_spans[0].quoted_name);
        assert!(age_cypher_body_spans(&uesc_toks, uesc, pg_opts).is_empty());
    }
}
