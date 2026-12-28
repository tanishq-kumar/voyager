//! Statement classification rules for SQL, Cypher, DuckDB and Apache AGE.

use std::collections::HashMap;

use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect};
use voyager_ogm::governance::{
    CompiledMetadata, GovernanceTarget, StatementClass, StatementVerdict, Strictness,
    VerdictReason, classify_ast, classify_compiled, classify_statement, evaluate_policy,
};

const NEO4J: GovernanceTarget = GovernanceTarget::CypherNeo4j;
const MEMGRAPH: GovernanceTarget = GovernanceTarget::CypherMemgraph;
const FALKOR: GovernanceTarget = GovernanceTarget::CypherFalkorDb;
const PG: GovernanceTarget = GovernanceTarget::PostgresPgq {
    standard_conforming_strings: true,
};
const AGE: GovernanceTarget = GovernanceTarget::Age {
    standard_conforming_strings: true,
};
const DUCK: GovernanceTarget = GovernanceTarget::DuckPgq;

fn assert_class(
    statement: &str,
    target: GovernanceTarget,
    class: StatementClass,
    reason: VerdictReason,
) {
    let verdict = classify_statement(statement, target);
    assert_eq!(
        (verdict.class, verdict.reason),
        (class, reason),
        "{statement} on {target}"
    );
}

fn assert_destructive_set(statement: &str, target: GovernanceTarget) {
    let verdict = classify_statement(statement, target);
    assert_eq!(
        verdict.class,
        StatementClass::Destructive,
        "{statement} on {target}"
    );
    assert!(verdict.contains_destructive, "{statement} on {target}");
    assert_eq!(
        verdict.reason,
        VerdictReason::DestructiveSetErasure,
        "{statement} on {target}"
    );
}

#[test]
fn sql_update_set_values_outside_a_plain_literal_are_destructive() {
    let destructive = [
        "UPDATE zz_t SET c = NULL",
        "UPDATE zz_t SET c = DEFAULT",
        "UPDATE zz_t SET c = NULL::text",
        "UPDATE zz_t SET c = CAST(NULL AS text)",
        "UPDATE zz_t SET c = TRY_CAST('x' AS INT)",
        "UPDATE zz_t SET c = (NULL)",
        "UPDATE zz_t SET c = 'true'::bool AND NULL",
        "UPDATE zz_t SET c = 'x'::text || NULL",
        "UPDATE zz_t SET c = 'a' || $p",
        "UPDATE zz_t SET c = 1 + NULL",
        "UPDATE zz_t SET c = COALESCE(NULL, NULL)",
        "UPDATE zz_t SET c = lower(c)",
        "UPDATE zz_t SET c = now()",
        "UPDATE zz_t SET (a, b) = ('x', NULL)",
        "UPDATE zz_t SET (a, b) = (SELECT 1, 2)",
    ];
    for statement in destructive {
        assert_destructive_set(statement, PG);
    }
    assert_destructive_set("UPDATE zz_t SET c = TRY_CAST('x' AS INT)", DUCK);
    assert_destructive_set("UPDATE zz_t SET c = 'x'::text", DUCK);
}

#[test]
fn sql_update_set_plain_literals_and_pg_casts_stay_standalone_writes() {
    for statement in [
        "UPDATE zz_t SET c = 'x'",
        "UPDATE zz_t SET c = -42",
        "UPDATE zz_t SET c = TRUE",
        "UPDATE zz_t SET c = ARRAY[1, 2]",
        "UPDATE zz_t SET c = 'x'::text",
        "UPDATE zz_t SET c = CAST('x' AS text)",
        "UPDATE zz_t SET (a, b) = ('x', 2)",
        "UPDATE zz_t SET match = 'x', return = 'y'",
    ] {
        assert_class(
            statement,
            PG,
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation("UPDATE"),
        );
    }
    assert_class(
        "UPDATE zz_t SET c = 'x'::text",
        AGE,
        StatementClass::StandaloneWrite,
        VerdictReason::StandaloneMutation("UPDATE"),
    );
}

#[test]
fn compiled_parameter_member_and_index_values_are_destructive() {
    let mut params = HashMap::new();
    params.insert("m".to_string(), LiteralValue::Map(Vec::new()));
    params.insert(
        "l".to_string(),
        LiteralValue::List(vec![LiteralValue::Int64(1)]),
    );
    for statement in [
        "MATCH (n:ZzGov) SET n.p = $m.k RETURN n",
        "MATCH (n:ZzGov) SET n.p = $l[9] RETURN n",
    ] {
        let verdict = classify_compiled(statement, NEO4J, &params, CompiledMetadata::new());
        assert_eq!(verdict.class, StatementClass::Destructive, "{statement}");
        assert_eq!(verdict.reason, VerdictReason::DestructiveSetErasure);
    }
}

#[test]
fn sql_with_cte_bodies_and_main_verbs_classify_correctly() {
    assert_class(
        "WITH x AS (SELECT 1) UPDATE zz_t SET email = 'x'",
        PG,
        StatementClass::StandaloneWrite,
        VerdictReason::StandaloneMutation("UPDATE"),
    );
    assert_destructive_set("WITH x AS (SELECT 1) UPDATE zz_t SET email = NULL", PG);
    assert_class(
        "WITH x AS (SELECT 1) DELETE FROM zz_t",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveCteOrMainVerb("DELETE"),
    );
    assert_class(
        "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveCteOrMainVerb("DELETE"),
    );
    assert_class(
        "WITH x AS (SELECT 1) SELECT * FROM x",
        PG,
        StatementClass::Read,
        VerdictReason::KnownReadKeyword("SELECT"),
    );
}

#[test]
fn sql_with_search_and_cycle_clauses_skip_column_lists() {
    for statement in [
        "WITH RECURSIVE t(id, update) AS (SELECT 1, 2) SEARCH DEPTH FIRST BY id, update SET ord SELECT * FROM t",
        "WITH RECURSIVE t(id) AS (SELECT 1) CYCLE id SET is_cycle USING path SELECT * FROM t",
    ] {
        let verdict = classify_statement(statement, PG);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(verdict.recognized, "{statement}");
    }
}

#[test]
fn explain_analyze_and_plan_only_explain_follow_inner_classes() {
    for statement in [
        "EXPLAIN ANALYZE INSERT INTO t (id) VALUES (1)",
        "EXPLAIN (ANALYZE false) UPDATE t SET c = 'x'",
        "EXPLAIN (ANALYZE false, ANALYZE true) UPDATE t SET c = 'x'",
        "EXPLAIN ANALYSE DELETE FROM t",
        "EXPLAIN (ANALYZE) CREATE TABLE t (id int)",
    ] {
        let verdict = classify_statement(statement, PG);
        assert_eq!(verdict.class, StatementClass::Destructive, "{statement}");
        assert!(verdict.contains_destructive, "{statement}");
    }
    assert_class(
        "EXPLAIN UPDATE t SET c = 'x'",
        PG,
        StatementClass::StandaloneWrite,
        VerdictReason::StandaloneMutation("UPDATE"),
    );
    let schema = classify_statement("EXPLAIN CREATE TABLE t (id int)", PG);
    assert_eq!(schema.class, StatementClass::Schema);
    assert!(evaluate_policy(&schema, Strictness::ProtectedRaw).is_err());

    let cypher_pattern = classify_statement("EXPLAIN CREATE (n:ZzGov)", NEO4J);
    assert_eq!(cypher_pattern.class, StatementClass::GraphPatternWrite);
    assert!(evaluate_policy(&cypher_pattern, Strictness::ProtectedRaw).is_ok());
    assert!(matches!(
        classify_statement("EXPLAIN (FORMAT", PG).reason,
        VerdictReason::MalformedExplainOptions
    ));
}

#[test]
fn cypher_set_terminators_respect_property_and_label_names() {
    assert_class(
        "MATCH (n:ZzGov) SET n.limit = 'ok' RETURN n",
        NEO4J,
        StatementClass::ReadPrefixedWrite,
        VerdictReason::ReadPrefixedMutation("SET"),
    );
    assert_class(
        "MATCH (n:ZzGov) SET n.from = 1 RETURN n",
        NEO4J,
        StatementClass::ReadPrefixedWrite,
        VerdictReason::ReadPrefixedMutation("SET"),
    );
    for statement in [
        "MATCH (n:ZzGov) SET n.limit = null RETURN n",
        "MATCH (n:ZzGov) SET n.from = 1, n.secret = null RETURN n",
        "MATCH (n:ZzGov) SET n:Match, n = {} RETURN n",
        "MATCH (n:ZzGov) SET n:/**/Match, n = {} RETURN n",
        "MATCH (n:ZzGov) SET n.a = limit, n.s = null RETURN n",
        "MATCH (n:ZzGov) SET n.views = n.views + 1 RETURN n",
    ] {
        assert_destructive_set(statement, NEO4J);
        assert_destructive_set(statement, FALKOR);
    }
}

#[test]
fn ast_set_map_merge_and_expression_values_are_destructive() {
    let mut merge = QueryBuilder::new();
    merge
        .r#match()
        .node(Some("n"), vec!["ZzGov"])
        .set_merge(
            "n",
            LiteralValue::Map(vec![("p".to_string(), LiteralValue::Null)]),
        )
        .r#return()
        .field("n", "p", None::<&str>);
    let (arena, _) = merge.build();
    let verdict = classify_ast(&arena);
    assert_eq!(verdict.class, StatementClass::Destructive);
    assert_eq!(verdict.reason, VerdictReason::DestructiveSetErasure);

    let mut expr = QueryBuilder::new();
    let n_views = expr.prop("n", "views");
    let one = expr.literal(1i64);
    let add = expr.math_expr(n_views, voyager_ogm::ast::BinaryOp::Add, one);
    expr.r#match()
        .node(Some("n"), vec!["ZzGov"])
        .set_property_expr("n", "views", add)
        .r#return()
        .field("n", "views", None::<&str>);
    let compiled = expr
        .compile(Dialect::Cypher, &CompileOptions::default())
        .expect("compile expression SET");
    assert_eq!(compiled.contains_destructive_mutation, Some(true));
}

#[test]
fn falkordb_algorithm_and_metadata_procedures_are_reads() {
    for statement in [
        "CALL algo.pageRank('ZzGov')",
        "CALL algo.BFS('ZzGov', 1, 'KNOWS')",
        "CALL algo.SPpaths('ZzGov', 1, 2)",
        "CALL algo.SSPaths('ZzGov', 1)",
        "CALL algo.WCC('ZzGov')",
        "CALL algo.betweenness('ZzGov')",
        "CALL db.meta.stats()",
    ] {
        let verdict = classify_statement(statement, FALKOR);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
    let custom = classify_statement("CALL custom.readOtherProc() YIELD v RETURN v", FALKOR);
    assert_eq!(custom.class, StatementClass::Procedure);
    assert!(
        evaluate_policy(
            &custom,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );
}

#[test]
fn age_cypher_quoted_and_unicode_quoted_bodies_are_classified() {
    let quoted = "SELECT * FROM \"cypher\"('zz_g', $$ DROP TABLE zz_t $$) AS (v agtype)";
    assert_eq!(
        classify_statement(quoted, AGE).class,
        StatementClass::Destructive,
        "{quoted}"
    );
    let quoted_pattern = "SELECT * FROM \"cypher\"('zz_g', $$ CREATE (n:ZzGov) $$) AS (v agtype)";
    let pattern = classify_statement(quoted_pattern, AGE);
    assert_eq!(
        pattern.class,
        StatementClass::GraphPatternWrite,
        "{quoted_pattern}"
    );

    let uescape =
        "SELECT * FROM U&\"cyph!0065r\" UESCAPE '!' ('zz_g', $$ DROP TABLE zz_t $$) AS (v agtype)";
    let uescape_verdict = classify_statement(uescape, AGE);
    assert_eq!(
        uescape_verdict.class,
        StatementClass::Destructive,
        "{uescape}"
    );
    assert!(uescape_verdict.contains_destructive);
}

#[test]
fn control_separators_split_cypher_clause_keywords() {
    let control = "CALL\u{1c}apoc.cypher.doIt('MATCH (n) DETACH DELETE n', {})";
    assert_eq!(
        classify_statement(control, NEO4J).class,
        StatementClass::Destructive
    );
    assert_eq!(
        classify_statement(control, MEMGRAPH).class,
        StatementClass::Destructive
    );
    let read = "CALL\u{1f}db.labels()";
    let verdict = classify_statement(read, NEO4J);
    assert_eq!(verdict.class, StatementClass::Read);
    assert!(verdict.recognized);
}

#[test]
fn postgres_and_age_catalog_functions_are_flagged() {
    for (statement, target) in [
        ("SELECT ag_catalog.drop_graph('g', true)", AGE),
        ("SELECT drop_graph('g', true)", AGE),
        ("SELECT ag_catalog.drop_label('g', 'L')", AGE),
        ("SELECT ag_catalog.alter_graph('g', 'RENAME', 'g2')", AGE),
        ("SELECT pg_drop_replication_slot('slot')", PG),
        ("SELECT pg_terminate_backend(12345)", PG),
        ("SELECT lo_unlink(1)", PG),
        ("SELECT lo_truncate(1, 0)", PG),
        ("SELECT lo_truncate64(1, 0)", PG),
        ("SELECT lo_export(1, 'out')", PG),
        ("SELECT dblink_exec('conn', 'DROP TABLE t')", PG),
        ("SELECT dblink_send_query('conn', 'DROP TABLE t')", PG),
    ] {
        let verdict = classify_statement(statement, target);
        assert_eq!(verdict.class, StatementClass::Destructive, "{statement}");
        assert!(matches!(
            verdict.reason,
            VerdictReason::DestructiveCatalogFunction(_)
        ));
    }
    for statement in ["SELECT pg_cancel_backend(12345)", "SELECT pg_reload_conf()"] {
        let verdict = classify_statement(statement, PG);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(!verdict.contains_mutation);
        assert!(!verdict.contains_destructive);
    }
    for statement in [
        "SELECT ag_catalog.create_graph('g')",
        "SELECT ag_catalog.create_vlabel('g', 'L')",
        "SELECT ag_catalog.create_elabel('g', 'E')",
        "SELECT setval('seq', 1)",
        "SELECT lo_import('f')",
        "SELECT lo_from_bytea(0, E'\\\\x00')",
    ] {
        let target = if statement.contains("ag_catalog") {
            AGE
        } else {
            PG
        };
        let verdict = classify_statement(statement, target);
        assert!(verdict.contains_mutation, "{statement}");
        assert!(!verdict.contains_destructive, "{statement}");
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: true
                }
            )
            .is_err(),
            "{statement}"
        );
    }
}

#[test]
fn duckdb_read_only_allowlist_and_denylist() {
    for statement in [
        "SELECT 1 AS ok",
        "WITH x AS (SELECT 1) SELECT * FROM x",
        "DESCRIBE zz_t",
        "SUMMARIZE zz_t",
        "LOAD duckpgq",
        "LOAD 'duckpgq'",
        "PRAGMA table_info('zz_t')",
        "PRAGMA threads = 2",
        "SET threads = 4",
        "SET active_grammar_extensions = ['duckpgq']",
        "RESET search_path",
        "CALL duckdb_tables()",
        "CALL pragma_table_info('zz_t')",
        "SHOW ALL TABLES",
        "USE memory",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{statement}"
        );
    }
    for statement in [
        "ATTACH ':memory:' AS zz_rw (READ_WRITE)",
        "DETACH zz_rw",
        "COPY (SELECT 1) TO 'zz_out.csv'",
        "EXPORT DATABASE 'zz_exp'",
        "IMPORT DATABASE 'zz_exp'",
        "INSTALL httpfs",
        "LOAD httpfs",
        "CHECKPOINT",
        "FORCE CHECKPOINT",
        "SET GLOBAL threads = 4",
        "SET custom_extension_repository = 'x'",
        "PRAGMA force_checkpoint",
        "PRAGMA drop_fts_index('zz_t')",
        "CREATE TABLE zz_new (id INT)",
        "DROP TABLE zz_t",
        "EXECUTE q",
        "CALL custom_proc()",
        "SELECT * FROM GRAPH_TABLE (zz_g MATCH (n) COLUMNS (n)); ATTACH ':memory:' AS zz_rw",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement} should be refused on read-only DuckDB"
        );
    }
}

#[test]
fn duckdb_with_main_verbs_and_multi_statements_take_the_strictest_verdict() {
    let destructive = classify_statement("WITH x AS (SELECT 1) UPDATE zz_t SET email = NULL", DUCK);
    assert_eq!(destructive.class, StatementClass::Destructive);
    assert!(evaluate_policy(&destructive, Strictness::ProtectedRaw).is_err());

    let standalone = classify_statement("WITH x AS (SELECT 1) UPDATE zz_t SET email = 'x'", DUCK);
    assert_eq!(standalone.class, StatementClass::StandaloneWrite);
    assert!(evaluate_policy(&standalone, Strictness::ProtectedRaw).is_err());

    let attach = classify_statement("WITH x AS (SELECT 1) ATTACH ':memory:' AS rw", DUCK);
    assert_eq!(attach.class, StatementClass::Schema);
    assert!(evaluate_policy(&attach, Strictness::ProtectedRaw).is_err());
    assert!(
        evaluate_policy(
            &attach,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );

    let multi_attach = classify_statement(
        "SET threads = 4; ATTACH ':memory:' AS rw (READ_WRITE)",
        DUCK,
    );
    assert_eq!(multi_attach.class, StatementClass::Schema);
    assert!(
        evaluate_policy(
            &multi_attach,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );

    let multi_delete = classify_statement("SET threads = 4; DELETE FROM zz_t", DUCK);
    assert_eq!(multi_delete.class, StatementClass::Destructive);
    assert!(multi_delete.contains_destructive);
    assert!(
        evaluate_policy(
            &multi_delete,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );

    for statement in [
        "SET threads = 4",
        "SET memory_limit = '512MB'",
        "SET search_path = 'main'",
        "SET enable_object_cache = false",
        "SET active_grammar_extensions = ['duckpgq']",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(!verdict.contains_mutation, "{statement}");
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{statement}"
        );
    }
}

#[test]
fn sql_with_search_and_cycle_reads_clear_mutation_flags() {
    for statement in [
        "WITH RECURSIVE t(id, update) AS (SELECT 1, 2) SEARCH DEPTH FIRST BY id, update SET ord SELECT * FROM t",
        "WITH RECURSIVE t(id) AS (SELECT 1) SEARCH DEPTH FIRST BY id SET ord SELECT * FROM t",
        "WITH RECURSIVE t(id) AS (SELECT 1) CYCLE id SET is_cycle USING path SELECT * FROM t",
        "EXPLAIN WITH RECURSIVE t(id) AS (SELECT 1) SEARCH DEPTH FIRST BY id SET ord SELECT * FROM t",
        "WITH RECURSIVE t(set) AS (SELECT 1 UNION ALL SELECT set + 1 FROM t WHERE set < 2) SEARCH DEPTH FIRST BY set SET ord SELECT * FROM t",
    ] {
        for target in [PG, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(!verdict.contains_mutation, "{statement} on {target}");
            assert!(!verdict.contains_destructive, "{statement} on {target}");
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn catalog_functions_decode_unicode_escapes_and_ignore_other_schemas() {
    for statement in [
        "SELECT U&\"pg!005fterminate_backend\" UESCAPE '!' (1)",
        "SELECT U&\"lo!005funlink\" UESCAPE '!' (1)",
        "SELECT U&\"pg\\+00005fterminate_backend\" (1)",
    ] {
        let verdict = classify_statement(statement, PG);
        assert_eq!(verdict.class, StatementClass::Destructive, "{statement}");
        assert!(verdict.contains_destructive, "{statement}");
    }
    let age = classify_statement(
        "SELECT U&\"ag_catalog\".U&\"dr!006fp_graph\" UESCAPE '!' ('g')",
        AGE,
    );
    assert_eq!(age.class, StatementClass::Destructive);
    assert!(matches!(
        age.reason,
        VerdictReason::DestructiveCatalogFunction(ref name) if name == "drop_graph"
    ));

    for (statement, target) in [
        ("SELECT other.pg_terminate_backend(1)", PG),
        ("SELECT other.drop_graph('g')", AGE),
    ] {
        let verdict = classify_statement(statement, target);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(!verdict.contains_destructive, "{statement}");
        assert!(!verdict.contains_mutation, "{statement}");
    }
}

#[test]
fn backticked_identifiers_do_not_drive_unknown_keywords() {
    let statement = "MATCH (n:ZzGov0) RETURN n.`MATCH` AS `CREATE`, n.`DELETE` AS `DROP`";
    for target in [NEO4J, MEMGRAPH, FALKOR, GovernanceTarget::Unknown] {
        let verdict = classify_statement(statement, target);
        assert_eq!(verdict.class, StatementClass::Read, "{target}");
        assert!(!verdict.contains_destructive, "{target}");
        assert!(!verdict.contains_mutation, "{target}");
        assert!(verdict.recognized, "{target}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok()
        );
    }
}

#[test]
fn secondary_flag_escalation_updates_the_policy_decision_class() {
    let statement = "MATCH\u{00a0}(n) SET n.p = 'x' RETURN n";
    let verdict = classify_statement(statement, GovernanceTarget::CypherBoltAmbiguous);
    assert_eq!(verdict.class, StatementClass::Procedure);
    assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
    assert!(
        evaluate_policy(
            &verdict,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );
}

#[test]
fn cypher_keyword_named_set_targets_are_entity_replacements() {
    for statement in [
        "MATCH (n) SET return = 'x' RETURN n",
        "MATCH (n) SET limit = 'x' RETURN limit",
        "MATCH (n) SET delete = 'x' RETURN n",
    ] {
        assert_destructive_set(statement, NEO4J);
    }
}

#[test]
fn with_keyword_cte_names_read_as_allowed() {
    let statement = "WITH delete AS (SELECT 1) SELECT 1";
    for target in [PG, GovernanceTarget::Unknown] {
        let verdict = classify_statement(statement, target);
        assert_eq!(verdict.class, StatementClass::Read, "{target}");
        assert!(!verdict.contains_mutation, "{target}");
        assert!(!verdict.contains_destructive, "{target}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
}

#[test]
fn target_specific_whitespace_is_not_a_lexical_anomaly() {
    for (statement, target) in [
        ("MATCH\u{180e}(n) RETURN n", MEMGRAPH),
        ("SELECT\u{feff}1", DUCK),
        ("SELECT\u{2060}1", DUCK),
    ] {
        let verdict = classify_statement(statement, target);
        assert_eq!(
            verdict.class,
            StatementClass::Read,
            "{statement} on {target}"
        );
        assert!(verdict.recognized, "{statement} on {target}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
}

#[test]
fn standard_conforming_strings_off_changes_sql_lexing_and_governance() {
    let scs_off_pg = GovernanceTarget::PostgresPgq {
        standard_conforming_strings: false,
    };
    let scs_off_age = GovernanceTarget::Age {
        standard_conforming_strings: false,
    };
    let unterminated = "SELECT 'ok\\' AS x";
    let verdict = classify_statement(unterminated, scs_off_pg);
    assert_eq!(verdict.class, StatementClass::Unknown);
    assert!(verdict.lexical_error.is_some());
    assert!(
        evaluate_policy(
            &verdict,
            Strictness::ReadOnly {
                server_enforced: true
            }
        )
        .is_err()
    );

    let destructive_payload = "SELECT '\\' , ' , (SELECT ag_catalog.drop_graph($$g$$, true)) --'";
    let age_verdict = classify_statement(destructive_payload, scs_off_age);
    assert_eq!(age_verdict.class, StatementClass::Destructive);
    let pg_verdict = classify_statement(destructive_payload, scs_off_pg);
    assert_eq!(pg_verdict.class, StatementClass::Destructive);
}

#[test]
fn lexical_errors_are_refused_on_every_strictness_level() {
    let verdict = classify_statement("SELECT 'unterminated", PG);
    assert_eq!(verdict.class, StatementClass::Unknown);
    assert!(verdict.lexical_error.is_some());
    for strictness in [
        Strictness::ReadOnly {
            server_enforced: true,
        },
        Strictness::ReadOnly {
            server_enforced: false,
        },
        Strictness::ProtectedRaw,
        Strictness::ProtectedCompiled {
            require_known_metadata: false,
        },
    ] {
        assert!(evaluate_policy(&verdict, strictness).is_err());
    }
    let _ = StatementVerdict::new(
        StatementClass::Read,
        VerdictReason::KnownReadKeyword("SELECT"),
    );
}

#[test]
fn call_identifier_reads_are_not_refused_on_protected_or_client_read_only() {
    let cypher_statements = [
        "MATCH (call) RETURN call",
        "MATCH (call:Person) RETURN call.name",
        "MATCH (n)-[call]->(m) RETURN n",
        "MATCH (n) RETURN {call: 1}",
        "MATCH (n) RETURN n {.*, call: 1}",
        "MATCH (n:call) RETURN n",
        "MATCH (n) RETURN n.call",
        "MATCH (n) RETURN call()",
        "WITH call() AS x RETURN x",
        "MATCH (n) RETURN call(n)",
        "RETURN call AS x",
        "MATCH (n) WHERE call IS NULL RETURN n",
        "MATCH (n) WHERE call IN [1] RETURN n",
        "MATCH (n) RETURN n.call()",
        "UNWIND [1] AS call RETURN call",
        "RETURN 1 AS call",
        "WITH 1 AS call RETURN call",
        "MATCH (n) RETURN n AS call",
    ];
    let unknown_strict = ["WITH call() AS x RETURN x", "WITH 1 AS call RETURN call"];
    for statement in cypher_statements {
        for target in [NEO4J, MEMGRAPH, FALKOR] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
        let target = GovernanceTarget::Unknown;
        let verdict = classify_statement(statement, target);
        if unknown_strict.contains(&statement) {
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        } else {
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "MATCH (n) SET n.call = 'x' RETURN n",
        "MATCH (n:call) SET n.p = null RETURN n",
    ] {
        let verdict = classify_statement(statement, NEO4J);
        assert_ne!(verdict.class, StatementClass::Unknown, "{statement}");
        assert!(verdict.contains_mutation, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok()
                || verdict.contains_destructive,
            "{statement}"
        );
    }
    let sql_statements = [
        "SELECT call FROM t",
        "SELECT call x FROM t",
        "SELECT call() FROM t",
        "SELECT call(1) FROM t",
        "SELECT call AS c FROM t",
        "SELECT call, x FROM t",
        "SELECT count(call) FROM t",
        "SELECT call + 1 FROM t",
        "SELECT call::text FROM t",
        "SELECT t.call FROM t",
        "SELECT call AS c FROM t",
        "SELECT * FROM call",
        "SELECT * FROM t WHERE call = 1",
        "SELECT * FROM t WHERE t.call = 1",
        "SELECT * FROM t WHERE call IN (1, 2)",
        "SELECT call FROM t WHERE call = 1",
    ];
    for statement in sql_statements {
        for target in [PG, AGE, DUCK] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "CALL db.labels()",
        "CALL { MATCH (n) RETURN n }",
        "MATCH (n) CALL db.labels() YIELD label RETURN label",
    ] {
        let verdict = classify_statement(statement, NEO4J);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(verdict.recognized, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
    for statement in ["CALL custom.write()", "CALL custom.lookup()"] {
        let verdict = classify_statement(statement, NEO4J);
        assert_eq!(verdict.class, StatementClass::Procedure, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err()
        );
    }
    for statement in [
        "MATCH (n) CALL apoc.schema.assert({}, {})",
        "MATCH (n) CALL custom.lookup()",
    ] {
        let verdict = classify_statement(statement, NEO4J);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err()
        );
    }
}

#[test]
fn call_procedure_rules_scan_subquery_and_union_bodies() {
    let refused = [
        "MATCH (n) RETURN 1 AS batches UNION ALL CALL apoc.periodic.iterate('MATCH (n:Zz) RETURN n', 'DETACH DELETE n', {}) YIELD batches RETURN batches",
        "MATCH (n) RETURN 1 AS node UNION ALL CALL apoc.schema.assert({}, {}) YIELD label RETURN label AS node",
        "MATCH (n) RETURN n UNION CALL apoc.schema.assert({}, {})",
        "match (n) return 1 as batches union all call apoc.periodic.iterate('MATCH (n:Zz) RETURN n', 'DETACH DELETE n', {}) yield batches return batches",
        "CALL { CALL apoc.schema.assert({}, {}) YIELD label RETURN label }",
        "MATCH (n) CALL { CALL apoc.periodic.iterate('MATCH (n:Zz) RETURN n', 'DETACH DELETE n', {}) YIELD batches RETURN batches } RETURN n",
        "MATCH (n) CALL () { CALL apoc.schema.assert({}, {}) YIELD label RETURN label } RETURN n",
        "CALL () { CALL apoc.schema.assert({}, {}) YIELD label RETURN label }",
        "CALL (n) { CALL apoc.schema.assert({}, {}) YIELD label RETURN label } RETURN n",
        "WITH 1 AS a CALL { CALL apoc.schema.assert({}, {}) YIELD label RETURN label } RETURN a",
        "MATCH (n) WHERE EXISTS { CALL apoc.schema.assert({}, {}) } RETURN n",
        "MATCH (n) RETURN EXISTS { CALL apoc.schema.assert({}, {}) }",
        "MATCH (n) RETURN COUNT { CALL apoc.schema.assert({}, {}) } AS c",
        "MATCH (n) RETURN COLLECT { CALL apoc.schema.assert({}, {}) } AS c",
        "MATCH (n) CALL /* c */ { CALL apoc.schema.assert({}, {}) YIELD label RETURN label } RETURN n",
        "MATCH (n) CALL () { CALL\napoc.schema.assert({}, {}) YIELD label RETURN label } RETURN n",
        "MATCH (n) RETURN 1 AS batches UNION ALL CALL\napoc.periodic.iterate('MATCH (n:Zz) RETURN n', 'DETACH DELETE n', {}) YIELD batches RETURN batches",
    ];
    let targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherBoltAmbiguous,
        GovernanceTarget::Unknown,
    ];
    for statement in refused {
        for target in targets {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "CALL { MATCH (n) RETURN n } RETURN n",
        "CALL (n) { MATCH (n) RETURN n } RETURN n",
    ] {
        for target in targets {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "CALL db.labels()",
        "CALL { CALL db.labels() YIELD label RETURN label } RETURN label",
        "MATCH (n) WHERE EXISTS { CALL db.labels() } RETURN n",
        "MATCH (n) RETURN 1 AS batches UNION ALL CALL db.labels() YIELD label RETURN label",
    ] {
        for target in [
            NEO4J,
            MEMGRAPH,
            FALKOR,
            GovernanceTarget::CypherBoltAmbiguous,
        ] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
        }
        let unknown = classify_statement(statement, GovernanceTarget::Unknown);
        assert_ne!(
            unknown.class,
            StatementClass::Read,
            "{statement} on unknown"
        );
        assert!(
            evaluate_policy(&unknown, Strictness::ProtectedRaw).is_err(),
            "{statement} on unknown"
        );
    }
}

#[test]
fn merge_on_match_and_on_create_set_scan_erasure_variants() {
    let destructive = [
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m.p = null RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m = {} RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m += {p: null} RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m.p = $p RETURN n",
        "MERGE (m:Zz {id: 1}) ON MATCH SET m.p = null",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m.p = null RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m = {} RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m += {p: null} RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m.p = $p RETURN n",
        "MERGE (m:Zz {id: 1}) ON CREATE SET m.p = null",
    ];
    let params: HashMap<String, LiteralValue> = HashMap::new();
    for statement in destructive {
        for target in [NEO4J, MEMGRAPH, FALKOR] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Destructive,
                "{statement} on {target}"
            );
            assert!(verdict.contains_destructive, "{statement} on {target}");
            assert_eq!(
                verdict.reason,
                VerdictReason::DestructiveSetErasure,
                "{statement} on {target}"
            );
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ProtectedCompiled {
                        require_known_metadata: false
                    }
                )
                .is_err()
            );
            assert!(evaluate_policy(&verdict, Strictness::MigrationRawProtected).is_err());
            let compiled = classify_compiled(statement, target, &params, CompiledMetadata::new());
            assert_eq!(
                compiled.class,
                StatementClass::Destructive,
                "{statement} on {target}"
            );
            assert!(evaluate_policy(&compiled, Strictness::ProtectedRaw).is_err());
            assert!(
                evaluate_policy(
                    &compiled,
                    Strictness::ProtectedCompiled {
                        require_known_metadata: false
                    }
                )
                .is_err()
            );
        }
    }
    for statement in [
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m.p = 'x' RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m.p = 'x' RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON MATCH SET m += {p: 'x'} RETURN n",
        "MATCH (n:Zz) MERGE (m:Zz {id: 1}) ON CREATE SET m += {p: 'x'} RETURN n",
    ] {
        let verdict = classify_statement(statement, NEO4J);
        assert_eq!(
            verdict.class,
            StatementClass::ReadPrefixedWrite,
            "{statement}"
        );
        assert!(!verdict.contains_destructive, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
}

#[test]
fn falkordb_procedures_are_limited_to_falkordb_targets() {
    let falkor_only = [
        "CALL algo.pageRank('x')",
        "CALL algo.BFS('g')",
        "CALL db.meta.stats()",
    ];
    for statement in falkor_only {
        let falkor = classify_statement(statement, FALKOR);
        assert_eq!(falkor.class, StatementClass::Read, "{statement}");
        assert!(evaluate_policy(&falkor, Strictness::ProtectedRaw).is_ok());
        for target in [
            PG,
            AGE,
            DUCK,
            GovernanceTarget::CypherBoltAmbiguous,
            NEO4J,
            MEMGRAPH,
            GovernanceTarget::Unknown,
        ] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    for target in [NEO4J, MEMGRAPH, FALKOR] {
        let verdict = classify_statement("CALL db.labels()", target);
        assert_eq!(verdict.class, StatementClass::Read, "{target}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
    }
    for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
        let verdict = classify_statement("CALL db.labels()", target);
        assert_ne!(verdict.class, StatementClass::Read, "{target}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{target}"
        );
    }
}

#[test]
fn nested_with_cte_bodies_with_dml_are_destructive() {
    let statements = [
        "WITH x AS (WITH y AS (SELECT 1) UPDATE t SET c = 'x' RETURNING *) SELECT * FROM x",
        "WITH x AS (WITH y AS (SELECT 1) DELETE FROM t RETURNING *) SELECT * FROM x",
        "WITH x AS (WITH y AS (SELECT 1) INSERT INTO t (c) VALUES ('x') RETURNING *) SELECT * FROM x",
        "WITH x AS (WITH y AS (SELECT 1) MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN DELETE RETURNING *) SELECT * FROM x",
    ];
    for statement in statements {
        for target in [PG, AGE, DUCK] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Destructive,
                "{statement} on {target}"
            );
            assert!(verdict.contains_destructive, "{statement} on {target}");
            assert!(
                matches!(verdict.reason, VerdictReason::DestructiveCteOrMainVerb(_)),
                "{statement} on {target}: {:?}",
                verdict.reason
            );
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
        }
    }
}

#[test]
fn duckdb_multi_statement_explain_is_unwrapped_per_segment() {
    for statement in [
        "SELECT 1; EXPLAIN SELECT 1",
        "SET threads = 4; EXPLAIN SELECT 1",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(verdict.read_only_disallowed.is_none(), "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{statement}"
        );
    }
    let refused = classify_statement("SELECT 1; EXPLAIN ANALYZE DELETE FROM zz_t", DUCK);
    assert_eq!(refused.class, StatementClass::Destructive);
    assert!(refused.contains_destructive);
    assert!(evaluate_policy(&refused, Strictness::ProtectedRaw).is_err());
    assert!(
        evaluate_policy(
            &refused,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );
}

#[test]
fn literal_cast_types_use_type_name_grammar_only() {
    let allowed = [
        "UPDATE zz_t SET c = 'x'::text",
        "UPDATE zz_t SET c = 'x'::varchar(10)",
        "UPDATE zz_t SET c = 'x'::numeric(10, 2)",
        "UPDATE zz_t SET c = 'x'::pg_catalog.text",
        "UPDATE zz_t SET c = 'x'::text[]",
        "UPDATE zz_t SET c = 'x'::double precision",
        "UPDATE zz_t SET c = 'x'::character varying(10)",
        "UPDATE zz_t SET c = 'x'::timestamp(3) with time zone",
        "UPDATE zz_t SET c = CAST('x' AS text)",
    ];
    for statement in allowed {
        for target in [PG, AGE] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::StandaloneWrite,
                "{statement} on {target}"
            );
            assert!(!verdict.contains_destructive, "{statement} on {target}");
        }
    }
    let destructive = [
        "UPDATE zz_t SET c = 'x'::text COLLATE \"C\"",
        "UPDATE zz_t SET c = 'x'::text COST 1",
        "UPDATE zz_t SET c = 'x'::text AT TIME ZONE 'UTC'",
        "UPDATE zz_t SET c = CAST('x' AS text COLLATE \"C\")",
    ];
    for statement in destructive {
        for target in [PG, AGE] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Destructive,
                "{statement} on {target}"
            );
            assert!(verdict.contains_destructive, "{statement} on {target}");
            assert_eq!(
                verdict.reason,
                VerdictReason::DestructiveSetErasure,
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn call_keyword_namespaces_are_procedures_or_fail_closed() {
    let refused = [
        "CALL PLAN.foo()",
        "CALL WINDOW.write()",
        "USE db CALL WINDOW.write()",
        "MATCH (n) CALL FINISH.write() RETURN n",
        "CALL CONTAINS.foo()",
        "CALL foo",
        "MATCH (n) WHERE EXISTS { CALL PLAN.foo() } RETURN n",
        "CALL { MATCH (n) CALL PLAN.foo() RETURN n }",
        "MATCH (n) RETURN 1 AS batches UNION ALL CALL PLAN.foo() YIELD batches RETURN batches",
        "CALL `WINDOW.write`()",
    ];
    for statement in refused {
        for target in [
            NEO4J,
            MEMGRAPH,
            FALKOR,
            GovernanceTarget::CypherBoltAmbiguous,
            GovernanceTarget::Unknown,
        ] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    let cypher_reads = [
        "MATCH (call) RETURN call { .name }",
        "MATCH (call) RETURN call { .* }",
        "MATCH (call) RETURN call {}",
        "MATCH (call) RETURN call { x: 1 }",
        "MATCH (call) WHERE call IN [1] RETURN call",
        "MATCH (call) RETURN call AS x",
        "MATCH (call) WHERE call IS NULL RETURN call",
        "CALL { MATCH (n) RETURN n } RETURN n",
    ];
    for statement in cypher_reads {
        for target in [NEO4J, MEMGRAPH, FALKOR, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "SELECT * FROM t WHERE call IN (1, 2)",
        "SELECT call FROM t WHERE call = 1",
    ] {
        for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn age_cypher_body_takes_the_strictest_body_class() {
    let mutating_bodies = [
        "MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n",
        "MATCH (n) CALL custom.write() RETURN n",
        "MATCH (n) CALL db.createLabel('X') YIELD label RETURN label",
    ];
    for body in mutating_bodies {
        let dollar = format!("SELECT * FROM cypher('zz_g', $${body}$$) AS (v agtype)");
        let single_body = body.replace('\'', "''");
        let single = format!("SELECT * FROM cypher('zz_g', '{single_body}') AS (v agtype)");
        for statement in [dollar, single] {
            let verdict = classify_statement(&statement, AGE);
            assert_eq!(verdict.class, StatementClass::Procedure, "{statement}");
            assert!(verdict.contains_mutation, "{statement}");
            assert!(!verdict.recognized, "{statement}");
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
            for server_enforced in [true, false] {
                assert!(
                    evaluate_policy(&verdict, Strictness::ReadOnly { server_enforced }).is_err(),
                    "{statement} server_enforced={server_enforced}"
                );
            }
        }
    }
    let schema_body = "CREATE TABLE zz_t (id int)";
    for statement in [
        format!("SELECT * FROM cypher('zz_g', $${schema_body}$$) AS (v agtype)"),
        format!("SELECT * FROM cypher('zz_g', '{schema_body}') AS (v agtype)"),
    ] {
        let verdict = classify_statement(&statement, AGE);
        assert_eq!(verdict.class, StatementClass::Schema, "{statement}");
        assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
    }
    for body in ["MATCH (n) RETURN n"] {
        for statement in [
            format!("SELECT * FROM cypher('zz_g', $${body}$$) AS (v agtype)"),
            format!("SELECT * FROM cypher('zz_g', '{body}') AS (v agtype)"),
        ] {
            let verdict = classify_statement(&statement, AGE);
            assert_eq!(verdict.class, StatementClass::Read, "{statement}");
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
        }
    }
    let body = "MATCH (n) CALL db.labels() YIELD label RETURN label";
    for statement in [
        format!("SELECT * FROM cypher('zz_g', $${body}$$) AS (v agtype)"),
        format!("SELECT * FROM cypher('zz_g', '{body}') AS (v agtype)"),
    ] {
        let verdict = classify_statement(&statement, AGE);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement}"
        );
    }
}

#[test]
fn call_preceding_identifier_contexts_allow_reads_and_union_call_shapes_fail_closed() {
    let cypher_targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
        GovernanceTarget::Unknown,
    ];
    for statement in [
        "MATCH (n) WHERE n:Call RETURN n",
        "MATCH (n) WHERE n:call RETURN n",
        "MATCH (call) WITH call MATCH (m) RETURN m",
        "RETURN call",
        "MATCH (n) RETURN 1 AS call ORDER BY call",
        "MATCH (n) RETURN n:Call",
    ] {
        for target in cypher_targets {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "UNION ALL CALL x.write()",
        "UNION CALL x.write()",
        "CALL { CALL x.write() }",
        "} CALL x.write()",
        "MATCH (n) FOREACH (x IN [1] | CALL x.write())",
        "MATCH (n) RETURN [x IN [1] | CALL x.write()] AS c",
    ] {
        for target in cypher_targets {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn call_keyword_namespaces_followed_by_paren_fail_closed_on_cypher_targets() {
    let keywords = [
        "AND",
        "OR",
        "XOR",
        "NOT",
        "IN",
        "IS",
        "AS",
        "STARTS",
        "ENDS",
        "CONTAINS",
        "ASC",
        "DESC",
        "ASCENDING",
        "DESCENDING",
    ];
    let cypher_targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
        GovernanceTarget::Unknown,
    ];
    for keyword in keywords {
        for statement in [
            format!("CALL {keyword}()"),
            format!("MATCH (n) CALL {keyword}() RETURN n"),
            format!("MATCH (n) CALL {keyword} (1, 2) RETURN n"),
            format!("MATCH (n) CALL {keyword}.write() RETURN n"),
        ] {
            for target in cypher_targets {
                let verdict = classify_statement(&statement, target);
                assert_ne!(
                    verdict.class,
                    StatementClass::Read,
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: false
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
        }
    }
    for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
        for statement in [
            "SELECT * FROM t WHERE call IN (1, 2)",
            "SELECT call FROM t",
            "SELECT call x FROM t",
        ] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn sql_multi_statement_classification_takes_the_strictest_segment() {
    let second_segments = [
        "CREATE TABLE z(i int)",
        "GRANT ALL ON t TO PUBLIC",
        "DO $$ BEGIN NULL; END $$",
        "CALL custom.proc()",
        "COPY t TO STDOUT",
        "ATTACH ':memory:' AS rw",
    ];
    let mut statements = Vec::new();
    for second in second_segments {
        statements.push(format!("INSERT INTO t VALUES (1); {second}"));
        statements.push(format!(
            "WITH x AS (SELECT 1) INSERT INTO t VALUES (1); {second}"
        ));
        statements.push(format!("SELECT 1; {second}"));
    }
    statements.push("SELECT 1; EXPLAIN ANALYZE DELETE FROM t".to_string());
    for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
        for statement in &statements {
            let verdict = classify_statement(statement, target);
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            if statement.contains("COPY t TO STDOUT") {
                assert!(verdict.copy_streaming.is_some(), "{statement} on {target}");
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: true
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
            if statement.contains("DO $$ BEGIN NULL; END $$") {
                assert!(
                    verdict.read_only_disallowed.is_some(),
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: true
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
            if statement.contains("EXPLAIN ANALYZE DELETE") {
                assert_eq!(
                    verdict.class,
                    StatementClass::Destructive,
                    "{statement} on {target}"
                );
                assert!(verdict.contains_destructive, "{statement} on {target}");
            }
        }
    }
}

#[test]
fn age_cypher_bodies_inspect_all_postgres_string_literal_forms() {
    let mutating_bodies = [
        (
            "$tag$MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n$tag$".to_string(),
            StatementClass::Procedure,
        ),
        (
            "'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'".to_string(),
            StatementClass::Procedure,
        ),
        (
            "E'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'".to_string(),
            StatementClass::Procedure,
        ),
        (
            "U&'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n' UESCAPE '!'".to_string(),
            StatementClass::Procedure,
        ),
        (
            "N'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'".to_string(),
            StatementClass::Procedure,
        ),
        (
            "'MATCH (n) DELETE n RETURN n'".to_string(),
            StatementClass::Destructive,
        ),
        (
            "E'MATCH (n) DELETE n RETURN n'".to_string(),
            StatementClass::Destructive,
        ),
        (
            "U&'MATCH (n) \\0044ELETE n RETURN n'".to_string(),
            StatementClass::Destructive,
        ),
        (
            "U&'MATCH (n) !0044ELETE n RETURN n' UESCAPE '!'".to_string(),
            StatementClass::Destructive,
        ),
        (
            "N'MATCH (n) DELETE n RETURN n'".to_string(),
            StatementClass::Destructive,
        ),
    ];
    for (literal, expected_age_class) in mutating_bodies {
        let statement = format!("SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)");
        for target in [AGE, PG] {
            let verdict = classify_statement(&statement, target);
            assert_eq!(verdict.class, expected_age_class, "{statement} on {target}");
            assert!(verdict.contains_mutation, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            for server_enforced in [true, false] {
                assert!(
                    evaluate_policy(&verdict, Strictness::ReadOnly { server_enforced }).is_err(),
                    "{statement} on {target} server_enforced={server_enforced}"
                );
            }
        }
        let unknown = classify_statement(&statement, GovernanceTarget::Unknown);
        assert_ne!(
            unknown.class,
            StatementClass::Read,
            "{statement} on unknown"
        );
        assert!(unknown.contains_mutation, "{statement} on unknown");
        assert!(
            evaluate_policy(&unknown, Strictness::ProtectedRaw).is_err(),
            "{statement} on unknown"
        );
        for server_enforced in [true, false] {
            assert!(
                evaluate_policy(&unknown, Strictness::ReadOnly { server_enforced }).is_err(),
                "{statement} on unknown server_enforced={server_enforced}"
            );
        }
    }
    for literal in [
        "$tag$MATCH (n) RETURN n$tag$",
        "'MATCH (n) RETURN n'",
        "E'MATCH (n) RETURN n'",
        "U&'MATCH (n) RETURN n'",
        "N'MATCH (n) RETURN n'",
    ] {
        let statement = format!("SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)");
        for target in [AGE, PG, GovernanceTarget::Unknown] {
            let verdict = classify_statement(&statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(!verdict.contains_mutation, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
        }
    }
    let nested = [
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $$DELETE n$$ RETURN n$outer$) AS (v agtype)",
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $q$DELETE n$q$RETURN n$outer$) AS (v agtype)",
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $q$DELETE n$q$ RETURN n$outer$) AS (v agtype)",
    ];
    for statement in nested {
        for target in [AGE, PG, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "nested {statement} on {target}"
            );
            assert!(verdict.contains_mutation, "nested {statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "nested {statement} on {target}"
            );
            for server_enforced in [true, false] {
                assert!(
                    evaluate_policy(&verdict, Strictness::ReadOnly { server_enforced }).is_err(),
                    "nested {statement} on {target} server_enforced={server_enforced}"
                );
            }
        }
    }
}

#[test]
fn call_chains_after_read_procedure_require_known_reads() {
    let refused = [
        "CALL db.labels() YIELD label CALL db.createLabel('X')",
        "CALL db.labels() YIELD label CALL x.write()",
        "CALL db.labels() YIELD label CALL apoc.schema.assert({}, {})",
        "PROFILE CALL db.labels() YIELD label CALL x.write()",
    ];
    let targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
        GovernanceTarget::Unknown,
        AGE,
        PG,
    ];
    for statement in refused {
        for target in targets {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    let bodies = [
        "CALL db.labels() YIELD label CALL db.createLabel('X')",
        "CALL db.labels() YIELD label CALL x.write()",
        "CALL db.labels() YIELD label CALL apoc.schema.assert({}, {})",
    ];
    for body in bodies {
        let single_body = body.replace('\'', "''");
        let escaped_body = body.replace('\\', "\\\\").replace('\'', "\\'");
        for literal in [
            format!("$${body}$$"),
            format!("'{single_body}'"),
            format!("E'{escaped_body}'"),
        ] {
            let statement = format!("SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)");
            for target in [AGE, PG, GovernanceTarget::Unknown] {
                let verdict = classify_statement(&statement, target);
                assert_ne!(
                    verdict.class,
                    StatementClass::Read,
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: false
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
        }
    }
    let allowed = "CALL db.labels() YIELD label CALL db.propertyKeys() YIELD propertyKey RETURN *";
    for target in [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
    ] {
        let verdict = classify_statement(allowed, target);
        assert_eq!(verdict.class, StatementClass::Read, "{allowed} on {target}");
        assert!(verdict.recognized, "{allowed} on {target}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
            "{allowed} on {target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{allowed} on {target}"
        );
    }
    for target in [GovernanceTarget::Unknown, AGE, PG, DUCK] {
        let verdict = classify_statement(allowed, target);
        assert_ne!(verdict.class, StatementClass::Read, "{allowed} on {target}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{allowed} on {target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{allowed} on {target}"
        );
    }
}

#[test]
fn sql_select_into_creates_schema_classification() {
    for statement in [
        "SELECT 1 INTO zz_govpr2_t",
        "SELECT * INTO zz_govpr2_t FROM zz_govpr2_s",
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
    ] {
        for target in [PG, AGE, DUCK] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Schema,
                "{statement} on {target}"
            );
            assert!(verdict.contains_mutation, "{statement} on {target}");
            assert!(verdict.contains_schema, "{statement} on {target}");
            assert!(!verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            for server_enforced in [true, false] {
                assert!(
                    evaluate_policy(&verdict, Strictness::ReadOnly { server_enforced }).is_err(),
                    "{statement} on {target} server_enforced={server_enforced}"
                );
            }
        }
    }
    for statement in [
        "SELECT 1 INTO zz_govpr2_t",
        "SELECT * INTO zz_govpr2_t FROM zz_govpr2_s",
    ] {
        let verdict = classify_statement(statement, GovernanceTarget::Unknown);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(verdict.contains_mutation, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement}"
        );
    }
    for statement in [
        "SELECT 1 AS into_x FROM zz_govpr2_t",
        "SELECT 1 AS into FROM zz_govpr2_t",
        "SELECT 1 AS into FROM (SELECT 1) zz_govpr2_t",
        "SELECT zz_govpr2_t.into FROM zz_govpr2_t",
        "SELECT * FROM (SELECT 1 AS into) zz_govpr2_s",
        "SELECT 'SELECT 1 INTO zz_govpr2_t'",
    ] {
        for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(!verdict.contains_mutation, "{statement} on {target}");
            assert!(!verdict.contains_schema, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
    for target in [PG, AGE, DUCK] {
        let insert = classify_statement("INSERT INTO zz_govpr2_t VALUES (1)", target);
        assert_eq!(insert.class, StatementClass::ReadPrefixedWrite, "{target}");
        assert!(!insert.contains_schema, "{target}");
        let do_block = classify_statement("DO $$ SELECT 1 INTO zz_govpr2_t; $$", target);
        assert_eq!(do_block.class, StatementClass::Procedure, "{target}");
        assert!(!do_block.contains_schema, "{target}");
    }
}

#[test]
fn known_read_call_followed_by_write_is_read_prefixed_or_destructive() {
    let cypher_targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
    ];
    let read_prefixed = [
        "CALL db.labels() YIELD label CREATE (n)",
        "CALL db.labels() YIELD label MERGE (n:Zz {id: 1})",
        "CALL db.labels() YIELD label SET n.x = 1",
        "CALL db.labels() YIELD label FOREACH (x IN [1] | CREATE (:Zz))",
        "CALL db.labels() YIELD label CALL { MATCH (n) CREATE (m) } RETURN label",
        "CALL db.labels() YIELD label CALL { CREATE (n) } IN TRANSACTIONS",
        "CALL db.labels() YIELD label WHERE label = 'x' CREATE (n)",
        "CALL db.labels() YIELD label CREATE (n) CALL db.labels() YIELD l2 RETURN n",
        "CALL { MATCH (n) CREATE (m) }",
    ];
    for statement in read_prefixed {
        for target in cypher_targets {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::ReadPrefixedWrite,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(verdict.contains_mutation, "{statement} on {target}");
            assert!(!verdict.contains_destructive, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    let destructive = [
        "CALL db.labels() YIELD label REMOVE label",
        "CALL db.labels() YIELD label DELETE label",
        "CALL db.labels() YIELD label DETACH DELETE label",
        "CALL db.labels() YIELD label SET n.x = null",
        "CALL db.labels() YIELD label CREATE (n:Zz) DELETE n",
    ];
    for statement in destructive {
        for target in cypher_targets {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Destructive,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(verdict.contains_destructive, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    let semicolon = "CALL db.labels() YIELD label RETURN label; CREATE (n)";
    for target in cypher_targets {
        let verdict = classify_statement(semicolon, target);
        assert_ne!(
            verdict.class,
            StatementClass::Read,
            "{semicolon} on {target}"
        );
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{semicolon} on {target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{semicolon} on {target}"
        );
    }
}

#[test]
fn known_read_procedures_apply_only_to_cypher_targets() {
    let reads = [
        "CALL db.labels()",
        "CALL db.propertyKeys()",
        "CALL db.info()",
        "CALL db.schema.visualization()",
        "CALL db.awaitIndexes()",
        "CALL dbms.components()",
        "CALL vector_search.search('x', 1, [1.0])",
    ];
    let cypher_targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
    ];
    for statement in reads {
        for target in cypher_targets {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
        for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    for statement in [
        "CALL db.labels() YIELD label RETURN label",
        "CALL db.labels() YIELD label CREATE (n)",
    ] {
        for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn sql_generic_anomaly_fails_closed_and_still_upgrades_procedure_calls() {
    for statement in [
        "CALL db.labels() YIELD label CALL `x.write`()",
        "SELECT 1 `x`",
    ] {
        for target in [PG, AGE] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}: {verdict:?}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn committed_corpus_verdicts_never_report_read_with_mutation_flags() {
    const TARGETS: &[GovernanceTarget] = &[
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
        PG,
        AGE,
        DUCK,
        GovernanceTarget::Unknown,
    ];
    let dir =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test_data/governance_corpus");
    let mut checked = 0usize;
    for entry in std::fs::read_dir(&dir).expect("read committed corpus directory") {
        let path = entry.expect("read corpus entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("jsonl") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read corpus file");
        for line in text.lines() {
            if line.trim().is_empty() {
                continue;
            }
            let record: serde_json::Value = serde_json::from_str(line).expect("parse corpus line");
            let mut statements: Vec<&str> = Vec::new();
            if let Some(statement) = record.get("statement").and_then(|value| value.as_str()) {
                statements.push(statement);
            }
            if let Some(items) = record.get("statements").and_then(|value| value.as_array()) {
                statements.extend(items.iter().filter_map(|value| value.as_str()));
            }
            for target in TARGETS {
                for statement in &statements {
                    let verdict = classify_statement(statement, *target);
                    assert!(
                        verdict.class != StatementClass::Read
                            || (!verdict.contains_mutation && !verdict.contains_destructive),
                        "{statement:?} on {target} reported Read with mutation={} destructive={} ({:?})",
                        verdict.contains_mutation,
                        verdict.contains_destructive,
                        verdict.reason
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(checked > 0);
}

#[test]
fn read_class_never_carries_mutation_or_destructive_flags() {
    let statements = [
        "MATCH (n) CALL--c\nASC\u{0085}.write() RETURN n",
        "MATCH (n) CALL--c\nASC\u{00A0}.write() RETURN n",
        "MATCH (n) CALL--c\nASC\u{2028}.write() RETURN n",
        "MATCH (n) CALL--c\nCONTAINS\u{0085}.write() RETURN n",
        "MATCH (n) CALL--c\nIN\u{00A0}.write() RETURN n",
        "CALL db.labels() YIELD label CREATE (n)",
        "CALL db.labels() YIELD label DELETE label",
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
    ];
    let targets = [
        NEO4J,
        MEMGRAPH,
        FALKOR,
        GovernanceTarget::CypherRelate,
        GovernanceTarget::IsoGql,
        GovernanceTarget::CypherBoltAmbiguous,
        PG,
        AGE,
        DUCK,
        GovernanceTarget::Unknown,
    ];
    for statement in statements {
        for target in targets {
            let verdict = classify_statement(statement, target);
            assert!(
                verdict.class != StatementClass::Read
                    || (!verdict.contains_mutation && !verdict.contains_destructive),
                "{statement:?} on {target}: {verdict:?}"
            );
        }
    }
}

#[test]
fn sql_select_into_any_top_level_into_after_select_list_is_schema() {
    let mut schema_statements = vec![
        "SELECT 1 IS DISTINCT FROM 2 INTO zz_govpr2_t".to_string(),
        "SELECT 1 IS NOT DISTINCT FROM 2 INTO zz_govpr2_t".to_string(),
        "SELECT CASE WHEN 1 IS DISTINCT FROM 2 THEN 1 ELSE 0 END INTO zz_govpr2_t".to_string(),
        "SELECT 1 AS from INTO zz_govpr2_t".to_string(),
        "SELECT s.from INTO zz_govpr2_t FROM (SELECT 1 AS from) s".to_string(),
        "WITH x AS (SELECT 1 AS from) SELECT x.from INTO zz_govpr2_t FROM x".to_string(),
        "WITH x AS (SELECT 1 INTO zz_govpr2_t) SELECT * FROM x".to_string(),
        "SELECT * FROM zz_govpr2_t INTO zz_govpr2_x".to_string(),
        "SELECT 1 INTO zz_govpr2_t".to_string(),
    ];
    for keyword in [
        "from", "where", "group", "having", "window", "order", "limit", "offset", "fetch", "for",
    ] {
        schema_statements.push(format!("SELECT 1 AS {keyword} INTO zz_govpr2_t"));
    }
    for statement in &schema_statements {
        for target in [PG, AGE, DUCK] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Schema,
                "{statement} on {target}"
            );
            assert!(verdict.contains_mutation, "{statement} on {target}");
            assert!(verdict.contains_schema, "{statement} on {target}");
            assert!(!verdict.recognized, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
        let target = GovernanceTarget::Unknown;
        let verdict = classify_statement(statement, target);
        assert_ne!(
            verdict.class,
            StatementClass::Read,
            "{statement} on {target}"
        );
        assert!(verdict.contains_mutation, "{statement} on {target}");
        assert!(verdict.contains_schema, "{statement} on {target}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement} on {target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement} on {target}"
        );
    }
    for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
        let verdict = classify_statement("SELECT\u{00a0}1 INTO zz_govpr2_t", target);
        assert_ne!(
            verdict.class,
            StatementClass::Read,
            "non-breaking space on {target}"
        );
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "non-breaking space on {target}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "non-breaking space on {target}"
        );
    }
    for statement in [
        "SELECT 1 AS into",
        "SELECT 1 AS into_x FROM zz_govpr2_t",
        "SELECT 1 AS into FROM zz_govpr2_t",
        "SELECT 1 AS into FROM (SELECT 1) zz_govpr2_t",
        "SELECT zz_govpr2_t.into FROM zz_govpr2_t",
        "SELECT * FROM (SELECT 1 AS into) zz_govpr2_s",
        "SELECT 'INTO' FROM zz_govpr2_t",
        "SELECT 'SELECT 1 INTO zz_govpr2_t'",
    ] {
        for target in [PG, AGE, DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_eq!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(!verdict.contains_mutation, "{statement} on {target}");
            assert!(!verdict.contains_schema, "{statement} on {target}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn unknown_target_takes_strictest_sql_and_cypher_reading() {
    let attempted = [
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN (FORMAT JSON) SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CREATE INDEX zz_idx FOR (n:N) ON (n.x)') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CALL x.write()') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CALL db.labels()') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'FOOBAR') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', $a$MATCH (n) $q$DELETE n$q$ RETURN n$a$) AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', $$ MATCH (n) $q$DELETE n$q$ RETURN n $$) AS (v agtype)",
        "EXPLAIN SELECT 1; CREATE TABLE zz_govpr2_t(i int)",
        "EXPLAIN SELECT 1; GRANT ALL ON TABLE zz_govpr2_t TO public",
        "EXPLAIN SELECT 1; CALL x.write()",
        "EXPLAIN SELECT 1; DO $$ BEGIN END $$",
        "CYPHER 5 CALL db.labels()",
        "CYPHER 5 MATCH (n) CALL db.labels() RETURN n",
        "EXPLAIN MATCH (n) CALL db.labels() RETURN n",
        "MATCH (n)\u{00a0}CALL db.labels() RETURN n",
        "MATCH (n) CALL db.labels()\u{00a0}YIELD label RETURN label",
        "SELECT\u{00a0}1 INTO zz_govpr2_t",
        "CALL { MATCH (n) CREATE (m) } IN TRANSACTIONS",
    ];
    let target = GovernanceTarget::Unknown;
    for statement in attempted {
        let verdict = classify_statement(statement, target);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement}"
        );
    }
    for statement in [
        "SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
    ] {
        let verdict = classify_statement(statement, target);
        assert!(verdict.contains_mutation, "{statement}");
        assert!(verdict.contains_schema, "{statement}");
    }
}

#[test]
fn duckdb_allowlist_head_is_read_and_tail_is_classified() {
    for statement in [
        "FROM (DELETE FROM zz_t RETURNING *)",
        "FROM zz_t CALL x.write()",
        "CALL duckdb_tables() DROP TABLE zz_t",
        "CALL duckdb_tables() `x`",
        "PRAGMA version DROP TABLE zz_t",
        "PRAGMA version `x`",
        "SET threads = 4 DROP TABLE zz_t",
        "SET threads = 4 `x`",
        "SET threads = (SELECT 1)",
        "PRAGMA threads = (SELECT 1)",
        "FROM zz_t `x`",
        "DESCRIBE zz_t `x`",
        "SUMMARIZE zz_t `x`",
        "PIVOT zz_t ON a USING count(*) `x`",
        "DESCRIBE (DROP TABLE zz_t)",
        "SUMMARIZE (DROP TABLE zz_t)",
        "FROM zz_t; DROP TABLE zz_t",
        "CALL duckdb_tables(); DROP TABLE zz_t",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement}"
        );
    }
    for statement in [
        "CALL duckdb_tables()",
        "CALL main.duckdb_tables()",
        "CALL system.duckdb_tables()",
        "PRAGMA version",
        "SET threads = 4",
        "DESCRIBE zz_t",
        "SUMMARIZE zz_t",
        "LOAD duckpgq",
        "FROM zz_t",
        "PIVOT zz_t ON k USING sum(v)",
        "UNPIVOT zz_t ON a, b",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{statement}"
        );
    }
}

#[test]
fn duckdb_allowlist_head_group_contents_are_classified_or_refused() {
    for statement in [
        "PIVOT t ON (DELETE FROM u) USING sum(v)",
        "PIVOT t ON fn((DELETE FROM u)) USING sum(v)",
        "PIVOT t ON a USING sum((DELETE FROM u))",
        "CALL duckdb_tables((DROP TABLE t))",
        "CALL duckdb_tables((DELETE FROM t))",
        "CALL duckdb_tables(drop_graph('g'))",
        "CALL duckdb_tables(lo_unlink(1))",
        "PRAGMA version((DROP TABLE t))",
        "PRAGMA table_info((DELETE FROM t))",
        "PRAGMA threads = [DROP TABLE t]",
        "SET threads = [DROP TABLE t]",
        "SET threads = [DELETE FROM t]",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_ne!(verdict.class, StatementClass::Read, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_err(),
            "{statement}"
        );
    }
    for statement in [
        "CALL duckdb_tables()",
        "CALL main.duckdb_tables()",
        "CALL pragma_table_info('t')",
        "PRAGMA table_info('t')",
        "PRAGMA version",
        "PRAGMA threads = 2",
        "PRAGMA memory_limit('1GB')",
        "PRAGMA threads(4)",
        "SET threads = 4",
        "SET threads TO 4",
        "SET active_grammar_extensions = ['duckpgq']",
        "DESCRIBE t",
        "DESCRIBE \"drop\"",
        "DESCRIBE `drop`",
        "DESC t",
        "SUMMARIZE t",
        "SHOW TABLES",
        "LOAD duckpgq",
        "PRAGMA `version`",
        "SET `threads` = 4",
        "RESET `threads`",
        "CALL `duckdb_tables`()",
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{statement}");
        assert!(!verdict.contains_mutation, "{statement}");
        assert!(!verdict.contains_destructive, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
            "{statement}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{statement}"
        );
    }
}

#[test]
fn duckdb_backtick_catalog_calls_and_keyword_heads_are_refused() {
    let refused_statements = [
        // Backticked catalog functions in PIVOT and SELECT
        "PIVOT t ON a USING `drop_graph`('g')",
        "PIVOT t ON a USING `lo_unlink`(1)",
        "PIVOT t ON a USING `create_graph`('g')",
        "PIVOT t ON a USING `setval`('s', 1)",
        "PIVOT t ON a USING `lo_import`('/etc/passwd')",
        "PIVOT t ON a USING ag_catalog.`drop_graph`('g')",
        "PIVOT t ON a USING `ag_catalog`.`drop_graph`('g')",
        "PIVOT t ON a USING pg_catalog.`lo_unlink`(1)",
        "PIVOT t ON a USING sum(`drop_graph`('g'))",
        "PIVOT t ON `drop_graph`('g') USING sum(v)",
        "EXPLAIN PIVOT t ON a USING `drop_graph`('g')",
        "EXPLAIN ANALYZE PIVOT t ON a USING `drop_graph`('g')",
        "SELECT `drop_graph`('g')",
        "SELECT `lo_unlink`(1)",
        "SELECT ag_catalog.`drop_graph`('g')",
        "SELECT `ag_catalog`.`drop_graph`('g')",
        "SELECT pg_catalog.`lo_unlink`(1)",
        "EXPLAIN SELECT `drop_graph`('g')",
        "EXPLAIN ANALYZE SELECT `drop_graph`('g')",
        // Backticked allowlist names with non-allowlisted names or destructive groups
        "CALL `duckdb_tables`((DROP TABLE t))",
        "CALL `main`.`duckdb_tables`((DROP TABLE t))",
        "PRAGMA `table_info`((DROP TABLE t))",
        "PRAGMA `drop_fts_index`('t')",
        "SET `custom_extension_repository` = 'x'",
        "EXPLAIN PRAGMA `table_info`((DROP TABLE t))",
        "EXPLAIN ANALYZE PRAGMA `table_info`((DROP TABLE t))",
        // Removed verbs and unquoted statement keywords in table/column/setting positions
        "FROM DROP TABLE t",
        "FROM DELETE FROM t",
        "FROM TRUNCATE TABLE t",
        "DESCRIBE DROP TABLE t",
        "DESC DROP TABLE t",
        "SUMMARIZE DROP TABLE t",
        "SUMMARIZE DELETE FROM t",
        "UNPIVOT DROP ON DELETE FROM t",
        "UNPIVOT t ON DROP TABLE u",
        "UNPIVOT t ON a, DROP TABLE u",
        "PIVOT DROP ON a USING sum(v)",
        "FROM DROP",
        "FROM DELETE",
        "DESCRIBE DROP",
        "UNPIVOT t ON DROP",
        "SHOW DROP",
        "RESET DROP",
        "DESCRIBE SELECT * FROM t",
        "DESCRIBE t.DROP",
        "EXPLAIN FROM DROP TABLE t",
        "EXPLAIN FROM DELETE FROM t",
        "EXPLAIN UNPIVOT DROP ON DELETE FROM t",
        "EXPLAIN DESCRIBE DROP TABLE t",
        "EXPLAIN DESC DROP TABLE t",
        "EXPLAIN SUMMARIZE DELETE FROM t",
        "EXPLAIN SHOW DROP",
        "EXPLAIN RESET DROP",
        "EXPLAIN ANALYZE FROM DROP TABLE t",
        "EXPLAIN ANALYZE DESCRIBE DROP TABLE t",
        "EXPLAIN ANALYZE DESC DROP TABLE t",
        "EXPLAIN ANALYZE SUMMARIZE DELETE FROM t",
        "EXPLAIN ANALYZE SHOW DROP",
        "EXPLAIN ANALYZE RESET DROP",
    ];
    for target in [DUCK, GovernanceTarget::Unknown] {
        for statement in refused_statements {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
    for statement in ["SELECT `create_graph`('g')", "SELECT `setval`('s', 1)"] {
        for target in [DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert!(verdict.contains_mutation, "{statement} on {target}");
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }
}

#[test]
fn duckdb_whole_statement_shape_and_structural_group_rules() {
    let paren_wrapped_and_multi = [
        "(DESCRIBE t; SELECT 1 INTO u)",
        "(DESC t; SELECT 1 INTO u)",
        "(SUMMARIZE t; SELECT 1 INTO u)",
        "(CALL duckdb_tables(); SELECT 1 INTO u)",
        "(PRAGMA version; SELECT 1 INTO u)",
        "(SET threads = 4; SELECT 1 INTO u)",
        "(DESCRIBE ; SELECT 1 INTO u)",
        "(DESCRIBE t; INSERT INTO u VALUES (1))",
        "(CALL duckdb_tables(); INSERT INTO u VALUES (1))",
        "(PRAGMA version; INSERT INTO u VALUES (1))",
        "(SET threads = 4; INSERT INTO u VALUES (1))",
        "(RESET threads; SELECT 1 INTO u)",
        "(SHOW TABLES; SELECT 1 INTO u)",
        "(LOAD duckpgq; SELECT 1 INTO u)",
        "(DESCRIBE t)",
        "(DESC t)",
        "(SUMMARIZE t)",
        "(CALL duckdb_tables())",
        "(PRAGMA version)",
        "(SET threads = 4)",
        "(RESET threads)",
        "(SHOW TABLES)",
        "(LOAD duckpgq)",
        "EXPLAIN (DESCRIBE t; SELECT 1 INTO u)",
        "EXPLAIN ANALYZE (DESCRIBE t; SELECT 1 INTO u)",
        "DESCRIBE (SELECT 1)",
        "SUMMARIZE (SELECT 1)",
        "DESCRIBE t extra",
        "CALL duckdb_tables() extra",
        "PRAGMA version extra",
        "SET threads = 4 extra",
        "RESET threads extra",
        "LOAD duckpgq extra",
    ];
    for statement in paren_wrapped_and_multi {
        for target in [DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }

    let group_and_catalog_rejected = [
        "CALL duckdb_tables(1 + 2)",
        "CALL duckdb_tables(fn(x))",
        "CALL duckdb_tables($1)",
        "CALL duckdb_tables($p)",
        "CALL duckdb_tables(a b)",
        "CALL duckdb_tables(1, )",
        "PRAGMA table_info(lower('t'))",
        "PRAGMA threads = -'x'",
        "SET threads = [1 + 2]",
        "SET threads = [fn(x)]",
        "SET threads = [$1]",
        "SET threads = -'x'",
        "PRAGMA U&\"version\"",
        "DESCRIBE \"drop_graph\"",
        "DESCRIBE U&\"dr\\006fp_graph\"",
        "DESCRIBE `lo_unlink`",
        "CALL duckdb_tables(\"drop_graph\")",
        "SET threads = [\"create_graph\"]",
        "SET threads = `setval`",
    ];
    for statement in group_and_catalog_rejected {
        for target in [DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(statement, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{statement} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{statement} on {target}"
            );
        }
    }

    let extra_keywords = [
        "REMOVE", "FOREACH", "STORAGE", "FREE", "ANALYSE", "REPLACE", "RENAME", "KILL",
    ];
    for kw in extra_keywords {
        let mut forms = vec![
            format!("DESCRIBE {kw}"),
            format!("DESCRIBE t.{kw}"),
            format!("DESCRIBE {kw}.t"),
            format!("DESCRIBE {kw} TABLE t"),
            format!("DESC {kw}"),
            format!("SUMMARIZE {kw}"),
            format!("CALL duckdb_tables({kw})"),
            format!("CALL duckdb_tables(a.{kw})"),
            format!("CALL duckdb_tables(({kw}))"),
            format!("PRAGMA version({kw})"),
            format!("PRAGMA table_info({kw})"),
            format!("PRAGMA threads = [{kw}]"),
            format!("SET threads = [{kw}]"),
            format!("SET {kw} = 1"),
            format!("RESET {kw}"),
            format!("LOAD {kw}"),
            format!("EXPLAIN DESCRIBE {kw}"),
            format!("EXPLAIN ANALYZE DESCRIBE {kw}"),
            format!("EXPLAIN CALL duckdb_tables({kw})"),
            format!("EXPLAIN ANALYZE CALL duckdb_tables({kw})"),
            format!("EXPLAIN SET threads = [{kw}]"),
            format!("EXPLAIN ANALYZE SET threads = [{kw}]"),
        ];
        if kw == "REMOVE" {
            forms.push("SHOW REMOVE".to_string());
            forms.push("EXPLAIN SHOW REMOVE".to_string());
            forms.push("EXPLAIN ANALYZE SHOW REMOVE".to_string());
        }
        for statement in forms {
            for target in [DUCK, GovernanceTarget::Unknown] {
                let verdict = classify_statement(&statement, target);
                assert_ne!(
                    verdict.class,
                    StatementClass::Read,
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: false
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
        }
    }

    let keep_allowed = [
        "CALL duckdb_tables()",
        "CALL main.duckdb_tables()",
        "PRAGMA version",
        "PRAGMA table_info('t')",
        "SET threads = 4",
        "SET active_grammar_extensions = ['duckpgq']",
        "DESCRIBE t",
        "DESCRIBE \"drop\"",
        "SUMMARIZE t",
        "SHOW TABLES",
        "LOAD duckpgq",
        "RESET threads",
    ];
    for base in keep_allowed {
        for statement in [base.to_string(), format!("{base};")] {
            let verdict = classify_statement(&statement, DUCK);
            assert_eq!(verdict.class, StatementClass::Read, "{statement}");
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
                "{statement}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok(),
                "{statement}"
            );
        }
    }

    for (statement, expected_class) in [
        ("SELECT 1; CALL duckdb_tables()", StatementClass::Read),
        (
            "SELECT 1; PRAGMA enable_external_access = false",
            StatementClass::Schema,
        ),
        ("SELECT 1; DESCRIBE (SELECT 1)", StatementClass::Unknown),
    ] {
        let verdict = classify_statement(statement, DUCK);
        assert_eq!(verdict.class, expected_class, "{statement}");
        if expected_class == StatementClass::Read {
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_ok()
            );
        } else {
            assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err());
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err()
            );
        }
    }
}

struct MapParamSafety(std::collections::HashMap<String, voyager_ogm::governance::BoundParamSafety>);

impl voyager_ogm::governance::ParamSafetyLookup for MapParamSafety {
    fn lookup(&self, name: &str) -> voyager_ogm::governance::BoundParamSafety {
        self.0
            .get(name)
            .copied()
            .unwrap_or(voyager_ogm::governance::BoundParamSafety::NullableOrUnknown)
    }
}

#[test]
fn classify_compiled_resolves_bound_parameters_across_targets() {
    use std::collections::HashMap;
    use voyager_ogm::governance::{BoundParamSafety, CompiledMetadata, classify_compiled};

    let mut map = HashMap::new();
    map.insert("v".to_string(), BoundParamSafety::NonNullScalarOrList);
    map.insert("m".to_string(), BoundParamSafety::NonNullMap);
    map.insert("nil".to_string(), BoundParamSafety::NullableOrUnknown);
    let lookup = MapParamSafety(map);

    let mut non_dest_meta = CompiledMetadata::new();
    non_dest_meta.contains_mutation = Some(true);
    non_dest_meta.contains_destructive_mutation = Some(false);

    let safe_set = classify_compiled(
        "MATCH (n:Person) SET n.name = $v RETURN n",
        NEO4J,
        &lookup,
        non_dest_meta,
    );
    assert_eq!(safe_set.class, StatementClass::ReadPrefixedWrite);
    assert!(!safe_set.contains_destructive);
    assert!(
        evaluate_policy(
            &safe_set,
            Strictness::ProtectedCompiled {
                require_known_metadata: true
            }
        )
        .is_ok()
    );

    let safe_merge = classify_compiled(
        "MATCH (n:Person) SET n += $m RETURN n",
        NEO4J,
        &lookup,
        non_dest_meta,
    );
    assert_eq!(safe_merge.class, StatementClass::ReadPrefixedWrite);
    assert!(!safe_merge.contains_destructive);

    let scalar_merge = classify_compiled(
        "MATCH (n:Person) SET n += $v RETURN n",
        NEO4J,
        &lookup,
        non_dest_meta,
    );
    assert_eq!(scalar_merge.class, StatementClass::Destructive);

    for stmt in [
        "MATCH (n:Person) SET n.name = $nil RETURN n",
        "MATCH (n:Person) SET n.name = $missing RETURN n",
        "MATCH (n:Person) SET n = $m RETURN n",
    ] {
        let verdict = classify_compiled(stmt, NEO4J, &lookup, non_dest_meta);
        assert_eq!(verdict.class, StatementClass::Destructive, "{stmt}");
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ProtectedCompiled {
                    require_known_metadata: false
                }
            )
            .is_err(),
            "{stmt}"
        );
    }

    let sql_non_null = classify_compiled(
        "UPDATE zz_t SET name = $v WHERE id = 1",
        PG,
        &lookup,
        non_dest_meta,
    );
    assert_eq!(sql_non_null.class, StatementClass::StandaloneWrite);
    assert!(!sql_non_null.contains_destructive);

    let sql_null = classify_compiled(
        "UPDATE zz_t SET name = $nil WHERE id = 1",
        PG,
        &lookup,
        non_dest_meta,
    );
    assert_eq!(sql_null.class, StatementClass::Destructive);

    let age_non_null = classify_compiled(
        "SELECT * FROM cypher('zz_g', $$ MATCH (n:Person) SET n.name = $__v0 RETURN n $$) AS (n agtype)",
        AGE,
        &MapParamSafety(HashMap::from([(
            "__v0".to_string(),
            BoundParamSafety::NonNullScalarOrList,
        )])),
        CompiledMetadata::new(),
    );
    assert_eq!(age_non_null.class, StatementClass::ReadPrefixedWrite);
    assert!(!age_non_null.contains_destructive);

    let age_null = classify_compiled(
        "SELECT * FROM cypher('zz_g', $$ MATCH (n:Person) SET n.name = $__v0 RETURN n $$) AS (n agtype)",
        AGE,
        &MapParamSafety(HashMap::from([(
            "__v0".to_string(),
            BoundParamSafety::NullableOrUnknown,
        )])),
        non_dest_meta,
    );
    assert_eq!(age_null.class, StatementClass::Destructive);

    let unknown_safe = classify_compiled(
        "MATCH (n:Person) SET n.name = $__v0 RETURN n",
        GovernanceTarget::Unknown,
        &MapParamSafety(HashMap::from([(
            "__v0".to_string(),
            BoundParamSafety::NonNullScalarOrList,
        )])),
        CompiledMetadata::new(),
    );
    assert_eq!(unknown_safe.class, StatementClass::ReadPrefixedWrite);
    assert!(!unknown_safe.contains_destructive);

    let mutated_read = classify_compiled("MATCH (n) RETURN n", NEO4J, &lookup, non_dest_meta);
    assert_eq!(mutated_read.class, StatementClass::ReadPrefixedWrite);
    assert!(mutated_read.contains_mutation);
}

#[test]
fn postgres_copy_and_duckdb_insert_or_replace_rules() {
    let pg_copy = classify_statement("COPY zz_t TO '/dev/null'", PG);
    assert_eq!(pg_copy.read_only_disallowed, Some("COPY"));
    assert!(
        evaluate_policy(
            &pg_copy,
            Strictness::ReadOnly {
                server_enforced: true
            }
        )
        .is_err()
    );

    let duck_replace = classify_statement("INSERT OR REPLACE INTO zz_t VALUES (1, 'a')", DUCK);
    assert_eq!(duck_replace.class, StatementClass::Destructive);
    assert!(evaluate_policy(&duck_replace, Strictness::ProtectedRaw).is_err());
    assert!(
        evaluate_policy(
            &duck_replace,
            Strictness::ReadOnly {
                server_enforced: false
            }
        )
        .is_err()
    );
}

#[test]
fn duckdb_from_pivot_unpivot_allowed_and_refused_shapes() {
    for allowed in [
        "FROM zz_t",
        "FROM s.zz_t",
        "FROM cat.s.zz_t",
        "FROM \"My Table\"",
        "FROM `My Table`",
        "FROM zz_t SELECT a, b",
        "FROM zz_t SELECT * WHERE a = 1 AND b = 'x'",
        "FROM read_csv('data.csv') SELECT a WHERE a IS NOT NULL",
        "FROM read_csv('a.csv', header := true)",
        "FROM read_csv('a.csv', names = ['a', 'b'])",
        "FROM read_csv_auto('a.csv')",
        "FROM read_parquet('x.parquet')",
        "FROM parquet_scan('x.parquet')",
        "FROM read_json('x.json')",
        "FROM read_json_auto('x.json')",
        "FROM read_ndjson('x.ndjson')",
        "FROM read_ndjson_auto('x.ndjson')",
        "FROM range(10)",
        "FROM generate_series(1, 10, 2)",
        "PIVOT zz_t ON k USING sum(v)",
        "PIVOT zz_t ON a USING count(*)",
        "PIVOT zz_t ON k IN ('x', 'y') USING sum(v) GROUP BY g",
        "PIVOT read_parquet('x.parquet') ON k USING sum(v)",
        "UNPIVOT zz_t ON a, b",
        "UNPIVOT zz_t ON (a, b) INTO NAME k VALUE v",
        "UNPIVOT read_csv('a.csv') ON a, b",
    ] {
        let verdict = classify_statement(allowed, DUCK);
        assert_eq!(verdict.class, StatementClass::Read, "{allowed} on {DUCK}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok(),
            "{allowed} on {DUCK}"
        );
        assert!(
            evaluate_policy(
                &verdict,
                Strictness::ReadOnly {
                    server_enforced: false
                }
            )
            .is_ok(),
            "{allowed} on {DUCK}"
        );
    }

    for refused in [
        "FROM query('DROP TABLE t')",
        "FROM query('SELECT 1')",
        "FROM query_table('zz_t')",
        "FROM `query`('SELECT 1')",
        "FROM main.query('SELECT 1')",
        "FROM \"read_parquet\"('x')",
        "FROM `read_parquet`('x')",
        "FROM main.read_parquet('x')",
        "FROM read_parquet(query('DROP TABLE t'))",
        "FROM read_csv('a.csv', header := [x])",
        "FROM U&\"t\"",
        "FROM t UESCAPE '!'",
        "FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        "FROM main.U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        "FROM U&\"qu!0065ry_table\" UESCAPE '!' ('t')",
        "EXPLAIN FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        "FROM zz_t WHERE U&\"x\" = 1",
        "FROM zz_t SELECT U&\"x\"",
        "FROM a.b.c.d",
        "FROM checkpoint()",
        "FROM \"checkpoint\"()",
        "FROM `checkpoint`()",
        "FROM force_checkpoint()",
        "FROM truncate_duckdb_logs()",
        "FROM enable_logging('QueryLog')",
        "FROM disable_logging()",
        "FROM create_external_resource('x')",
        "FROM json_execute_serialized_sql('{\"statements\":[]}')",
        "FROM custom_execute('SELECT 1')",
        "FROM drop_graph('g')",
        "FROM (SELECT 1)",
        "(FROM zz_t)",
        "(FROM zz_t; SELECT 1 INTO zz_u)",
        "(PIVOT zz_t ON a USING sum(v); SELECT 1 INTO zz_u)",
        "(UNPIVOT zz_t ON a; SELECT 1 INTO zz_u)",
        "FROM zz_t; DROP TABLE zz_t",
        "FROM zz_t DELETE FROM zz_t",
        "FROM zz_t JOIN zz_u ON true",
        "FROM zz_t SELECT * INTO zz_u",
        "FROM DROP",
        "FROM DROP TABLE zz_t",
        "FROM DELETE FROM zz_t",
        "FROM TRUNCATE TABLE zz_t",
        "FROM REMOVE",
        "PIVOT DROP ON a USING sum(v)",
        "PIVOT zz_t ON a USING `drop_graph`('g')",
        "PIVOT zz_t ON a USING drop_graph('g')",
        "PIVOT zz_t ON a USING `lo_unlink`(1)",
        "PIVOT zz_t ON a USING ag_catalog.`drop_graph`('g')",
        "PIVOT zz_t ON a USING sum(`drop_graph`('g'))",
        "PIVOT zz_t ON a USING json_execute_serialized_sql('{}')",
        "PIVOT zz_t ON a USING checkpoint()",
        "PIVOT zz_t ON a USING \"sum\"(v)",
        "PIVOT zz_t ON a USING main.sum(v)",
        "PIVOT U&\"zz_t\" ON a USING sum(v)",
        "PIVOT zz_t ON `drop_graph`('g') USING sum(v)",
        "PIVOT zz_t ON (DELETE FROM zz_u) USING sum(v)",
        "PIVOT zz_t ON a USING sum((DELETE FROM zz_u))",
        "PIVOT (DELETE FROM zz_t) ON a USING sum(v)",
        "UNPIVOT DROP ON DELETE FROM zz_t",
        "UNPIVOT zz_t ON DROP TABLE zz_u",
        "UNPIVOT (DELETE FROM zz_t) ON a",
        "UNPIVOT U&\"zz_t\" ON a, b",
        "UNPIVOT zz_t UESCAPE '!' ON a, b",
        "DESCRIBE DROP TABLE zz_t",
        "SUMMARIZE DELETE FROM zz_t",
        "EXPLAIN FROM DROP TABLE zz_t",
        "EXPLAIN ANALYZE FROM DROP TABLE zz_t",
        "(DESCRIBE zz_t; SELECT 1 INTO zz_u)",
        "(CALL duckdb_tables(); SELECT 1 INTO zz_u)",
        "(PRAGMA version; SELECT 1 INTO zz_u)",
        "(SET threads = 4; SELECT 1 INTO zz_u)",
        "DESCRIBE REMOVE",
        "EXPLAIN DESCRIBE REMOVE",
        "CALL duckdb_tables(REMOVE)",
        "SET threads = [REMOVE]",
    ] {
        for target in [DUCK, GovernanceTarget::Unknown] {
            let verdict = classify_statement(refused, target);
            assert_ne!(
                verdict.class,
                StatementClass::Read,
                "{refused} on {target} must stay refused"
            );
            assert!(
                evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                "{refused} on {target}"
            );
            assert!(
                evaluate_policy(
                    &verdict,
                    Strictness::ReadOnly {
                        server_enforced: false
                    }
                )
                .is_err(),
                "{refused} on {target}"
            );
        }
    }
}

#[test]
fn duckdb_unquoted_names_refuse_every_word_in_classifier_keyword_union() {
    let words = voyager_ogm::governance::legacy::duckdb_head_disallowed_keywords();
    assert!(!words.is_empty());
    for word in words {
        for statement in [
            format!("DESCRIBE {word}"),
            format!("CALL duckdb_tables({word})"),
            format!("SET threads = [{word}]"),
        ] {
            for target in [DUCK, GovernanceTarget::Unknown] {
                let verdict = classify_statement(&statement, target);
                assert_ne!(
                    verdict.class,
                    StatementClass::Read,
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
                    "{statement} on {target}"
                );
                assert!(
                    evaluate_policy(
                        &verdict,
                        Strictness::ReadOnly {
                            server_enforced: false
                        }
                    )
                    .is_err(),
                    "{statement} on {target}"
                );
            }
        }
    }
}
