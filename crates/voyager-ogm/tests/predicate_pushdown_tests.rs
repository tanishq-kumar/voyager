//! Unit, golden and negative tests for node predicate pushdown scope.

use std::collections::HashMap;

use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile_with_report};
use voyager_ogm::optimizer::{OptimizationLevel, OptimizerRule};

const REPORT_PREFIX: &str = "predicate_pushdown:";

fn all_dialects() -> Vec<(&'static str, Dialect)> {
    vec![
        ("cypher", Dialect::Cypher),
        ("cypher_25", Dialect::Cypher25),
        ("falkordb", Dialect::FalkorDb),
        (
            "age",
            Dialect::Age {
                graph_name: "age_graph".to_string(),
            },
        ),
        ("iso_gql", Dialect::IsoGql),
        ("sql_pgq", Dialect::SqlPgq),
        ("duck_pgq", Dialect::DuckPgq),
    ]
}

type Compiled = (String, HashMap<String, LiteralValue>, Vec<String>);

fn compile_with<F: FnOnce(&mut QueryBuilder)>(
    build: F,
    dialect: Dialect,
    level: OptimizationLevel,
    disabled: Vec<OptimizerRule>,
) -> Result<Compiled, String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let graph_name = if matches!(&dialect, Dialect::Age { .. }) {
        "age_graph"
    } else {
        "g"
    };
    let options = CompileOptions::default()
        .with_optimization_level(level)
        .with_optimization_report(true)
        .with_disabled_rules(disabled)
        .with_graph_name(graph_name);
    compile_with_report(builder, dialect, &options)
        .map(|(compiled, report)| (compiled.statement, compiled.parameters, report.changes))
        .map_err(|error| error.to_string())
}

fn build_own_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("Alice".into()))
        .field("a", "name", Some("name"));
}

fn build_optional_own_match(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder
        .optional_match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("x"))
        .node(Some("b"), vec!["Person"])
        .where_eq("b", "name", LiteralValue::String("B".into()));
    builder
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_optional_between(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder
        .optional_match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("x"))
        .node(Some("b"), vec!["Person"]);
    builder
        .r#match()
        .node(Some("d"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("A".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_erroring_optional(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let name = builder.prop("a", "name");
    let a = builder.literal(LiteralValue::String("A".into()));
    let when = builder.binary_expr(name, BinaryOp::Eq, a);
    let then = builder.literal(LiteralValue::Bool(true));
    let left = builder.prop("a", "name");
    let right = builder.prop("a", "name");
    let diff = builder.binary_expr(left, BinaryOp::Sub, right);
    let one = builder.literal(LiteralValue::Int64(1));
    let division = builder.binary_expr(one, BinaryOp::Div, diff);
    let zero = builder.literal(LiteralValue::Int64(0));
    let otherwise = builder.binary_expr(division, BinaryOp::Eq, zero);
    let case = builder.case_when(None, vec![(when, then)], Some(otherwise));
    builder
        .optional_match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("x"))
        .node(Some("b"), vec!["Person"])
        .where_expr(case);
    builder
        .r#match()
        .node(Some("d"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("A".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_cross_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .match_node(Some("d"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("A".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_earlier_bound_reused(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("x"))
        .node(Some("b"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("A".into()))
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_unknown_clause_before(builder: &mut QueryBuilder) {
    builder.match_node(Some("seed"), vec!["Person"]);
    let mut inner = QueryBuilder::new();
    let c = inner.match_node(Some("c"), vec!["Person"]).ident("c");
    inner.r#return().select_expr(c, Some("c"));
    builder.call_subquery(inner, Vec::new());
    builder
        .match_node(Some("a"), vec!["Person"])
        .where_eq("a", "name", LiteralValue::String("A".into()))
        .field("a", "name", Some("name"));
}

fn assert_no_predicate_report(changes: &[String]) {
    assert!(
        !changes
            .iter()
            .any(|change| change.starts_with(REPORT_PREFIX)),
        "{changes:?}"
    );
}

fn assert_rule_does_not_fire(shape: &str, build: impl Fn(&mut QueryBuilder)) {
    for (dialect_name, dialect) in all_dialects() {
        let on = compile_with(&build, dialect.clone(), OptimizationLevel::Standard, vec![]);
        let off = compile_with(
            &build,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::PredicatePushdown],
        );
        match (on, off) {
            (
                Ok((on_statement, on_parameters, on_changes)),
                Ok((off_statement, off_parameters, off_changes)),
            ) => {
                assert_eq!(
                    on_statement, off_statement,
                    "{dialect_name} {shape}: ineligible node predicate must keep text"
                );
                assert_eq!(
                    on_parameters, off_parameters,
                    "{dialect_name} {shape}: ineligible node predicate must keep parameters"
                );
                assert_no_predicate_report(&on_changes);
                assert_no_predicate_report(&off_changes);
            }
            (Err(on), Err(off)) => assert_eq!(
                on, off,
                "{dialect_name} {shape}: ineligible shape must fail identically"
            ),
            (on, off) => {
                panic!("{dialect_name} {shape}: changed compile outcome: on={on:?} off={off:?}")
            }
        }
    }
}

#[test]
fn hoists_within_the_owning_match_only() {
    for (dialect_name, dialect) in all_dialects() {
        let (statement, parameters, changes) = compile_with(
            build_own_match,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{dialect_name} own match compile failed: {error}"));
        assert!(
            changes
                .iter()
                .any(|change| change.starts_with(REPORT_PREFIX)),
            "{dialect_name}: expected a predicate_pushdown report entry, got {changes:?}"
        );
        assert_eq!(
            parameters.get("__v0"),
            Some(&LiteralValue::String("Alice".into())),
            "{dialect_name}"
        );
        let (off_statement, _, off_changes) = compile_with(
            build_own_match,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::PredicatePushdown],
        )
        .expect("disabled compile");
        assert_no_predicate_report(&off_changes);
        assert!(
            off_statement.contains("WHERE") && off_statement.contains("$__v0"),
            "{dialect_name}: disabled rule must leave WHERE intact: {off_statement}"
        );
        if dialect_name != "age" {
            assert_ne!(statement, off_statement, "{dialect_name}");
        }
    }
}

#[test]
fn golden_owning_match_pushdown_on_cypher() {
    let (statement, parameters, changes) = compile_with(
        build_own_match,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("cypher compile");
    assert_eq!(
        statement,
        "MATCH (a:Person {name: $__v0}) RETURN a.name AS name"
    );
    assert_eq!(
        parameters.get("__v0"),
        Some(&LiteralValue::String("Alice".into()))
    );
    assert_eq!(
        changes,
        vec![
            "predicate_pushdown: hoisted `a.name` equality into inline node pattern".to_string(),
            "boolean_simplification: eliminated empty WHERE clause after predicate pushdown"
                .to_string()
        ]
    );
}

#[test]
fn hoists_inside_its_own_optional_match() {
    let (_, _, changes) = compile_with(
        build_optional_own_match,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("optional own match compile");
    assert!(
        changes
            .iter()
            .any(|change| change.starts_with(REPORT_PREFIX)),
        "{changes:?}"
    );
}

#[test]
fn never_moves_a_where_across_an_optional_match() {
    assert_rule_does_not_fire("optional match between", build_optional_between);
    assert_rule_does_not_fire("erroring optional match between", build_erroring_optional);
}

#[test]
fn never_moves_a_where_into_an_earlier_or_unknown_clause() {
    assert_rule_does_not_fire("earlier MATCH binds target", build_cross_match);
    assert_rule_does_not_fire(
        "target bound earlier and reused",
        build_earlier_bound_reused,
    );
    assert_rule_does_not_fire("unknown clause before target", build_unknown_clause_before);
}
