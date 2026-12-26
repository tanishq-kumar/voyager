//! PostgreSQL SQL/PGQ identifier, graph-name and literal rules.

use super::{IdentKind, invalid_identifier, is_ascii_plain_identifier, reject_empty_or_nul};
use crate::error::Result;

/// Returns `true` when `value` is a plain ASCII PostgreSQL identifier.
pub fn is_plain_identifier(value: &str) -> bool {
    is_ascii_plain_identifier(value)
}

/// Validates an unquoted PostgreSQL SQL/PGQ graph name.
///
/// Graph names are emitted unquoted, so they must match
/// `[A-Za-z_][A-Za-z0-9_]{0,62}`.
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
            "graph names must be 1-63 ASCII letters, digits, or underscores starting with a letter or underscore",
        ))
    }
}

/// Formats a PostgreSQL identifier, always double quoted with embedded quotes doubled.
///
/// Empty identifiers and NUL bytes are rejected.
pub fn quote_ident(value: &str) -> Result<String> {
    reject_empty_or_nul(IdentKind::Alias, value)?;
    Ok(format!("\"{}\"", value.replace('"', "\"\"")))
}

/// Formats an index, constraint or sequence identifier.
///
/// These names also reject line breaks so they cannot split a DDL statement.
pub fn quote_object_ident(kind: IdentKind, value: &str) -> Result<String> {
    reject_empty_or_nul(kind, value)?;
    if value.contains('\r') || value.contains('\n') {
        return Err(invalid_identifier(
            kind,
            value,
            "line breaks are not allowed in an index, constraint, or sequence name",
        ));
    }
    quote_ident(value)
}

fn is_valid_pre_quoted(segment: &str) -> bool {
    let bytes = segment.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return false;
    }
    let interior = &bytes[1..bytes.len() - 1];
    let mut index = 0;
    while index < interior.len() {
        if interior[index] == b'"' {
            if index + 1 < interior.len() && interior[index + 1] == b'"' {
                index += 2;
            } else {
                return false;
            }
        } else {
            index += 1;
        }
    }
    true
}

/// Formats a possibly schema-qualified SQL identifier.
///
/// Segments are split on every dot. A segment already wrapped in double quotes
/// is preserved only when every interior double quote is paired (`""`); any
/// other segment is double quoted with embedded quotes doubled. Empty
/// identifiers, empty segments and NUL bytes are rejected.
pub fn quote_qualified_ident_preserving_valid_quoted(identifier: &str) -> Result<String> {
    reject_empty_or_nul(IdentKind::Alias, identifier)?;
    let segments: Vec<&str> = identifier.split('.').collect();
    if segments.iter().any(|segment| segment.is_empty()) {
        return Err(invalid_identifier(
            IdentKind::Alias,
            identifier,
            "identifier segments must not be empty",
        ));
    }
    let mut quoted = Vec::with_capacity(segments.len());
    for segment in segments {
        if is_valid_pre_quoted(segment) {
            quoted.push(segment.to_string());
        } else {
            quoted.push(quote_ident(segment)?);
        }
    }
    Ok(quoted.join("."))
}

/// Quotes a PostgreSQL single-quoted string literal.
///
/// Single quotes are doubled and NUL bytes and backslashes are rejected so the
/// literal behaves the same regardless of `standard_conforming_strings`.
pub fn quote_string_literal(value: &str) -> Result<String> {
    if value.contains('\0') {
        return Err(invalid_identifier(
            IdentKind::Property,
            value,
            "literal must not contain a NUL byte",
        ));
    }
    if value.contains('\\') {
        return Err(invalid_identifier(
            IdentKind::Property,
            value,
            "literal must not contain a backslash",
        ));
    }
    Ok(format!("'{}'", value.replace('\'', "''")))
}

/// Validates a PostgreSQL text-search configuration name.
///
/// Accepts `name` or `schema.name` where each part matches
/// `[A-Za-z_][A-Za-z0-9_]{0,62}`. Matching is case-insensitive because
/// PostgreSQL folds unquoted identifiers.
pub fn validate_pg_regconfig(regconfig: &str) -> Result<()> {
    let valid_part = |part: &str| {
        let bytes = part.as_bytes();
        !bytes.is_empty()
            && bytes.len() <= 63
            && (bytes[0] == b'_' || bytes[0].is_ascii_alphabetic())
            && bytes[1..]
                .iter()
                .all(|byte| *byte == b'_' || byte.is_ascii_alphanumeric())
    };
    let mut parts = regconfig.split('.');
    let first = parts.next().unwrap_or("");
    let valid = valid_part(first)
        && match parts.next() {
            None => true,
            Some(second) => valid_part(second) && parts.next().is_none(),
        };
    if valid {
        Ok(())
    } else {
        Err(invalid_identifier(
            IdentKind::Analyzer,
            regconfig,
            "text-search configurations must be a plain identifier or schema.name of 1-63 ASCII letters, digits, or underscores per part",
        ))
    }
}

/// Wraps `body` in a dollar-quoted string literal whose tag does not occur in `body`.
pub fn dollar_quote(body: &str, tag: &str) -> String {
    let base = if !tag.is_empty()
        && tag
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        tag
    } else {
        "voyager"
    };
    let mut suffix = 0usize;
    loop {
        let candidate = if suffix == 0 {
            format!("${base}$")
        } else {
            format!("${base}_{suffix}$")
        };
        if !body.contains(&candidate) {
            return format!("{candidate}{body}{candidate}");
        }
        suffix += 1;
    }
}
