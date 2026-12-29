//! PostgreSQL SQL/PGQ identifier, graph-name and literal rules.

use super::{
    IdentKind, invalid_identifier, is_ascii_plain_identifier, is_lowercase_ascii_plain_identifier,
    reject_empty_or_nul,
};
use crate::error::Result;

/// Sorted lowercase PostgreSQL keywords across all `pg_get_keywords()`
/// categories (`C`, `R`, `T`, `U`) generated from live PostgreSQL 19 via
/// `SELECT DISTINCT lower(word) FROM pg_get_keywords() ORDER BY 1`
/// (511 entries; strict superset of PostgreSQL 18's 494 entries). Any matching
/// constraint, index, or sequence name is double-quoted rather than emitted bare.
const PG_KEYWORDS: &[&str] = &[
    "abort",
    "absent",
    "absolute",
    "access",
    "action",
    "add",
    "admin",
    "after",
    "aggregate",
    "all",
    "also",
    "alter",
    "always",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asensitive",
    "assertion",
    "assignment",
    "asymmetric",
    "at",
    "atomic",
    "attach",
    "attribute",
    "authorization",
    "backward",
    "before",
    "begin",
    "between",
    "bigint",
    "binary",
    "bit",
    "boolean",
    "both",
    "breadth",
    "by",
    "cache",
    "call",
    "called",
    "cascade",
    "cascaded",
    "case",
    "cast",
    "catalog",
    "chain",
    "char",
    "character",
    "characteristics",
    "check",
    "checkpoint",
    "class",
    "close",
    "cluster",
    "coalesce",
    "collate",
    "collation",
    "column",
    "columns",
    "comment",
    "comments",
    "commit",
    "committed",
    "compression",
    "concurrently",
    "conditional",
    "configuration",
    "conflict",
    "connection",
    "constraint",
    "constraints",
    "content",
    "continue",
    "conversion",
    "copy",
    "cost",
    "create",
    "cross",
    "csv",
    "cube",
    "current",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "cursor",
    "cycle",
    "data",
    "database",
    "day",
    "deallocate",
    "dec",
    "decimal",
    "declare",
    "default",
    "defaults",
    "deferrable",
    "deferred",
    "definer",
    "delete",
    "delimiter",
    "delimiters",
    "depends",
    "depth",
    "desc",
    "destination",
    "detach",
    "dictionary",
    "disable",
    "discard",
    "distinct",
    "do",
    "document",
    "domain",
    "double",
    "drop",
    "each",
    "edge",
    "else",
    "empty",
    "enable",
    "encoding",
    "encrypted",
    "end",
    "enforced",
    "enum",
    "error",
    "escape",
    "event",
    "except",
    "exclude",
    "excluding",
    "exclusive",
    "execute",
    "exists",
    "explain",
    "expression",
    "extension",
    "external",
    "extract",
    "false",
    "family",
    "fetch",
    "filter",
    "finalize",
    "first",
    "float",
    "following",
    "for",
    "force",
    "foreign",
    "format",
    "forward",
    "freeze",
    "from",
    "full",
    "function",
    "functions",
    "generated",
    "global",
    "grant",
    "granted",
    "graph",
    "graph_table",
    "greatest",
    "group",
    "grouping",
    "groups",
    "handler",
    "having",
    "header",
    "hold",
    "hour",
    "identity",
    "if",
    "ignore",
    "ilike",
    "immediate",
    "immutable",
    "implicit",
    "import",
    "in",
    "include",
    "including",
    "increment",
    "indent",
    "index",
    "indexes",
    "inherit",
    "inherits",
    "initially",
    "inline",
    "inner",
    "inout",
    "input",
    "insensitive",
    "insert",
    "instead",
    "int",
    "integer",
    "intersect",
    "interval",
    "into",
    "invoker",
    "is",
    "isnull",
    "isolation",
    "join",
    "json",
    "json_array",
    "json_arrayagg",
    "json_exists",
    "json_object",
    "json_objectagg",
    "json_query",
    "json_scalar",
    "json_serialize",
    "json_table",
    "json_value",
    "keep",
    "key",
    "keys",
    "label",
    "language",
    "large",
    "last",
    "lateral",
    "leading",
    "leakproof",
    "least",
    "left",
    "level",
    "like",
    "limit",
    "listen",
    "load",
    "local",
    "localtime",
    "localtimestamp",
    "location",
    "lock",
    "locked",
    "logged",
    "lsn",
    "mapping",
    "match",
    "matched",
    "materialized",
    "maxvalue",
    "merge",
    "merge_action",
    "method",
    "minute",
    "minvalue",
    "mode",
    "month",
    "move",
    "name",
    "names",
    "national",
    "natural",
    "nchar",
    "nested",
    "new",
    "next",
    "nfc",
    "nfd",
    "nfkc",
    "nfkd",
    "no",
    "node",
    "none",
    "normalize",
    "normalized",
    "not",
    "nothing",
    "notify",
    "notnull",
    "nowait",
    "null",
    "nullif",
    "nulls",
    "numeric",
    "object",
    "objects",
    "of",
    "off",
    "offset",
    "oids",
    "old",
    "omit",
    "on",
    "only",
    "operator",
    "option",
    "options",
    "or",
    "order",
    "ordinality",
    "others",
    "out",
    "outer",
    "over",
    "overlaps",
    "overlay",
    "overriding",
    "owned",
    "owner",
    "parallel",
    "parameter",
    "parser",
    "partial",
    "partition",
    "partitions",
    "passing",
    "password",
    "path",
    "period",
    "placing",
    "plan",
    "plans",
    "policy",
    "portion",
    "position",
    "preceding",
    "precision",
    "prepare",
    "prepared",
    "preserve",
    "primary",
    "prior",
    "privileges",
    "procedural",
    "procedure",
    "procedures",
    "program",
    "properties",
    "property",
    "publication",
    "quote",
    "quotes",
    "range",
    "read",
    "real",
    "reassign",
    "recursive",
    "ref",
    "references",
    "referencing",
    "refresh",
    "reindex",
    "relationship",
    "relative",
    "release",
    "rename",
    "repack",
    "repeatable",
    "replace",
    "replica",
    "reset",
    "respect",
    "restart",
    "restrict",
    "return",
    "returning",
    "returns",
    "revoke",
    "right",
    "role",
    "rollback",
    "rollup",
    "routine",
    "routines",
    "row",
    "rows",
    "rule",
    "savepoint",
    "scalar",
    "schema",
    "schemas",
    "scroll",
    "search",
    "second",
    "security",
    "select",
    "sequence",
    "sequences",
    "serializable",
    "server",
    "session",
    "session_user",
    "set",
    "setof",
    "sets",
    "share",
    "show",
    "similar",
    "simple",
    "skip",
    "smallint",
    "snapshot",
    "some",
    "source",
    "split",
    "sql",
    "stable",
    "standalone",
    "start",
    "statement",
    "statistics",
    "stdin",
    "stdout",
    "storage",
    "stored",
    "strict",
    "string",
    "strip",
    "subscription",
    "substring",
    "support",
    "symmetric",
    "sysid",
    "system",
    "system_user",
    "table",
    "tables",
    "tablesample",
    "tablespace",
    "target",
    "temp",
    "template",
    "temporary",
    "text",
    "then",
    "ties",
    "time",
    "timestamp",
    "to",
    "trailing",
    "transaction",
    "transform",
    "treat",
    "trigger",
    "trim",
    "true",
    "truncate",
    "trusted",
    "type",
    "types",
    "uescape",
    "unbounded",
    "uncommitted",
    "unconditional",
    "unencrypted",
    "union",
    "unique",
    "unknown",
    "unlisten",
    "unlogged",
    "until",
    "update",
    "user",
    "using",
    "vacuum",
    "valid",
    "validate",
    "validator",
    "value",
    "values",
    "varchar",
    "variadic",
    "varying",
    "verbose",
    "version",
    "vertex",
    "view",
    "views",
    "virtual",
    "volatile",
    "wait",
    "when",
    "where",
    "whitespace",
    "window",
    "with",
    "within",
    "without",
    "work",
    "wrapper",
    "write",
    "xml",
    "xmlattributes",
    "xmlconcat",
    "xmlelement",
    "xmlexists",
    "xmlforest",
    "xmlnamespaces",
    "xmlparse",
    "xmlpi",
    "xmlroot",
    "xmlserialize",
    "xmltable",
    "year",
    "yes",
    "zone",
];

/// Returns `true` when `value` matches any PostgreSQL keyword from
/// `pg_get_keywords()` across all categories (`C`, `R`, `T`, `U`), ASCII
/// case-insensitively.
pub fn is_keyword(value: &str) -> bool {
    if !value.is_ascii() {
        return false;
    }
    PG_KEYWORDS
        .binary_search_by(|kw| {
            kw.bytes()
                .cmp(value.bytes().map(|byte| byte.to_ascii_lowercase()))
        })
        .is_ok()
}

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

/// Formats a PostgreSQL index, constraint, or sequence name unquoted only when
/// it matches `[a-z_][a-z0-9_]*` and is not a PostgreSQL keyword (all
/// `pg_get_keywords()` categories); otherwise validates and double-quotes it to
/// preserve case and avoid keyword collisions.
pub fn quote_object_ident_if_needed(kind: IdentKind, value: &str) -> Result<String> {
    if is_lowercase_ascii_plain_identifier(value) && !is_keyword(value) {
        Ok(value.to_string())
    } else {
        quote_object_ident(kind, value)
    }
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
