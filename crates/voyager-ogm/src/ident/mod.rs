//! Per-dialect identifier validation and quoting.
//!
//! Every statement emitter, DDL helper, driver and Python bridge validates and
//! quotes identifiers through this module so each engine follows one rule.
//! None of the module depends on a Cargo feature and it compiles with
//! `--no-default-features`.

use crate::error::{Error, Result};

pub mod age;
pub mod cypher;
pub mod duckdb;
pub mod falkordb;
pub mod iso_gql;
pub mod sql_pgq;

/// The role an identifier plays in a statement or command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IdentKind {
    /// A node label or relationship type.
    Label,
    /// A property or map key.
    Property,
    /// A graph name.
    GraphName,
    /// An index name.
    Index,
    /// A constraint name.
    Constraint,
    /// A transaction savepoint name.
    Savepoint,
    /// A full-text search analyzer name.
    Analyzer,
    /// A sequence name.
    Sequence,
    /// A table name.
    Table,
    /// A column name.
    Column,
    /// A query variable or projection alias.
    Alias,
    /// An ISO GQL graph type name.
    GraphType,
    /// A query parameter name.
    Parameter,
}

impl IdentKind {
    /// Returns the lowercase label used in validation error messages.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Label => "label",
            Self::Property => "property name",
            Self::GraphName => "graph name",
            Self::Index => "index name",
            Self::Constraint => "constraint name",
            Self::Savepoint => "savepoint name",
            Self::Analyzer => "analyzer",
            Self::Sequence => "sequence name",
            Self::Table => "table name",
            Self::Column => "column name",
            Self::Alias => "alias",
            Self::GraphType => "graph type name",
            Self::Parameter => "parameter name",
        }
    }
}

/// Returns `true` when `value` is a plain Unicode identifier.
///
/// A plain identifier starts with a Unicode letter or `_` and continues with
/// Unicode letters, digits, or `_`. Unicode letters are accepted because Cypher
/// and ISO GQL allow them.
pub fn is_plain_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// Returns `true` when `value` is a plain ASCII identifier.
///
/// A plain ASCII identifier matches `[A-Za-z_][A-Za-z0-9_]*`.
pub fn is_ascii_plain_identifier(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(*first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| *byte == b'_' || byte.is_ascii_alphanumeric())
}

/// Returns `true` when `value` is a lowercase plain ASCII identifier.
///
/// Matches `[a-z_][a-z0-9_]*`. Used by PostgreSQL and DuckDB object-name
/// quoting so identifiers with uppercase letters are double-quoted to preserve
/// case instead of being folded to lowercase.
pub fn is_lowercase_ascii_plain_identifier(value: &str) -> bool {
    let bytes = value.as_bytes();
    let Some(first) = bytes.first() else {
        return false;
    };
    if !(*first == b'_' || first.is_ascii_lowercase()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| *byte == b'_' || byte.is_ascii_digit() || byte.is_ascii_lowercase())
}

/// Returns `true` when `value` is one or more plain identifiers joined by single dots.
///
/// Examples: `toLower`, `date.truncate`, `apoc.coll.sum`.
pub fn is_dotted_identifier(value: &str) -> bool {
    !value.is_empty() && value.split('.').all(is_plain_identifier)
}

/// Validates a transaction savepoint name.
///
/// Savepoint names are emitted unquoted in `SAVEPOINT` / `ROLLBACK TO` /
/// `RELEASE` statements, so they must start with an ASCII letter or `_` and
/// continue with ASCII letters, digits, or `_`.
pub fn validate_savepoint_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let valid_start = chars
        .next()
        .map(|c| c.is_ascii_alphabetic() || c == '_')
        .unwrap_or(false);
    let valid_rest = chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if valid_start && valid_rest {
        Ok(())
    } else {
        Err(Error::InvalidInput(format!(
            "Invalid savepoint name {name:?}; expected an unquoted SQL identifier"
        )))
    }
}

pub(crate) fn reject_empty_or_nul(kind: IdentKind, value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Error::InvalidInput(format!(
            "Invalid {}: identifier must not be empty",
            kind.as_str()
        )));
    }
    if value.contains('\0') {
        return Err(Error::InvalidInput(format!(
            "Invalid {}: identifier must not contain a NUL byte",
            kind.as_str()
        )));
    }
    Ok(())
}

pub(crate) fn invalid_identifier(kind: IdentKind, value: &str, rule: &str) -> Error {
    Error::InvalidInput(format!("Invalid {} {value:?}: {rule}", kind.as_str()))
}
