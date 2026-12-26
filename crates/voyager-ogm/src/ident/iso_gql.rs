//! ISO GQL identifier rules.

use super::{IdentKind, invalid_identifier, reject_empty_or_nul};
use crate::error::Result;
use voyager_lex::{DialectConfig, Lexer, TokenKind};

/// Returns `true` when `value` is a plain ISO GQL identifier.
pub fn is_plain_identifier(value: &str) -> bool {
    super::is_plain_identifier(value)
}

fn check_identifier(value: &str) -> Result<()> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    if value.contains('\r') || value.contains('\n') {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "line breaks are not allowed in an ISO GQL identifier",
        ));
    }
    Ok(())
}

fn emitted_ident(value: &str) -> String {
    if is_plain_identifier(value) {
        value.to_string()
    } else {
        format!("\"{}\"", value.replace('"', "\"\""))
    }
}

fn quotes_as_single_token(quoted: &str) -> bool {
    let mut tokens = Lexer::new(quoted, DialectConfig::ISO_GQL).non_trivia();
    let Some(token) = tokens.next() else {
        return false;
    };
    if tokens.next().is_some() {
        return false;
    }
    matches!(
        token.kind,
        TokenKind::Ident | TokenKind::QuotedIdent | TokenKind::StringLit
    ) && token.text(quoted) == quoted
}

fn checked_quoted(value: &str, quoted: String) -> Result<String> {
    if quotes_as_single_token(&quoted) {
        Ok(quoted)
    } else {
        Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "cannot be emitted as one ISO GQL identifier token",
        ))
    }
}

/// Formats an ISO GQL identifier.
///
/// Plain Unicode identifiers are emitted bare; every other identifier uses the
/// double-quoted delimited form the ISO GQL emitter writes (embedded double
/// quotes doubled). Inputs whose delimited form cannot re-lex as one token are
/// rejected.
pub fn quote_ident(value: &str) -> Result<String> {
    check_identifier(value)?;
    checked_quoted(value, emitted_ident(value))
}

/// Formats an ISO GQL identifier as a delimited name even when it is plain.
pub fn quote_ident_always(value: &str) -> Result<String> {
    check_identifier(value)?;
    let quoted = format!("\"{}\"", value.replace('"', "\"\""));
    checked_quoted(value, quoted)
}

/// Validates an ISO GQL graph type name.
pub fn validate_graph_type_name(value: &str) -> Result<()> {
    quote_ident(value).map(|_| ())
}
