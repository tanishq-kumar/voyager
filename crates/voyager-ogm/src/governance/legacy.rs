//! Statement-classification helpers internal to the Voyager workspace; not
//! covered by semver.
//!
//! The CLI, the drivers and the Python bindings use these helpers to keep the
//! exact verdicts of the existing statement classification, including the
//! dual-dialect [`classify_statement_mutations`] reading, which has no public
//! counterpart. Items here can change or disappear in any release.

use super::ParamSafetyLookup;
use super::cypher::{
    ProcedureReadAllowlist, leading_tokens_are_known_read,
    procedure_is_destructive as cypher_proc_destructive,
    procedure_is_mutating as cypher_proc_mutating, statement_calls_are_known_reads,
};
use super::dialect::{
    MAX_GOVERNANCE_DEPTH, collect_cypher_ignored_anomaly_spans, collect_sql_ignored_anomaly_spans,
    contains_cypher_only_whitespace, decode_cypher_unicode_escapes as decode_cypher_escapes_impl,
    lex_statement_tokens, sql_postgres_with_cypher_whitespace,
};
use super::sql::{
    age_cypher_body_spans, classify_tokens_mutations, classify_tokens_mutations_with_params,
};
use voyager_lex::{DialectConfig, Span, Token};

/// Legacy lexical mutation classification result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementMutationInfo {
    /// Whether the statement contains a known mutating clause or procedure.
    pub contains_mutation: bool,
    /// Whether the statement contains a known destructive clause or procedure.
    pub contains_destructive_mutation: bool,
    /// Canonical keyword of the first mutating clause, if any.
    pub mutation_clause: Option<&'static str>,
    /// Canonical keyword of the first destructive clause, if any.
    pub destructive_clause: Option<&'static str>,
    /// Whether at least one known statement or procedure keyword was found.
    pub recognized: bool,
}

/// Legacy target query syntax selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernanceSyntax {
    /// PostgreSQL / Apache AGE outer SQL (`standard_conforming_strings = on`).
    Sql,
    /// Cypher engines (Neo4j, Memgraph, FalkorDB) and AGE `cypher()` bodies.
    Cypher,
    /// Target dialect is unknown: merge SQL and Cypher readings.
    Unknown,
}

/// Returns `true` when a procedure call is known to mutate graph data or schema.
#[must_use]
pub fn procedure_is_mutating(namespace: Option<&str>, procedure: &str) -> bool {
    cypher_proc_mutating(namespace, procedure)
}

/// Returns `true` when a procedure call is known to destroy data or schema.
#[must_use]
pub fn procedure_is_destructive(namespace: Option<&str>, procedure: &str) -> bool {
    cypher_proc_destructive(namespace, procedure)
}

/// Splits `text` into ASCII identifier/keyword subwords.
pub fn ascii_ident_subwords(text: &str) -> impl Iterator<Item = &str> {
    super::safety_net::ascii_ident_subwords(text)
}

/// Decodes Cypher `\uXXXX` escapes when the decoded text tokenizes cleanly.
#[must_use]
pub fn decode_cypher_unicode_escapes(statement: &str) -> Option<String> {
    decode_cypher_escapes_impl(statement)
}

/// Returns the sorted upper-cased union of every keyword and name list used by
/// the SQL and Cypher governance classifiers (workspace-internal test helper).
#[must_use]
pub fn duckdb_head_disallowed_keywords() -> Vec<String> {
    super::report::duckdb_head_disallowed_keywords()
}

/// Classifies a raw statement's mutation footprint using dual-dialect lexical rules.
#[must_use]
pub fn classify_statement_mutations(statement: &str) -> StatementMutationInfo {
    classify_statement_mutations_impl(statement, true)
}

fn classify_statement_mutations_impl(
    statement: &str,
    decode_cypher_escapes: bool,
) -> StatementMutationInfo {
    let sql = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
    let sql_block_comment_ambiguous =
        sql.saw_nested_block_comment || sql.saw_unterminated_block_comment;
    let cypher = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);

    let cypher_ignored_spans = if cypher.saw_error {
        Vec::new()
    } else {
        collect_cypher_ignored_anomaly_spans(&cypher, statement)
    };
    let sql_ignored_spans = if sql.saw_error {
        Vec::new()
    } else {
        collect_sql_ignored_anomaly_spans(&sql)
    };

    let mut sql_info = if sql.saw_error {
        unrecognized_statement_info()
    } else {
        classify_tokens_mutations(
            &sql.tokens,
            statement,
            DialectConfig::SQL_POSTGRES,
            false,
            &cypher_ignored_spans,
        )
        .0
    };

    let mut cypher_info = if cypher.saw_error {
        unrecognized_statement_info()
    } else {
        classify_tokens_mutations(
            &cypher.tokens,
            statement,
            DialectConfig::CYPHER_NEO4J,
            true,
            &sql_ignored_spans,
        )
        .0
    };
    if decode_cypher_escapes && let Some(decoded) = decode_cypher_escapes_impl(statement) {
        cypher_info = merge_cypher_readings(cypher_info, classify_cypher_reading(&decoded));
    }

    if sql_block_comment_ambiguous {
        let mut merged = merge_dual_dialect_info(sql_info, cypher_info);
        merged.recognized = false;
        return merged;
    }

    if !sql_info.recognized
        && !sql.saw_error
        && cypher_info.recognized
        && contains_cypher_only_whitespace(statement)
    {
        let sql_dual_cfg = sql_postgres_with_cypher_whitespace();
        let sql_dual_lex = lex_statement_tokens(statement, sql_dual_cfg, true);
        if !sql_dual_lex.saw_error
            && !sql_dual_lex.saw_nested_block_comment
            && !sql_dual_lex.saw_unterminated_block_comment
        {
            let sql_dual_info = classify_tokens_mutations(
                &sql_dual_lex.tokens,
                statement,
                sql_dual_cfg,
                false,
                &cypher_ignored_spans,
            )
            .0;
            sql_info = merge_sql_cypher_whitespace_fallback(sql_info, sql_dual_info);
        }
    }

    merge_dual_dialect_info(sql_info, cypher_info)
}

/// Classifies a raw statement for protected-profile governance under `Unknown` syntax.
#[must_use]
pub fn classify_statement_governance(statement: &str) -> StatementMutationInfo {
    classify_statement_governance_for_syntax(statement, GovernanceSyntax::Unknown)
}

/// Classifies a raw statement for protected-profile governance under `syntax`.
#[must_use]
pub fn classify_statement_governance_for_syntax(
    statement: &str,
    syntax: GovernanceSyntax,
) -> StatementMutationInfo {
    classify_statement_governance_for_syntax_with_params(statement, syntax, None)
}

pub(crate) fn classify_statement_governance_for_syntax_with_params(
    statement: &str,
    syntax: GovernanceSyntax,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementMutationInfo {
    match syntax {
        GovernanceSyntax::Sql => classify_statement_governance_for_dialect(
            statement,
            DialectConfig::SQL_POSTGRES,
            false,
            0,
            params,
        ),
        GovernanceSyntax::Cypher => {
            let info = classify_statement_governance_for_dialect(
                statement,
                DialectConfig::CYPHER_NEO4J,
                false,
                0,
                params,
            );
            let Some(decoded) = decode_cypher_escapes_impl(statement) else {
                return info;
            };
            merge_cypher_readings(
                info,
                classify_statement_governance_for_dialect(
                    &decoded,
                    DialectConfig::CYPHER_NEO4J,
                    false,
                    0,
                    params,
                ),
            )
        }
        GovernanceSyntax::Unknown => {
            let sql_lex = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
            let cypher_lex = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);

            let cypher_ignored_spans = if cypher_lex.saw_error {
                Vec::new()
            } else {
                collect_cypher_ignored_anomaly_spans(&cypher_lex, statement)
            };
            let sql_ignored_spans = if sql_lex.saw_error {
                Vec::new()
            } else {
                collect_sql_ignored_anomaly_spans(&sql_lex)
            };

            let mut sql = if sql_lex.saw_error {
                unrecognized_statement_info()
            } else {
                classify_tokens_governance_for_dialect(
                    statement,
                    DialectConfig::SQL_POSTGRES,
                    &sql_lex.tokens,
                    sql_lex.saw_nested_block_comment,
                    true,
                    0,
                    &cypher_ignored_spans,
                    params,
                )
            };
            let mut cypher = if cypher_lex.saw_error {
                unrecognized_statement_info()
            } else {
                classify_tokens_governance_for_dialect(
                    statement,
                    DialectConfig::CYPHER_NEO4J,
                    &cypher_lex.tokens,
                    cypher_lex.saw_nested_block_comment,
                    true,
                    0,
                    &sql_ignored_spans,
                    params,
                )
            };
            if let Some(decoded) = decode_cypher_escapes_impl(statement) {
                cypher = merge_cypher_readings(
                    cypher,
                    classify_statement_governance_for_dialect(
                        &decoded,
                        DialectConfig::CYPHER_NEO4J,
                        true,
                        0,
                        params,
                    ),
                );
            }
            if !sql.recognized
                && !sql_lex.saw_error
                && !sql_lex.saw_nested_block_comment
                && cypher.recognized
                && contains_cypher_only_whitespace(statement)
            {
                let sql_dual_cfg = sql_postgres_with_cypher_whitespace();
                let sql_dual_lex = lex_statement_tokens(statement, sql_dual_cfg, true);
                if !sql_dual_lex.saw_error && !sql_dual_lex.saw_nested_block_comment {
                    let sql_dual = classify_tokens_governance_for_dialect(
                        statement,
                        sql_dual_cfg,
                        &sql_dual_lex.tokens,
                        sql_dual_lex.saw_nested_block_comment,
                        true,
                        0,
                        &cypher_ignored_spans,
                        params,
                    );
                    sql = merge_sql_cypher_whitespace_fallback(sql, sql_dual);
                }
            }
            merge_dual_dialect_info(sql, cypher)
        }
    }
}

/// Classifies the Cypher governance reading of text whose `\uXXXX` escapes were already decoded.
#[must_use]
pub fn classify_cypher_governance_reading(statement: &str) -> StatementMutationInfo {
    classify_statement_governance_for_dialect(
        statement,
        DialectConfig::CYPHER_NEO4J,
        false,
        0,
        None,
    )
}

fn unrecognized_statement_info() -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: false,
        contains_destructive_mutation: false,
        mutation_clause: None,
        destructive_clause: None,
        recognized: false,
    }
}

fn procedure_allowlist_for_dialect(dialect: DialectConfig) -> ProcedureReadAllowlist {
    if dialect == DialectConfig::CYPHER_NEO4J
        || dialect == DialectConfig::CYPHER_MEMGRAPH
        || dialect == DialectConfig::CYPHER_FALKORDB
        || dialect == DialectConfig::CYPHER_RELATE
        || dialect == DialectConfig::ISO_GQL
    {
        ProcedureReadAllowlist::Cypher
    } else {
        ProcedureReadAllowlist::None
    }
}

fn classify_statement_governance_for_dialect(
    statement: &str,
    dialect: DialectConfig,
    reject_nested_block_comments: bool,
    depth: usize,
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementMutationInfo {
    if depth > MAX_GOVERNANCE_DEPTH {
        return unrecognized_statement_info();
    }
    let lexed = lex_statement_tokens(statement, dialect, false);
    if lexed.saw_error {
        return unrecognized_statement_info();
    }
    classify_tokens_governance_for_dialect(
        statement,
        dialect,
        &lexed.tokens,
        lexed.saw_nested_block_comment,
        reject_nested_block_comments,
        depth,
        &[],
        params,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal governance adapter passes optional parameter safety lookup"
)]
fn classify_tokens_governance_for_dialect(
    statement: &str,
    dialect: DialectConfig,
    tokens: &[Token],
    saw_nested_block_comment: bool,
    reject_nested_block_comments: bool,
    depth: usize,
    ignored_anomaly_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> StatementMutationInfo {
    if depth > MAX_GOVERNANCE_DEPTH {
        return unrecognized_statement_info();
    }

    let allow_entity_replace = !dialect.dollar_quotes;
    let (mut mutations, saw_lexical_anomaly) = classify_tokens_mutations_with_params(
        tokens,
        statement,
        dialect,
        allow_entity_replace,
        ignored_anomaly_spans,
        params,
    );
    let procedure_allowlist = procedure_allowlist_for_dialect(dialect);
    let mut recognized = (!reject_nested_block_comments || !saw_nested_block_comment)
        && !saw_lexical_anomaly
        && leading_tokens_are_known_read(tokens, statement, procedure_allowlist)
        && statement_calls_are_known_reads(
            tokens,
            statement,
            procedure_allowlist,
            dialect.dollar_quotes,
        );

    if dialect.dollar_quotes {
        let age_bodies = age_cypher_body_spans(tokens, statement);
        for tok in tokens {
            let voyager_lex::TokenKind::DollarStringLit { tag_len } = tok.kind else {
                continue;
            };
            let body_start = tok.span.start as usize + tag_len as usize;
            let body_end = tok.span.end as usize - tag_len as usize;
            let body = &statement[body_start..body_end];
            if age_bodies.contains(&tok.span) {
                let body_info = classify_statement_governance_for_dialect(
                    body,
                    DialectConfig::CYPHER_AGE_BODY,
                    reject_nested_block_comments,
                    depth + 1,
                    params,
                );
                if body_info.contains_destructive_mutation {
                    mutations.contains_destructive_mutation = true;
                    if mutations.destructive_clause.is_none() {
                        mutations.destructive_clause = body_info.destructive_clause;
                    }
                }
                if body_info.contains_mutation {
                    mutations.contains_mutation = true;
                    if mutations.mutation_clause.is_none() {
                        mutations.mutation_clause = body_info.mutation_clause;
                    }
                }
                if !body_info.recognized {
                    recognized = false;
                }
            } else {
                let body_info = classify_statement_mutations_impl(body, false);
                if body_info.contains_destructive_mutation {
                    mutations.contains_destructive_mutation = true;
                    if mutations.destructive_clause.is_none() {
                        mutations.destructive_clause = body_info.destructive_clause;
                    }
                }
            }
        }
    }

    mutations.recognized = recognized;
    mutations
}

fn merge_sql_cypher_whitespace_fallback(
    sql: StatementMutationInfo,
    sql_dual: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: sql.contains_mutation || sql_dual.contains_mutation,
        contains_destructive_mutation: sql.contains_destructive_mutation
            || sql_dual.contains_destructive_mutation,
        mutation_clause: sql.mutation_clause.or(sql_dual.mutation_clause),
        destructive_clause: sql.destructive_clause.or(sql_dual.destructive_clause),
        recognized: sql.recognized || sql_dual.recognized,
    }
}

fn merge_dual_dialect_info(
    sql: StatementMutationInfo,
    cypher: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: sql.contains_mutation || cypher.contains_mutation,
        contains_destructive_mutation: sql.contains_destructive_mutation
            || cypher.contains_destructive_mutation,
        mutation_clause: sql.mutation_clause.or(cypher.mutation_clause),
        destructive_clause: sql.destructive_clause.or(cypher.destructive_clause),
        recognized: sql.recognized && cypher.recognized,
    }
}

fn merge_cypher_readings(
    original: StatementMutationInfo,
    decoded: StatementMutationInfo,
) -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: original.contains_mutation || decoded.contains_mutation,
        contains_destructive_mutation: original.contains_destructive_mutation
            || decoded.contains_destructive_mutation,
        mutation_clause: original.mutation_clause.or(decoded.mutation_clause),
        destructive_clause: original.destructive_clause.or(decoded.destructive_clause),
        recognized: original.recognized,
    }
}

fn classify_cypher_reading(statement: &str) -> StatementMutationInfo {
    let cypher = lex_statement_tokens(statement, DialectConfig::CYPHER_NEO4J, true);
    if cypher.saw_error {
        return unrecognized_statement_info();
    }
    let sql = lex_statement_tokens(statement, DialectConfig::SQL_POSTGRES, true);
    let sql_ignored_spans = if sql.saw_error {
        Vec::new()
    } else {
        collect_sql_ignored_anomaly_spans(&sql)
    };
    classify_tokens_mutations(
        &cypher.tokens,
        statement,
        DialectConfig::CYPHER_NEO4J,
        true,
        &sql_ignored_spans,
    )
    .0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_clause_keywords_are_classified_as_their_decoded_clause() {
        for (statement, clause) in [
            (r"MATCH (n:ZzUescOffline) \u0044ELETE n", "DELETE"),
            (
                r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
                "DETACH DELETE",
            ),
            (
                r"MATCH (n:ZzUescOffline) \u0044ETACH \u0044ELETE n",
                "DETACH DELETE",
            ),
            (r"MATCH (n:ZzUescOffline) DELETE \u006E", "DELETE"),
            (r"MATCH (n:zz_uesc_\u004c) DELETE n", "DELETE"),
            (r"MATCH (n:ZzUescOffline) \u0053ET n.p = null", "SET"),
            (r"MATCH (n:ZzUescOffline) SET \u006E.p = null", "SET"),
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some(clause), "{statement}");
        }
    }

    #[test]
    fn escaped_read_statements_and_controls_stay_reads() {
        for statement in [
            r"RETURN 1 AS a\u0062",
            r"RETURN 1 AS `a\u0062`",
            r"MATCH (n:ZzUescOffline) RETURN n \u0041S x",
            r"MATCH (n:ZzUescOffline) RETURN \u0027DELETE\u0027 AS x",
            r"MATCH\u0020(n:ZzUescOffline) RETURN n",
            r"MATCH (n:ZzUescCaf\u00e9) RETURN n",
            r"MATCH (n:ZzUescOffline) WHERE n.p = $p RETURN n",
            r"MATCH (n:ZzUescOffline) \U00000044ELETE n",
            r"MATCH (n:ZzUescOffline) \\u0044ELETE n",
            r"MATCH (n:ZzUescOffline) \u00ZZDELETE n",
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn escaped_literal_that_breaks_the_decoded_text_keeps_written_verdict() {
        for statement in [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u005c"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
            assert!(!classify_statement_governance(statement).contains_destructive_mutation);
        }
        for statement in [r"RETURN '\u0027'", r"RETURN '\u005c'"] {
            let cypher =
                classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
            assert!(cypher.recognized, "{statement}");
            assert!(!cypher.contains_mutation, "{statement}");
        }
    }

    #[test]
    fn decoded_literal_boundary_forms_keep_their_written_verdict() {
        for statement in [
            "SELECT '''",
            r"SELECT '\'",
            "RETURN '''",
            r"RETURN '\'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"'"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(!info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn escaped_readings_that_form_mutating_text_stay_strict() {
        for (statement, clause) in [
            (r"RETURN 'a' DETACH DELETE n RETURN 'b'", "DETACH DELETE"),
            (r"SELECT 1 -- \u0044ROP TABLE t", "DROP"),
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some(clause), "{statement}");
        }
    }

    #[test]
    fn escaped_clause_keywords_are_destructive_in_cypher_governance() {
        for statement in [
            r"MATCH (n:ZzUescOffline) \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) DETACH \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) \u0053ET n.p = null",
        ] {
            let info =
                classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            let unknown = classify_statement_governance(statement);
            assert!(unknown.contains_destructive_mutation, "{statement}");
        }
        let read = classify_statement_governance_for_syntax(
            r"MATCH (n:ZzUescOffline) RETURN n \u0041S x",
            GovernanceSyntax::Cypher,
        );
        assert!(read.recognized);
        assert!(!read.contains_mutation);
    }

    #[test]
    fn sql_governance_does_not_decode_cypher_unicode_escapes() {
        let literal = classify_statement_governance_for_syntax(
            r"SELECT '\u0044ELETE'",
            GovernanceSyntax::Sql,
        );
        assert!(literal.recognized);
        assert!(!literal.contains_destructive_mutation);
        let opaque_body = classify_statement_governance_for_syntax(
            r"DO $$ \u0044ELETE zz_uesc_t $$",
            GovernanceSyntax::Sql,
        );
        assert!(!opaque_body.contains_destructive_mutation);
    }

    #[test]
    fn dialect_agnostic_reading_decodes_sql_text_with_an_escaped_clause_keyword() {
        for statement in [
            r"SELECT $$ \u0044ELETE $$",
            r"DO $$ \u0044ELETE zz_uesc_t $$",
            r"SELECT * FROM ag_catalog.cypher('g', $$ MATCH (n) \u0044ELETE n $$) AS (v agtype)",
        ] {
            let info = classify_statement_mutations(statement);
            assert!(
                info.contains_destructive_mutation,
                "{statement} must be destructive after the decoded Cypher reading"
            );
        }
    }

    #[test]
    fn decoded_reading_adds_flags_through_every_odd_decoded_form() {
        let comment_pair = "MATCH (n:ZzUescOffline) // $q$ note $q$\n\\u0044ELETE n";
        let backtick_pair = "MATCH (n:ZzUescOffline) WHERE n.`$q$ $q$` = 1 \\u0044ELETE n";
        for statement in [
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u200bb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\u034fb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\ufe0fb \u0044ELETE n",
            r"MATCH (n:ZzUescOffline) WITH n, 1 AS a\uDB40\uDD00b \u0044ELETE n",
            comment_pair,
            backtick_pair,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(info.contains_mutation, "{statement}");
            assert!(info.contains_destructive_mutation, "{statement}");
            assert_eq!(info.destructive_clause, Some("DELETE"), "{statement}");
            let governance = classify_statement_governance(statement);
            assert!(
                governance.contains_destructive_mutation,
                "{statement} must be destructive in governance"
            );
        }
    }

    #[test]
    fn r1_controls_keep_their_written_verdict_after_unconditional_merge() {
        for statement in [
            r"SELECT '\u0027'",
            r"SELECT '\u005c'",
            r"RETURN '\u0027'",
            r"RETURN '\u005c'",
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
            r#"MATCH (n:ZzUescOffline) WHERE n.p = '{"q":"\u005c"}' RETURN n"#,
        ] {
            let info = classify_statement_mutations(statement);
            assert!(info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
            let governance = classify_statement_governance(statement);
            assert!(governance.recognized, "{statement}");
            assert!(!governance.contains_mutation, "{statement}");
            assert!(!governance.contains_destructive_mutation, "{statement}");
        }
        for statement in ["SELECT '''", r"SELECT '\'", "RETURN '''", r"RETURN '\'"] {
            let info = classify_statement_mutations(statement);
            assert!(!info.recognized, "{statement}");
            assert!(!info.contains_mutation, "{statement}");
            assert!(!info.contains_destructive_mutation, "{statement}");
        }
    }

    #[test]
    fn governance_recursion_depth_limit_fails_closed() {
        let at_limit = classify_statement_governance_for_dialect(
            "MATCH (n) RETURN n",
            DialectConfig::CYPHER_AGE_BODY,
            false,
            MAX_GOVERNANCE_DEPTH,
            None,
        );
        assert!(at_limit.recognized);

        let over_limit = classify_statement_governance_for_dialect(
            "MATCH (n) RETURN n",
            DialectConfig::CYPHER_AGE_BODY,
            false,
            MAX_GOVERNANCE_DEPTH + 1,
            None,
        );
        assert!(!over_limit.recognized);
        assert!(!over_limit.contains_mutation);
        assert!(!over_limit.contains_destructive_mutation);
    }
}
