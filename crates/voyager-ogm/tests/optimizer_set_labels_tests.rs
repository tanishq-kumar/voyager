//! Dead-variable pruning must treat `SET n:Label` as a use of `n`.
//!
//! `AstNode::SetLabels` carries no expression handles, so every optimizer walk that
//! only looked at `SetItem` items used to miss the node variable it relabels. Under
//! [`OptimizationLevel::Aggressive`] a generated `_`-prefixed variable that appears
//! only in `SET n:Label` was therefore pruned from its `MATCH`/`MERGE` pattern while
//! the `SET` item still referenced it. These tests pin the variable in place at the
//! Aggressive level across every dialect that can render a `SET` label item.

use voyager_ogm::ast::{
    AstNode, BinaryOp, ExecutionMode, LabelExpression, NodeHandle, QueryAstArena, QueryClause,
};
use voyager_ogm::bulk::{BulkMergeConfig, compile_bulk_merge_split};
use voyager_ogm::error::Error;
use voyager_ogm::optimizer::{AstOptimizer, OptimizationLevel};
use voyager_ogm::{CompileOptions, Dialect, compile};

/// `MATCH (_person_0:Person) SET _person_0:Employee`
///
/// `_person_0` is a generated-looking alias referenced only by the label item.
fn hand_built_set_labels_query() -> (QueryAstArena, NodeHandle) {
    let mut arena = QueryAstArena::new();
    let node = arena.alloc(AstNode::NodePattern {
        variable: Some("_person_0".to_string()),
        label_expression: Some(LabelExpression::Label("Person".to_string())),
        predicates: Vec::new(),
    });
    let match_clause = arena.alloc(AstNode::MatchClause {
        optional: false,
        paths: vec![node],
        where_clause: None,
    });
    let set_labels = arena.alloc(AstNode::SetLabels {
        variable: "_person_0".to_string(),
        labels: vec!["Employee".to_string()],
    });
    let set_clause = arena.alloc(AstNode::SetClause {
        items: vec![set_labels],
    });
    let root = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: vec![
            QueryClause::Match(match_clause),
            QueryClause::Mutation(set_clause),
        ],
    });
    (arena, root)
}

/// `UNWIND $batch AS row MERGE (_person_0:Person {_person_0.id = row.id}) ON CREATE SET _person_0:Employee`
///
/// Mirrors exactly the arena [`compile_bulk_merge_split`] builds for a key-only
/// multi-label bulk upsert: no properties, one extra label, so `SetLabels` is the
/// only `SET` item and `_person_0` is its only reference outside the MERGE pattern.
fn key_only_multilabel_bulk_merge_arena() -> (QueryAstArena, NodeHandle) {
    let mut arena = QueryAstArena::new();
    let node_var = "_person_0";

    let batch_param = arena.alloc(AstNode::Parameter("batch".to_string()));
    let unwind = arena.alloc(AstNode::UnwindClause {
        expression: batch_param,
        alias: "row".to_string(),
    });

    let node_var_ident = arena.alloc(AstNode::Identifier(node_var.to_string()));
    let row_alias_ident = arena.alloc(AstNode::Identifier("row".to_string()));
    let node_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: node_var_ident,
        property: "id".to_string(),
    });
    let row_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: row_alias_ident,
        property: "id".to_string(),
    });
    let key_pred = arena.alloc(AstNode::BinaryExpression {
        left: node_key_prop,
        op: BinaryOp::Eq,
        right: row_key_prop,
    });
    let node_pattern = arena.alloc(AstNode::NodePattern {
        variable: Some(node_var.to_string()),
        label_expression: Some(LabelExpression::Label("Person".to_string())),
        predicates: vec![key_pred],
    });

    let set_labels = arena.alloc(AstNode::SetLabels {
        variable: node_var.to_string(),
        labels: vec!["Employee".to_string()],
    });
    let merge_clause = arena.alloc(AstNode::MergeClause {
        path: node_pattern,
        on_create_set: vec![set_labels],
        on_match_set: Vec::new(),
    });

    let root = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: vec![
            QueryClause::Unwind(unwind),
            QueryClause::Mutation(merge_clause),
        ],
    });
    (arena, root)
}

fn aggressive_options() -> CompileOptions {
    CompileOptions::new().with_optimization_level(OptimizationLevel::Aggressive)
}

#[test]
fn test_hand_built_set_labels_variable_survives_aggressive_pruning() {
    let (mut arena, root) = hand_built_set_labels_query();

    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();
    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with("dead_variable_pruning")),
        "SET n:Label is a use of n, so no dead-variable pruning must happen, got: {:?}",
        report.changes
    );

    let compiled = compile((arena, root), Dialect::Cypher, &aggressive_options()).unwrap();
    assert_eq!(
        compiled.statement, "MATCH (_person_0:Person) SET _person_0:Employee",
        "the variable referenced by SET _person_0:Employee must stay bound"
    );
}

#[test]
fn test_hand_built_set_labels_variable_survives_every_cypher_family_aggressive() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let (arena, root) = hand_built_set_labels_query();
        let compiled = compile((arena, root), dialect.clone(), &aggressive_options())
            .unwrap_or_else(|error| panic!("{dialect} must compile SET n:Label: {error}"));
        assert!(
            compiled.statement.contains("(_person_0:Person)"),
            "{dialect}: expected the SET label target to stay bound in the MATCH, got: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("SET _person_0:Employee"),
            "{dialect}: expected the SET label item to keep its variable, got: {}",
            compiled.statement
        );
    }
}

#[test]
fn test_hand_built_set_labels_rejected_dialects_report_unsupported_feature() {
    // Apache AGE vertices hold exactly one label and ISO GQL has no `SET` label form;
    // SQL/PGQ and DuckPGQ accept no DML mutation at all. Every one of them must reject
    // the query, and the rejection must still name the dialect.
    for (dialect, reason) in [
        (
            Dialect::Age {
                graph_name: "voyager_graph".to_string(),
            },
            "exactly one label",
        ),
        (Dialect::IsoGql, "no SET label form"),
        (Dialect::SqlPgq, "read-only query operator"),
        (Dialect::DuckPgq, "read-only query operator"),
    ] {
        let (arena, root) = hand_built_set_labels_query();
        let error = compile((arena, root), dialect.clone(), &aggressive_options())
            .expect_err(&format!("{dialect} must reject SET n:Label"));
        match error {
            Error::UnsupportedFeature {
                dialect: name,
                feature,
            } => {
                assert_eq!(name, dialect.canonical_name(), "unexpected dialect name");
                assert!(
                    feature.contains(reason),
                    "{dialect}: expected the diagnostic to mention {reason:?}, got: {feature}"
                );
            }
            other => panic!("{dialect}: expected UnsupportedFeature, got {other:?}"),
        }
    }
}

#[test]
fn test_key_only_multilabel_bulk_merge_keeps_variable_at_aggressive() {
    let config = BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &[],
        create_only_properties: &[],
        extra_labels: &["Employee"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "cypher",
        graph_name: None,
    };
    let unoptimized = compile_bulk_merge_split(&config).unwrap();
    assert_eq!(
        unoptimized.statement,
        "UNWIND $batch AS row MERGE (_person_0:Person {id: row.id}) \
         ON CREATE SET _person_0:Employee"
    );

    // At Aggressive the passes inline the equality key into the pattern map, and the only
    // reference left to `_person_0` outside that pattern is the label item. Pruning it
    // would leave `ON CREATE SET :Employee` behind, which no engine accepts, so the
    // Aggressive text must stay byte-identical to the text the SDK compiler emits.
    let (arena, root) = key_only_multilabel_bulk_merge_arena();
    let optimized = compile((arena, root), Dialect::Cypher, &aggressive_options()).unwrap();
    assert_eq!(
        optimized.statement, unoptimized.statement,
        "Aggressive optimization must not rewrite a bulk MERGE that relabels its node"
    );
}

#[test]
fn test_key_only_multilabel_bulk_merge_survives_aggressive_on_cypher_family() {
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let (arena, root) = key_only_multilabel_bulk_merge_arena();
        let compiled = compile((arena, root), dialect.clone(), &aggressive_options())
            .unwrap_or_else(|error| panic!("{dialect} must compile the bulk MERGE: {error}"));
        assert!(
            compiled.statement.contains("MERGE (_person_0:Person"),
            "{dialect}: the merged variable was pruned, got: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("SET _person_0:Employee"),
            "{dialect}: the create-only label item lost its variable, got: {}",
            compiled.statement
        );
    }
}
