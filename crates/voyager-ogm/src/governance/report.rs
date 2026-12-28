//! Per-engine statement classification and reporting.
//!
//! [`classify_statement_verdict`] lexes a statement with the target engine's
//! lexical rules and classifies it into [`StatementClass`], setting the
//! mutation, destructive, schema and read-only flags used by policy evaluation.

use std::collections::HashSet;
use std::sync::OnceLock;

use voyager_lex::pg_params::decode_quoted_ident;
use voyager_lex::{
    DialectConfig, LexErrorKind, Lexer, Span, Token, TokenKind, is_pg_dollar_tag,
    unwrap_cypher_prefix, unwrap_sql_explain,
};

use super::cypher::{
    CALL_EXPRESSION_PREFIXES, CALL_EXPRESSION_WORDS, CALL_IDENTIFIER_KEYWORDS,
    DESTRUCTIVE_PROCEDURE_PREFIXES, DESTRUCTIVE_PROCEDURE_VERBS, FALKOR_READ_ONLY_PROCEDURES,
    MUTATING_PROCEDURE_PREFIXES, MUTATING_PROCEDURE_VERBS, ProcedureReadAllowlist,
    READ_ONLY_PROCEDURE_PREFIXES, READ_ONLY_PROCEDURES, READ_STATEMENT_KEYWORDS,
    SET_CLAUSE_TERMINATORS, SUBQUERY_WRITE_CLAUSES, StatementCallRole, first_unrecognized_call,
    is_string_literal_kind, parse_statement_procedure, procedure_is_destructive,
    procedure_is_known_read, procedure_is_mutating, skip_balanced_token_delimiters,
    statement_call_role, statement_calls_are_known_reads, unquote_backtick_ident,
};
use super::dialect::{
    MAX_GOVERNANCE_DEPTH, collect_cypher_ignored_anomaly_spans, decode_cypher_unicode_escapes,
    lex_statement_tokens,
};
use super::safety_net::{
    DESTRUCTIVE_CLAUSE_KEYWORDS, has_suspicious_dollar_adjacency, span_is_ignored,
    token_has_lexical_anomaly,
};
use super::sql::{
    SQL_EXPRESSION_PREFIXES, SQL_MUTATION_KEYWORDS, SQL_RECOGNIZED_CLAUSE_KEYWORDS,
    StatementMutationInfo, classify_tokens_mutations_with_params, sql_insert_on_conflict_do_update,
};
use super::{
    BoundParamSafety, CopyStreamingKind, GovernanceTarget, ParamSafetyLookup, StatementClass,
    StatementVerdict, VerdictReason,
};

const SCHEMA_LEADING_KEYWORDS: &[&str] = &[
    "ALTER",
    "GRANT",
    "REVOKE",
    "COMMENT",
    "SET",
    "RESET",
    "VACUUM",
    "REINDEX",
    "CLUSTER",
    "REFRESH",
    "ANALYZE",
    "ATTACH",
    "DETACH",
    "COPY",
    "PRAGMA",
    "CHECKPOINT",
    "INSTALL",
    "EXPORT",
    "IMPORT",
    "STORAGE",
    "FREE",
];

const STANDALONE_WRITE_LEADING_KEYWORDS: &[&str] = &["UPDATE", "UPSERT", "FOREACH"];

const DYNAMIC_BLOCK_LEADING_KEYWORDS: &[&str] = &["DO", "EXECUTE", "PREPARE"];

const DUCKDB_READ_VERBS: &[&str] = &["DESCRIBE", "DESC", "SUMMARIZE"];

const DUCKDB_PRAGMA_READ_NAMES: &[&str] = &[
    "table_info",
    "database_list",
    "database_size",
    "version",
    "show_tables",
    "show_tables_expanded",
    "show",
    "functions",
    "platform",
    "storage_info",
    "metadata_info",
    "collations",
    "user_agent",
];

const DUCKDB_SAFE_SET_NAMES: &[&str] = &[
    "threads",
    "worker_threads",
    "memory_limit",
    "max_memory",
    "operator_memory_limit",
    "search_path",
    "schema",
    "timezone",
    "explain_output",
    "max_execution_time",
    "default_order",
    "default_null_order",
    "preserve_insertion_order",
    "enable_progress_bar",
    "progress_bar_time",
    "enable_object_cache",
    "arrow_large_buffer_size",
    "arrow_output_version",
    "arrow_output_list_view",
    "disable_timestamptz_casts",
    "enable_profiling",
    "active_grammar_extensions",
];

const DUCKDB_ALLOWED_CALLS: &[&str] = &[
    "duckdb_tables",
    "duckdb_columns",
    "duckdb_databases",
    "duckdb_extensions",
    "duckdb_functions",
    "duckdb_indexes",
    "duckdb_schemas",
    "duckdb_settings",
    "duckdb_types",
    "duckdb_views",
    "duckdb_constraints",
    "duckdb_keywords",
    "duckdb_sequences",
    "duckdb_memories",
    "duckdb_optimizers",
    "duckdb_temporary_files",
    "pragma_table_info",
    "pragma_database_list",
    "pragma_database_size",
    "pragma_storage_info",
    "pragma_version",
    "pragma_metadata_info",
    "pragma_show",
    "pragma_collations",
    "pragma_functions",
    "pragma_platform",
    "pragma_user_agent",
];

const DUCKDB_ALLOWED_FROM_TABLE_FUNCTIONS: &[&str] = &[
    "read_csv",
    "read_csv_auto",
    "read_parquet",
    "parquet_scan",
    "read_json",
    "read_json_auto",
    "read_ndjson",
    "read_ndjson_auto",
    "range",
    "generate_series",
];

const DUCKDB_ALLOWED_PIVOT_AGGREGATES: &[&str] = &[
    "any_value",
    "arg_max",
    "arg_min",
    "array_agg",
    "avg",
    "bit_and",
    "bit_or",
    "bit_xor",
    "bool_and",
    "bool_or",
    "count",
    "first",
    "group_concat",
    "last",
    "list",
    "max",
    "mean",
    "median",
    "min",
    "mode",
    "product",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "string_agg",
    "sum",
    "var_pop",
    "var_samp",
    "variance",
];

const DUCKDB_HEAD_STATEMENT_KEYWORDS: &[&str] = &[
    "SELECT",
    "WITH",
    "VALUES",
    "TABLE",
    "FROM",
    "WHERE",
    "GROUP",
    "HAVING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "JOIN",
    "ON",
    "USING",
    "INTO",
    "RETURNING",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "UPSERT",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "REMOVE",
    "FOREACH",
    "ATTACH",
    "DETACH",
    "COPY",
    "EXPORT",
    "IMPORT",
    "UNLOAD",
    "INSTALL",
    "LOAD",
    "CHECKPOINT",
    "FORCE",
    "VACUUM",
    "ANALYZE",
    "ANALYSE",
    "REINDEX",
    "CLUSTER",
    "REFRESH",
    "COMMENT",
    "GRANT",
    "REVOKE",
    "STORAGE",
    "FREE",
    "REPLACE",
    "RENAME",
    "KILL",
    "CALL",
    "PRAGMA",
    "SET",
    "RESET",
    "EXECUTE",
    "PREPARE",
    "DEALLOCATE",
    "DO",
    "USE",
    "SHOW",
    "DESCRIBE",
    "DESC",
    "SUMMARIZE",
    "PIVOT",
    "UNPIVOT",
    "EXPLAIN",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "RELEASE",
    "TRANSACTION",
    "AS",
    "DISTINCT",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "EXISTS",
    "IN",
    "IS",
    "LIKE",
    "BETWEEN",
    "AND",
    "OR",
    "NOT",
    "BY",
];

const SQL_SELECT_HEAD_VERBS: &[&str] = &["SELECT", "WITH", "TABLE", "VALUES", "SHOW", "USE"];

const DUCKDB_DISALLOWED_LABELS: &[&str] = &[
    "ATTACH",
    "DETACH",
    "COPY",
    "EXPORT",
    "IMPORT",
    "INSTALL",
    "LOAD",
    "CHECKPOINT",
    "FORCE",
    "VACUUM",
    "ANALYZE",
    "CREATE",
    "ALTER",
    "DROP",
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "TRUNCATE",
    "PREPARE",
    "EXECUTE",
    "DEALLOCATE",
    "SET",
    "RESET",
    "PRAGMA",
    "CALL",
];

const SQL_SET_CLAUSE_TERMINATORS: &[&str] = &[
    "WHERE",
    "FROM",
    "RETURNING",
    "ORDER",
    "LIMIT",
    "OFFSET",
    "WINDOW",
    "WHEN",
    "GROUP",
    "HAVING",
];

const SQL_TYPE_KEYWORD_WORDS: &[&str] = &[
    "AND", "OR", "NOT", "DEFAULT", "AS", "FROM", "WHERE", "SELECT", "CASE", "WHEN", "THEN", "ELSE",
    "END", "IN", "IS", "LIKE", "BETWEEN", "CAST", "TRY_CAST", "COALESCE", "ARRAY", "ROW",
    "COLLATE", "COST",
];

const SQL_TYPE_LITERAL_WORDS: &[&str] = &["TRUE", "FALSE", "NULL"];

// Matches the `EXPLAIN` / `CYPHER` / `PROFILE` option words recognized by `voyager_lex::explain`.
const EXPLAIN_PREFIX_WORDS: &[&str] = &[
    "EXPLAIN",
    "ANALYZE",
    "ANALYSE",
    "FORMAT",
    "VERBOSE",
    "COSTS",
    "SETTINGS",
    "GENERIC_PLAN",
    "BUFFERS",
    "SERIALIZE",
    "WAL",
    "TIMING",
    "SUMMARY",
    "MEMORY",
    "CYPHER",
    "PROFILE",
];

const AGE_DESTRUCTIVE_CATALOG_FUNCTIONS: &[&str] = &["drop_graph", "drop_label", "alter_graph"];
const AGE_MUTATING_CATALOG_FUNCTIONS: &[&str] = &["create_graph", "create_vlabel", "create_elabel"];
const PG_DESTRUCTIVE_CATALOG_FUNCTIONS: &[&str] = &[
    "lo_unlink",
    "lo_truncate",
    "lo_truncate64",
    "lo_put",
    "lo_export",
    "pg_drop_replication_slot",
    "pg_terminate_backend",
    "dblink_exec",
    "dblink_send_query",
];
const PG_MUTATING_CATALOG_FUNCTIONS: &[&str] = &["lo_import", "lo_from_bytea", "setval"];

struct Lexed {
    tokens: Vec<Token>,
    line_comments: Vec<Span>,
    saw_error: bool,
    error: Option<(LexErrorKind, u32)>,
}

fn lex_with(statement: &str, dialect: DialectConfig, collect_line_comments: bool) -> Lexed {
    let lexed = lex_statement_tokens(statement, dialect, collect_line_comments);
    let error = if lexed.saw_error {
        Lexer::new(statement, dialect).find_map(|tok| match tok.kind {
            TokenKind::Error(kind) => Some((kind, tok.span.start)),
            _ => None,
        })
    } else {
        None
    };
    Lexed {
        tokens: lexed.tokens,
        line_comments: lexed.line_comments,
        saw_error: lexed.saw_error,
        error,
    }
}

fn lexical_error_verdict(kind: LexErrorKind, offset: u32) -> StatementVerdict {
    let mut verdict = StatementVerdict::new(
        StatementClass::Unknown,
        VerdictReason::LexicalError { kind, offset },
    );
    verdict.decision_class = StatementClass::Unknown;
    verdict.lexical_error = Some((kind, offset));
    verdict
}

fn ignored_spans_for(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    line_comments: &[Span],
) -> Vec<Span> {
    if dialect.dollar_quotes {
        let mut spans = super::safety_net::collect_sql_dollar_spans(tokens);
        spans.extend_from_slice(line_comments);
        spans
    } else {
        let mut spans = super::safety_net::collect_cypher_backtick_spans(tokens, src);
        spans.extend_from_slice(line_comments);
        spans
    }
}

fn has_anomaly(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    ignored_spans: &[Span],
) -> bool {
    // A character emitted as target whitespace is a separator for that engine,
    // even when Unicode classifies it as default-ignorable (for example U+180E
    // for Memgraph or U+FEFF/U+2060 for DuckDB).
    has_suspicious_dollar_adjacency(tokens, dialect, ignored_spans)
        || tokens.iter().any(|&tok| {
            token_has_lexical_anomaly(tok, src, dialect, ignored_spans)
                || (tok.kind == TokenKind::Symbol && !span_is_ignored(tok.span, ignored_spans))
        })
}

fn strip_outer_parens(tokens: &[Token]) -> &[Token] {
    let mut current = tokens;
    loop {
        if current.len() < 2
            || current[0].kind != TokenKind::LParen
            || current[current.len() - 1].kind != TokenKind::RParen
        {
            return current;
        }
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (offset, tok) in current.iter().enumerate() {
            match tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && offset + 1 < current.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps_all {
            return current;
        }
        current = &current[1..current.len() - 1];
    }
}

fn split_top_level_tokens(tokens: &[Token], separator: TokenKind) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    for (index, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            kind if kind == separator && paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

fn token_word<'a>(tokens: &[Token], index: usize, src: &'a str) -> Option<&'a str> {
    tokens
        .get(index)
        .filter(|tok| tok.kind == TokenKind::Ident)
        .map(|tok| tok.text(src))
}

fn first_word<'a>(tokens: &[Token], src: &'a str) -> Option<&'a str> {
    token_word(tokens, 0, src)
}

fn is_word(tok: Token, src: &str, word: &str) -> bool {
    tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case(word)
}

fn static_keyword(word: &str, list: &[&'static str]) -> Option<&'static str> {
    list.iter()
        .copied()
        .find(|kw| word.eq_ignore_ascii_case(kw))
}

fn find_called_procedure(
    tokens: &[Token],
    src: &str,
    pred: impl Fn(&str) -> bool,
    sql_keywords: bool,
) -> Option<String> {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        let call_index = index;
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
            continue;
        }
        if let StatementCallRole::Procedure { procedure, after } =
            statement_call_role(tokens, call_index, src, sql_keywords)
        {
            index = after.max(index);
            if pred(&procedure) {
                return Some(procedure);
            }
        }
    }
    None
}

fn base_mutation_info(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    allow_entity_replace: bool,
    ignored_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementMutationInfo {
    classify_tokens_mutations_with_params(
        tokens,
        src,
        dialect,
        allow_entity_replace,
        ignored_spans,
        params,
    )
    .0
}

fn apply_mutation_info(verdict: &mut StatementVerdict, info: &StatementMutationInfo) {
    if info.contains_mutation {
        verdict.contains_mutation = true;
    }
    if info.contains_destructive_mutation {
        verdict.contains_destructive = true;
    }
    if verdict.mutation_clause.is_none() {
        verdict.mutation_clause = info.mutation_clause;
    }
    if verdict.destructive_clause.is_none() {
        verdict.destructive_clause = info.destructive_clause;
    }
}

fn class_severity(class: StatementClass) -> u8 {
    match class {
        StatementClass::Read => 0,
        StatementClass::ReadPrefixedWrite => 1,
        StatementClass::GraphPatternWrite => 2,
        StatementClass::StandaloneWrite | StatementClass::Schema => 3,
        StatementClass::Procedure => 4,
        StatementClass::Destructive => 5,
        StatementClass::Unknown => 6,
    }
}

fn apply_age_body_strictest(verdict: &mut StatementVerdict, body: Option<&StatementVerdict>) {
    let Some(body) = body else {
        return;
    };
    if body.contains_mutation {
        verdict.contains_mutation = true;
    }
    if body.contains_destructive {
        verdict.contains_destructive = true;
    }
    if body.contains_schema {
        verdict.contains_schema = true;
    }
    if verdict.mutation_clause.is_none() {
        verdict.mutation_clause = body.mutation_clause;
    }
    if verdict.destructive_clause.is_none() {
        verdict.destructive_clause = body.destructive_clause;
    }
    if verdict.read_only_disallowed.is_none() {
        verdict.read_only_disallowed = body.read_only_disallowed;
    }
    if verdict.copy_streaming.is_none() {
        verdict.copy_streaming = body.copy_streaming;
    }
    if verdict.lexical_error.is_none() {
        verdict.lexical_error = body.lexical_error;
    }
    if class_severity(body.class) > class_severity(verdict.class) {
        verdict.class = body.class;
        verdict.reason = body.reason.clone();
        verdict.recognized = verdict.recognized && body.recognized;
    }
    if class_severity(body.decision_class) > class_severity(verdict.decision_class) {
        verdict.decision_class = body.decision_class;
    }
}

fn apply_flag_only_secondary(primary: &mut StatementVerdict, secondary: &StatementVerdict) {
    if secondary.contains_mutation {
        primary.contains_mutation = true;
    }
    if secondary.contains_destructive {
        primary.contains_destructive = true;
    }
    if secondary.contains_schema {
        primary.contains_schema = true;
    }
    if primary.mutation_clause.is_none() {
        primary.mutation_clause = secondary.mutation_clause;
    }
    if primary.destructive_clause.is_none() {
        primary.destructive_clause = secondary.destructive_clause;
    }
    if secondary.class == StatementClass::Unknown
        && !secondary.contains_mutation
        && !secondary.contains_destructive
    {
        return;
    }
    let primary_rank = class_severity(primary.class);
    let secondary_rank = class_severity(secondary.class);
    let upgrades = match (primary.class, secondary.class) {
        (_, StatementClass::Destructive) => true,
        (
            StatementClass::Read,
            StatementClass::ReadPrefixedWrite
            | StatementClass::GraphPatternWrite
            | StatementClass::StandaloneWrite
            | StatementClass::Schema
            | StatementClass::Procedure,
        ) => true,
        (
            StatementClass::ReadPrefixedWrite,
            StatementClass::GraphPatternWrite
            | StatementClass::StandaloneWrite
            | StatementClass::Schema
            | StatementClass::Procedure,
        ) => true,
        (
            StatementClass::GraphPatternWrite,
            StatementClass::StandaloneWrite | StatementClass::Schema | StatementClass::Procedure,
        ) => true,
        _ => secondary_rank > primary_rank,
    };
    if upgrades {
        primary.class = secondary.class;
        primary.reason = secondary.reason.clone();
        let target_decision =
            if class_severity(secondary.decision_class) > class_severity(secondary.class) {
                secondary.decision_class
            } else {
                secondary.class
            };
        if class_severity(target_decision) > class_severity(primary.decision_class) {
            primary.decision_class = target_decision;
        }
    }
}

fn is_pattern_create_or_merge(tokens: &[Token], src: &str) -> bool {
    let Some(first) = first_word(tokens, src) else {
        return false;
    };
    if !(first.eq_ignore_ascii_case("CREATE") || first.eq_ignore_ascii_case("MERGE")) {
        return false;
    }
    if first.eq_ignore_ascii_case("MERGE")
        && token_word(tokens, 1, src).is_some_and(|w| w.eq_ignore_ascii_case("INTO"))
    {
        return false;
    }
    tokens.get(1).is_some_and(|t| t.kind == TokenKind::LParen)
        || (tokens
            .get(1)
            .is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent))
            && tokens.get(2).is_some_and(|t| t.kind == TokenKind::Eq))
}

fn destructive_reason_for(
    clause: &'static str,
    tokens: &[Token],
    src: &str,
    sql_keywords: bool,
) -> VerdictReason {
    match clause {
        "SET" => VerdictReason::DestructiveSetErasure,
        "CALL" => find_called_procedure(
            tokens,
            src,
            |name| procedure_is_destructive(None, name),
            sql_keywords,
        )
        .map_or(
            VerdictReason::DestructiveClause("CALL"),
            VerdictReason::DestructiveProcedure,
        ),
        _ => VerdictReason::DestructiveClause(clause),
    }
}

fn apply_unrecognized_call_upgrade(
    verdict: &mut StatementVerdict,
    tokens: &[Token],
    src: &str,
    anomaly: bool,
    allowlist: ProcedureReadAllowlist,
) {
    if verdict.class != StatementClass::Read || anomaly {
        return;
    }
    let Some(name) = first_unrecognized_call(tokens, src, allowlist, false) else {
        return;
    };
    let (class, reason, destructive) = if procedure_is_destructive(None, &name) {
        (
            StatementClass::Destructive,
            VerdictReason::DestructiveProcedure(name),
            true,
        )
    } else if procedure_is_mutating(None, &name) {
        (
            StatementClass::Procedure,
            VerdictReason::MutatingProcedure(name),
            false,
        )
    } else {
        (
            StatementClass::Procedure,
            VerdictReason::UnknownProcedure(name),
            false,
        )
    };
    verdict.class = class;
    verdict.reason = reason;
    verdict.recognized = false;
    verdict.decision_class = class;
    if destructive {
        verdict.contains_destructive = true;
        verdict.destructive_clause.get_or_insert("CALL");
    }
}

fn non_write_leading_class(
    tokens: &[Token],
    src: &str,
    family_is_sql: bool,
    allowlist: ProcedureReadAllowlist,
) -> (StatementClass, VerdictReason) {
    let Some(leading) = first_word(tokens, src) else {
        return (
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    };
    if leading.eq_ignore_ascii_case("CALL") {
        let (name, _) = parse_statement_procedure(tokens, 1, src);
        if name.is_empty() {
            return (
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        }
        if !procedure_is_known_read(&name, allowlist) {
            let reason = if procedure_is_destructive(None, &name) {
                VerdictReason::DestructiveProcedure(name)
            } else if procedure_is_mutating(None, &name) {
                VerdictReason::MutatingProcedure(name)
            } else {
                VerdictReason::UnknownProcedure(name)
            };
            return (StatementClass::Procedure, reason);
        }
        return (
            StatementClass::Read,
            VerdictReason::KnownReadProcedure(name),
        );
    }
    if leading.eq_ignore_ascii_case("LOAD") {
        return if token_word(tokens, 1, src).is_some_and(|w| w.eq_ignore_ascii_case("CSV")) {
            (
                StatementClass::StandaloneWrite,
                VerdictReason::StandaloneMutation("LOAD"),
            )
        } else {
            (StatementClass::Schema, VerdictReason::SchemaClause("LOAD"))
        };
    }
    if family_is_sql {
        if leading.eq_ignore_ascii_case("CREATE") {
            return (
                StatementClass::Schema,
                VerdictReason::SchemaClause("CREATE"),
            );
        }
        if leading.eq_ignore_ascii_case("MERGE") {
            return (
                StatementClass::StandaloneWrite,
                VerdictReason::StandaloneMutation("MERGE"),
            );
        }
    } else if is_pattern_create_or_merge(tokens, src) {
        let kw = if leading.eq_ignore_ascii_case("CREATE") {
            "CREATE"
        } else {
            "MERGE"
        };
        return (
            StatementClass::GraphPatternWrite,
            VerdictReason::GraphPatternMutation(kw),
        );
    } else if leading.eq_ignore_ascii_case("CREATE") {
        return (
            StatementClass::Schema,
            VerdictReason::SchemaClause("CREATE"),
        );
    } else if leading.eq_ignore_ascii_case("MERGE") {
        return (
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation("MERGE"),
        );
    }
    if let Some(kw) = static_keyword(leading, STANDALONE_WRITE_LEADING_KEYWORDS) {
        return (
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation(kw),
        );
    }
    if !family_is_sql && leading.eq_ignore_ascii_case("SET") {
        return (
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation("SET"),
        );
    }
    if let Some(kw) = static_keyword(leading, DYNAMIC_BLOCK_LEADING_KEYWORDS) {
        return (
            StatementClass::Procedure,
            VerdictReason::DynamicExecutionBlock(kw),
        );
    }
    if let Some(kw) = static_keyword(leading, SCHEMA_LEADING_KEYWORDS) {
        return (StatementClass::Schema, VerdictReason::SchemaClause(kw));
    }
    (
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    )
}

// ---------------------------------------------------------------------------
// Cypher / ISO GQL classification

fn classify_cypher_tokens(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    depth: usize,
    is_sql_family: bool,
    allowlist: ProcedureReadAllowlist,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    if depth > MAX_GOVERNANCE_DEPTH {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::RecursionLimitExceeded,
        );
    }
    let line_comments: Vec<Span> = Vec::new();
    let ignored_spans = ignored_spans_for(tokens, src, dialect, &line_comments);
    let anomaly = has_anomaly(tokens, src, dialect, &ignored_spans);
    let info = base_mutation_info(tokens, src, dialect, true, &ignored_spans, params);

    let prefix = unwrap_cypher_prefix(tokens, src);
    if prefix.malformed_options {
        let mut verdict = StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::MalformedExplainOptions,
        );
        apply_mutation_info(&mut verdict, &info);
        verdict.recognized = false;
        return verdict;
    }
    let inner = prefix.unwrapped;
    if inner.is_empty() {
        let mut verdict = StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
        apply_mutation_info(&mut verdict, &info);
        return verdict;
    }
    if prefix.had_explain
        && (inner
            .first()
            .is_some_and(|tok| tok.kind == TokenKind::LParen)
            || first_word(inner, src).is_some_and(|word| {
                word.eq_ignore_ascii_case("ANALYZE") || word.eq_ignore_ascii_case("ANALYSE")
            }))
    {
        let sql_prefix = unwrap_sql_explain(tokens, src);
        if sql_prefix.had_explain
            && !sql_prefix.malformed_options
            && first_word(sql_prefix.unwrapped, src)
                .is_some_and(|word| static_keyword(word, READ_STATEMENT_KEYWORDS).is_some())
        {
            return classify_cypher_tokens(
                sql_prefix.unwrapped,
                src,
                dialect,
                depth,
                is_sql_family,
                allowlist,
                params,
            );
        }
    }

    let mut verdict = StatementVerdict::new(
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    );
    apply_mutation_info(&mut verdict, &info);
    let inner_recognized = !anomaly
        && super::cypher::leading_tokens_are_known_read(inner, src, allowlist)
        && statement_calls_are_known_reads(inner, src, allowlist, false);
    let leading = first_word(inner, src);

    if verdict.contains_destructive {
        let clause = verdict.destructive_clause.unwrap_or("destructive clause");
        let reason = destructive_reason_for(clause, inner, src, false);
        verdict.class = StatementClass::Destructive;
        verdict.reason = reason;
        verdict.destructive_clause = Some(clause);
        verdict.contains_mutation = true;
        verdict.recognized = inner_recognized;
        verdict.decision_class = StatementClass::Destructive;
    } else if verdict.contains_mutation {
        let clause = verdict.mutation_clause.unwrap_or("CREATE");
        if leading
            .is_some_and(|w| w.eq_ignore_ascii_case("CREATE") || w.eq_ignore_ascii_case("MERGE"))
            && is_pattern_create_or_merge(inner, src)
        {
            let kw = if leading.is_some_and(|w| w.eq_ignore_ascii_case("CREATE")) {
                "CREATE"
            } else {
                "MERGE"
            };
            verdict.class = StatementClass::GraphPatternWrite;
            verdict.reason = VerdictReason::GraphPatternMutation(kw);
            verdict.recognized = false;
            verdict.decision_class = StatementClass::GraphPatternWrite;
        } else if leading.is_some_and(|w| {
            w.eq_ignore_ascii_case("FOREACH")
                || w.eq_ignore_ascii_case("LOAD")
                || w.eq_ignore_ascii_case("UPDATE")
                || w.eq_ignore_ascii_case("UPSERT")
                || w.eq_ignore_ascii_case("SET")
        }) {
            let kw = leading.unwrap_or("SET").to_ascii_uppercase();
            let reason = if kw == "LOAD" {
                VerdictReason::StandaloneMutation("LOAD")
            } else if kw == "SET" {
                VerdictReason::StandaloneMutation("SET")
            } else if kw == "UPDATE" {
                VerdictReason::StandaloneMutation("UPDATE")
            } else if kw == "UPSERT" {
                VerdictReason::StandaloneMutation("UPSERT")
            } else {
                VerdictReason::StandaloneMutation("FOREACH")
            };
            verdict.class = StatementClass::StandaloneWrite;
            verdict.reason = reason;
            verdict.recognized = false;
            verdict.decision_class = StatementClass::StandaloneWrite;
        } else if inner_recognized {
            verdict.class = StatementClass::ReadPrefixedWrite;
            verdict.reason = VerdictReason::ReadPrefixedMutation(clause);
            verdict.recognized = true;
            verdict.decision_class = StatementClass::ReadPrefixedWrite;
        } else {
            let (class, reason) = non_write_leading_class(inner, src, is_sql_family, allowlist);
            let class = if class == StatementClass::Unknown {
                StatementClass::Procedure
            } else {
                class
            };
            verdict.class = class;
            verdict.reason = reason;
            verdict.recognized = false;
            verdict.decision_class = class;
            apply_unrecognized_call_upgrade(&mut verdict, inner, src, anomaly, allowlist);
            if verdict.class == StatementClass::Read {
                verdict.class = StatementClass::Unknown;
                verdict.reason = VerdictReason::UnrecognizedLeadingToken;
                verdict.decision_class = StatementClass::Unknown;
            }
        }
    } else if inner_recognized {
        if let Some(proc) = leading.filter(|w| w.eq_ignore_ascii_case("CALL")) {
            let _ = proc;
            let (name, _) = parse_statement_procedure(inner, 1, src);
            verdict.class = StatementClass::Read;
            verdict.reason = VerdictReason::KnownReadProcedure(name);
            verdict.recognized = true;
        } else {
            let keyword = leading
                .and_then(|w| static_keyword(w, READ_STATEMENT_KEYWORDS))
                .unwrap_or("READ");
            verdict.class = StatementClass::Read;
            verdict.reason = VerdictReason::KnownReadKeyword(keyword);
            verdict.recognized = true;
        }
        verdict.decision_class = StatementClass::Read;
    } else {
        let (class, reason) = non_write_leading_class(inner, src, is_sql_family, allowlist);
        verdict.class = class;
        verdict.reason = reason.clone();
        verdict.recognized = false;
        verdict.decision_class = class;
        if class == StatementClass::Schema
            && matches!(reason, VerdictReason::DynamicExecutionBlock("DO"))
        {
            verdict.read_only_disallowed = Some("DO");
        }
        apply_unrecognized_call_upgrade(&mut verdict, inner, src, anomaly, allowlist);
    }

    if anomaly && verdict.class == StatementClass::Read {
        verdict.class = StatementClass::Unknown;
        verdict.reason = VerdictReason::LexicalAnomaly("unquoted identifier");
        verdict.recognized = false;
        verdict.decision_class = StatementClass::Unknown;
    }

    if prefix.had_explain && !prefix.has_analyze {
        verdict.decision_class = match verdict.class {
            StatementClass::GraphPatternWrite => StatementClass::ReadPrefixedWrite,
            other => other,
        };
        if verdict.class == StatementClass::Read {
            verdict.reason = VerdictReason::PlanOnlyExplain;
        } else if verdict.class == StatementClass::GraphPatternWrite {
            verdict.recognized = true;
        } else if matches!(
            verdict.class,
            StatementClass::StandaloneWrite
                | StatementClass::Schema
                | StatementClass::Procedure
                | StatementClass::Unknown
        ) {
            verdict.recognized = false;
        }
    } else if prefix.has_analyze
        && verdict.contains_mutation
        && verdict.class != StatementClass::Destructive
    {
        let clause = verdict.mutation_clause.unwrap_or("mutation");
        verdict.reason = VerdictReason::ExplainAnalyzeMutation(clause);
    }
    verdict
}

fn classify_cypher_statement(
    statement: &str,
    target: GovernanceTarget,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    let (dialect, _is_iso) = match target {
        GovernanceTarget::CypherNeo4j => (DialectConfig::CYPHER_NEO4J, false),
        GovernanceTarget::CypherMemgraph => (DialectConfig::CYPHER_MEMGRAPH, false),
        GovernanceTarget::CypherFalkorDb => (DialectConfig::CYPHER_FALKORDB, false),
        GovernanceTarget::CypherRelate => (DialectConfig::CYPHER_RELATE, false),
        GovernanceTarget::IsoGql => (DialectConfig::ISO_GQL, true),
        _ => (DialectConfig::CYPHER_NEO4J, false),
    };
    classify_cypher_statement_with_dialect(
        statement,
        dialect,
        ProcedureReadAllowlist::for_cypher_target(matches!(
            target,
            GovernanceTarget::CypherFalkorDb
        )),
        params,
    )
}

fn classify_cypher_statement_no_decode(
    statement: &str,
    dialect: DialectConfig,
    allowlist: ProcedureReadAllowlist,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    let lexed = lex_with(statement, dialect, true);
    if lexed.saw_error {
        let (kind, offset) = lexed.error.unwrap_or((LexErrorKind::UnterminatedString, 0));
        lexical_error_verdict(kind, offset)
    } else {
        classify_cypher_tokens(
            &lexed.tokens,
            statement,
            dialect,
            0,
            false,
            allowlist,
            params,
        )
    }
}

fn classify_cypher_statement_with_dialect(
    statement: &str,
    dialect: DialectConfig,
    allowlist: ProcedureReadAllowlist,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    let mut verdict = classify_cypher_statement_no_decode(statement, dialect, allowlist, params);
    if !dialect.dollar_quotes
        && let Some(decoded) = decode_cypher_unicode_escapes(statement)
    {
        let decoded_lex = lex_with(&decoded, dialect, true);
        if !decoded_lex.saw_error {
            let extra = classify_cypher_tokens(
                &decoded_lex.tokens,
                &decoded,
                dialect,
                0,
                false,
                allowlist,
                params,
            );
            merge_cypher_extra_reading(&mut verdict, &extra);
        }
    }
    verdict
}

fn classify_falkor_flag_reading(
    statement: &str,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    // The secondary flag-only reading keeps FalkorDB's line-comment and backtick
    // rules without splitting Neo4j-valid Unicode identifiers into keyword
    // prefixes.
    let mut dialect = DialectConfig::CYPHER_FALKORDB;
    dialect.high_bytes_in_ident = true;
    classify_cypher_statement_with_dialect(
        statement,
        dialect,
        ProcedureReadAllowlist::Cypher,
        params,
    )
}

fn merge_cypher_extra_reading(primary: &mut StatementVerdict, extra: &StatementVerdict) {
    if extra.contains_mutation {
        primary.contains_mutation = true;
    }
    if extra.contains_schema {
        primary.contains_schema = true;
    }
    if extra.contains_destructive {
        primary.contains_destructive = true;
        primary.class = StatementClass::Destructive;
        if class_severity(StatementClass::Destructive) > class_severity(primary.decision_class) {
            primary.decision_class = StatementClass::Destructive;
        }
        primary.reason = extra.reason.clone();
    }
    if primary.mutation_clause.is_none() {
        primary.mutation_clause = extra.mutation_clause;
    }
    if primary.destructive_clause.is_none() {
        primary.destructive_clause = extra.destructive_clause;
    }
}

// ---------------------------------------------------------------------------
// SQL classification

fn sql_top_level_segments(tokens: &[Token]) -> Vec<&[Token]> {
    split_top_level_tokens(tokens, TokenKind::Semicolon)
        .into_iter()
        .filter(|segment| !segment.is_empty())
        .collect()
}

fn sql_ident_segment(tokens: &[Token], index: usize, src: &str) -> Option<(String, usize)> {
    let tok = *tokens.get(index)?;
    match tok.kind {
        TokenKind::Ident => Some((tok.text(src).to_ascii_lowercase(), 1)),
        TokenKind::QuotedIdent => decode_quoted_ident(tokens, index, src).or_else(|| {
            let raw = tok.text(src);
            if let Some(body) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
                Some((body.replace("\"\"", "\""), 1))
            } else {
                unquote_backtick_ident(raw).map(|s| (s.to_ascii_lowercase(), 1))
            }
        }),
        _ => None,
    }
}

fn scan_catalog_functions(
    tokens: &[Token],
    src: &str,
    case_insensitive_quoted: bool,
) -> (Option<String>, Vec<String>) {
    let mut destructive = None;
    let mut mutating = Vec::new();
    let mut i = 0usize;
    while i < tokens.len() {
        let Some((_, _)) = sql_ident_segment(tokens, i, src) else {
            i += 1;
            continue;
        };
        let mut j = i;
        let mut segments = Vec::new();
        while let Some((name, consumed)) = sql_ident_segment(tokens, j, src) {
            segments.push(name);
            j += consumed;
            if tokens.get(j).is_some_and(|t| t.kind == TokenKind::Dot) {
                j += 1;
                continue;
            }
            break;
        }
        if !segments.is_empty() && tokens.get(j).is_some_and(|t| t.kind == TokenKind::LParen) {
            let mut name = segments.last().cloned().unwrap_or_default();
            if case_insensitive_quoted {
                name.make_ascii_lowercase();
            }
            let schema = if segments.len() >= 2 {
                Some(segments[segments.len() - 2].as_str())
            } else {
                None
            };
            let age_scope =
                schema.is_none() || schema.is_some_and(|s| s.eq_ignore_ascii_case("ag_catalog"));
            let pg_scope = schema.is_none()
                || schema.is_some_and(|s| {
                    s.eq_ignore_ascii_case("pg_catalog") || s.eq_ignore_ascii_case("public")
                });
            let destructive_name = (age_scope
                && AGE_DESTRUCTIVE_CATALOG_FUNCTIONS.contains(&name.as_str()))
                || (pg_scope && PG_DESTRUCTIVE_CATALOG_FUNCTIONS.contains(&name.as_str()));
            let mutating_name = (age_scope
                && AGE_MUTATING_CATALOG_FUNCTIONS.contains(&name.as_str()))
                || (pg_scope && PG_MUTATING_CATALOG_FUNCTIONS.contains(&name.as_str()));
            if destructive_name {
                destructive.get_or_insert(name);
            } else if mutating_name {
                mutating.push(name);
            }
        }
        i = j;
    }
    (destructive, mutating)
}

fn contains_pg_dollar_tag(text: &str) -> bool {
    let bytes = text.as_bytes();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte != b'$' {
            continue;
        }
        let mut cursor = index + 1;
        while cursor < bytes.len() {
            if bytes[cursor] == b'$' {
                if is_pg_dollar_tag(&text[index..=cursor]) {
                    return true;
                }
                break;
            }
            cursor += 1;
        }
    }
    false
}

fn is_age_body_literal_kind(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::StringLit
            | TokenKind::EscapeStringLit
            | TokenKind::UnicodeStringLit
            | TokenKind::NationalStringLit
            | TokenKind::BitStringLit
            | TokenKind::HexStringLit
            | TokenKind::DollarStringLit { .. }
    )
}

fn age_body_literal_spans(tokens: &[Token], src: &str) -> HashSet<Span> {
    let mut spans = HashSet::new();
    for index in 0..tokens.len() {
        let name_len = match tokens[index].kind {
            TokenKind::Ident => {
                if !tokens[index].text(src).eq_ignore_ascii_case("cypher") {
                    continue;
                }
                1
            }
            TokenKind::QuotedIdent => {
                let Some((name, consumed)) = decode_quoted_ident(tokens, index, src) else {
                    continue;
                };
                if !name.eq_ignore_ascii_case("cypher") {
                    continue;
                }
                consumed
            }
            _ => continue,
        };
        let open = index + name_len;
        if tokens.get(open).map(|tok| tok.kind) != Some(TokenKind::LParen) {
            continue;
        }
        let mut cur = open + 1;
        let mut depth = 1usize;
        let mut argument = 0usize;
        let mut arg_start = cur;
        let mut second_range = None;
        while cur < tokens.len() {
            match tokens[cur].kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        if argument == 1 && arg_start < cur {
                            second_range = Some((arg_start, cur));
                        }
                        break;
                    }
                }
                TokenKind::Comma if depth == 1 => {
                    if argument == 1 {
                        if arg_start < cur {
                            second_range = Some((arg_start, cur));
                        }
                        break;
                    }
                    argument += 1;
                    arg_start = cur + 1;
                }
                _ => {}
            }
            cur += 1;
        }
        if let Some((start_idx, end_idx)) = second_range {
            let mut i = start_idx;
            while i < end_idx {
                let tok = tokens[i];
                if is_age_body_literal_kind(tok.kind) {
                    spans.insert(tok.span);
                    if tok.kind == TokenKind::UnicodeStringLit
                        && tokens.get(i + 1).is_some_and(|t| {
                            t.kind == TokenKind::Ident
                                && t.text(src).eq_ignore_ascii_case("UESCAPE")
                        })
                    {
                        i += 3;
                        continue;
                    }
                }
                i += 1;
            }
        }
    }
    spans
}

fn pg_take_hex_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    first: Option<u32>,
    total: usize,
) -> Option<char> {
    let mut value = first.unwrap_or(0);
    let mut taken = usize::from(first.is_some());
    while taken < total {
        let digit = chars.peek().and_then(|ch| ch.to_digit(16))?;
        value = (value << 4) | digit;
        chars.next();
        taken += 1;
    }
    char::from_u32(value)
}

fn decode_pg_quoted_body(inner: &str, allow_backslash: bool) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' && chars.peek() == Some(&'\'') {
            chars.next();
            out.push('\'');
            continue;
        }
        if !allow_backslash || ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'r' | 't' | 'b' | 'f') => out.push(' '),
            Some('x') => {
                let mut value = 0u8;
                let mut count = 0usize;
                while count < 2 {
                    if let Some(&digit) = chars.peek()
                        && let Some(hex) = digit.to_digit(16)
                    {
                        value = (value << 4) | (hex as u8);
                        chars.next();
                        count += 1;
                    } else {
                        break;
                    }
                }
                if count > 0 && value.is_ascii() {
                    out.push(value as char);
                } else {
                    out.push(' ');
                }
            }
            Some('u') => match pg_take_hex_escape(&mut chars, None, 4) {
                Some(decoded) => out.push(decoded),
                None => out.push(' '),
            },
            Some('U') => match pg_take_hex_escape(&mut chars, None, 8) {
                Some(decoded) => out.push(decoded),
                None => out.push(' '),
            },
            Some(first @ '0'..='7') => {
                let mut value = first.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    if let Some(&digit) = chars.peek()
                        && matches!(digit, '0'..='7')
                    {
                        value = (value << 3) | digit.to_digit(8).unwrap_or(0);
                        chars.next();
                    } else {
                        break;
                    }
                }
                match char::from_u32(value) {
                    Some(decoded) => out.push(decoded),
                    None => out.push(' '),
                }
            }
            Some(other) => out.push(other),
            None => break,
        }
    }
    out
}

fn decode_pg_unicode_body(inner: &str, escape: char) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\'' && chars.peek() == Some(&'\'') {
            chars.next();
            out.push('\'');
            continue;
        }
        if ch != escape {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some(next) if next == escape => out.push(escape),
            Some('+') => match pg_take_hex_escape(&mut chars, None, 6) {
                Some(decoded) => out.push(decoded),
                None => out.push(' '),
            },
            Some(first) if first.is_ascii_hexdigit() => {
                let first_value = first.to_digit(16).unwrap_or(0);
                match pg_take_hex_escape(&mut chars, Some(first_value), 4) {
                    Some(decoded) => out.push(decoded),
                    None => out.push(' '),
                }
            }
            Some(_) => out.push(' '),
            None => break,
        }
    }
    out
}

fn decode_hex_body(inner: &str) -> String {
    let bytes: Vec<u8> = inner
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .filter_map(|pair| {
            let text = std::str::from_utf8(pair).ok()?;
            u8::from_str_radix(text, 16).ok()
        })
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn age_unicode_escape_char(tokens: &[Token], literal_index: usize, src: &str) -> Option<char> {
    let keyword = tokens.get(literal_index + 1)?;
    if keyword.kind != TokenKind::Ident || !keyword.text(src).eq_ignore_ascii_case("UESCAPE") {
        return Some('\\');
    }
    let escape_tok = *tokens.get(literal_index + 2)?;
    let raw = escape_tok.text(src);
    let decoded = match escape_tok.kind {
        TokenKind::StringLit => raw
            .strip_prefix('\'')?
            .strip_suffix('\'')?
            .replace("''", "'"),
        TokenKind::EscapeStringLit => {
            let inner = raw
                .strip_prefix("E'")
                .or_else(|| raw.strip_prefix("e'"))?
                .strip_suffix('\'')?;
            decode_pg_quoted_body(inner, true)
        }
        TokenKind::DollarStringLit { tag_len } => {
            let tag = tag_len as usize;
            raw.get(tag..raw.len().checked_sub(tag)?)?.to_string()
        }
        _ => return Some('\\'),
    };
    let mut chars = decoded.chars();
    match (chars.next(), chars.next()) {
        (Some(ch), None) => Some(ch),
        _ => Some('\\'),
    }
}

fn decode_age_cypher_body(
    tokens: &[Token],
    index: usize,
    tok: Token,
    src: &str,
    dialect: DialectConfig,
) -> Option<String> {
    let raw = tok.text(src);
    match tok.kind {
        TokenKind::DollarStringLit { tag_len } => {
            let tag = tag_len as usize;
            raw.get(tag..raw.len().checked_sub(tag)?)
                .map(str::to_string)
        }
        TokenKind::StringLit => raw
            .strip_prefix('\'')?
            .strip_suffix('\'')
            .map(|inner| decode_pg_quoted_body(inner, dialect.single_quote_backslash_escape)),
        TokenKind::EscapeStringLit => {
            let inner = raw
                .strip_prefix("E'")
                .or_else(|| raw.strip_prefix("e'"))?
                .strip_suffix('\'')?;
            Some(decode_pg_quoted_body(inner, true))
        }
        TokenKind::UnicodeStringLit => {
            let inner = raw
                .strip_prefix("U&'")
                .or_else(|| raw.strip_prefix("u&'"))?
                .strip_suffix('\'')?;
            let escape = age_unicode_escape_char(tokens, index, src).unwrap_or('\\');
            Some(decode_pg_unicode_body(inner, escape))
        }
        TokenKind::NationalStringLit => {
            let inner = raw
                .strip_prefix("N'")
                .or_else(|| raw.strip_prefix("n'"))?
                .strip_suffix('\'')?;
            Some(decode_pg_quoted_body(
                inner,
                dialect.single_quote_backslash_escape,
            ))
        }
        TokenKind::BitStringLit => raw
            .strip_prefix("B'")
            .or_else(|| raw.strip_prefix("b'"))?
            .strip_suffix('\'')
            .map(str::to_string),
        TokenKind::HexStringLit => raw
            .strip_prefix("X'")
            .or_else(|| raw.strip_prefix("x'"))?
            .strip_suffix('\'')
            .map(decode_hex_body),
        _ => None,
    }
}

fn sql_type_tokens_are_valid(tokens: &[Token], src: &str) -> bool {
    if tokens.is_empty() {
        return false;
    }
    let mut i = 0usize;
    // Optional schema-qualified type name: identifier ('.' identifier)*.
    loop {
        let Some(tok) = tokens.get(i) else {
            return false;
        };
        match tok.kind {
            TokenKind::Ident => {
                let word = tok.text(src);
                if SQL_TYPE_KEYWORD_WORDS
                    .iter()
                    .any(|w| word.eq_ignore_ascii_case(w))
                    || SQL_TYPE_LITERAL_WORDS
                        .iter()
                        .any(|w| word.eq_ignore_ascii_case(w))
                {
                    return false;
                }
            }
            TokenKind::QuotedIdent => {}
            _ => return false,
        }
        i += 1;
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::Dot) {
            i += 1;
            if tokens.get(i).is_none() {
                return false;
            }
            continue;
        }
        break;
    }
    let mut saw_varying = false;
    let mut saw_precision = false;
    let mut saw_time_zone = false;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::LBracket => {
                if tokens.get(i + 1).map(|t| t.kind) != Some(TokenKind::RBracket) {
                    return false;
                }
                i += 2;
            }
            TokenKind::LParen => {
                i += 1;
                if tokens.get(i).map(|t| t.kind) != Some(TokenKind::IntLit) {
                    return false;
                }
                i += 1;
                if tokens.get(i).map(|t| t.kind) == Some(TokenKind::Comma) {
                    i += 1;
                    if tokens.get(i).map(|t| t.kind) != Some(TokenKind::IntLit) {
                        return false;
                    }
                    i += 1;
                }
                if tokens.get(i).map(|t| t.kind) != Some(TokenKind::RParen) {
                    return false;
                }
                i += 1;
            }
            TokenKind::Ident => {
                let word = tokens[i].text(src);
                if word.eq_ignore_ascii_case("WITH") || word.eq_ignore_ascii_case("WITHOUT") {
                    if saw_time_zone
                        || !tokens.get(i + 1).is_some_and(|t| is_word(*t, src, "TIME"))
                        || !tokens.get(i + 2).is_some_and(|t| is_word(*t, src, "ZONE"))
                    {
                        return false;
                    }
                    saw_time_zone = true;
                    i += 3;
                } else if word.eq_ignore_ascii_case("VARYING") {
                    if saw_varying {
                        return false;
                    }
                    saw_varying = true;
                    i += 1;
                } else if word.eq_ignore_ascii_case("PRECISION")
                    || word.eq_ignore_ascii_case("DOUBLE")
                {
                    if saw_precision {
                        return false;
                    }
                    saw_precision = true;
                    i += 1;
                } else {
                    return false;
                }
            }
            _ => return false,
        }
    }
    true
}

fn sql_non_null_literal(
    tokens: &[Token],
    src: &str,
    allow_casts: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    let tokens = strip_outer_parens(tokens);
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 1
        && matches!(
            tokens[0].kind,
            TokenKind::NamedParam | TokenKind::PositionalParam
        )
    {
        let Some(lookup) = params else {
            return false;
        };
        let Some(name) = tokens[0].text(src).strip_prefix('$') else {
            return false;
        };
        return matches!(
            lookup.lookup(name),
            BoundParamSafety::NonNullScalarOrList | BoundParamSafety::NonNullMap
        );
    }
    if let Some(first) = tokens.first() {
        if first.kind == TokenKind::Ident {
            let word = first.text(src);
            if word.eq_ignore_ascii_case("NULL") || word.eq_ignore_ascii_case("DEFAULT") {
                return false;
            }
            if word.eq_ignore_ascii_case("TRY_CAST") {
                return false;
            }
            if word.eq_ignore_ascii_case("CAST") {
                if !allow_casts {
                    return false;
                }
                return sql_cast_call_literal(tokens, src);
            }
            if word.eq_ignore_ascii_case("ARRAY")
                && tokens.get(1).map(|t| t.kind) == Some(TokenKind::LBracket)
            {
                return sql_list_literal(&tokens[1..], src, allow_casts, params);
            }
        }
        if first.kind == TokenKind::LBracket || first.kind == TokenKind::LBrace {
            return sql_list_literal(tokens, src, allow_casts, params);
        }
    }
    // Explicit `literal::type` casts on PostgreSQL/AGE only.
    let colon_count = tokens
        .iter()
        .filter(|t| t.kind == TokenKind::ColonColon)
        .count();
    if colon_count > 0 {
        if !allow_casts || colon_count != 1 {
            return false;
        }
        let Some(cc) = tokens.iter().position(|t| t.kind == TokenKind::ColonColon) else {
            return false;
        };
        if cc == 0 || cc + 1 >= tokens.len() {
            return false;
        }
        if !sql_non_null_literal(&tokens[..cc], src, false, None) {
            return false;
        }
        return sql_type_tokens_are_valid(&tokens[cc + 1..], src);
    }
    basic_sql_literal(tokens, src)
}

fn basic_sql_literal(tokens: &[Token], src: &str) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 1 {
        let tok = tokens[0];
        if tok.kind == TokenKind::Ident {
            let word = tok.text(src);
            return word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE");
        }
        return is_string_literal_kind(tok.kind)
            || matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit);
    }
    tokens.len() == 2
        && matches!(tokens[0].kind, TokenKind::Plus | TokenKind::Minus)
        && matches!(tokens[1].kind, TokenKind::IntLit | TokenKind::FloatLit)
}

fn sql_list_literal(
    tokens: &[Token],
    src: &str,
    allow_casts: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    if tokens.len() < 2 {
        return false;
    }
    let (open, close) = match (tokens[0].kind, tokens[tokens.len() - 1].kind) {
        (TokenKind::LBracket, TokenKind::RBracket) => (TokenKind::LBracket, TokenKind::RBracket),
        (TokenKind::LBrace, TokenKind::RBrace) => (TokenKind::LBrace, TokenKind::RBrace),
        _ => return false,
    };
    let mut depth = 0usize;
    for (i, tok) in tokens.iter().enumerate() {
        if tok.kind == open {
            depth += 1;
        } else if tok.kind == close {
            depth = depth.saturating_sub(1);
            if depth == 0 && i + 1 < tokens.len() {
                return false;
            }
        }
    }
    let inner = &tokens[1..tokens.len() - 1];
    if inner.is_empty() {
        return true;
    }
    for part in split_top_level_tokens(inner, TokenKind::Comma) {
        if open == TokenKind::LBrace {
            let mut colon = None;
            let mut paren = 0usize;
            let mut bracket = 0usize;
            let mut brace = 0usize;
            for (i, tok) in part.iter().enumerate() {
                match tok.kind {
                    TokenKind::LParen => paren += 1,
                    TokenKind::RParen => paren = paren.saturating_sub(1),
                    TokenKind::LBracket => bracket += 1,
                    TokenKind::RBracket => bracket = bracket.saturating_sub(1),
                    TokenKind::LBrace => brace += 1,
                    TokenKind::RBrace => brace = brace.saturating_sub(1),
                    TokenKind::Colon if paren == 0 && bracket == 0 && brace == 0 => {
                        colon = Some(i);
                        break;
                    }
                    _ => {}
                }
            }
            if let Some(c) = colon {
                if !basic_sql_literal(&part[..c], src) {
                    return false;
                }
                if !sql_non_null_literal(&part[c + 1..], src, allow_casts, params) {
                    return false;
                }
                continue;
            }
        }
        if !sql_non_null_literal(part, src, allow_casts, params) {
            return false;
        }
    }
    true
}

fn sql_cast_call_literal(tokens: &[Token], src: &str) -> bool {
    if tokens.len() < 4
        || !is_word(tokens[0], src, "CAST")
        || tokens[1].kind != TokenKind::LParen
        || tokens[tokens.len() - 1].kind != TokenKind::RParen
    {
        return false;
    }
    let after_open =
        skip_balanced_token_delimiters(tokens, 1, TokenKind::LParen, TokenKind::RParen);
    if after_open != Some(tokens.len()) {
        return false;
    }
    let inner = &tokens[2..tokens.len() - 1];
    // Find the single top-level AS separator.
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut as_pos = None;
    for (i, tok) in inner.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && tok.text(src).eq_ignore_ascii_case("AS") =>
            {
                if as_pos.is_some() {
                    return false;
                }
                as_pos = Some(i);
            }
            _ => {}
        }
    }
    let Some(pos) = as_pos else {
        return false;
    };
    if pos == 0 || pos + 1 >= inner.len() {
        return false;
    }
    sql_non_null_literal(&inner[..pos], src, false, None)
        && sql_type_tokens_are_valid(&inner[pos + 1..], src)
}

fn sql_update_set_item_destructive(
    item: &[Token],
    src: &str,
    allow_casts: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    let item = strip_outer_parens(item);
    if item.is_empty() {
        return false;
    }
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut eq = None;
    for (i, tok) in item.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Eq if paren == 0 && bracket == 0 && brace == 0 => {
                eq = Some(i);
                break;
            }
            _ => {}
        }
    }
    let Some(eq_pos) = eq else {
        return true;
    };
    if eq_pos == 0 || eq_pos + 1 >= item.len() {
        return true;
    }
    let lhs = &item[..eq_pos];
    let rhs = &item[eq_pos + 1..];
    if lhs.first().map(|t| t.kind) == Some(TokenKind::LParen) {
        // PostgreSQL tuple assignment: every element of a tuple RHS must be a
        // non-null literal; subqueries and ROW(...) are rejected.
        if rhs.first().map(|t| t.kind) != Some(TokenKind::LParen)
            || skip_balanced_token_delimiters(rhs, 0, TokenKind::LParen, TokenKind::RParen)
                != Some(rhs.len())
        {
            return true;
        }
        let inner = &rhs[1..rhs.len() - 1];
        let first = inner
            .first()
            .and_then(|t| (t.kind == TokenKind::Ident).then(|| t.text(src)));
        if first.is_some_and(|w| {
            w.eq_ignore_ascii_case("SELECT")
                || w.eq_ignore_ascii_case("VALUES")
                || w.eq_ignore_ascii_case("TABLE")
                || w.eq_ignore_ascii_case("WITH")
                || w.eq_ignore_ascii_case("ROW")
        }) {
            return true;
        }
        split_top_level_tokens(inner, TokenKind::Comma)
            .into_iter()
            .any(|part| !sql_non_null_literal(part, src, allow_casts, params))
    } else {
        !sql_non_null_literal(rhs, src, allow_casts, params)
    }
}

fn sql_set_clause_destructive(
    tokens: &[Token],
    set_index: usize,
    src: &str,
    allow_casts: bool,
    is_merge: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    let mut index = set_index + 1;
    let mut item_start = index;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut destructive = false;
    let mut saw_item = false;

    while index < tokens.len() {
        let tok = tokens[index];
        match tok.kind {
            TokenKind::LParen => {
                paren += 1;
                index += 1;
            }
            TokenKind::RParen => {
                if paren == 0 {
                    break;
                }
                paren -= 1;
                index += 1;
            }
            TokenKind::LBracket => {
                bracket += 1;
                index += 1;
            }
            TokenKind::RBracket => {
                bracket = bracket.saturating_sub(1);
                index += 1;
            }
            TokenKind::LBrace => {
                brace += 1;
                index += 1;
            }
            TokenKind::RBrace => {
                brace = brace.saturating_sub(1);
                index += 1;
            }
            TokenKind::Comma if paren == 0 && bracket == 0 && brace == 0 => {
                saw_item = true;
                if sql_update_set_item_destructive(
                    &tokens[item_start..index],
                    src,
                    allow_casts,
                    params,
                ) {
                    destructive = true;
                }
                index += 1;
                item_start = index;
            }
            TokenKind::Semicolon if paren == 0 && bracket == 0 && brace == 0 => break,
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && sql_set_clause_terminator(tok.text(src), is_merge) =>
            {
                break;
            }
            _ => index += 1,
        }
    }
    if (index > item_start || !saw_item)
        && sql_update_set_item_destructive(&tokens[item_start..index], src, allow_casts, params)
    {
        destructive = true;
    }
    destructive
}

fn sql_set_clause_terminator(word: &str, is_merge: bool) -> bool {
    let _ = is_merge;
    SQL_SET_CLAUSE_TERMINATORS
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw))
}

fn sql_update_statement_destructive(
    tokens: &[Token],
    src: &str,
    allow_casts: bool,
    is_merge: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut saw_update = !is_merge;
    let mut i = 0usize;
    while i < tokens.len() {
        let tok = tokens[i];
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Ident if paren == 0 && bracket == 0 && brace == 0 => {
                let word = tok.text(src);
                if is_merge && word.eq_ignore_ascii_case("UPDATE") {
                    saw_update = true;
                } else if word.eq_ignore_ascii_case("SET") && saw_update {
                    if sql_set_clause_destructive(tokens, i, src, allow_casts, is_merge, params) {
                        return true;
                    }
                    if is_merge {
                        saw_update = false;
                    }
                } else if is_merge
                    && (word.eq_ignore_ascii_case("INSERT")
                        || word.eq_ignore_ascii_case("DELETE")
                        || word.eq_ignore_ascii_case("WHEN"))
                {
                    saw_update = false;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

fn sql_copy_streaming(tokens: &[Token], src: &str) -> Option<CopyStreamingKind> {
    if !first_word(tokens, src).is_some_and(|w| w.eq_ignore_ascii_case("COPY")) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = 1usize;
    while i < tokens.len() {
        match tokens[i].kind {
            TokenKind::LParen => depth += 1,
            TokenKind::RParen => depth = depth.saturating_sub(1),
            TokenKind::Ident if depth == 0 => {
                let word = tokens[i].text(src);
                let next = token_word(tokens, i + 1, src);
                if word.eq_ignore_ascii_case("FROM")
                    && next.is_some_and(|w| w.eq_ignore_ascii_case("STDIN"))
                {
                    return Some(CopyStreamingKind::FromStdin);
                }
                if word.eq_ignore_ascii_case("TO")
                    && next.is_some_and(|w| w.eq_ignore_ascii_case("STDOUT"))
                {
                    return Some(CopyStreamingKind::ToStdout);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

pub(crate) fn duckdb_head_disallowed_keywords() -> Vec<String> {
    let mut words: Vec<String> = duckdb_head_disallowed_keyword_set()
        .iter()
        .cloned()
        .collect();
    words.sort();
    words
}

fn duckdb_head_disallowed_keyword_set() -> &'static HashSet<String> {
    static KEYWORDS: OnceLock<HashSet<String>> = OnceLock::new();
    KEYWORDS.get_or_init(|| {
        let mut set = HashSet::new();
        let word_lists: &[&[&str]] = &[
            SCHEMA_LEADING_KEYWORDS,
            STANDALONE_WRITE_LEADING_KEYWORDS,
            DYNAMIC_BLOCK_LEADING_KEYWORDS,
            DUCKDB_READ_VERBS,
            SQL_SELECT_HEAD_VERBS,
            DUCKDB_DISALLOWED_LABELS,
            SQL_SET_CLAUSE_TERMINATORS,
            SQL_TYPE_KEYWORD_WORDS,
            EXPLAIN_PREFIX_WORDS,
            DUCKDB_HEAD_STATEMENT_KEYWORDS,
            AGE_DESTRUCTIVE_CATALOG_FUNCTIONS,
            AGE_MUTATING_CATALOG_FUNCTIONS,
            PG_DESTRUCTIVE_CATALOG_FUNCTIONS,
            PG_MUTATING_CATALOG_FUNCTIONS,
            READ_STATEMENT_KEYWORDS,
            SET_CLAUSE_TERMINATORS,
            CALL_IDENTIFIER_KEYWORDS,
            CALL_EXPRESSION_WORDS,
            CALL_EXPRESSION_PREFIXES,
            SUBQUERY_WRITE_CLAUSES,
            MUTATING_PROCEDURE_VERBS,
            DESTRUCTIVE_PROCEDURE_VERBS,
            SQL_EXPRESSION_PREFIXES,
            SQL_MUTATION_KEYWORDS,
            SQL_RECOGNIZED_CLAUSE_KEYWORDS,
            DESTRUCTIVE_CLAUSE_KEYWORDS,
        ];
        for list in word_lists {
            for &word in *list {
                set.insert(word.to_ascii_uppercase());
            }
        }
        let dotted_lists: &[&[&str]] = &[
            MUTATING_PROCEDURE_PREFIXES,
            DESTRUCTIVE_PROCEDURE_PREFIXES,
            READ_ONLY_PROCEDURES,
            FALKOR_READ_ONLY_PROCEDURES,
            READ_ONLY_PROCEDURE_PREFIXES,
        ];
        for list in dotted_lists {
            for &entry in *list {
                for segment in entry.split('.') {
                    if !segment.is_empty() {
                        set.insert(segment.to_ascii_uppercase());
                    }
                }
            }
        }
        set
    })
}

fn duckdb_head_disallowed_unquoted_name(word: &str) -> bool {
    duckdb_head_disallowed_keyword_set().contains(&word.to_ascii_uppercase())
}

fn is_listed_catalog_function(lower_name: &str) -> bool {
    AGE_DESTRUCTIVE_CATALOG_FUNCTIONS.contains(&lower_name)
        || AGE_MUTATING_CATALOG_FUNCTIONS.contains(&lower_name)
        || PG_DESTRUCTIVE_CATALOG_FUNCTIONS.contains(&lower_name)
        || PG_MUTATING_CATALOG_FUNCTIONS.contains(&lower_name)
        || DESTRUCTIVE_PROCEDURE_PREFIXES
            .iter()
            .chain(MUTATING_PROCEDURE_PREFIXES.iter())
            .any(|prefix| !prefix.ends_with('.') && lower_name.eq_ignore_ascii_case(prefix))
}

fn duckdb_name_at(tokens: &[Token], index: usize, src: &str) -> Option<(String, usize)> {
    let tok = tokens.get(index)?;
    match tok.kind {
        TokenKind::Ident => Some((tok.text(src).to_ascii_lowercase(), 1)),
        TokenKind::QuotedIdent => {
            let raw = tok.text(src);
            let unquoted = raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map(|s| s.replace("\"\"", "\""))
                .or_else(|| unquote_backtick_ident(raw))?;
            Some((unquoted.to_ascii_lowercase(), 1))
        }
        _ => None,
    }
}

fn duckdb_ident_part_end(tokens: &[Token], index: usize, src: &str) -> Option<usize> {
    let tok = tokens.get(index)?;
    match tok.kind {
        TokenKind::Ident => {
            let word = tok.text(src);
            if duckdb_head_disallowed_unquoted_name(word)
                || is_listed_catalog_function(&word.to_ascii_lowercase())
                || SQL_TYPE_LITERAL_WORDS
                    .iter()
                    .any(|lit| word.eq_ignore_ascii_case(lit))
            {
                return None;
            }
            Some(index + 1)
        }
        TokenKind::QuotedIdent => {
            let (name, consumed) = sql_ident_segment(tokens, index, src)?;
            if is_listed_catalog_function(&name.to_ascii_lowercase()) {
                return None;
            }
            Some(index + consumed)
        }
        _ => None,
    }
}

fn duckdb_head_group_content_is_plain(tokens: &[Token], src: &str) -> bool {
    if tokens.is_empty() {
        return true;
    }
    for part in split_top_level_tokens(tokens, TokenKind::Comma) {
        if part.is_empty() {
            return false;
        }
        if part.len() == 1
            && (is_string_literal_kind(part[0].kind)
                || matches!(part[0].kind, TokenKind::IntLit | TokenKind::FloatLit)
                || (part[0].kind == TokenKind::Ident
                    && SQL_TYPE_LITERAL_WORDS
                        .iter()
                        .any(|lit| part[0].text(src).eq_ignore_ascii_case(lit))))
        {
            continue;
        }
        if part.len() == 2
            && matches!(part[0].kind, TokenKind::Plus | TokenKind::Minus)
            && matches!(part[1].kind, TokenKind::IntLit | TokenKind::FloatLit)
        {
            continue;
        }
        if matches!(part[0].kind, TokenKind::LParen | TokenKind::LBracket) {
            let (open, close) = if part[0].kind == TokenKind::LParen {
                (TokenKind::LParen, TokenKind::RParen)
            } else {
                (TokenKind::LBracket, TokenKind::RBracket)
            };
            if skip_balanced_token_delimiters(part, 0, open, close) != Some(part.len()) {
                return false;
            }
            if !duckdb_head_group_content_is_plain(&part[1..part.len() - 1], src) {
                return false;
            }
            continue;
        }
        if duckdb_column_ref_end(part, 0, src) == Some(part.len()) {
            continue;
        }
        return false;
    }
    true
}

fn duckdb_allowed_read_head(tokens: &[Token], src: &str) -> Option<StatementVerdict> {
    if tokens.iter().any(|tok| tok.kind == TokenKind::Semicolon) {
        return None;
    }
    let first = tokens.first()?;
    if first.kind != TokenKind::Ident {
        return None;
    }
    let word = first.text(src);
    let upper = word.to_ascii_uppercase();
    if SQL_SELECT_HEAD_VERBS.contains(&upper.as_str()) {
        return None;
    }
    if let Some(kw) = static_keyword(word, DUCKDB_READ_VERBS) {
        let end = duckdb_read_verb_head_end(tokens, src)?;
        if end != tokens.len() {
            return None;
        }
        let mut verdict = StatementVerdict::new(
            StatementClass::Read,
            VerdictReason::DuckDbAllowedStatement(kw),
        );
        verdict.decision_class = StatementClass::Read;
        verdict.recognized = static_keyword(word, READ_STATEMENT_KEYWORDS).is_some();
        return Some(verdict);
    }
    if upper == "LOAD" {
        if tokens.len() == 2 {
            let arg = tokens[1];
            let is_duckpgq = match arg.kind {
                TokenKind::Ident => arg.text(src).eq_ignore_ascii_case("duckpgq"),
                TokenKind::StringLit => arg
                    .text(src)
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .is_some_and(|s| s.eq_ignore_ascii_case("duckpgq")),
                _ => false,
            };
            if is_duckpgq {
                let mut verdict = StatementVerdict::new(
                    StatementClass::Read,
                    VerdictReason::DuckDbAllowedStatement("LOAD"),
                );
                verdict.decision_class = StatementClass::Read;
                verdict.recognized = false;
                return Some(verdict);
            }
        }
        return None;
    }
    if upper == "FROM" {
        return duckdb_allowed_from_head(tokens, src);
    }
    if upper == "PIVOT" {
        return duckdb_allowed_pivot_head(tokens, src);
    }
    if upper == "UNPIVOT" {
        return duckdb_allowed_unpivot_head(tokens, src);
    }
    if upper == "PRAGMA" {
        return duckdb_allowed_pragma_head(tokens, src);
    }
    if upper == "SET" || upper == "RESET" {
        return duckdb_allowed_set_head(tokens, src, upper == "RESET");
    }
    if upper == "CALL" {
        let (name, after) = parse_statement_procedure(tokens, 1, src);
        if name.is_empty() || tokens.get(after).map(|t| t.kind) != Some(TokenKind::LParen) {
            return None;
        }
        let lower = name.to_ascii_lowercase();
        let short = lower
            .strip_prefix("main.")
            .or_else(|| lower.strip_prefix("system."))
            .unwrap_or(&lower);
        if DUCKDB_ALLOWED_CALLS.contains(&short) {
            let end = skip_balanced_token_delimiters(
                tokens,
                after,
                TokenKind::LParen,
                TokenKind::RParen,
            )?;
            if end != tokens.len() {
                return None;
            }
            if !duckdb_head_group_content_is_plain(&tokens[after + 1..end - 1], src) {
                return None;
            }
            let mut verdict = StatementVerdict::new(
                StatementClass::Read,
                VerdictReason::DuckDbAllowedStatement("CALL"),
            );
            verdict.decision_class = StatementClass::Read;
            verdict.recognized = false;
            return Some(verdict);
        }
    }
    None
}

fn duckdb_column_ref_end(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    i = duckdb_ident_part_end(tokens, i, src)?;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
        i += 1;
        i = duckdb_ident_part_end(tokens, i, src)?;
    }
    Some(i)
}

fn duckdb_read_verb_head_end(tokens: &[Token], src: &str) -> Option<usize> {
    let next = tokens.get(1)?;
    match next.kind {
        TokenKind::Ident | TokenKind::QuotedIdent => duckdb_column_ref_end(tokens, 1, src),
        _ => None,
    }
}

fn duckdb_literal_end(tokens: &[Token], i: usize, src: &str) -> Option<usize> {
    let tok = *tokens.get(i)?;
    if matches!(tok.kind, TokenKind::Plus | TokenKind::Minus) {
        let next = tokens.get(i + 1)?;
        return if matches!(next.kind, TokenKind::IntLit | TokenKind::FloatLit) {
            Some(i + 2)
        } else {
            None
        };
    }
    if is_string_literal_kind(tok.kind)
        || matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit)
    {
        return Some(i + 1);
    }
    if tok.kind == TokenKind::Ident
        && SQL_TYPE_LITERAL_WORDS
            .iter()
            .any(|lit| tok.text(src).eq_ignore_ascii_case(lit))
    {
        return Some(i + 1);
    }
    if tok.kind == TokenKind::LBracket {
        let after =
            skip_balanced_token_delimiters(tokens, i, TokenKind::LBracket, TokenKind::RBracket)?;
        let inner = &tokens[i + 1..after - 1];
        if !inner.is_empty()
            && !split_top_level_tokens(inner, TokenKind::Comma)
                .into_iter()
                .all(|part| duckdb_literal_end(part, 0, src) == Some(part.len()))
        {
            return None;
        }
        return Some(after);
    }
    None
}

fn duckdb_from_table_func_args_ok(inner: &[Token], src: &str) -> bool {
    if inner.is_empty() {
        return true;
    }
    for part in split_top_level_tokens(inner, TokenKind::Comma) {
        if part.is_empty() {
            return false;
        }
        if duckdb_literal_end(part, 0, src) == Some(part.len()) {
            continue;
        }
        if duckdb_ident_part_end(part, 0, src) == Some(1)
            && part
                .get(1)
                .is_some_and(|t| matches!(t.kind, TokenKind::Eq | TokenKind::ColonEq))
            && duckdb_literal_end(part, 2, src) == Some(part.len())
        {
            continue;
        }
        return false;
    }
    true
}

fn duckdb_from_select_list_end(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("SELECT")) {
        return None;
    }
    i += 1;
    loop {
        if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Star) {
            i += 1;
        } else if let Some(next) = duckdb_column_ref_end(tokens, i, src) {
            if tokens.get(next).is_some_and(|t| t.kind == TokenKind::Dot)
                && tokens
                    .get(next + 1)
                    .is_some_and(|t| t.kind == TokenKind::Star)
            {
                i = next + 2;
            } else {
                i = next;
            }
        } else {
            i = duckdb_literal_end(tokens, i, src)?;
        }
        if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
            i = duckdb_ident_part_end(tokens, i + 1, src)?;
        }
        if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
            i += 1;
            continue;
        }
        break;
    }
    Some(i)
}

fn duckdb_from_where_operand_end(tokens: &[Token], i: usize, src: &str) -> Option<usize> {
    duckdb_literal_end(tokens, i, src).or_else(|| duckdb_column_ref_end(tokens, i, src))
}

fn duckdb_from_where_end(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("WHERE")) {
        return None;
    }
    i += 1;
    loop {
        let next = duckdb_from_where_operand_end(tokens, i, src)?;
        if tokens.get(next).is_some_and(|t| {
            matches!(
                t.kind,
                TokenKind::Eq
                    | TokenKind::BangEq
                    | TokenKind::LtGt
                    | TokenKind::Lt
                    | TokenKind::LtEq
                    | TokenKind::Gt
                    | TokenKind::GtEq
            )
        }) {
            i = duckdb_from_where_operand_end(tokens, next + 1, src)?;
        } else if token_word(tokens, next, src).is_some_and(|w| w.eq_ignore_ascii_case("IS")) {
            let mut cursor = next + 1;
            if token_word(tokens, cursor, src).is_some_and(|w| w.eq_ignore_ascii_case("NOT")) {
                cursor += 1;
            }
            if !token_word(tokens, cursor, src).is_some_and(|w| {
                SQL_TYPE_LITERAL_WORDS
                    .iter()
                    .any(|lit| w.eq_ignore_ascii_case(lit))
            }) {
                return None;
            }
            i = cursor + 1;
        } else if token_word(tokens, next, src).is_some_and(|w| w.eq_ignore_ascii_case("IN"))
            && tokens
                .get(next + 1)
                .is_some_and(|t| t.kind == TokenKind::LParen)
        {
            let after = skip_balanced_token_delimiters(
                tokens,
                next + 1,
                TokenKind::LParen,
                TokenKind::RParen,
            )?;
            let inner = &tokens[next + 2..after - 1];
            if inner.is_empty() || !duckdb_head_group_content_is_plain(inner, src) {
                return None;
            }
            i = after;
        } else if token_word(tokens, next, src).is_some_and(|w| w.eq_ignore_ascii_case("NOT"))
            && token_word(tokens, next + 1, src).is_some_and(|w| w.eq_ignore_ascii_case("IN"))
            && tokens
                .get(next + 2)
                .is_some_and(|t| t.kind == TokenKind::LParen)
        {
            let after = skip_balanced_token_delimiters(
                tokens,
                next + 2,
                TokenKind::LParen,
                TokenKind::RParen,
            )?;
            let inner = &tokens[next + 3..after - 1];
            if inner.is_empty() || !duckdb_head_group_content_is_plain(inner, src) {
                return None;
            }
            i = after;
        } else {
            i = next;
        }
        if token_word(tokens, i, src)
            .is_some_and(|w| w.eq_ignore_ascii_case("AND") || w.eq_ignore_ascii_case("OR"))
        {
            i += 1;
            continue;
        }
        break;
    }
    Some(i)
}

fn tokens_contain_u_escape(tokens: &[Token], src: &str) -> bool {
    tokens.iter().any(|tok| {
        (tok.kind == TokenKind::QuotedIdent && {
            let text = tok.text(src);
            text.starts_with("U&") || text.starts_with("u&")
        }) || (tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case("UESCAPE"))
    })
}

fn duckdb_plain_ident_part_end(tokens: &[Token], index: usize, src: &str) -> Option<usize> {
    let tok = tokens.get(index)?;
    match tok.kind {
        TokenKind::Ident => {
            let word = tok.text(src);
            if duckdb_head_disallowed_unquoted_name(word)
                || is_listed_catalog_function(&word.to_ascii_lowercase())
                || SQL_TYPE_LITERAL_WORDS
                    .iter()
                    .any(|lit| word.eq_ignore_ascii_case(lit))
            {
                return None;
            }
            Some(index + 1)
        }
        TokenKind::QuotedIdent => {
            let raw = tok.text(src);
            let unquoted = raw
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .map(|s| s.replace("\"\"", "\""))
                .or_else(|| unquote_backtick_ident(raw))?;
            if is_listed_catalog_function(&unquoted.to_ascii_lowercase()) {
                return None;
            }
            Some(index + 1)
        }
        _ => None,
    }
}

fn duckdb_source_table_ref_end(tokens: &[Token], start: usize, src: &str) -> Option<usize> {
    let mut i = duckdb_plain_ident_part_end(tokens, start, src)?;
    let mut parts = 1usize;
    while parts < 3 && tokens.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
        i += 1;
        i = duckdb_plain_ident_part_end(tokens, i, src)?;
        parts += 1;
    }
    if tokens
        .get(i)
        .is_some_and(|t| matches!(t.kind, TokenKind::Dot | TokenKind::LParen))
    {
        return None;
    }
    Some(i)
}

fn duckdb_allowed_source_end(tokens: &[Token], start: usize, src: &str) -> Option<usize> {
    if let Some(tok) = tokens.get(start)
        && tok.kind == TokenKind::Ident
        && tokens
            .get(start + 1)
            .is_some_and(|t| t.kind == TokenKind::LParen)
    {
        let name = tok.text(src);
        if !DUCKDB_ALLOWED_FROM_TABLE_FUNCTIONS
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
        {
            return None;
        }
        let after = skip_balanced_token_delimiters(
            tokens,
            start + 1,
            TokenKind::LParen,
            TokenKind::RParen,
        )?;
        if !duckdb_from_table_func_args_ok(&tokens[start + 2..after - 1], src) {
            return None;
        }
        return Some(after);
    }
    duckdb_source_table_ref_end(tokens, start, src)
}

fn duckdb_allowed_from_head(tokens: &[Token], src: &str) -> Option<StatementVerdict> {
    if tokens_contain_u_escape(tokens, src) {
        return None;
    }
    let mut i = duckdb_allowed_source_end(tokens, 1, src)?;
    let mut saw_where = false;
    let mut saw_select = false;
    while i < tokens.len() {
        if !saw_where && token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("WHERE"))
        {
            saw_where = true;
            i = duckdb_from_where_end(tokens, i, src)?;
        } else if !saw_select
            && token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("SELECT"))
        {
            saw_select = true;
            i = duckdb_from_select_list_end(tokens, i, src)?;
        } else {
            return None;
        }
    }
    if i != tokens.len() {
        return None;
    }
    let mut verdict = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::DuckDbAllowedStatement("FROM"),
    );
    verdict.decision_class = StatementClass::Read;
    verdict.recognized = false;
    Some(verdict)
}

fn duckdb_allowed_pivot_head(tokens: &[Token], src: &str) -> Option<StatementVerdict> {
    if tokens_contain_u_escape(tokens, src) {
        return None;
    }
    let mut i = duckdb_allowed_source_end(tokens, 1, src)?;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("ON")) {
        return None;
    }
    i += 1;
    loop {
        i = duckdb_column_ref_end(tokens, i, src)?;
        if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("IN"))
            && tokens
                .get(i + 1)
                .is_some_and(|t| t.kind == TokenKind::LParen)
        {
            let after = skip_balanced_token_delimiters(
                tokens,
                i + 1,
                TokenKind::LParen,
                TokenKind::RParen,
            )?;
            let inner = &tokens[i + 2..after - 1];
            if inner.is_empty() || !duckdb_head_group_content_is_plain(inner, src) {
                return None;
            }
            i = after;
        }
        if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
            i += 1;
            continue;
        }
        break;
    }
    if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("USING")) {
        i += 1;
        loop {
            let fn_tok = tokens.get(i)?;
            if fn_tok.kind != TokenKind::Ident
                || !DUCKDB_ALLOWED_PIVOT_AGGREGATES
                    .iter()
                    .any(|agg| fn_tok.text(src).eq_ignore_ascii_case(agg))
            {
                return None;
            }
            i += 1;
            if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
                return None;
            }
            let after =
                skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)?;
            let args = &tokens[i + 1..after - 1];
            let star_arg = args.len() == 1 && args[0].kind == TokenKind::Star;
            if !star_arg && (args.is_empty() || !duckdb_head_group_content_is_plain(args, src)) {
                return None;
            }
            i = after;
            if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
                i = duckdb_plain_ident_part_end(tokens, i + 1, src)?;
            }
            if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
                i += 1;
                continue;
            }
            break;
        }
    }
    if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("GROUP"))
        && token_word(tokens, i + 1, src).is_some_and(|w| w.eq_ignore_ascii_case("BY"))
    {
        i += 2;
        loop {
            i = duckdb_column_ref_end(tokens, i, src)?;
            if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
                i += 1;
                continue;
            }
            break;
        }
    }
    if i != tokens.len() {
        return None;
    }
    let mut verdict = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::DuckDbAllowedStatement("PIVOT"),
    );
    verdict.decision_class = StatementClass::Read;
    verdict.recognized = false;
    Some(verdict)
}

fn duckdb_allowed_unpivot_head(tokens: &[Token], src: &str) -> Option<StatementVerdict> {
    if tokens_contain_u_escape(tokens, src) {
        return None;
    }
    let mut i = duckdb_allowed_source_end(tokens, 1, src)?;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("ON")) {
        return None;
    }
    i += 1;
    loop {
        if tokens.get(i).is_some_and(|t| t.kind == TokenKind::LParen) {
            let after =
                skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)?;
            let inner = &tokens[i + 1..after - 1];
            if inner.is_empty()
                || !split_top_level_tokens(inner, TokenKind::Comma)
                    .into_iter()
                    .all(|part| duckdb_column_ref_end(part, 0, src) == Some(part.len()))
            {
                return None;
            }
            i = after;
        } else {
            i = duckdb_column_ref_end(tokens, i, src)?;
        }
        if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
            i += 1;
            continue;
        }
        break;
    }
    if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("INTO")) {
        i += 1;
        if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("NAME")) {
            return None;
        }
        i = duckdb_ident_part_end(tokens, i + 1, src)?;
        if !token_word(tokens, i, src)
            .is_some_and(|w| w.eq_ignore_ascii_case("VALUE") || w.eq_ignore_ascii_case("VALUES"))
        {
            return None;
        }
        i += 1;
        loop {
            i = duckdb_ident_part_end(tokens, i, src)?;
            if tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
                i += 1;
                continue;
            }
            break;
        }
    }
    if i != tokens.len() {
        return None;
    }
    let mut verdict = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::DuckDbAllowedStatement("UNPIVOT"),
    );
    verdict.decision_class = StatementClass::Read;
    verdict.recognized = false;
    Some(verdict)
}

fn duckdb_scalar_literal_value_end(tokens: &[Token], i: usize, src: &str) -> Option<usize> {
    let tok = *tokens.get(i)?;
    if matches!(tok.kind, TokenKind::Plus | TokenKind::Minus) {
        let next = tokens.get(i + 1)?;
        return if matches!(next.kind, TokenKind::IntLit | TokenKind::FloatLit) {
            Some(i + 2)
        } else {
            None
        };
    }
    match tok.kind {
        TokenKind::LBracket => {
            let after = skip_balanced_token_delimiters(
                tokens,
                i,
                TokenKind::LBracket,
                TokenKind::RBracket,
            )?;
            if !duckdb_head_group_content_is_plain(&tokens[i + 1..after - 1], src) {
                return None;
            }
            Some(after)
        }
        TokenKind::IntLit
        | TokenKind::FloatLit
        | TokenKind::StringLit
        | TokenKind::EscapeStringLit
        | TokenKind::UnicodeStringLit
        | TokenKind::BitStringLit
        | TokenKind::HexStringLit
        | TokenKind::NationalStringLit => Some(i + 1),
        TokenKind::QuotedIdent => {
            let (name, consumed) = sql_ident_segment(tokens, i, src)?;
            if is_listed_catalog_function(&name.to_ascii_lowercase()) {
                return None;
            }
            Some(i + consumed)
        }
        TokenKind::Ident => {
            let word = tok.text(src);
            if SQL_TYPE_LITERAL_WORDS
                .iter()
                .any(|lit| word.eq_ignore_ascii_case(lit))
            {
                Some(i + 1)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn strip_trailing_semicolons(tokens: &[Token]) -> &[Token] {
    let mut end = tokens.len();
    while end > 0 && tokens[end - 1].kind == TokenKind::Semicolon {
        end -= 1;
    }
    &tokens[..end]
}

fn duckdb_allowed_pragma_head(tokens: &[Token], src: &str) -> Option<StatementVerdict> {
    if tokens.len() < 2 {
        return None;
    }
    let (name, consumed) = duckdb_name_at(tokens, 1, src)?;
    let value_start = 1 + consumed;
    let rest = &tokens[value_start..];
    let is_call = rest.first().map(|t| t.kind) == Some(TokenKind::LParen);
    let present = !rest.is_empty();
    let allowed = if DUCKDB_PRAGMA_READ_NAMES.contains(&name.as_str()) {
        true
    } else if DUCKDB_SAFE_SET_NAMES.contains(&name.as_str()) {
        present
    } else {
        false
    };
    if !allowed {
        return None;
    }
    let end = if rest.is_empty() {
        tokens.len()
    } else if is_call {
        let after = skip_balanced_token_delimiters(
            tokens,
            value_start,
            TokenKind::LParen,
            TokenKind::RParen,
        )?;
        if after != tokens.len() {
            return None;
        }
        if name == "active_grammar_extensions" {
            if !duckdb_active_grammar_rhs(rest, src, true) {
                return None;
            }
        } else if !duckdb_head_group_content_is_plain(&tokens[value_start + 1..after - 1], src) {
            return None;
        }
        after
    } else if name == "active_grammar_extensions" {
        if !duckdb_active_grammar_rhs(rest, src, false) {
            return None;
        }
        tokens.len()
    } else if rest[0].kind == TokenKind::Eq || is_word(rest[0], src, "TO") {
        let value_index = value_start + 1;
        if value_index >= tokens.len() {
            return None;
        }
        duckdb_scalar_literal_value_end(tokens, value_index, src)?
    } else {
        return None;
    };
    if end != tokens.len() {
        return None;
    }
    let mut verdict = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::DuckDbAllowedStatement("PRAGMA"),
    );
    verdict.decision_class = StatementClass::Read;
    verdict.recognized = false;
    Some(verdict)
}

fn duckdb_active_grammar_rhs(tokens: &[Token], src: &str, is_call: bool) -> bool {
    let mut rhs = tokens;
    if is_call {
        if rhs.last().map(|t| t.kind) != Some(TokenKind::RParen) {
            return false;
        }
        rhs = &rhs[1..rhs.len() - 1];
    } else if rhs
        .first()
        .is_some_and(|t| t.kind == TokenKind::Eq || is_word(*t, src, "TO"))
    {
        rhs = &rhs[1..];
    }
    let rhs = strip_outer_parens(rhs);
    if rhs.is_empty() {
        return true;
    }
    if skip_balanced_token_delimiters(rhs, 0, TokenKind::LBracket, TokenKind::RBracket)
        != Some(rhs.len())
    {
        return false;
    }
    let inner = &rhs[1..rhs.len() - 1];
    if inner.is_empty() {
        return true;
    }
    split_top_level_tokens(inner, TokenKind::Comma)
        .into_iter()
        .all(|part| {
            part.len() == 1
                && part[0].kind == TokenKind::StringLit
                && part[0]
                    .text(src)
                    .strip_prefix('\'')
                    .and_then(|s| s.strip_suffix('\''))
                    .is_some_and(|s| s.eq_ignore_ascii_case("duckpgq"))
        })
}

fn duckdb_allowed_set_head(
    tokens: &[Token],
    src: &str,
    is_reset: bool,
) -> Option<StatementVerdict> {
    if tokens.len() < 2 {
        return None;
    }
    let mut i = 1usize;
    if token_word(tokens, i, src)
        .is_some_and(|w| w.eq_ignore_ascii_case("SESSION") || w.eq_ignore_ascii_case("LOCAL"))
    {
        i += 1;
    } else if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("GLOBAL")) {
        return None;
    }
    let (name, consumed) = duckdb_name_at(tokens, i, src)?;
    if !DUCKDB_SAFE_SET_NAMES.contains(&name.as_str()) {
        return None;
    }
    i += consumed;
    let end = if is_reset {
        if i != tokens.len() {
            return None;
        }
        i
    } else if i == tokens.len() {
        i
    } else {
        let mut value_index = i;
        if tokens[value_index].kind == TokenKind::Eq || is_word(tokens[value_index], src, "TO") {
            value_index += 1;
        }
        if value_index >= tokens.len() {
            return None;
        }
        if name == "active_grammar_extensions" {
            if !duckdb_active_grammar_rhs(&tokens[value_index..], src, false) {
                return None;
            }
            tokens.len()
        } else {
            duckdb_scalar_literal_value_end(tokens, value_index, src)?
        }
    };
    if end != tokens.len() {
        return None;
    }
    let mut verdict = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::DuckDbAllowedStatement(if is_reset { "RESET" } else { "SET" }),
    );
    verdict.decision_class = StatementClass::Read;
    verdict.recognized = false;
    Some(verdict)
}

fn duckdb_disallowed_label(tokens: &[Token], src: &str) -> &'static str {
    let Some(word) = first_word(tokens, src) else {
        return "statement";
    };
    DUCKDB_DISALLOWED_LABELS
        .iter()
        .copied()
        .find(|kw| word.eq_ignore_ascii_case(kw))
        .unwrap_or("statement")
}

fn classify_duckdb_segment(
    tokens: &[Token],
    src: &str,
    depth: usize,
    ignored_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    let prefix = unwrap_sql_explain(tokens, src);
    if prefix.malformed_options {
        let mut verdict = StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::MalformedExplainOptions,
        );
        verdict.recognized = false;
        return verdict;
    }
    let inner = prefix.unwrapped;
    if inner.is_empty() {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    }
    let mut verdict = classify_duckdb_segment_inner(inner, src, depth, ignored_spans, params);
    if prefix.had_explain && !prefix.has_analyze {
        if verdict.class == StatementClass::Read {
            verdict.reason = VerdictReason::PlanOnlyExplain;
        }
        if verdict.class == StatementClass::GraphPatternWrite {
            verdict.recognized = true;
            verdict.decision_class = StatementClass::ReadPrefixedWrite;
        }
    } else if prefix.has_analyze && verdict.contains_mutation {
        let clause = verdict
            .destructive_clause
            .or(verdict.mutation_clause)
            .unwrap_or("mutation");
        verdict.class = StatementClass::Destructive;
        verdict.decision_class = StatementClass::Destructive;
        verdict.contains_destructive = true;
        verdict.destructive_clause.get_or_insert(clause);
        verdict.reason = VerdictReason::ExplainAnalyzeMutation(clause);
    }
    verdict
}

fn classify_duckdb_segment_inner(
    tokens: &[Token],
    src: &str,
    depth: usize,
    ignored_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    if !has_anomaly(tokens, src, DialectConfig::SQL_DUCKDB, ignored_spans)
        && let Some(allowed) = duckdb_allowed_read_head(tokens, src)
        && allowed.read_only_disallowed.is_none()
    {
        return allowed;
    }
    if first_word(tokens, src).is_some_and(|w| w.eq_ignore_ascii_case("WITH")) {
        let ctx = SqlClassContext {
            target: GovernanceTarget::DuckPgq,
            dialect: DialectConfig::SQL_DUCKDB,
            allow_casts: false,
            inspect_age: false,
            ignored_spans,
            params,
        };
        return classify_sql_with(tokens, src, ctx, depth);
    }
    if let Some(verdict) = sql_generic_allowed_select(tokens, src, depth, ignored_spans, params) {
        return verdict;
    }
    let ctx = SqlClassContext {
        target: GovernanceTarget::DuckPgq,
        dialect: DialectConfig::SQL_DUCKDB,
        allow_casts: false,
        inspect_age: false,
        ignored_spans,
        params,
    };
    let mut verdict = classify_sql_generic(tokens, src, ctx, depth);
    if verdict.read_only_disallowed.is_none() {
        verdict.read_only_disallowed = Some(duckdb_disallowed_label(tokens, src));
    }
    // An unsupported DuckDB statement is refused on read-only connections even
    // when its generic class is `Read`.
    if verdict.class == StatementClass::Read {
        verdict.decision_class = StatementClass::StandaloneWrite;
    }
    verdict
}

fn sql_generic_allowed_select(
    tokens: &[Token],
    src: &str,
    depth: usize,
    ignored_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> Option<StatementVerdict> {
    let tokens = strip_trailing_semicolons(tokens);
    let word = first_word(tokens, src)?;
    if !SQL_SELECT_HEAD_VERBS
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw))
    {
        return None;
    }
    let ctx = SqlClassContext {
        target: GovernanceTarget::DuckPgq,
        dialect: DialectConfig::SQL_DUCKDB,
        allow_casts: false,
        inspect_age: false,
        ignored_spans,
        params,
    };
    let verdict = if word.eq_ignore_ascii_case("WITH") {
        classify_sql_with(tokens, src, ctx, depth)
    } else {
        classify_sql_generic(tokens, src, ctx, depth)
    };
    if verdict.class == StatementClass::Read
        && !verdict.contains_mutation
        && !verdict.contains_destructive
        && verdict.read_only_disallowed.is_none()
    {
        Some(verdict)
    } else {
        None
    }
}

fn merge_sql_segment_verdicts(
    mut current: StatementVerdict,
    verdict: StatementVerdict,
) -> StatementVerdict {
    let contains_mutation = current.contains_mutation || verdict.contains_mutation;
    let contains_destructive = current.contains_destructive || verdict.contains_destructive;
    let contains_schema = current.contains_schema || verdict.contains_schema;
    let read_only_disallowed = current
        .read_only_disallowed
        .or(verdict.read_only_disallowed);
    let copy_streaming = current.copy_streaming.or(verdict.copy_streaming);
    let lexical_error = current.lexical_error.or(verdict.lexical_error);
    let metadata_unknown_mutation =
        current.metadata_unknown_mutation || verdict.metadata_unknown_mutation;
    let metadata_unknown_destructive =
        current.metadata_unknown_destructive || verdict.metadata_unknown_destructive;
    let recognized = current.recognized && verdict.recognized;
    let mutation_clause = current.mutation_clause.or(verdict.mutation_clause);
    let destructive_clause = current.destructive_clause.or(verdict.destructive_clause);
    let stricter_decision =
        if class_severity(verdict.decision_class) > class_severity(current.decision_class) {
            verdict.decision_class
        } else {
            current.decision_class
        };
    if class_severity(verdict.class) > class_severity(current.class) {
        current = verdict;
    }
    current.decision_class = stricter_decision;
    current.contains_mutation = contains_mutation;
    current.contains_destructive = contains_destructive;
    current.contains_schema = contains_schema;
    current.read_only_disallowed = read_only_disallowed;
    current.copy_streaming = copy_streaming;
    current.lexical_error = lexical_error;
    current.metadata_unknown_mutation = metadata_unknown_mutation;
    current.metadata_unknown_destructive = metadata_unknown_destructive;
    current.recognized = recognized;
    if current.mutation_clause.is_none() {
        current.mutation_clause = mutation_clause;
    }
    if current.destructive_clause.is_none() {
        current.destructive_clause = destructive_clause;
    }
    current
}

fn classify_pg_segment(
    tokens: &[Token],
    src: &str,
    ctx: SqlClassContext<'_>,
    depth: usize,
) -> StatementVerdict {
    let prefix = unwrap_sql_explain(tokens, src);
    if prefix.malformed_options {
        let mut verdict = StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::MalformedExplainOptions,
        );
        verdict.recognized = false;
        return verdict;
    }
    let inner = prefix.unwrapped;
    if inner.is_empty() {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    }
    let mut verdict = classify_sql_inner(inner, src, ctx, depth);
    if prefix.had_explain && !prefix.has_analyze {
        if verdict.class == StatementClass::Read {
            verdict.reason = VerdictReason::PlanOnlyExplain;
        }
        if verdict.class == StatementClass::GraphPatternWrite {
            verdict.recognized = true;
            verdict.decision_class = StatementClass::ReadPrefixedWrite;
        }
    } else if prefix.has_analyze && verdict.contains_mutation {
        let clause = verdict
            .destructive_clause
            .or(verdict.mutation_clause)
            .unwrap_or("mutation");
        verdict.class = StatementClass::Destructive;
        verdict.decision_class = StatementClass::Destructive;
        verdict.contains_destructive = true;
        verdict.destructive_clause.get_or_insert(clause);
        verdict.reason = VerdictReason::ExplainAnalyzeMutation(clause);
    }
    verdict
}

fn classify_sql_statement_with_age_depth(
    statement: &str,
    target: GovernanceTarget,
    inspect_age: bool,
    depth: usize,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    if depth > MAX_GOVERNANCE_DEPTH {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::RecursionLimitExceeded,
        );
    }
    let (dialect, allow_casts) = match target {
        GovernanceTarget::PostgresPgq {
            standard_conforming_strings,
        } => (
            DialectConfig::sql_postgres(standard_conforming_strings),
            true,
        ),
        GovernanceTarget::Age {
            standard_conforming_strings,
        } => (
            DialectConfig::sql_postgres_age(standard_conforming_strings),
            true,
        ),
        GovernanceTarget::DuckPgq => (DialectConfig::SQL_DUCKDB, false),
        _ => (DialectConfig::SQL_POSTGRES, true),
    };
    let lexed = lex_with(statement, dialect, true);
    if lexed.saw_error {
        let (kind, offset) = lexed.error.unwrap_or((LexErrorKind::UnterminatedString, 0));
        return lexical_error_verdict(kind, offset);
    }
    let ignored_spans = ignored_spans_for(&lexed.tokens, statement, dialect, &lexed.line_comments);
    let ctx = SqlClassContext {
        target,
        dialect,
        allow_casts,
        inspect_age,
        ignored_spans: &ignored_spans,
        params,
    };
    let segments = sql_top_level_segments(&lexed.tokens);
    let mut merged: Option<StatementVerdict> = None;
    for segment in segments {
        let verdict = if target == GovernanceTarget::DuckPgq {
            classify_duckdb_segment(segment, statement, depth, &ignored_spans, params)
        } else {
            classify_pg_segment(segment, statement, ctx, depth)
        };
        merged = Some(match merged {
            Some(current) => merge_sql_segment_verdicts(current, verdict),
            None => verdict,
        });
    }
    merged.unwrap_or_else(|| {
        StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        )
    })
}

#[derive(Clone, Copy)]
struct SqlClassContext<'a> {
    target: GovernanceTarget,
    dialect: DialectConfig,
    allow_casts: bool,
    inspect_age: bool,
    ignored_spans: &'a [Span],
    params: Option<&'a dyn ParamSafetyLookup>,
}

fn classify_sql_inner(
    tokens: &[Token],
    src: &str,
    ctx: SqlClassContext<'_>,
    depth: usize,
) -> StatementVerdict {
    let SqlClassContext {
        target,
        ignored_spans,
        params,
        ..
    } = ctx;
    if depth > MAX_GOVERNANCE_DEPTH {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::RecursionLimitExceeded,
        );
    }
    let tokens = strip_outer_parens(tokens);
    if tokens.is_empty() {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    }
    let mut verdict = if first_word(tokens, src).is_some_and(|w| w.eq_ignore_ascii_case("WITH")) {
        classify_sql_with(tokens, src, ctx, depth)
    } else if target == GovernanceTarget::DuckPgq {
        classify_duckdb_segment(tokens, src, depth, ignored_spans, params)
    } else {
        classify_sql_generic(tokens, src, ctx, depth)
    };
    if verdict.class == StatementClass::Schema {
        verdict.contains_schema = true;
    }
    verdict
}

fn sql_dml_in_tokens(tokens: &[Token], src: &str) -> Option<&'static str> {
    let tokens = strip_outer_parens(tokens);
    let first = first_word(tokens, src)?;
    if first.eq_ignore_ascii_case("UPDATE") {
        return Some("UPDATE");
    }
    if first.eq_ignore_ascii_case("DELETE") {
        return Some("DELETE");
    }
    if first.eq_ignore_ascii_case("INSERT") {
        return Some("INSERT");
    }
    if first.eq_ignore_ascii_case("MERGE") {
        return Some("MERGE");
    }
    if !first.eq_ignore_ascii_case("WITH") {
        return None;
    }
    let mut i = 1usize;
    if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("RECURSIVE")) {
        i += 1;
    }
    loop {
        let tok = tokens.get(i)?;
        if !matches!(tok.kind, TokenKind::Ident | TokenKind::QuotedIdent) {
            return None;
        }
        i += 1;
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::LParen) {
            i = skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)?;
        }
        if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
            return None;
        }
        i += 1;
        if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("NOT"))
            && token_word(tokens, i + 1, src)
                .is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
        {
            i += 2;
        } else if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
        {
            i += 1;
        }
        if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
            return None;
        }
        let after_body =
            skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)?;
        if let Some(clause) = sql_dml_in_tokens(&tokens[i + 1..after_body - 1], src) {
            return Some(clause);
        }
        i = after_body;
        while let Some(word) = token_word(tokens, i, src) {
            if word.eq_ignore_ascii_case("SEARCH") {
                i = parse_search_clause(tokens, i, src)?;
            } else if word.eq_ignore_ascii_case("CYCLE") {
                i = parse_cycle_clause(tokens, i, src)?;
            } else {
                break;
            }
        }
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::Comma) {
            i += 1;
            continue;
        }
        break;
    }
    if i >= tokens.len() {
        return None;
    }
    sql_dml_in_tokens(&tokens[i..], src)
}

fn classify_sql_with(
    tokens: &[Token],
    src: &str,
    ctx: SqlClassContext<'_>,
    depth: usize,
) -> StatementVerdict {
    let SqlClassContext {
        dialect,
        ignored_spans,
        ..
    } = ctx;
    let anomaly = has_anomaly(tokens, src, dialect, ignored_spans);
    let mut i = 1usize;
    if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("RECURSIVE")) {
        i += 1;
    }
    let mut cte_destructive_reason: Option<VerdictReason> = None;
    let mut cte_schema = false;
    let mut cte_schema_reason: Option<VerdictReason> = None;
    let mut cte_mutation = false;
    let mut cte_mutation_clause: Option<&'static str> = None;
    let mut cte_graph_write = false;
    let mut cte_unknown = false;
    let mut cte_destructive_clause: Option<&'static str> = None;

    loop {
        let Some(tok) = tokens.get(i) else {
            return StatementVerdict::new(
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        };
        if !matches!(tok.kind, TokenKind::Ident | TokenKind::QuotedIdent) {
            return StatementVerdict::new(
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        }
        i += 1;
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::LParen) {
            let Some(after_cols) =
                skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)
            else {
                return StatementVerdict::new(
                    StatementClass::Unknown,
                    VerdictReason::UnrecognizedLeadingToken,
                );
            };
            i = after_cols;
        }
        if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
            return StatementVerdict::new(
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        }
        i += 1;
        if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("NOT"))
            && token_word(tokens, i + 1, src)
                .is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
        {
            i += 2;
        } else if token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
        {
            i += 1;
        }
        if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
            return StatementVerdict::new(
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        }
        let Some(after_body) =
            skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)
        else {
            return StatementVerdict::new(
                StatementClass::Unknown,
                VerdictReason::UnrecognizedLeadingToken,
            );
        };
        let body = &tokens[i + 1..after_body - 1];
        let body_verdict = classify_sql_inner(body, src, ctx, depth + 1);
        let body_dml = sql_dml_in_tokens(body, src);
        if let Some(clause) = body_dml {
            cte_mutation = true;
            cte_destructive_clause.get_or_insert(clause);
            if cte_destructive_reason.is_none() {
                cte_destructive_reason = Some(VerdictReason::DestructiveCteOrMainVerb(clause));
            }
        } else if body_verdict.class == StatementClass::Destructive
            || body_verdict.contains_destructive
        {
            if body_verdict.contains_mutation {
                cte_mutation = true;
            }
            if cte_destructive_reason.is_none() {
                cte_destructive_reason = Some(VerdictReason::DestructiveCteOrMainVerb(
                    body_verdict
                        .destructive_clause
                        .or(body_verdict.mutation_clause)
                        .unwrap_or("DELETE"),
                ));
            }
            cte_destructive_clause.get_or_insert(
                body_verdict
                    .destructive_clause
                    .or(body_verdict.mutation_clause)
                    .unwrap_or("DELETE"),
            );
        } else if body_verdict.class == StatementClass::Unknown {
            cte_unknown = true;
            if cte_destructive_reason.is_none() {
                cte_destructive_reason = Some(VerdictReason::DestructiveCteOrMainVerb("UNKNOWN"));
            }
        } else if body_verdict.class == StatementClass::GraphPatternWrite {
            cte_graph_write = true;
            cte_mutation = true;
        } else if body_verdict.contains_mutation
            || matches!(
                body_verdict.class,
                StatementClass::ReadPrefixedWrite
                    | StatementClass::StandaloneWrite
                    | StatementClass::Schema
                    | StatementClass::Procedure
            )
        {
            cte_mutation = true;
            if body_verdict.class == StatementClass::Schema || body_verdict.contains_schema {
                cte_schema = true;
                cte_schema_reason.get_or_insert_with(|| body_verdict.reason.clone());
            }
            if cte_mutation_clause.is_none() {
                cte_mutation_clause = body_verdict.mutation_clause;
            }
        }
        i = after_body;
        // SEARCH / CYCLE clauses are skipped structurally up to their SET or
        // USING column, not by stopping at commas or column identifiers.
        while let Some(word) = token_word(tokens, i, src) {
            if word.eq_ignore_ascii_case("SEARCH") {
                let Some(after_clause) = parse_search_clause(tokens, i, src) else {
                    return StatementVerdict::new(
                        StatementClass::Unknown,
                        VerdictReason::UnrecognizedLeadingToken,
                    );
                };
                i = after_clause;
            } else if word.eq_ignore_ascii_case("CYCLE") {
                let Some(after_clause) = parse_cycle_clause(tokens, i, src) else {
                    return StatementVerdict::new(
                        StatementClass::Unknown,
                        VerdictReason::UnrecognizedLeadingToken,
                    );
                };
                i = after_clause;
            } else {
                break;
            }
        }
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::Comma) {
            i += 1;
            continue;
        }
        break;
    }

    let main_tokens = &tokens[i..];
    if main_tokens.is_empty() {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::UnrecognizedLeadingToken,
        );
    }
    let main_verdict = classify_sql_inner(main_tokens, src, ctx, depth + 1);
    let main_first = first_word(main_tokens, src);
    let main_destructive =
        main_verdict.class == StatementClass::Destructive || main_verdict.contains_destructive;
    let contains_destructive = cte_destructive_reason.is_some() || main_destructive;
    let mut verdict = StatementVerdict::new(
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    );
    verdict.contains_mutation = cte_mutation || cte_graph_write || main_verdict.contains_mutation;
    verdict.mutation_clause = main_verdict.mutation_clause.or(cte_mutation_clause);
    verdict.contains_destructive = contains_destructive;
    verdict.contains_schema = cte_schema || main_verdict.contains_schema;
    if contains_destructive {
        verdict.class = StatementClass::Destructive;
        verdict.decision_class = StatementClass::Destructive;
        verdict.contains_mutation = true;
        if let Some(reason) = cte_destructive_reason {
            verdict.destructive_clause = cte_destructive_clause;
            verdict.reason = reason;
        } else if main_destructive {
            let main_clause = main_verdict
                .destructive_clause
                .or(main_verdict.mutation_clause);
            verdict.destructive_clause = main_clause;
            if main_verdict.reason == VerdictReason::DestructiveSetErasure {
                verdict.reason = VerdictReason::DestructiveSetErasure;
            } else if matches!(
                main_verdict.reason,
                VerdictReason::DestructiveCatalogFunction(_)
            ) {
                verdict.reason = main_verdict.reason.clone();
            } else {
                verdict.reason =
                    VerdictReason::DestructiveCteOrMainVerb(main_clause.unwrap_or("UPDATE"));
            }
        } else {
            verdict.reason = VerdictReason::DestructiveClause("destructive clause");
        }
        verdict.recognized = main_verdict.recognized && !cte_unknown && !anomaly;
        return verdict;
    }
    if cte_graph_write && !main_verdict.contains_mutation {
        verdict.class = StatementClass::GraphPatternWrite;
        verdict.decision_class = StatementClass::GraphPatternWrite;
        verdict.reason = VerdictReason::GraphPatternMutation("CREATE");
        verdict.recognized = false;
        return verdict;
    }
    if matches!(main_verdict.class, StatementClass::StandaloneWrite) {
        verdict.class = StatementClass::StandaloneWrite;
        verdict.decision_class = StatementClass::StandaloneWrite;
        verdict.reason = VerdictReason::StandaloneMutation(
            main_first
                .map(|w| {
                    if w.eq_ignore_ascii_case("UPDATE") {
                        "UPDATE"
                    } else if w.eq_ignore_ascii_case("MERGE") {
                        "MERGE"
                    } else {
                        "UPDATE"
                    }
                })
                .unwrap_or("UPDATE"),
        );
        verdict.recognized = false;
    } else if matches!(main_verdict.class, StatementClass::Schema) || cte_schema {
        verdict.class = StatementClass::Schema;
        verdict.decision_class = StatementClass::Schema;
        verdict.reason = if matches!(main_verdict.class, StatementClass::Schema) {
            main_verdict.reason.clone()
        } else {
            cte_schema_reason
                .clone()
                .unwrap_or(VerdictReason::SchemaClause("INTO"))
        };
        verdict.recognized = false;
        verdict.contains_schema = true;
    } else if matches!(main_verdict.class, StatementClass::Procedure) {
        verdict.class = StatementClass::Procedure;
        verdict.decision_class = StatementClass::Procedure;
        verdict.reason = main_verdict.reason.clone();
        verdict.recognized = false;
    } else if matches!(main_verdict.class, StatementClass::Unknown) || cte_unknown {
        verdict.class = StatementClass::Unknown;
        verdict.decision_class = StatementClass::Unknown;
        verdict.reason = VerdictReason::UnrecognizedLeadingToken;
        verdict.recognized = false;
    } else if main_verdict.contains_mutation || cte_mutation {
        verdict.class = StatementClass::ReadPrefixedWrite;
        verdict.decision_class = StatementClass::ReadPrefixedWrite;
        verdict.reason = VerdictReason::ReadPrefixedMutation(
            main_verdict
                .mutation_clause
                .or(cte_mutation_clause)
                .unwrap_or("INSERT"),
        );
        verdict.recognized = !anomaly;
    } else {
        verdict.class = StatementClass::Read;
        verdict.decision_class = StatementClass::Read;
        verdict.reason = main_verdict.reason.clone();
        verdict.recognized = main_verdict.recognized && !anomaly;
    }
    if anomaly && verdict.class != StatementClass::Destructive {
        verdict.class = StatementClass::Unknown;
        verdict.decision_class = StatementClass::Unknown;
        verdict.reason = VerdictReason::LexicalAnomaly("unquoted identifier");
        verdict.recognized = false;
    }
    verdict
}

fn skip_column_ref(tokens: &[Token], mut i: usize) -> Option<usize> {
    if !tokens
        .get(i)
        .is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent))
    {
        return None;
    }
    i += 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Dot) {
        i += 1;
        if !tokens
            .get(i)
            .is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent))
        {
            return None;
        }
        i += 1;
    }
    Some(i)
}

fn skip_column_ref_list(tokens: &[Token], mut i: usize) -> Option<usize> {
    i = skip_column_ref(tokens, i)?;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
        i += 1;
        i = skip_column_ref(tokens, i)?;
    }
    Some(i)
}

fn parse_search_clause(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("SEARCH")) {
        return None;
    }
    i += 1;
    let direction = token_word(tokens, i, src)?;
    if !(direction.eq_ignore_ascii_case("DEPTH") || direction.eq_ignore_ascii_case("BREADTH")) {
        return None;
    }
    i += 1;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("FIRST")) {
        return None;
    }
    i += 1;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("BY")) {
        return None;
    }
    i += 1;
    i = skip_column_ref_list(tokens, i)?;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("SET")) {
        return None;
    }
    i += 1;
    skip_column_ref(tokens, i)
}

fn parse_cycle_clause(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("CYCLE")) {
        return None;
    }
    i += 1;
    i = skip_column_ref_list(tokens, i)?;
    if !token_word(tokens, i, src).is_some_and(|w| w.eq_ignore_ascii_case("SET")) {
        return None;
    }
    i += 1;
    i = skip_column_ref(tokens, i)?;
    let using_at = find_top_level_word(tokens, i, src, "USING")?;
    i = using_at + 1;
    skip_column_ref(tokens, i)
}

fn find_top_level_word(tokens: &[Token], start: usize, src: &str, word: &str) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut i = start;
    while i < tokens.len() {
        let tok = tokens[i];
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && tok.text(src).eq_ignore_ascii_case(word) =>
            {
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn select_into_clause(tokens: &[Token], src: &str) -> bool {
    if !first_word(tokens, src).is_some_and(|word| word.eq_ignore_ascii_case("SELECT")) {
        return false;
    }
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    for (index, tok) in tokens.iter().enumerate().skip(1) {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Ident if paren == 0 && bracket == 0 && brace == 0 => {
                if !tok.text(src).eq_ignore_ascii_case("INTO") {
                    continue;
                }
                let Some(prev) = index.checked_sub(1).map(|prev| tokens[prev]) else {
                    return true;
                };
                if prev.kind == TokenKind::Dot {
                    continue;
                }
                if prev.kind == TokenKind::Ident
                    && ["AS", "INSERT", "MERGE"]
                        .iter()
                        .any(|keyword| prev.text(src).eq_ignore_ascii_case(keyword))
                {
                    continue;
                }
                return true;
            }
            _ => {}
        }
    }
    false
}

fn sql_insert_or_replace(tokens: &[Token], src: &str) -> bool {
    token_word(tokens, 0, src).is_some_and(|w| w.eq_ignore_ascii_case("INSERT"))
        && token_word(tokens, 1, src).is_some_and(|w| w.eq_ignore_ascii_case("OR"))
        && token_word(tokens, 2, src).is_some_and(|w| w.eq_ignore_ascii_case("REPLACE"))
}

fn classify_sql_generic(
    tokens: &[Token],
    src: &str,
    ctx: SqlClassContext<'_>,
    depth: usize,
) -> StatementVerdict {
    let SqlClassContext {
        dialect,
        allow_casts,
        inspect_age,
        ignored_spans,
        params,
        ..
    } = ctx;
    let tokens = strip_trailing_semicolons(tokens);
    let base = base_mutation_info(tokens, src, dialect, false, ignored_spans, params);
    let anomaly = has_anomaly(tokens, src, dialect, ignored_spans);

    let mut verdict = StatementVerdict::new(
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    );
    apply_mutation_info(&mut verdict, &base);

    let leading = first_word(tokens, src);
    let leading_upper = leading.map(str::to_ascii_uppercase);
    let leading_is = |word: &str| leading_upper.as_deref() == Some(word);
    if leading_is("COPY") {
        verdict.read_only_disallowed = Some("COPY");
    }
    let select_into = select_into_clause(tokens, src);
    if select_into {
        verdict.contains_mutation = true;
        verdict.mutation_clause.get_or_insert("INTO");
    }

    // PostgreSQL/AGE/DuckDB catalog function checks.
    let (destructive_catalog, mutating_catalog) =
        scan_catalog_functions(tokens, src, ctx.target == GovernanceTarget::DuckPgq);
    if destructive_catalog.is_some() {
        verdict.contains_mutation = true;
        verdict.contains_destructive = true;
        verdict.mutation_clause.get_or_insert("CALL");
        verdict.destructive_clause.get_or_insert("CALL");
    } else if !mutating_catalog.is_empty() {
        verdict.contains_mutation = true;
        verdict.mutation_clause.get_or_insert("CALL");
    }

    // Apache AGE `cypher()` bodies in every PostgreSQL string literal form.
    let mut age_body_destructive_reason: Option<VerdictReason> = None;
    let mut age_body_destructive_clause: Option<&'static str> = None;
    let mut age_body_graph_write = false;
    let mut age_body_unknown = false;
    let mut age_body_anomaly = false;
    let mut age_body_strictest: Option<StatementVerdict> = None;
    if dialect.dollar_quotes {
        let age_spans = if inspect_age {
            age_body_literal_spans(tokens, src)
        } else {
            HashSet::new()
        };
        for (index, tok) in tokens.iter().enumerate() {
            let tok = *tok;
            if !is_age_body_literal_kind(tok.kind) {
                continue;
            }
            if age_spans.contains(&tok.span) {
                let Some(body) = decode_age_cypher_body(tokens, index, tok, src, dialect) else {
                    age_body_unknown = true;
                    continue;
                };
                let body_lexed = lex_with(&body, DialectConfig::CYPHER_AGE_BODY, true);
                if body_lexed.saw_error
                    || body_lexed
                        .tokens
                        .iter()
                        .any(|token| token.kind == TokenKind::Dollar)
                    || contains_pg_dollar_tag(&body)
                {
                    age_body_unknown = true;
                } else {
                    let body_verdict = classify_cypher_tokens(
                        &body_lexed.tokens,
                        &body,
                        DialectConfig::CYPHER_AGE_BODY,
                        depth + 1,
                        false,
                        ProcedureReadAllowlist::None,
                        params,
                    );
                    if body_verdict.contains_destructive {
                        verdict.contains_mutation = true;
                        verdict.contains_destructive = true;
                        age_body_destructive_reason.get_or_insert(body_verdict.reason.clone());
                        age_body_destructive_clause
                            .get_or_insert(body_verdict.destructive_clause.unwrap_or("SET"));
                    } else if body_verdict.contains_mutation {
                        verdict.contains_mutation = true;
                        verdict
                            .mutation_clause
                            .get_or_insert(body_verdict.mutation_clause.unwrap_or("CREATE"));
                        if body_verdict.class == StatementClass::GraphPatternWrite {
                            age_body_graph_write = true;
                        }
                    }
                    if !body_verdict.recognized {
                        age_body_anomaly = true;
                        if !body_verdict.contains_mutation {
                            age_body_unknown = true;
                        }
                    }
                    let body_rank = class_severity(body_verdict.class);
                    let replace_strictest = age_body_strictest.as_ref().is_none_or(|current| {
                        body_rank > class_severity(current.class)
                            || (body_rank == class_severity(current.class)
                                && body_verdict.contains_destructive
                                && !current.contains_destructive)
                    });
                    if replace_strictest {
                        age_body_strictest = Some(body_verdict);
                    }
                }
            } else if let TokenKind::DollarStringLit { tag_len } = tok.kind {
                let tag = tag_len as usize;
                let body_start = tok.span.start as usize + tag;
                let body_end = tok.span.end as usize - tag;
                if body_start <= body_end {
                    let body_raw = &src[body_start..body_end];
                    let body_verdict = classify_statement_verdict_depth(
                        body_raw,
                        GovernanceTarget::Unknown,
                        depth + 1,
                        params,
                    );
                    if body_verdict.contains_destructive {
                        verdict.contains_destructive = true;
                        verdict.contains_mutation = true;
                        verdict
                            .destructive_clause
                            .get_or_insert(body_verdict.destructive_clause.unwrap_or("DELETE"));
                    }
                }
            }
        }
        if age_body_unknown {
            verdict.contains_mutation = true;
        }
    }

    // DuckDB INSERT OR REPLACE is treated as destructive outside the internal bulk fallback.
    if ctx.target == GovernanceTarget::DuckPgq && sql_insert_or_replace(tokens, src) {
        verdict.contains_mutation = true;
        verdict.contains_destructive = true;
        verdict.mutation_clause.get_or_insert("INSERT");
        verdict.destructive_clause.get_or_insert("REPLACE");
    }

    // SQL UPDATE / MERGE SET literal checks.
    let mut sql_set_destructive = false;
    if leading_is("UPDATE") {
        sql_set_destructive =
            sql_update_statement_destructive(tokens, src, allow_casts, false, params);
    } else if leading_is("MERGE") {
        sql_set_destructive =
            sql_update_statement_destructive(tokens, src, allow_casts, true, params);
    }
    if sql_set_destructive {
        verdict.contains_mutation = true;
        verdict.contains_destructive = true;
        verdict.mutation_clause.get_or_insert("UPDATE");
        verdict.destructive_clause.get_or_insert("SET");
    }

    verdict.copy_streaming = sql_copy_streaming(tokens, src);

    let inner_recognized = !anomaly
        && super::cypher::leading_tokens_are_known_read(tokens, src, ProcedureReadAllowlist::None)
        && statement_calls_are_known_reads(tokens, src, ProcedureReadAllowlist::None, true);

    if verdict.contains_destructive {
        verdict.class = StatementClass::Destructive;
        verdict.decision_class = StatementClass::Destructive;
        if let Some(name) = destructive_catalog {
            verdict.destructive_clause.get_or_insert("CALL");
            verdict.reason = VerdictReason::DestructiveCatalogFunction(name);
        } else if sql_set_destructive && age_body_destructive_reason.is_none() {
            verdict.destructive_clause.get_or_insert("SET");
            verdict.reason = VerdictReason::DestructiveSetErasure;
        } else if let Some(reason) = age_body_destructive_reason {
            verdict
                .destructive_clause
                .get_or_insert(age_body_destructive_clause.unwrap_or("SET"));
            verdict.reason = reason;
        } else {
            let clause = verdict.destructive_clause.unwrap_or("destructive clause");
            if clause == "UPDATE" && sql_insert_on_conflict_do_update(tokens, src) {
                verdict.reason = VerdictReason::DestructiveCteOrMainVerb("UPDATE");
            } else {
                verdict.reason = destructive_reason_for(clause, tokens, src, true);
            }
        }
        verdict.recognized =
            inner_recognized && !age_body_anomaly && !leading_is("UPDATE") && !leading_is("MERGE");
        if leading_is("UPDATE") || leading_is("MERGE") {
            verdict.recognized = false;
        }
        apply_age_body_strictest(&mut verdict, age_body_strictest.as_ref());
        return verdict;
    }

    if verdict.contains_mutation {
        if leading_is("CREATE") || leading_is("ALTER") {
            verdict.class = StatementClass::Schema;
            verdict.reason = VerdictReason::SchemaClause(if leading_is("CREATE") {
                "CREATE"
            } else {
                "ALTER"
            });
            verdict.recognized = false;
        } else if leading_is("INSERT") {
            verdict.class = StatementClass::ReadPrefixedWrite;
            verdict.reason = VerdictReason::ReadPrefixedMutation("INSERT");
            verdict.mutation_clause.get_or_insert("INSERT");
            verdict.recognized = inner_recognized;
        } else if leading_is("UPDATE") || leading_is("MERGE") {
            verdict.class = StatementClass::StandaloneWrite;
            verdict.reason = VerdictReason::StandaloneMutation(if leading_is("UPDATE") {
                "UPDATE"
            } else {
                "MERGE"
            });
            verdict.recognized = false;
        } else if leading_is("CALL") {
            let (name, _) = parse_statement_procedure(tokens, 1, src);
            let reason = if procedure_is_destructive(None, &name) {
                VerdictReason::DestructiveProcedure(name)
            } else if procedure_is_mutating(None, &name) {
                VerdictReason::MutatingProcedure(name)
            } else {
                VerdictReason::UnknownProcedure(name)
            };
            verdict.class = StatementClass::Procedure;
            verdict.reason = reason;
            verdict.recognized = false;
        } else if select_into {
            verdict.class = StatementClass::Schema;
            verdict.reason = VerdictReason::SchemaClause("INTO");
            verdict.recognized = false;
        } else if age_body_graph_write && !verdict.contains_destructive {
            verdict.class = StatementClass::GraphPatternWrite;
            verdict.reason = VerdictReason::GraphPatternMutation("CREATE");
            verdict.recognized = false;
        } else if inner_recognized && !age_body_unknown {
            verdict.class = StatementClass::ReadPrefixedWrite;
            verdict.reason =
                VerdictReason::ReadPrefixedMutation(verdict.mutation_clause.unwrap_or("INSERT"));
            verdict.recognized = true;
        } else {
            let (class, reason) =
                non_write_leading_class(tokens, src, true, ProcedureReadAllowlist::None);
            verdict.class = class;
            verdict.reason = reason;
            verdict.recognized = false;
        }
        verdict.decision_class = verdict.class;
        apply_age_body_strictest(&mut verdict, age_body_strictest.as_ref());
        return verdict;
    }

    if inner_recognized && !age_body_unknown && !age_body_graph_write {
        if leading_is("CALL") {
            let (name, _) = parse_statement_procedure(tokens, 1, src);
            verdict.class = StatementClass::Read;
            verdict.reason = VerdictReason::KnownReadProcedure(name);
            verdict.recognized = true;
        } else {
            let keyword = leading
                .and_then(|w| static_keyword(w, READ_STATEMENT_KEYWORDS))
                .unwrap_or("READ");
            verdict.class = StatementClass::Read;
            verdict.reason = VerdictReason::KnownReadKeyword(keyword);
            verdict.recognized = true;
        }
        verdict.decision_class = StatementClass::Read;
        apply_age_body_strictest(&mut verdict, age_body_strictest.as_ref());
        return verdict;
    }
    if age_body_graph_write && !age_body_unknown {
        verdict.class = StatementClass::GraphPatternWrite;
        verdict.decision_class = StatementClass::GraphPatternWrite;
        verdict.reason = VerdictReason::GraphPatternMutation("CREATE");
        verdict.recognized = false;
        apply_age_body_strictest(&mut verdict, age_body_strictest.as_ref());
        return verdict;
    }
    let (mut class, reason) =
        non_write_leading_class(tokens, src, true, ProcedureReadAllowlist::None);
    if class == StatementClass::Procedure {
        // `DO` and dynamic execution blocks are refused on read-only connections.
        if matches!(reason, VerdictReason::DynamicExecutionBlock(word) if word.eq_ignore_ascii_case("DO"))
        {
            verdict.read_only_disallowed = Some("DO");
        }
    }
    if class == StatementClass::Unknown && leading_is("SELECT") {
        class = StatementClass::Unknown;
    }
    if class == StatementClass::Read
        && let Some(name) = first_unrecognized_call(tokens, src, ProcedureReadAllowlist::None, true)
    {
        class = StatementClass::Procedure;
        verdict.reason = VerdictReason::UnknownProcedure(name);
    } else {
        verdict.reason = reason;
    }
    if anomaly && class == StatementClass::Read {
        class = StatementClass::Unknown;
        verdict.reason = VerdictReason::LexicalAnomaly("unquoted identifier");
    }
    verdict.class = class;
    verdict.recognized = false;
    verdict.decision_class = class;
    apply_age_body_strictest(&mut verdict, age_body_strictest.as_ref());
    verdict
}

// ---------------------------------------------------------------------------
// Multi-reading targets and public entry point

fn mask_spans(statement: &str, spans: &[Span]) -> Option<String> {
    if spans.is_empty() {
        return None;
    }
    let mut bytes = statement.as_bytes().to_vec();
    for span in spans {
        let start = span.start as usize;
        let end = (span.end as usize).min(bytes.len());
        if start < end {
            bytes[start..end].fill(b' ');
        }
    }
    String::from_utf8(bytes).ok()
}

fn cypher_backtick_spans(statement: &str) -> Vec<Span> {
    let mut spans = Vec::new();
    for tok in Lexer::new(statement, DialectConfig::CYPHER_NEO4J) {
        match tok.kind {
            TokenKind::QuotedIdent if tok.text(statement).starts_with('`') => {
                spans.push(tok.span);
            }
            TokenKind::NamedParam if tok.text(statement).starts_with("$`") => {
                spans.push(tok.span);
            }
            _ => {}
        }
    }
    spans
}

fn sql_with_skipped_spans(statement: &str) -> Vec<Span> {
    let lexed = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
    if lexed.saw_error {
        return Vec::new();
    }
    let prefix = unwrap_sql_explain(&lexed.tokens, statement);
    if prefix.malformed_options {
        return Vec::new();
    }
    let tokens = prefix.unwrapped;
    if !first_word(tokens, statement).is_some_and(|w| w.eq_ignore_ascii_case("WITH")) {
        return Vec::new();
    }
    let collect = || -> Option<Vec<Span>> {
        let mut spans = Vec::new();
        let mut i = 1usize;
        if token_word(tokens, i, statement).is_some_and(|w| w.eq_ignore_ascii_case("RECURSIVE")) {
            i += 1;
        }
        loop {
            let name_tok = *tokens.get(i)?;
            if !matches!(name_tok.kind, TokenKind::Ident | TokenKind::QuotedIdent) {
                return None;
            }
            spans.push(name_tok.span);
            i += 1;
            if tokens.get(i).is_some_and(|t| t.kind == TokenKind::LParen) {
                let after = skip_balanced_token_delimiters(
                    tokens,
                    i,
                    TokenKind::LParen,
                    TokenKind::RParen,
                )?;
                spans.extend(tokens[i..after].iter().map(|tok| tok.span));
                i = after;
            }
            if !token_word(tokens, i, statement).is_some_and(|w| w.eq_ignore_ascii_case("AS")) {
                return None;
            }
            i += 1;
            if token_word(tokens, i, statement).is_some_and(|w| w.eq_ignore_ascii_case("NOT"))
                && token_word(tokens, i + 1, statement)
                    .is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
            {
                i += 2;
            } else if token_word(tokens, i, statement)
                .is_some_and(|w| w.eq_ignore_ascii_case("MATERIALIZED"))
            {
                i += 1;
            }
            if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
                return None;
            }
            let after_body =
                skip_balanced_token_delimiters(tokens, i, TokenKind::LParen, TokenKind::RParen)?;
            i = after_body;
            while let Some(word) = token_word(tokens, i, statement) {
                let start = i;
                let end = if word.eq_ignore_ascii_case("SEARCH") {
                    parse_search_clause(tokens, i, statement)?
                } else if word.eq_ignore_ascii_case("CYCLE") {
                    parse_cycle_clause(tokens, i, statement)?
                } else {
                    break;
                };
                spans.extend(tokens[start..end].iter().map(|tok| tok.span));
                i = end;
            }
            if tokens.get(i).map(|t| t.kind) == Some(TokenKind::Comma) {
                i += 1;
                continue;
            }
            break;
        }
        Some(spans)
    };
    collect().unwrap_or_default()
}

fn apply_unknown_backtick_catalog_scan(
    verdict: &mut StatementVerdict,
    statement: &str,
    secondary: &str,
) {
    let cypher_lex = lex_with(secondary, DialectConfig::CYPHER_NEO4J, false);
    if cypher_lex.saw_error {
        return;
    }
    let sql_lex = lex_with(statement, DialectConfig::SQL_POSTGRES, false);
    let dollar_spans = if sql_lex.saw_error {
        Vec::new()
    } else {
        super::safety_net::collect_sql_dollar_spans(&sql_lex.tokens)
    };
    let filtered_tokens: Vec<Token> = cypher_lex
        .tokens
        .into_iter()
        .filter(|tok| !span_is_ignored(tok.span, &dollar_spans))
        .collect();
    let (destructive_catalog, mutating_catalog) =
        scan_catalog_functions(&filtered_tokens, secondary, true);
    if let Some(name) = destructive_catalog {
        verdict.contains_mutation = true;
        verdict.contains_destructive = true;
        verdict.mutation_clause.get_or_insert("CALL");
        verdict.destructive_clause.get_or_insert("CALL");
        if class_severity(StatementClass::Destructive) > class_severity(verdict.class) {
            verdict.class = StatementClass::Destructive;
            verdict.reason = VerdictReason::DestructiveCatalogFunction(name);
            verdict.recognized = false;
        }
        if class_severity(StatementClass::Destructive) > class_severity(verdict.decision_class) {
            verdict.decision_class = StatementClass::Destructive;
        }
    } else if !mutating_catalog.is_empty() {
        verdict.contains_mutation = true;
        verdict.mutation_clause.get_or_insert("CALL");
        let prefix = unwrap_sql_explain(&filtered_tokens, secondary);
        if prefix.has_analyze {
            verdict.contains_destructive = true;
            verdict.destructive_clause.get_or_insert("CALL");
            if class_severity(StatementClass::Destructive) > class_severity(verdict.class) {
                verdict.class = StatementClass::Destructive;
                verdict.reason = VerdictReason::ExplainAnalyzeMutation("CALL");
                verdict.recognized = false;
            }
            if class_severity(StatementClass::Destructive) > class_severity(verdict.decision_class)
            {
                verdict.decision_class = StatementClass::Destructive;
            }
        }
    }
}

pub(crate) fn classify_statement_verdict(
    statement: &str,
    target: GovernanceTarget,
) -> StatementVerdict {
    classify_statement_verdict_with_params(statement, target, None)
}

pub(crate) fn classify_statement_verdict_with_params(
    statement: &str,
    target: GovernanceTarget,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    classify_statement_verdict_depth(statement, target, 0, params)
}

fn classify_statement_verdict_depth(
    statement: &str,
    target: GovernanceTarget,
    depth: usize,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementVerdict {
    if depth > MAX_GOVERNANCE_DEPTH {
        return StatementVerdict::new(
            StatementClass::Unknown,
            VerdictReason::RecursionLimitExceeded,
        );
    }
    let mut verdict = match target {
        GovernanceTarget::CypherNeo4j
        | GovernanceTarget::CypherMemgraph
        | GovernanceTarget::CypherFalkorDb
        | GovernanceTarget::CypherRelate
        | GovernanceTarget::IsoGql => classify_cypher_statement(statement, target, params),
        GovernanceTarget::PostgresPgq { .. }
        | GovernanceTarget::Age { .. }
        | GovernanceTarget::DuckPgq => {
            classify_sql_statement_with_age_depth(statement, target, true, depth, params)
        }
        GovernanceTarget::CypherBoltAmbiguous => {
            let mut primary =
                classify_cypher_statement(statement, GovernanceTarget::CypherNeo4j, params);
            let secondary = classify_falkor_flag_reading(statement, params);
            apply_flag_only_secondary(&mut primary, &secondary);
            primary
        }
        GovernanceTarget::Unknown => {
            let backtick_spans = cypher_backtick_spans(statement);
            let skipped_spans = sql_with_skipped_spans(statement);
            let sql_source = mask_spans(statement, &backtick_spans);
            let secondary_source = mask_spans(statement, &skipped_spans);
            let sql_raw = sql_source.as_deref().unwrap_or(statement);
            let mut sql = classify_sql_statement_with_age_depth(
                sql_raw,
                GovernanceTarget::PostgresPgq {
                    standard_conforming_strings: true,
                },
                true,
                depth,
                params,
            );
            let secondary = secondary_source.as_deref().unwrap_or(statement);
            let cypher =
                classify_cypher_statement(secondary, GovernanceTarget::CypherNeo4j, params);
            let sql_lex = lex_statement_tokens(sql_raw, DialectConfig::SQL_POSTGRES, true);
            if !sql.recognized
                && !sql_lex.saw_error
                && !sql_lex.saw_nested_block_comment
                && !sql_lex.saw_unterminated_block_comment
                && cypher.recognized
                && super::dialect::contains_cypher_only_whitespace(sql_raw)
            {
                let cypher_lex = lex_statement_tokens(sql_raw, DialectConfig::CYPHER_NEO4J, true);
                let cypher_ignored = if cypher_lex.saw_error {
                    Vec::new()
                } else {
                    collect_cypher_ignored_anomaly_spans(&cypher_lex, sql_raw)
                };
                let sql_dual_cfg = super::dialect::sql_postgres_with_cypher_whitespace();
                let sql_dual_lex = lex_statement_tokens(sql_raw, sql_dual_cfg, true);
                if !sql_dual_lex.saw_error
                    && !sql_dual_lex.saw_nested_block_comment
                    && !sql_dual_lex.saw_unterminated_block_comment
                {
                    let sql_dual_ctx = SqlClassContext {
                        target: GovernanceTarget::PostgresPgq {
                            standard_conforming_strings: true,
                        },
                        dialect: sql_dual_cfg,
                        allow_casts: true,
                        inspect_age: true,
                        ignored_spans: &cypher_ignored,
                        params,
                    };
                    let mut sql_dual_merged: Option<StatementVerdict> = None;
                    for segment in sql_top_level_segments(&sql_dual_lex.tokens) {
                        let v = classify_pg_segment(segment, sql_raw, sql_dual_ctx, depth);
                        sql_dual_merged = Some(match sql_dual_merged {
                            Some(cur) => merge_sql_segment_verdicts(cur, v),
                            None => v,
                        });
                    }
                    if let Some(sql_dual) = sql_dual_merged {
                        apply_flag_only_secondary(&mut sql, &sql_dual);
                        if sql_dual.recognized {
                            sql.recognized = true;
                            if sql.class == StatementClass::Unknown {
                                sql.class = sql_dual.class;
                                sql.decision_class = sql_dual.decision_class;
                                sql.reason = sql_dual.reason;
                            }
                        }
                    }
                }
            }
            let mut merged = merge_dual_readings(&sql, &cypher);
            if sql_lex.saw_nested_block_comment || sql_lex.saw_unterminated_block_comment {
                merged.recognized = false;
            }
            apply_unknown_backtick_catalog_scan(&mut merged, statement, secondary);
            let falkor = classify_falkor_flag_reading(secondary, params);
            apply_flag_only_secondary(&mut merged, &falkor);
            merged
        }
    };
    if verdict.class == StatementClass::Schema {
        verdict.contains_schema = true;
    }
    if verdict.class == StatementClass::Read {
        if verdict.contains_destructive {
            verdict.class = StatementClass::Destructive;
            verdict.decision_class = StatementClass::Destructive;
            verdict.reason = VerdictReason::DestructiveClause(
                verdict.destructive_clause.unwrap_or("destructive clause"),
            );
        } else if verdict.contains_mutation {
            verdict.class = StatementClass::ReadPrefixedWrite;
            verdict.decision_class = StatementClass::ReadPrefixedWrite;
            verdict.reason =
                VerdictReason::ReadPrefixedMutation(verdict.mutation_clause.unwrap_or("mutation"));
        }
    }
    debug_assert!(
        verdict.class != StatementClass::Read
            || (!verdict.contains_mutation && !verdict.contains_destructive),
        "statement classified Read with mutation/destructive flags: {statement:?} on {target}: {verdict:?}"
    );
    verdict
}

fn merge_dual_readings(sql: &StatementVerdict, cypher: &StatementVerdict) -> StatementVerdict {
    let contains_mutation = sql.contains_mutation || cypher.contains_mutation;
    let contains_destructive = sql.contains_destructive || cypher.contains_destructive;
    let recognized = sql.recognized && cypher.recognized;
    let mutation_clause = sql.mutation_clause.or(cypher.mutation_clause);
    let destructive_clause = sql.destructive_clause.or(cypher.destructive_clause);
    let (class, reason) = if class_severity(cypher.class) > class_severity(sql.class) {
        (cypher.class, cypher.reason.clone())
    } else {
        (sql.class, sql.reason.clone())
    };
    let stricter_decision = [class, sql.decision_class, cypher.decision_class]
        .into_iter()
        .max_by_key(|c| class_severity(*c))
        .unwrap_or(class);
    let mut verdict = StatementVerdict::new(class, reason);
    verdict.decision_class = stricter_decision;
    verdict.contains_mutation = contains_mutation;
    verdict.contains_destructive = contains_destructive;
    verdict.contains_schema = sql.contains_schema || cypher.contains_schema;
    verdict.recognized = recognized;
    verdict.mutation_clause = mutation_clause;
    verdict.destructive_clause = destructive_clause;
    verdict.copy_streaming = sql.copy_streaming.or(cypher.copy_streaming);
    verdict.read_only_disallowed = sql.read_only_disallowed.or(cypher.read_only_disallowed);
    verdict.lexical_error = sql.lexical_error.or(cypher.lexical_error);
    verdict.metadata_unknown_mutation =
        sql.metadata_unknown_mutation || cypher.metadata_unknown_mutation;
    verdict.metadata_unknown_destructive =
        sql.metadata_unknown_destructive || cypher.metadata_unknown_destructive;
    verdict
}

#[cfg(feature = "migrations")]
mod raw_migration {
    use super::*;

    fn raw_migration_cypher_config(target: GovernanceTarget) -> Option<DialectConfig> {
        match target {
            GovernanceTarget::CypherNeo4j | GovernanceTarget::CypherBoltAmbiguous => {
                Some(DialectConfig::CYPHER_NEO4J)
            }
            GovernanceTarget::CypherMemgraph => Some(DialectConfig::CYPHER_MEMGRAPH),
            GovernanceTarget::CypherFalkorDb => Some(DialectConfig::CYPHER_FALKORDB),
            GovernanceTarget::CypherRelate => Some(DialectConfig::CYPHER_RELATE),
            GovernanceTarget::IsoGql => Some(DialectConfig::ISO_GQL),
            _ => None,
        }
    }

    fn raw_migration_sql_config(target: GovernanceTarget) -> Option<DialectConfig> {
        match target {
            GovernanceTarget::PostgresPgq {
                standard_conforming_strings,
            } => Some(DialectConfig::sql_postgres(standard_conforming_strings)),
            GovernanceTarget::Age {
                standard_conforming_strings,
            } => Some(DialectConfig::sql_postgres_age(standard_conforming_strings)),
            GovernanceTarget::DuckPgq => Some(DialectConfig::SQL_DUCKDB),
            GovernanceTarget::Unknown => Some(DialectConfig::SQL_POSTGRES),
            _ => None,
        }
    }

    fn unquote_plain_cypher_string(raw: &str) -> Option<String> {
        let quote = raw.chars().next()?;
        if (quote != '\'' && quote != '"') || !raw.ends_with(quote) || raw.len() < 2 {
            return None;
        }
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('b') => out.push('\x08'),
                    Some('f') => out.push('\x0c'),
                    Some('\\') => out.push('\\'),
                    Some('\'') => out.push('\''),
                    Some('"') => out.push('"'),
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        let decoded = char::from_u32(code)?;
                        out.push(decoded);
                    }
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => return None,
                }
            } else {
                out.push(ch);
            }
        }
        Some(out)
    }

    fn apoc_iterate_third_arg_is_plain_literal(tokens: &[Token], src: &str) -> bool {
        let mut brace = 0usize;
        let mut bracket = 0usize;
        let mut paren = 0usize;
        for (idx, tok) in tokens.iter().enumerate() {
            match tok.kind {
                TokenKind::LBrace => brace += 1,
                TokenKind::RBrace => {
                    if brace == 0 {
                        return false;
                    }
                    brace -= 1;
                }
                TokenKind::LBracket => bracket += 1,
                TokenKind::RBracket => {
                    if bracket == 0 {
                        return false;
                    }
                    bracket -= 1;
                }
                TokenKind::LParen => paren += 1,
                TokenKind::RParen => {
                    if paren == 0 {
                        return false;
                    }
                    paren -= 1;
                }
                TokenKind::StringLit
                | TokenKind::IntLit
                | TokenKind::FloatLit
                | TokenKind::Comma
                | TokenKind::Colon => {}
                TokenKind::Ident => {
                    // Inside a config map `{batchSize: 100}`, allow key names followed by `:`
                    // and boolean literals after `:`, rejecting variables/function calls/expressions.
                    let is_map_key = brace > 0
                        && tokens
                            .get(idx + 1)
                            .is_some_and(|t| t.kind == TokenKind::Colon);
                    let is_after_colon = brace > 0
                        && idx > 0
                        && tokens
                            .get(idx - 1)
                            .is_some_and(|t| t.kind == TokenKind::Colon);
                    let text_lower = tok.text(src).to_ascii_lowercase();
                    let is_bool = is_after_colon && matches!(text_lower.as_str(), "true" | "false");
                    if !is_map_key && !is_bool {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        brace == 0 && bracket == 0 && paren == 0
    }

    fn cypher_tokens_apoc_iterate_spans_if_a5_safe(
        tokens: &[Token],
        src: &str,
        target: GovernanceTarget,
        depth: usize,
    ) -> Option<Vec<Span>> {
        if depth >= MAX_GOVERNANCE_DEPTH {
            return None;
        }
        let mut spans = Vec::new();
        let mut idx = 0usize;
        while idx < tokens.len() {
            let tok = tokens[idx];
            if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
                idx += 1;
                continue;
            }
            match statement_call_role(tokens, idx, src, false) {
                StatementCallRole::Identifier => {
                    idx += 1;
                }
                StatementCallRole::Ambiguous => return None,
                StatementCallRole::Subquery { .. } => {
                    idx += 1;
                }
                StatementCallRole::Procedure { procedure, after } => {
                    let lower = procedure.to_ascii_lowercase();
                    if lower == "apoc.periodic.iterate" {
                        if tokens.get(after).map(|t| t.kind) != Some(TokenKind::LParen) {
                            return None;
                        }
                        let after_paren = skip_balanced_token_delimiters(
                            tokens,
                            after,
                            TokenKind::LParen,
                            TokenKind::RParen,
                        )?;
                        let args_tokens = &tokens[after + 1..after_paren - 1];
                        let args = split_top_level_tokens(args_tokens, TokenKind::Comma);
                        if args.len() < 2 || args.len() > 3 {
                            return None;
                        }
                        for query_arg in [&args[0], &args[1]] {
                            if query_arg.len() != 1 || query_arg[0].kind != TokenKind::StringLit {
                                return None;
                            }
                            let raw = query_arg[0].text(src);
                            let body = unquote_plain_cypher_string(raw)?;
                            if raw_cypher_string_body_destructive(&body, target, depth + 1) {
                                return None;
                            }
                        }
                        if args.len() == 3 && !apoc_iterate_third_arg_is_plain_literal(args[2], src)
                        {
                            return None;
                        }
                        let call_start = tokens.get(idx + 1)?.span.start;
                        let call_end = tokens.get(after_paren - 1)?.span.end;
                        spans.push(Span {
                            start: call_start,
                            end: call_end,
                        });
                        idx = after_paren;
                    } else if procedure_is_destructive(None, &procedure)
                        || lower.starts_with("apoc.cypher.")
                        || lower.starts_with("apoc.periodic.")
                        || lower.starts_with("apoc.trigger.")
                    {
                        return None;
                    } else {
                        idx = after.max(idx + 1);
                    }
                }
            }
        }
        (!spans.is_empty()).then_some(spans)
    }

    fn apoc_iterate_rest_is_read(
        statement: &str,
        spans: &[Span],
        dialect: DialectConfig,
        target: GovernanceTarget,
    ) -> bool {
        let mut rewritten = statement.to_string();
        for span in spans.iter().rev() {
            let start = span.start as usize;
            let end = span.end as usize;
            if start > end || end > rewritten.len() {
                return false;
            }
            rewritten.replace_range(start..end, "db.labels()");
        }
        let allowlist = ProcedureReadAllowlist::for_cypher_target(matches!(
            target,
            GovernanceTarget::CypherFalkorDb
        ));
        let rest_verdict =
            classify_cypher_statement_no_decode(&rewritten, dialect, allowlist, None);
        rest_verdict.lexical_error.is_none()
            && !matches!(rest_verdict.reason, VerdictReason::LexicalAnomaly(_))
            && rest_verdict.class == StatementClass::Read
            && rest_verdict.decision_class == StatementClass::Read
            && !rest_verdict.contains_mutation
            && !rest_verdict.contains_destructive
            && !rest_verdict.contains_schema
            && !cypher_has_non_read_apoc_call(&rewritten, target)
    }

    fn raw_cypher_string_body_destructive(
        body: &str,
        target: GovernanceTarget,
        depth: usize,
    ) -> bool {
        if depth >= MAX_GOVERNANCE_DEPTH {
            return true;
        }
        let Some(dialect) = raw_migration_cypher_config(target) else {
            return true;
        };
        let lexed = lex_with(body, dialect, true);
        if lexed.saw_error {
            return true;
        }
        for sub in split_top_level_tokens(&lexed.tokens, TokenKind::Semicolon) {
            if sub.is_empty() {
                continue;
            }
            let start = sub.first().map(|t| t.span.start as usize).unwrap_or(0);
            let end = sub
                .last()
                .map(|t| t.span.end as usize)
                .unwrap_or(body.len());
            let piece = body.get(start..end).unwrap_or(body);
            if classify_raw_migration_statement_depth(piece, target, depth) {
                return true;
            }
        }
        false
    }

    fn apoc_periodic_iterate_is_a5_safe(
        statement: &str,
        target: GovernanceTarget,
        depth: usize,
        check_decoded: bool,
    ) -> bool {
        let Some(dialect) = raw_migration_cypher_config(target) else {
            return false;
        };
        let lexed = lex_with(statement, dialect, true);
        if lexed.saw_error {
            return false;
        }
        let Some(spans) =
            cypher_tokens_apoc_iterate_spans_if_a5_safe(&lexed.tokens, statement, target, depth)
        else {
            return false;
        };
        if !apoc_iterate_rest_is_read(statement, &spans, dialect, target) {
            return false;
        }
        if check_decoded && let Some(decoded) = decode_cypher_unicode_escapes(statement) {
            let decoded_lex = lex_with(&decoded, dialect, true);
            if decoded_lex.saw_error {
                return false;
            }
            let Some(decoded_spans) = cypher_tokens_apoc_iterate_spans_if_a5_safe(
                &decoded_lex.tokens,
                &decoded,
                target,
                depth,
            ) else {
                return false;
            };
            if !apoc_iterate_rest_is_read(&decoded, &decoded_spans, dialect, target) {
                return false;
            }
        }
        true
    }

    fn cypher_has_non_read_apoc_call(statement: &str, target: GovernanceTarget) -> bool {
        let Some(dialect) = raw_migration_cypher_config(target) else {
            return false;
        };
        let check_tokens = |tokens: &[Token], src: &str| {
            for (idx, tok) in tokens.iter().enumerate() {
                if tok.kind == TokenKind::Ident
                    && tok.text(src).eq_ignore_ascii_case("CALL")
                    && let StatementCallRole::Procedure { procedure, .. } =
                        statement_call_role(tokens, idx, src, false)
                {
                    let lower = procedure.to_ascii_lowercase();
                    if lower.starts_with("apoc.cypher.")
                        || (lower.starts_with("apoc.periodic.") && lower != "apoc.periodic.iterate")
                        || lower.starts_with("apoc.trigger.")
                    {
                        return true;
                    }
                }
            }
            false
        };
        let lexed = lex_with(statement, dialect, true);
        if !lexed.saw_error && check_tokens(&lexed.tokens, statement) {
            return true;
        }
        if let Some(decoded) = decode_cypher_unicode_escapes(statement) {
            let decoded_lex = lex_with(&decoded, dialect, true);
            if !decoded_lex.saw_error && check_tokens(&decoded_lex.tokens, &decoded) {
                return true;
            }
        }
        false
    }

    fn sql_segment_has_dynamic_block(statement: &str, target: GovernanceTarget) -> bool {
        let Some(dialect) = raw_migration_sql_config(target) else {
            return false;
        };
        let lexed = lex_with(statement, dialect, true);
        if lexed.saw_error {
            return true;
        }
        for segment in sql_top_level_segments(&lexed.tokens) {
            let prefix = unwrap_sql_explain(segment, statement);
            if prefix.malformed_options {
                return true;
            }
            if let Some(head) = first_word(prefix.unwrapped, statement)
                && (head.eq_ignore_ascii_case("DO") || head.eq_ignore_ascii_case("EXECUTE"))
            {
                return true;
            }
        }
        false
    }

    fn sql_segment_has_update_set_erasure(statement: &str, target: GovernanceTarget) -> bool {
        let Some(dialect) = raw_migration_sql_config(target) else {
            return false;
        };
        let lexed = lex_with(statement, dialect, true);
        if lexed.saw_error {
            return true;
        }
        let allow_casts = target != GovernanceTarget::DuckPgq;
        sql_top_level_segments(&lexed.tokens)
            .into_iter()
            .any(|segment| {
                let prefix = unwrap_sql_explain(segment, statement);
                !prefix.malformed_options
                    && sql_update_statement_destructive(
                        prefix.unwrapped,
                        statement,
                        allow_casts,
                        true,
                        None,
                    )
            })
    }

    /// Classifies a single-decoded Cypher raw migration string without re-decoding `\uXXXX`.
    pub(crate) fn classify_decoded_cypher_migration_statement(
        decoded: &str,
        target: GovernanceTarget,
    ) -> bool {
        let Some(dialect) = raw_migration_cypher_config(target) else {
            return false;
        };
        let allowlist = ProcedureReadAllowlist::for_cypher_target(matches!(
            target,
            GovernanceTarget::CypherFalkorDb
        ));
        let verdict = classify_cypher_statement_no_decode(decoded, dialect, allowlist, None);
        if verdict.lexical_error.is_some()
            || matches!(verdict.reason, VerdictReason::LexicalAnomaly(_))
        {
            return true;
        }
        if verdict.contains_destructive {
            if matches!(
                &verdict.reason,
                VerdictReason::DestructiveProcedure(name) if name.eq_ignore_ascii_case("apoc.periodic.iterate")
            ) && apoc_periodic_iterate_is_a5_safe(decoded, target, 0, false)
            {
                return false;
            }
            return true;
        }
        cypher_has_non_read_apoc_call(decoded, target)
    }

    /// Classifies a raw migration statement under `target` (with Addendum A5 exceptions).
    ///
    /// Returns `true` when the statement must be marked `StepSafety::Destructive`.
    pub(crate) fn classify_raw_migration_statement(
        statement: &str,
        target: GovernanceTarget,
    ) -> bool {
        classify_raw_migration_statement_depth(statement, target, 0)
    }

    fn classify_raw_migration_statement_depth(
        statement: &str,
        target: GovernanceTarget,
        depth: usize,
    ) -> bool {
        if depth >= MAX_GOVERNANCE_DEPTH {
            return true;
        }
        let verdict = classify_statement_verdict(statement, target);
        if verdict.lexical_error.is_some() {
            return true;
        }
        if matches!(verdict.reason, VerdictReason::LexicalAnomaly(_)) {
            if let Some(dialect) = raw_migration_cypher_config(target)
                && let Some(decoded) = decode_cypher_unicode_escapes(statement)
            {
                let decoded_lex = lex_with(&decoded, dialect, true);
                if !decoded_lex.saw_error {
                    return classify_decoded_cypher_migration_statement(&decoded, target);
                }
            }
            return true;
        }
        if verdict.contains_destructive {
            if matches!(
                &verdict.reason,
                VerdictReason::DestructiveProcedure(name) if name.eq_ignore_ascii_case("apoc.periodic.iterate")
            ) && raw_migration_cypher_config(target).is_some()
                && apoc_periodic_iterate_is_a5_safe(statement, target, depth, true)
            {
                return false;
            }
            return true;
        }
        if matches!(
            verdict.reason,
            VerdictReason::DynamicExecutionBlock("DO" | "EXECUTE")
        ) || verdict.read_only_disallowed == Some("DO")
            || sql_segment_has_dynamic_block(statement, target)
            || sql_segment_has_update_set_erasure(statement, target)
        {
            return true;
        }
        if cypher_has_non_read_apoc_call(statement, target) {
            return true;
        }
        false
    }
}

#[cfg(feature = "migrations")]
pub(crate) use raw_migration::{
    classify_decoded_cypher_migration_statement, classify_raw_migration_statement,
};
