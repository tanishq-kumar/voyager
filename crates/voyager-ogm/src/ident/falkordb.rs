//! FalkorDB identifier, graph-name and literal rules.

use super::{IdentKind, invalid_identifier, is_ascii_plain_identifier, reject_empty_or_nul};
use crate::error::{Error, Result};

/// Maximum length (in ASCII characters) accepted by FalkorDB `GRAPH.CONSTRAINT`
/// for a label, relationship type, or property name.
pub const MAX_CONSTRAINT_TOKEN_LEN: usize = 512;

/// Returns `true` when `value` is a plain ASCII FalkorDB identifier.
pub fn is_plain_identifier(value: &str) -> bool {
    is_ascii_plain_identifier(value)
}

/// Validates a FalkorDB `GRAPH.CONSTRAINT` label, relationship type, or property name.
///
/// FalkorDB's `GRAPH.CONSTRAINT CREATE|DROP` command accepts only plain ASCII
/// identifiers (`[A-Za-z_][A-Za-z0-9_]*`) of 1-512 characters.
pub fn validate_constraint_token(kind: IdentKind, value: &str) -> Result<()> {
    if value.len() <= MAX_CONSTRAINT_TOKEN_LEN && is_ascii_plain_identifier(value) {
        Ok(())
    } else {
        Err(invalid_identifier(
            kind,
            value,
            "FalkorDB GRAPH.CONSTRAINT tokens must be 1-512 ASCII letters, digits, or underscores starting with a letter or underscore",
        ))
    }
}

/// Validates a FalkorDB graph name used in text commands.
///
/// Text commands such as `GRAPH.CONSTRAINT CREATE <graph> ...` interpolate the
/// graph name as one whitespace-delimited token, so it must match
/// `[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}`. Binary RESP graph keys are not
/// restricted by this rule.
pub fn validate_graph_name(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0] == b'_' || bytes[0].is_ascii_alphanumeric())
        && bytes[1..].iter().all(|byte| {
            *byte == b'_' || *byte == b'.' || *byte == b'-' || byte.is_ascii_alphanumeric()
        });
    if valid {
        Ok(())
    } else {
        Err(invalid_identifier(
            IdentKind::GraphName,
            value,
            "FalkorDB text graph names must be 1-128 ASCII letters, digits, underscores, dots, or hyphens starting with a letter, digit, or underscore",
        ))
    }
}

/// Formats a Cypher label, property or map key for FalkorDB.
///
/// Plain ASCII identifiers are emitted bare. Other identifiers are backtick
/// quoted. FalkorDB does not support escaping a backtick inside a backtick
/// identifier, so names containing a backtick are rejected.
pub fn quote_ident(value: &str) -> Result<String> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    if value.contains('`') {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "FalkorDB identifiers cannot contain a backtick",
        ));
    }
    if is_ascii_plain_identifier(value) {
        Ok(value.to_string())
    } else {
        Ok(format!("`{value}`"))
    }
}

/// Quotes a double-quoted FalkorDB string literal.
pub fn quote_string_literal(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "Invalid FalkorDB string literal {value:?}: literal must not contain a NUL byte"
        )));
    }
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    Ok(quoted)
}
