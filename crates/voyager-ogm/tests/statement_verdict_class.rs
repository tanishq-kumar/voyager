//! Reported `StatementClass` and `VerdictReason` of the public statement and
//! AST classifiers, and the guarantee that this reporting leaves the flags and
//! the `evaluate_policy` decisions of the existing classification unchanged.

use voyager_lex::LexErrorKind;
use voyager_ogm::ErrorCode;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::governance::legacy::{GovernanceSyntax, classify_statement_governance_for_syntax};
use voyager_ogm::governance::{
    GovernanceTarget, StatementClass, Strictness, VerdictReason, classify_ast, classify_statement,
    evaluate_policy,
};

const NEO4J: GovernanceTarget = GovernanceTarget::CypherNeo4j;
const PG: GovernanceTarget = GovernanceTarget::PostgresPgq {
    standard_conforming_strings: true,
};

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
        "{statement} under {target}"
    );
}

#[test]
fn read_statements_report_read_keyword_procedure_or_plan_only_explain() {
    assert_class(
        "MATCH (n) RETURN n",
        NEO4J,
        StatementClass::Read,
        VerdictReason::KnownReadKeyword("MATCH"),
    );
    assert_class(
        "SELECT 1",
        PG,
        StatementClass::Read,
        VerdictReason::KnownReadKeyword("SELECT"),
    );
    assert_class(
        "CYPHER 25 MATCH (n) RETURN n",
        NEO4J,
        StatementClass::Read,
        VerdictReason::KnownReadKeyword("MATCH"),
    );
    assert_class(
        "CALL db.labels()",
        NEO4J,
        StatementClass::Read,
        VerdictReason::KnownReadProcedure("db.labels".to_string()),
    );
    assert_class(
        "EXPLAIN SELECT 1",
        PG,
        StatementClass::Read,
        VerdictReason::PlanOnlyExplain,
    );
    assert_class(
        "EXPLAIN MATCH (n) RETURN n",
        NEO4J,
        StatementClass::Read,
        VerdictReason::PlanOnlyExplain,
    );
}

#[test]
fn read_prefixed_writes_report_the_first_mutating_clause() {
    assert_class(
        "MATCH (n:Person) CREATE (m:Person)",
        NEO4J,
        StatementClass::ReadPrefixedWrite,
        VerdictReason::ReadPrefixedMutation("CREATE"),
    );
    assert_class(
        "INSERT INTO t (id) VALUES (1)",
        PG,
        StatementClass::ReadPrefixedWrite,
        VerdictReason::ReadPrefixedMutation("INSERT"),
    );
    assert_class(
        "EXPLAIN ANALYZE INSERT INTO t (id) VALUES (1)",
        PG,
        StatementClass::Destructive,
        VerdictReason::ExplainAnalyzeMutation("INSERT"),
    );
}

#[test]
fn leading_create_or_merge_pattern_reports_graph_pattern_write() {
    assert_class(
        "CREATE (n:Person {name: 'Ada'})",
        NEO4J,
        StatementClass::GraphPatternWrite,
        VerdictReason::GraphPatternMutation("CREATE"),
    );
    assert_class(
        "CREATE p = (a:Person)-[:KNOWS]->(b:Person)",
        NEO4J,
        StatementClass::GraphPatternWrite,
        VerdictReason::GraphPatternMutation("CREATE"),
    );
    assert_class(
        "MERGE (n:Person {id: 1})",
        NEO4J,
        StatementClass::GraphPatternWrite,
        VerdictReason::GraphPatternMutation("MERGE"),
    );
    assert_class(
        "PROFILE CREATE (n:Person)",
        NEO4J,
        StatementClass::GraphPatternWrite,
        VerdictReason::ExplainAnalyzeMutation("CREATE"),
    );
}

#[test]
fn leading_update_or_merge_into_reports_standalone_write() {
    assert_class(
        "UPDATE t SET c = 1",
        PG,
        StatementClass::StandaloneWrite,
        VerdictReason::StandaloneMutation("UPDATE"),
    );
    assert_class(
        "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET c = 1",
        PG,
        StatementClass::StandaloneWrite,
        VerdictReason::StandaloneMutation("MERGE"),
    );
}

#[test]
fn ddl_admin_and_session_statements_report_schema() {
    assert_class(
        "CREATE INDEX person_name FOR (n:Person) ON (n.name)",
        NEO4J,
        StatementClass::Schema,
        VerdictReason::SchemaClause("CREATE"),
    );
    assert_class(
        "CREATE TABLE t (id int)",
        PG,
        StatementClass::Schema,
        VerdictReason::SchemaClause("CREATE"),
    );
    assert_class(
        "ALTER TABLE t ADD COLUMN c int",
        PG,
        StatementClass::Schema,
        VerdictReason::SchemaClause("ALTER"),
    );
    assert_class(
        "GRANT SELECT ON t TO reader",
        PG,
        StatementClass::Schema,
        VerdictReason::SchemaClause("GRANT"),
    );
}

#[test]
fn procedure_calls_and_dynamic_blocks_report_procedure() {
    assert_class(
        "CALL apoc.create.node(['Person'], {name: 'Ada'})",
        NEO4J,
        StatementClass::Procedure,
        VerdictReason::MutatingProcedure("apoc.create.node".to_string()),
    );
    assert_class(
        "CALL custom.lookup()",
        NEO4J,
        StatementClass::Procedure,
        VerdictReason::UnknownProcedure("custom.lookup".to_string()),
    );
    assert_class(
        "DO $$ BEGIN PERFORM 1; END $$",
        PG,
        StatementClass::Procedure,
        VerdictReason::DynamicExecutionBlock("DO"),
    );
}

#[test]
fn destructive_statements_report_clause_erasure_procedure_or_cte() {
    assert_class(
        "MATCH (n) DETACH DELETE n",
        NEO4J,
        StatementClass::Destructive,
        VerdictReason::DestructiveClause("DETACH DELETE"),
    );
    assert_class(
        "MATCH (n) SET n.name = null",
        NEO4J,
        StatementClass::Destructive,
        VerdictReason::DestructiveSetErasure,
    );
    assert_class(
        "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
        NEO4J,
        StatementClass::Destructive,
        VerdictReason::DestructiveProcedure("apoc.periodic.iterate".to_string()),
    );
    assert_class(
        "DROP TABLE t",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveClause("DROP"),
    );
    assert_class(
        "WITH gone AS (DELETE FROM t RETURNING *) SELECT * FROM gone",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveCteOrMainVerb("DELETE"),
    );
}

#[test]
fn unclassifiable_statements_report_unknown() {
    assert_class(
        "FOO BAR",
        NEO4J,
        StatementClass::Unknown,
        VerdictReason::UnrecognizedLeadingToken,
    );
    assert_class(
        "SELECT 'abc",
        PG,
        StatementClass::Unknown,
        VerdictReason::LexicalError {
            kind: LexErrorKind::UnterminatedString,
            offset: 7,
        },
    );
    let verdict = classify_statement("SELECT 'abc", PG);
    assert_eq!(
        verdict.lexical_error,
        Some((LexErrorKind::UnterminatedString, 7))
    );
}

#[test]
fn reported_class_keeps_flags_of_the_existing_classification() {
    let cases: &[(&str, GovernanceTarget, GovernanceSyntax)] = &[
        ("CREATE (n)", NEO4J, GovernanceSyntax::Cypher),
        ("CREATE TABLE t (id int)", PG, GovernanceSyntax::Sql),
        ("DROP TABLE t", PG, GovernanceSyntax::Sql),
        (
            "DROP TABLE t",
            GovernanceTarget::Unknown,
            GovernanceSyntax::Unknown,
        ),
        ("MATCH (n) CREATE (m)", NEO4J, GovernanceSyntax::Cypher),
        ("CALL custom.lookup()", NEO4J, GovernanceSyntax::Cypher),
        ("SELECT 'abc", PG, GovernanceSyntax::Sql),
    ];
    for &(statement, target, syntax) in cases {
        let verdict = classify_statement(statement, target);
        let info = classify_statement_governance_for_syntax(statement, syntax);
        assert_eq!(verdict.recognized, info.recognized, "{statement}");
        assert_eq!(
            verdict.contains_mutation, info.contains_mutation,
            "{statement}"
        );
        assert_eq!(
            verdict.contains_destructive, info.contains_destructive_mutation,
            "{statement}"
        );
        assert_eq!(verdict.mutation_clause, info.mutation_clause, "{statement}");
        assert_eq!(
            verdict.destructive_clause, info.destructive_clause,
            "{statement}"
        );
    }
}

#[test]
fn reported_class_does_not_change_policy_decisions() {
    // A recognized-only check: unrecognized statements stay refused on a
    // protected raw profile whatever class they report.
    for statement in [
        "CREATE (n)",
        "CREATE INDEX i FOR (n:L) ON (n.p)",
        "CALL custom.lookup()",
    ] {
        let verdict = classify_statement(statement, NEO4J);
        assert_ne!(verdict.class, StatementClass::Unknown, "{statement}");
        let refusal = evaluate_policy(&verdict, Strictness::ProtectedRaw)
            .expect_err("unrecognized statement stays refused");
        assert_eq!(refusal.code, ErrorCode::DestructiveOperationBlocked);
    }
    let read_prefixed = classify_statement("MATCH (n) CREATE (m)", NEO4J);
    assert!(evaluate_policy(&read_prefixed, Strictness::ProtectedRaw).is_ok());

    // Server-enforced read-only lets an unrecognized statement without a
    // mutation flag through, as before.
    let unknown_procedure = classify_statement("CALL custom.lookup()", NEO4J);
    assert_eq!(unknown_procedure.class, StatementClass::Procedure);
    assert!(
        evaluate_policy(
            &unknown_procedure,
            Strictness::ReadOnly {
                server_enforced: true
            }
        )
        .is_ok()
    );

    // An unrecognized schema statement stays refused on a raw migration step.
    let schema = classify_statement("ALTER TABLE t ADD COLUMN c int", PG);
    assert_eq!(schema.class, StatementClass::Schema);
    assert!(evaluate_policy(&schema, Strictness::MigrationRawProtected).is_err());
}

#[test]
fn ast_classifier_reports_graph_pattern_procedure_and_destructive_classes() {
    let mut create = QueryBuilder::new();
    create.create().node(Some("n"), vec!["Person"]);
    let verdict = classify_ast(&create.build().0);
    assert_eq!(verdict.class, StatementClass::GraphPatternWrite);
    assert_eq!(
        verdict.reason,
        VerdictReason::GraphPatternMutation("CREATE")
    );

    let mut call = QueryBuilder::new();
    call.call_procedure("apoc.create.node", Vec::new());
    let verdict = classify_ast(&call.build().0);
    assert_eq!(verdict.class, StatementClass::Procedure);
    assert_eq!(
        verdict.reason,
        VerdictReason::MutatingProcedure("apoc.create.node".to_string())
    );
    // The decision stays the one of a read-prefixed write.
    assert!(evaluate_policy(&verdict, Strictness::ProtectedRaw).is_ok());

    let mut erase = QueryBuilder::new();
    erase
        .match_node(Some("n"), vec!["Person"])
        .set_property("n", "name", LiteralValue::Null);
    let verdict = classify_ast(&erase.build().0);
    assert_eq!(verdict.class, StatementClass::Destructive);
    assert_eq!(verdict.reason, VerdictReason::DestructiveSetErasure);

    let mut delete = QueryBuilder::new();
    delete
        .match_node(Some("n"), vec!["Person"])
        .detach_delete(vec!["n"]);
    let verdict = classify_ast(&delete.build().0);
    assert_eq!(verdict.class, StatementClass::Destructive);
    assert_eq!(
        verdict.reason,
        VerdictReason::DestructiveClause("DETACH DELETE")
    );
}

const DUCK: GovernanceTarget = GovernanceTarget::DuckPgq;
const MEMGRAPH: GovernanceTarget = GovernanceTarget::CypherMemgraph;

#[test]
fn leading_admin_engine_and_extension_keywords_report_schema() {
    let cases: &[(&str, GovernanceTarget, &str)] = &[
        ("ATTACH DATABASE 'other.db' AS other", DUCK, "ATTACH"),
        ("DETACH DATABASE other", DUCK, "DETACH"),
        ("CHECKPOINT", DUCK, "CHECKPOINT"),
        ("INSTALL httpfs", DUCK, "INSTALL"),
        ("LOAD httpfs", DUCK, "LOAD"),
        ("EXPORT DATABASE 'backup_dir'", DUCK, "EXPORT"),
        ("IMPORT DATABASE 'backup_dir'", DUCK, "IMPORT"),
        ("STORAGE MODE IN_MEMORY_ANALYTICAL", MEMGRAPH, "STORAGE"),
        ("FREE MEMORY", MEMGRAPH, "FREE"),
        ("VACUUM t", PG, "VACUUM"),
        ("SET search_path = public", PG, "SET"),
    ];
    for &(statement, target, keyword) in cases {
        assert_class(
            statement,
            target,
            StatementClass::Schema,
            VerdictReason::SchemaClause(keyword),
        );
    }
}

#[test]
fn leading_copy_reports_schema_and_foreach_load_csv_report_standalone_write() {
    for &(statement, target) in &[("COPY t TO STDOUT", PG), ("COPY t FROM STDIN", PG)] {
        assert_class(
            statement,
            target,
            StatementClass::Schema,
            VerdictReason::SchemaClause("COPY"),
        );
    }
    let cases: &[(&str, GovernanceTarget, &str)] = &[
        (
            "FOREACH (x IN [1, 2] | CREATE (:Item {v: x}))",
            NEO4J,
            "FOREACH",
        ),
        (
            "LOAD CSV FROM 'file:///items.csv' AS row CREATE (:Item {v: row[0]})",
            NEO4J,
            "LOAD",
        ),
    ];
    for &(statement, target, keyword) in cases {
        assert_class(
            statement,
            target,
            StatementClass::StandaloneWrite,
            VerdictReason::StandaloneMutation(keyword),
        );
    }
}

#[test]
fn leading_prepare_and_execute_report_procedure() {
    assert_class(
        "PREPARE q AS SELECT 1",
        PG,
        StatementClass::Procedure,
        VerdictReason::DynamicExecutionBlock("PREPARE"),
    );
    assert_class(
        "EXECUTE q",
        PG,
        StatementClass::Procedure,
        VerdictReason::DynamicExecutionBlock("EXECUTE"),
    );
}

#[test]
fn sql_set_null_is_destructive_and_on_conflict_update_is_destructive() {
    assert_class(
        "UPDATE t SET c = NULL",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveSetErasure,
    );
    assert!(classify_statement("UPDATE t SET c = NULL", PG).contains_destructive);
    assert_class(
        "INSERT INTO t (id, c) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET c = 3",
        PG,
        StatementClass::Destructive,
        VerdictReason::DestructiveCteOrMainVerb("UPDATE"),
    );
}

#[test]
fn bolt_ambiguous_target_uses_cypher_and_falkor_readings() {
    let cr_statement = "MATCH (n) // \rDETACH DELETE n";
    let ambiguous = classify_statement(cr_statement, GovernanceTarget::CypherBoltAmbiguous);
    assert_eq!(ambiguous.class, StatementClass::Destructive);
    assert!(ambiguous.contains_destructive);

    let falkor = classify_statement(cr_statement, GovernanceTarget::CypherFalkorDb);
    assert_eq!(falkor.class, StatementClass::Read);
    assert!(!falkor.contains_destructive);

    let neo4j = classify_statement(cr_statement, NEO4J);
    assert_eq!(neo4j.class, StatementClass::Destructive);
}

#[test]
fn newly_reported_classes_keep_existing_decisions() {
    // Unrecognized statements stay refused on a protected raw profile.
    for (statement, target) in [
        ("COPY t TO STDOUT", PG),
        ("PREPARE q AS SELECT 1", PG),
        ("FOREACH (x IN [1] | CREATE (:Item))", NEO4J),
    ] {
        let verdict = classify_statement(statement, target);
        assert!(!verdict.recognized, "{statement}");
        assert!(
            evaluate_policy(&verdict, Strictness::ProtectedRaw).is_err(),
            "{statement}"
        );
    }
    let pragma = classify_statement("PRAGMA table_info('t')", DUCK);
    assert_eq!(pragma.class, StatementClass::Read);
    assert!(!pragma.recognized);
    assert!(evaluate_policy(&pragma, Strictness::ProtectedRaw).is_ok());
}
