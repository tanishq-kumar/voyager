//! openCypher identifier and literal rules for Neo4j 5, Cypher 25, Memgraph and Relate.

use super::{IdentKind, invalid_identifier, is_plain_identifier, reject_empty_or_nul};
use crate::error::Result;

fn check_identifier(value: &str) -> Result<()> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    if value.contains('\r') || value.contains('\n') {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "line breaks are not allowed in a Cypher identifier",
        ));
    }
    if value.contains("\\u") || value.contains("\\U") {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "unicode escape sequences are not allowed in a Cypher identifier",
        ));
    }
    Ok(())
}

/// Returns `true` when `value` is a plain Cypher identifier.
pub fn is_plain(value: &str) -> bool {
    is_plain_identifier(value)
}

/// Formats a Cypher label, property or alias.
///
/// Plain identifiers are emitted bare; every other identifier is backtick
/// quoted with embedded backticks doubled. Empty names, NUL bytes, line breaks
/// and Cypher unicode escape sequences are rejected.
pub fn quote_ident(value: &str) -> Result<String> {
    check_identifier(value)?;
    if is_plain_identifier(value) {
        Ok(value.to_string())
    } else {
        Ok(format!("`{}`", value.replace('`', "``")))
    }
}

/// Formats a Cypher identifier with backticks even when it is plain.
///
/// Rejects NUL bytes and Cypher `\uXXXX` / `\UXXXXXXXX` unicode escape
/// sequences; empty names and line breaks are backtick-quoted.
pub fn quote_ident_always(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "identifier must not contain a NUL byte",
        ));
    }
    if value.contains("\\u") || value.contains("\\U") {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "unicode escape sequences are not allowed in a Cypher identifier",
        ));
    }
    Ok(format!("`{}`", value.replace('`', "``")))
}

/// Validates an index or constraint name, which also rejects C0 control characters.
pub fn validate_object_name(kind: IdentKind, value: &str) -> Result<()> {
    check_identifier(value)?;
    if value.chars().any(|c| c.is_control()) {
        return Err(invalid_identifier(
            kind,
            value,
            "control characters are not allowed in an index or constraint name",
        ));
    }
    Ok(())
}

/// Validates a Neo4j full-text analyzer name.
pub fn validate_analyzer(analyzer: &str) -> Result<()> {
    let valid = !analyzer.is_empty()
        && analyzer.len() <= 64
        && analyzer
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if valid {
        Ok(())
    } else {
        Err(invalid_identifier(
            IdentKind::Analyzer,
            analyzer,
            "analyzers must be 1-64 ASCII letters, digits, underscores, or hyphens",
        ))
    }
}

/// Quotes a Cypher string literal.
///
/// Backslashes and single quotes are escaped with a backslash. NUL bytes and
/// unicode escape sequences are rejected so the emitted literal cannot be
/// reinterpreted by the lexer.
pub fn quote_string_literal(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(invalid_identifier(
            IdentKind::Property,
            value,
            "literal must not contain a NUL byte",
        ));
    }
    if value.contains("\\u") || value.contains("\\U") {
        return Err(invalid_identifier(
            IdentKind::Property,
            value,
            "literal must not contain unicode escape sequences",
        ));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            other => quoted.push(other),
        }
    }
    quoted.push('\'');
    Ok(quoted)
}
