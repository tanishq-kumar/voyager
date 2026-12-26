//! DuckDB / DuckPGQ identifier, graph-name and literal rules.

use super::{IdentKind, invalid_identifier, reject_empty_or_nul};
use crate::error::{Error, Result};

/// Returns `true` when `value` is a plain DuckDB identifier.
pub fn is_plain_identifier(value: &str) -> bool {
    super::is_ascii_plain_identifier(value)
}

/// Validates a DuckPGQ property-graph name.
///
/// Property graphs use the unquoted form `CREATE PROPERTY GRAPH <name>`, so the
/// name must match `[A-Za-z_][A-Za-z0-9_]{0,62}`.
pub fn validate_graph_name(value: &str) -> Result<()> {
    let bytes = value.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0] == b'_' || bytes[0].is_ascii_alphabetic())
        && bytes[1..]
            .iter()
            .all(|byte| *byte == b'_' || byte.is_ascii_alphanumeric());
    if valid {
        Ok(())
    } else {
        let quote_note = if value.contains('\'') || value.contains('"') || value.contains('`') {
            " Names containing a single quote, double quote, or backtick are not allowed."
        } else {
            ""
        };
        Err(Error::InvalidInput(format!(
            "Invalid graph name {value:?} for DuckPGQ: graph names must be 1-63 ASCII letters, digits, or underscores starting with a letter or underscore.{quote_note}"
        )))
    }
}

/// Formats a DuckDB table, column, index, constraint or sequence identifier.
///
/// Identifiers are always double quoted with embedded double quotes doubled.
pub fn quote_ident(value: &str) -> Result<String> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    Ok(format!("\"{}\"", value.replace('"', "\"\"")))
}

/// Validates an index, constraint or sequence name, which also rejects line breaks.
pub fn validate_object_name(kind: IdentKind, value: &str) -> Result<()> {
    reject_empty_or_nul(kind, value)?;
    if value.contains('\r') || value.contains('\n') {
        return Err(invalid_identifier(
            kind,
            value,
            "line breaks are not allowed in an index, constraint, or sequence name",
        ));
    }
    Ok(())
}

/// Quotes a DuckDB single-quoted string literal.
pub fn quote_string_literal(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(invalid_identifier(
            IdentKind::Property,
            value,
            "literal must not contain a NUL byte",
        ));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}
