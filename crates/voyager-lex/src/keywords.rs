//! Case-insensitive SQL and Cypher keyword lookup tables.

/// Sorted uppercase SQL keywords (including SQL/PGQ terms).
const SQL_KEYWORDS: &[&str] = &[
    "ADD",
    "ALL",
    "ALTER",
    "AND",
    "ANY",
    "ARRAY",
    "AS",
    "ASC",
    "BEGIN",
    "BETWEEN",
    "BY",
    "CALL",
    "CASE",
    "CAST",
    "CHECK",
    "COLUMN",
    "COLUMNS",
    "COMMIT",
    "CONSTRAINT",
    "COPY",
    "CREATE",
    "CROSS",
    "CURRENT",
    "DEFAULT",
    "DELETE",
    "DESC",
    "DESTINATION",
    "DISTINCT",
    "DO",
    "DROP",
    "EDGE",
    "ELSE",
    "END",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FILTER",
    "FOR",
    "FOREIGN",
    "FROM",
    "FULL",
    "GRANT",
    "GRAPH_TABLE",
    "GROUP",
    "HAVING",
    "IF",
    "IN",
    "INDEX",
    "INNER",
    "INSERT",
    "INTO",
    "IS",
    "JOIN",
    "KEY",
    "LABEL",
    "LEFT",
    "LIKE",
    "LIMIT",
    "MATCH",
    "MERGE",
    "NOT",
    "NULL",
    "OFFSET",
    "ON",
    "OR",
    "ORDER",
    "OUTER",
    "PRIMARY",
    "PROPERTIES",
    "PROPERTY",
    "REFERENCES",
    "RETURNING",
    "REVOKE",
    "RIGHT",
    "ROLLBACK",
    "ROW",
    "ROWS",
    "SELECT",
    "SET",
    "SHOW",
    "SOURCE",
    "START",
    "TABLE",
    "TABLES",
    "THEN",
    "TO",
    "TRANSACTION",
    "TRUE",
    "TRUNCATE",
    "UNION",
    "UNIQUE",
    "UPDATE",
    "USING",
    "VALUES",
    "VERTEX",
    "WHEN",
    "WHERE",
    "WITH",
];

/// Sorted uppercase openCypher / Cypher 25 / ISO GQL keywords.
const CYPHER_KEYWORDS: &[&str] = &[
    "ACYCLIC",
    "ALL",
    "AND",
    "ANY",
    "AS",
    "ASC",
    "ASCENDING",
    "BY",
    "CALL",
    "CASE",
    "CONSTRAINT",
    "CONTAINS",
    "COUNT",
    "CREATE",
    "CYPHER",
    "DELETE",
    "DESC",
    "DESCENDING",
    "DETACH",
    "DIFFERENT",
    "DISTINCT",
    "DROP",
    "ELEMENTS",
    "ELSE",
    "END",
    "ENDS",
    "EXISTS",
    "EXPLAIN",
    "FALSE",
    "FILTER",
    "FINISH",
    "FOR",
    "FOREACH",
    "GRAPH",
    "IN",
    "INDEX",
    "IS",
    "LABELED",
    "LET",
    "LIMIT",
    "LOAD",
    "MATCH",
    "MERGE",
    "NEXT",
    "NODETACH",
    "NONE",
    "NOT",
    "NULL",
    "ON",
    "OPTIONAL",
    "OR",
    "ORDER",
    "PROFILE",
    "REDUCE",
    "RELATIONSHIPS",
    "REMOVE",
    "REPEATABLE",
    "RETURN",
    "SET",
    "SHORTEST",
    "SINGLE",
    "SKIP",
    "STARTS",
    "THEN",
    "TRANSACTIONS",
    "TRUE",
    "UNION",
    "UNIQUE",
    "UNWIND",
    "USE",
    "WHEN",
    "WHERE",
    "WITH",
    "XOR",
    "YIELD",
];

#[inline]
fn contains_ascii_ignore_case(table: &[&str], ident: &str) -> bool {
    if !ident.is_ascii() || ident.is_empty() {
        return false;
    }
    table
        .binary_search_by(|entry| {
            let mut ea = entry.bytes();
            let mut ib = ident.bytes();
            loop {
                match (ea.next(), ib.next()) {
                    (Some(a), Some(b)) => {
                        let cmp = a.cmp(&b.to_ascii_uppercase());
                        if cmp != core::cmp::Ordering::Equal {
                            return cmp;
                        }
                    }
                    (None, None) => return core::cmp::Ordering::Equal,
                    (None, Some(_)) => return core::cmp::Ordering::Less,
                    (Some(_), None) => return core::cmp::Ordering::Greater,
                }
            }
        })
        .is_ok()
}

/// Returns `true` if `ident` matches a known SQL / SQL-PGQ keyword (ASCII case-insensitive).
#[inline]
pub fn is_sql_keyword(ident: &str) -> bool {
    contains_ascii_ignore_case(SQL_KEYWORDS, ident)
}

/// Returns `true` if `ident` matches a known openCypher / Cypher 25 / ISO GQL keyword (ASCII case-insensitive).
#[inline]
pub fn is_cypher_keyword(ident: &str) -> bool {
    contains_ascii_ignore_case(CYPHER_KEYWORDS, ident)
}
