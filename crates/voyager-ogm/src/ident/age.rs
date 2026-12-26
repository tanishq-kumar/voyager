//! Apache AGE identifier, graph-name and literal rules.

use super::{IdentKind, invalid_identifier, reject_empty_or_nul, sql_pgq};
use crate::error::Result;

/// Returns `true` when `value` is a valid Apache AGE graph name.
///
/// The 1-63 ASCII identifier rule is the existing Apache AGE rule; the engine's
/// 3-63 rule with dots and hyphens is applied separately.
pub fn is_valid_graph_name(value: &str) -> bool {
    validate_graph_name(value).is_ok()
}

/// Validates an Apache AGE graph name.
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
        Err(invalid_identifier(
            IdentKind::GraphName,
            value,
            "Apache AGE graph names must be 1-63 ASCII letters, digits, or underscores starting with a letter or underscore",
        ))
    }
}

/// Formats a label or index name, always double quoted.
pub fn quote_ident(value: &str) -> Result<String> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    if value.contains('\r') || value.contains('\n') {
        return Err(invalid_identifier(
            IdentKind::Alias,
            value,
            "line breaks are not allowed in an Apache AGE identifier",
        ));
    }
    sql_pgq::quote_ident(value)
}

/// Formats a graph name as a PostgreSQL string literal for `cypher('<name>', ...)`.
pub fn quote_graph_name_literal(value: &str) -> Result<String> {
    validate_graph_name(value)?;
    sql_pgq::quote_string_literal(value)
}

/// Formats a graph name as a PostgreSQL schema identifier.
pub fn quote_graph_name_schema(value: &str) -> Result<String> {
    validate_graph_name(value)?;
    sql_pgq::quote_ident(value)
}

/// Formats a property key as a PostgreSQL string literal.
pub fn quote_property_key_literal(value: &str) -> Result<String> {
    sql_pgq::quote_string_literal(value)
}

/// Validates an Apache AGE / PostgreSQL text-search analyzer configuration.
pub fn validate_analyzer(analyzer: &str) -> Result<()> {
    sql_pgq::validate_pg_regconfig(analyzer)
}
