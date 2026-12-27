//! Prefix unwrapping for `EXPLAIN`, `PROFILE`, and `CYPHER <version>` headers.

use crate::{Token, TokenKind};

/// Result of stripping leading `EXPLAIN`, `PROFILE`, or `CYPHER <version>` prefixes
/// from a statement's non-trivia token slice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ExplainPrefix<'a> {
    /// Tokens remaining after the recognized prefix(es).
    pub unwrapped: &'a [Token],
    /// `true` when an `EXPLAIN` prefix was consumed.
    pub had_explain: bool,
    /// `true` when any `ANALYZE` or `ANALYSE` token appears anywhere in the
    /// `EXPLAIN` prefix or inside any parenthesized option list, or when Cypher
    /// `PROFILE` appears.
    pub has_analyze: bool,
    /// `true` on an unclosed `(`, dangling `FORMAT`, invalid `CYPHER <ver>`, or
    /// an empty statement tail after a prefix.
    pub malformed_options: bool,
}

impl<'a> ExplainPrefix<'a> {
    /// Creates an [`ExplainPrefix`] wrapping `unwrapped` with all flags `false`.
    #[must_use]
    pub const fn new(unwrapped: &'a [Token]) -> Self {
        Self {
            unwrapped,
            had_explain: false,
            has_analyze: false,
            malformed_options: false,
        }
    }
}

/// Strips SQL `EXPLAIN [options | (opt, ...)]` prefixes (PostgreSQL, Apache AGE, DuckDB).
///
/// Inside parenthesized option lists, every nested `ANALYZE` or `ANALYSE` token
/// sets `has_analyze = true` unconditionally.
#[must_use]
pub fn unwrap_sql_explain<'a>(tokens: &'a [Token], src: &str) -> ExplainPrefix<'a> {
    let Some(first) = tokens.first() else {
        return ExplainPrefix::new(tokens);
    };
    if first.kind != TokenKind::Ident || !first.text(src).eq_ignore_ascii_case("EXPLAIN") {
        return ExplainPrefix::new(tokens);
    }

    let mut has_analyze = false;
    let mut malformed_options = false;
    let mut i = 1usize;

    while i < tokens.len() {
        let token = tokens[i];
        if token.kind == TokenKind::LParen {
            let mut depth = 1usize;
            i += 1;
            while i < tokens.len() && depth > 0 {
                match tokens[i].kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => depth -= 1,
                    TokenKind::Ident
                        if tokens[i].text(src).eq_ignore_ascii_case("ANALYZE")
                            || tokens[i].text(src).eq_ignore_ascii_case("ANALYSE") =>
                    {
                        has_analyze = true;
                    }
                    _ => {}
                }
                i += 1;
            }
            if depth > 0 {
                malformed_options = true;
            }
            continue;
        }
        if token.kind == TokenKind::Ident {
            let word = token.text(src);
            if word.eq_ignore_ascii_case("FORMAT") {
                if i + 1 >= tokens.len() {
                    malformed_options = true;
                }
                i = (i + 2).min(tokens.len());
                continue;
            }
            if word.eq_ignore_ascii_case("ANALYZE") || word.eq_ignore_ascii_case("ANALYSE") {
                has_analyze = true;
                i += 1;
                continue;
            }
            if word.eq_ignore_ascii_case("VERBOSE")
                || word.eq_ignore_ascii_case("COSTS")
                || word.eq_ignore_ascii_case("SETTINGS")
                || word.eq_ignore_ascii_case("GENERIC_PLAN")
                || word.eq_ignore_ascii_case("BUFFERS")
                || word.eq_ignore_ascii_case("SERIALIZE")
                || word.eq_ignore_ascii_case("WAL")
                || word.eq_ignore_ascii_case("TIMING")
                || word.eq_ignore_ascii_case("SUMMARY")
                || word.eq_ignore_ascii_case("MEMORY")
            {
                i += 1;
                continue;
            }
        }
        break;
    }

    if i >= tokens.len() {
        malformed_options = true;
    }

    ExplainPrefix {
        unwrapped: &tokens[i..],
        had_explain: true,
        has_analyze,
        malformed_options,
    }
}

fn is_cypher_version_token(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return false;
    };
    if !matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit) {
        return false;
    }
    let text = tok.text(src);
    if !text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !text.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some(next) = tokens.get(index + 1)
        && next.span.start == tok.span.end
        && next.kind != TokenKind::Semicolon
    {
        return false;
    }
    true
}

/// Strips Cypher `CYPHER <version>`, `EXPLAIN`, and `PROFILE` prefixes.
#[must_use]
pub fn unwrap_cypher_prefix<'a>(tokens: &'a [Token], src: &str) -> ExplainPrefix<'a> {
    let mut i = 0usize;
    let mut had_explain = false;
    let mut has_analyze = false;
    let mut malformed_options = false;
    let mut consumed_prefix = false;

    while i < tokens.len() {
        let tok = tokens[i];
        if tok.kind != TokenKind::Ident {
            break;
        }
        let word = tok.text(src);
        if word.eq_ignore_ascii_case("CYPHER") {
            if !is_cypher_version_token(tokens, i + 1, src) {
                malformed_options = true;
                break;
            }
            i += 2;
            consumed_prefix = true;
            continue;
        }
        if word.eq_ignore_ascii_case("EXPLAIN") {
            had_explain = true;
            consumed_prefix = true;
            i += 1;
            continue;
        }
        if word.eq_ignore_ascii_case("PROFILE") {
            has_analyze = true;
            consumed_prefix = true;
            i += 1;
            continue;
        }
        break;
    }

    if consumed_prefix && i >= tokens.len() {
        malformed_options = true;
    }

    ExplainPrefix {
        unwrapped: &tokens[i..],
        had_explain,
        has_analyze,
        malformed_options,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DialectConfig, Lexer};

    extern crate alloc;
    use alloc::vec::Vec;

    fn lex(src: &str, cfg: DialectConfig) -> Vec<Token> {
        Lexer::new(src, cfg).non_trivia().collect()
    }

    #[test]
    fn sql_explain_unwraps_options_and_flags_any_analyze() {
        let src = "EXPLAIN (ANALYZE false, FORMAT JSON) SELECT 1";
        let tokens = lex(src, DialectConfig::SQL_POSTGRES);
        let prefix = unwrap_sql_explain(&tokens, src);
        assert!(prefix.had_explain);
        assert!(prefix.has_analyze);
        assert!(!prefix.malformed_options);
        assert_eq!(prefix.unwrapped[0].text(src), "SELECT");

        let bare = "EXPLAIN ANALYSE DELETE FROM t";
        let bare_tokens = lex(bare, DialectConfig::SQL_POSTGRES);
        let bare_prefix = unwrap_sql_explain(&bare_tokens, bare);
        assert!(bare_prefix.had_explain);
        assert!(bare_prefix.has_analyze);
        assert!(!bare_prefix.malformed_options);
        assert_eq!(bare_prefix.unwrapped[0].text(bare), "DELETE");

        let plan_only = "EXPLAIN FORMAT JSON SELECT 1";
        let plan_tokens = lex(plan_only, DialectConfig::SQL_POSTGRES);
        let plan_prefix = unwrap_sql_explain(&plan_tokens, plan_only);
        assert!(plan_prefix.had_explain);
        assert!(!plan_prefix.has_analyze);
        assert!(!plan_prefix.malformed_options);
        assert_eq!(plan_prefix.unwrapped[0].text(plan_only), "SELECT");

        let unclosed = "EXPLAIN (ANALYZE";
        let unclosed_tokens = lex(unclosed, DialectConfig::SQL_POSTGRES);
        let unclosed_prefix = unwrap_sql_explain(&unclosed_tokens, unclosed);
        assert!(unclosed_prefix.had_explain);
        assert!(unclosed_prefix.has_analyze);
        assert!(unclosed_prefix.malformed_options);
        assert!(unclosed_prefix.unwrapped.is_empty());

        let dangling = "EXPLAIN FORMAT";
        let dangling_tokens = lex(dangling, DialectConfig::SQL_POSTGRES);
        let dangling_prefix = unwrap_sql_explain(&dangling_tokens, dangling);
        assert!(dangling_prefix.malformed_options);
        assert!(dangling_prefix.unwrapped.is_empty());

        let duplicate_options = "EXPLAIN (ANALYZE off, ANALYZE) UPDATE t SET c = NULL";
        let dup_tokens = lex(duplicate_options, DialectConfig::SQL_POSTGRES);
        let dup_prefix = unwrap_sql_explain(&dup_tokens, duplicate_options);
        assert!(dup_prefix.had_explain);
        assert!(dup_prefix.has_analyze);
        assert!(!dup_prefix.malformed_options);
        assert_eq!(dup_prefix.unwrapped[0].text(duplicate_options), "UPDATE");

        let commented_analyze = "EXPLAIN (/* ANALYZE */ COSTS false) SELECT 1";
        let commented_tokens = lex(commented_analyze, DialectConfig::SQL_POSTGRES);
        let commented_prefix = unwrap_sql_explain(&commented_tokens, commented_analyze);
        assert!(commented_prefix.had_explain);
        assert!(!commented_prefix.has_analyze);
        assert!(!commented_prefix.malformed_options);
    }

    #[test]
    fn cypher_prefix_unwraps_version_explain_and_profile() {
        let src = "CYPHER 25 EXPLAIN MATCH (n) RETURN n";
        let tokens = lex(src, DialectConfig::CYPHER_NEO4J);
        let prefix = unwrap_cypher_prefix(&tokens, src);
        assert!(prefix.had_explain);
        assert!(!prefix.has_analyze);
        assert!(!prefix.malformed_options);
        assert_eq!(prefix.unwrapped[0].text(src), "MATCH");

        let prof = "CYPHER 5 PROFILE MATCH (n) RETURN n";
        let prof_tokens = lex(prof, DialectConfig::CYPHER_NEO4J);
        let prof_prefix = unwrap_cypher_prefix(&prof_tokens, prof);
        assert!(!prof_prefix.had_explain);
        assert!(prof_prefix.has_analyze);
        assert!(!prof_prefix.malformed_options);
        assert_eq!(prof_prefix.unwrapped[0].text(prof), "MATCH");

        let bad_ver = "CYPHER x MATCH (n) RETURN n";
        let bad_tokens = lex(bad_ver, DialectConfig::CYPHER_NEO4J);
        let bad_prefix = unwrap_cypher_prefix(&bad_tokens, bad_ver);
        assert!(bad_prefix.malformed_options);
    }
}
