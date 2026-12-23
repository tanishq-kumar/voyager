//! Dialect lexing and Cypher `\uXXXX` pre-lex decoding for statement governance.

use super::safety_net::{collect_cypher_backtick_spans, collect_sql_dollar_spans};
use voyager_lex::{DialectConfig, LexErrorKind, Lexer, Span, Token, TokenKind, WhitespaceMode};

/// Defensive recursion cap for nested `cypher()` governance classification.
pub(crate) const MAX_GOVERNANCE_DEPTH: usize = 8;

pub(crate) struct LexedStatement {
    pub(crate) tokens: Vec<Token>,
    pub(crate) line_comments: Vec<Span>,
    pub(crate) saw_nested_block_comment: bool,
    pub(crate) saw_unterminated_block_comment: bool,
    pub(crate) saw_error: bool,
}

/// Lexes `statement` into non-trivia tokens under `dialect`, optionally retaining
/// [`TokenKind::LineComment`] spans for cross-dialect anomaly suppression.
pub(crate) fn lex_statement_tokens(
    statement: &str,
    dialect: DialectConfig,
    collect_line_comments: bool,
) -> LexedStatement {
    let mut tokens = Vec::with_capacity((statement.len() / 4).max(8));
    let mut line_comments = Vec::new();
    let mut saw_nested_block_comment = false;
    let mut saw_unterminated_block_comment = false;
    let mut saw_error = false;

    for tok in Lexer::new(statement, dialect) {
        match tok.kind {
            TokenKind::BlockComment { nested } => {
                if nested {
                    saw_nested_block_comment = true;
                }
            }
            TokenKind::LineComment => {
                if collect_line_comments {
                    line_comments.push(tok.span);
                }
            }
            TokenKind::Whitespace | TokenKind::Newline => {}
            TokenKind::Error(kind) => {
                saw_error = true;
                if kind == LexErrorKind::UnterminatedBlockComment {
                    saw_unterminated_block_comment = true;
                }
                break;
            }
            _ => tokens.push(tok),
        }
    }

    LexedStatement {
        tokens,
        line_comments,
        saw_nested_block_comment,
        saw_unterminated_block_comment,
        saw_error,
    }
}

pub(crate) fn collect_cypher_ignored_anomaly_spans(
    cypher: &LexedStatement,
    src: &str,
) -> Vec<Span> {
    let mut spans = collect_cypher_backtick_spans(&cypher.tokens, src);
    spans.extend_from_slice(&cypher.line_comments);
    spans
}

pub(crate) fn collect_sql_ignored_anomaly_spans(sql: &LexedStatement) -> Vec<Span> {
    let mut spans = collect_sql_dollar_spans(&sql.tokens);
    spans.extend_from_slice(&sql.line_comments);
    spans
}

pub(crate) fn sql_postgres_with_cypher_whitespace() -> DialectConfig {
    let mut cfg = DialectConfig::SQL_POSTGRES;
    cfg.whitespace_mode = WhitespaceMode::Unicode;
    cfg
}

pub(crate) fn contains_cypher_only_whitespace(statement: &str) -> bool {
    statement
        .chars()
        .any(|c| !c.is_ascii() && c.is_whitespace())
}

/// Decodes the `\uXXXX` escapes that Cypher engines process before tokenizing.
pub(crate) fn decode_cypher_unicode_escapes(statement: &str) -> Option<String> {
    if !statement.contains("\\u") {
        return None;
    }
    let chars: Vec<char> = statement.chars().collect();
    let mut decoded = String::with_capacity(statement.len());
    let mut changed = false;
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' {
            if chars.get(index + 1) == Some(&'u')
                && let Some(decoded_ch) = decode_cypher_unicode_escape_at(&chars, index)
            {
                decoded.push(decoded_ch);
                index += decoded_ch.len_utf16() * 6;
                changed = true;
                continue;
            }
            decoded.push(ch);
            index += 1;
            if let Some(next) = chars.get(index) {
                decoded.push(*next);
                index += 1;
            }
            continue;
        }
        decoded.push(ch);
        index += 1;
    }
    if !changed || lex_statement_tokens(&decoded, DialectConfig::CYPHER_NEO4J, true).saw_error {
        return None;
    }
    Some(decoded)
}

fn decode_cypher_unicode_escape_at(chars: &[char], index: usize) -> Option<char> {
    let code_unit = |start: usize| -> Option<u32> {
        let hex: String = chars.get(start..start + 4)?.iter().collect();
        if !hex.chars().all(|ch| ch.is_ascii_hexdigit()) {
            return None;
        }
        u32::from_str_radix(&hex, 16).ok()
    };
    let high = code_unit(index + 2)?;
    if (0xD800..=0xDBFF).contains(&high) {
        if chars.get(index + 6) != Some(&'\\') || chars.get(index + 7) != Some(&'u') {
            return None;
        }
        let low = code_unit(index + 8)?;
        if (0xDC00..=0xDFFF).contains(&low) {
            let combined = 0x10000 + ((high - 0xD800) << 10) + (low - 0xDC00);
            return char::from_u32(combined);
        }
        return None;
    }
    char::from_u32(high)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cypher_unicode_escape_decoder_matches_engine_forms() {
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 1 AS a\u0062").as_deref(),
            Some("RETURN 1 AS ab")
        );
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 1 AS a\u0062\u0063").as_deref(),
            Some("RETURN 1 AS abc")
        );
        assert_eq!(decode_cypher_unicode_escapes(r"a\\u0044"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"a\U00000062"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"a\u00ZZ"), None);
        assert_eq!(decode_cypher_unicode_escapes("plain text"), None);
        assert_eq!(
            decode_cypher_unicode_escapes(r"RETURN 'a\uD83D\uDE00'").as_deref(),
            Some("RETURN 'a\u{1f600}'")
        );
        assert_eq!(
            decode_cypher_unicode_escapes(r"\uD800\uDC00").as_deref(),
            Some("\u{10000}")
        );
        assert_eq!(decode_cypher_unicode_escapes(r"\uD800xxDC00"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"RETURN '\u0027'"), None);
        assert_eq!(decode_cypher_unicode_escapes(r"RETURN '\u005c'"), None);
    }
}
