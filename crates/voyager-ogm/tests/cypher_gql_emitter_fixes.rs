//! Regression tests for the Cypher / ISO GQL emitter fixes: `fn.power`, duplicated
//! ISO GQL `UPSERT SET` assignments, and FalkorDB existential subqueries.

use voyager_ogm::Error;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::{AgeEmitter, CypherEmitter, IsoGqlEmitter};
use voyager_ogm::visitor::AstVisitor;

fn power_builder() -> (
    voyager_ogm::ast::QueryAstArena,
    voyager_ogm::ast::NodeHandle,
) {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let age = builder.prop("p", "age");
    let exponent = builder.literal(2);
    let power = builder.function("power", vec![age, exponent]);
    builder.r#return().custom_expr(power, Some("v"));
    builder.build()
}

#[test]
fn power_emits_infix_exponentiation_for_cypher() {
    let (arena, root) = power_builder();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN (p.age ^ $__v0) AS v"
    );
}

#[test]
fn power_emits_infix_exponentiation_for_age() {
    let (arena, root) = power_builder();
    let mut emitter = AgeEmitter::new("age_graph");
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert!(compiled.statement.contains("(p.age ^ $__v0) AS v"));
    assert!(!compiled.statement.contains("power("));
}

#[test]
fn power_stays_a_function_call_for_iso_gql() {
    // ISO GQL inherits SQL's `POWER(numeric, numeric)` function, so the Cypher
    // infix rewrite must not leak into the GQL emitter.
    let (arena, root) = power_builder();
    let mut emitter = IsoGqlEmitter::new();
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) RETURN power(p.age, $__v0) AS v"
    );
}

#[test]
fn iso_gql_merge_emits_each_set_assignment_once() {
    let mut builder = QueryBuilder::new();
    builder
        .merge()
        .node(Some("p"), vec!["Person"])
        .on_create_set("p", "name", "Ada")
        .on_create_set("p", "age", 36)
        .on_match_set("p", "name", "Ada")
        .on_match_set("p", "age", 36);

    let (arena, root) = builder.build();

    let mut emitter = IsoGqlEmitter::new();
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "UPSERT (p:Person) SET p.name = $__v0, p.age = $__v1"
    );
    assert_eq!(compiled.parameters.len(), 2);
}

fn exists_builder() -> (
    voyager_ogm::ast::QueryAstArena,
    voyager_ogm::ast::NodeHandle,
) {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("u"), vec!["User"]);
    let sub_path = builder.subquery(|q| {
        q.node_var("u")
            .to_types(vec!["AUTHORED"])
            .node(Some("p"), vec!["Post"]);
    });
    let exists = builder.exists_subquery(sub_path);
    builder.where_expr(exists).r#return();
    builder.select_property("u", "name", None::<&str>);
    builder.build()
}

#[test]
fn generic_cypher_still_emits_exists_subquery() {
    let (arena, root) = exists_builder();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter.visit_query(&arena, root).unwrap();
    assert!(compiled.statement.contains("EXISTS { MATCH"));
}

#[test]
fn falkordb_rejects_exists_subquery_at_compile_time() {
    let (arena, root) = exists_builder();
    let mut emitter = CypherEmitter::new().for_falkordb();
    match emitter.visit_query(&arena, root) {
        Err(Error::UnsupportedFeature { dialect, feature }) => {
            assert_eq!(dialect, "falkordb");
            assert!(feature.contains("EXISTS"), "feature was: {feature}");
        }
        other => panic!("expected UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn falkordb_rejects_count_subquery_at_compile_time() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("u"), vec!["User"]);
    let sub_path = builder.subquery(|q| {
        q.node(Some("f"), vec!["User"]);
    });
    let count = builder.count_subquery(sub_path);
    builder.r#return().custom_expr(count, Some("friends"));
    let (arena, root) = builder.build();

    let mut emitter = CypherEmitter::new().for_falkordb();
    match emitter.visit_query(&arena, root) {
        Err(Error::UnsupportedFeature { dialect, feature }) => {
            assert_eq!(dialect, "falkordb");
            assert!(feature.contains("COUNT"), "feature was: {feature}");
        }
        other => panic!("expected UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn falkordb_rejects_label_expressions_it_cannot_parse() {
    use voyager_ogm::ast::LabelExpression;

    for expression in ["Person | Company", "!Inactive"] {
        let mut builder = QueryBuilder::new();
        let expr = LabelExpression::parse(expression).expect("label expression");
        builder
            .node_expr(Some("n"), expr)
            .select_property("n", "name", None::<&str>);
        let (arena, root) = builder.build();
        let mut emitter = CypherEmitter::new().for_falkordb();
        match emitter.visit_query(&arena, root) {
            Err(Error::UnsupportedFeature { dialect, feature }) => {
                assert_eq!(dialect, "falkordb");
                assert!(
                    feature.contains("Label expressions"),
                    "{expression}: {feature}"
                );
            }
            other => panic!("{expression}: expected UnsupportedFeature, got {other:?}"),
        }
    }

    // A pure conjunction stays supported.
    let mut builder = QueryBuilder::new();
    let expr = LabelExpression::And(
        Box::new(LabelExpression::label("Person")),
        Box::new(LabelExpression::label("Admin")),
    );
    builder
        .node_expr(Some("n"), expr)
        .select_property("n", "name", None::<&str>);
    let (arena, root) = builder.build();
    let compiled = CypherEmitter::new()
        .for_falkordb()
        .visit_query(&arena, root)
        .expect("label conjunction is supported");
    assert!(
        compiled.statement.contains(":Person:Admin"),
        "{}",
        compiled.statement
    );
}
