//! Unit, golden and negative tests for single-hop edge property equality pushdown.

use std::collections::HashMap;

use voyager_ogm::ast::{BinaryOp, LiteralValue, UnaryOp};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile_with_report};
use voyager_ogm::optimizer::{OptimizationLevel, OptimizerRule};

const REPORT_ENTRY: &str =
    "edge_predicate_pushdown: hoisted `r.since` equality into inline edge pattern";
const REPORT_PREFIX: &str = "edge_predicate_pushdown:";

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

fn build_positive(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .where_eq("r", "since", 2020i64);
    builder
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_optional(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder
        .optional_match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .where_eq("r", "since", 2020i64);
    builder
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_previous_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .r#match()
        .match_node(Some("c"), vec!["Person"])
        .where_eq("r", "since", 2020i64);
    builder
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_edge_after_optional_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"]);
    builder
        .optional_match()
        .node(Some("b"), vec!["Person"])
        .to(vec!["KNOWS"], Some("x"))
        .node(Some("c"), vec!["Person"]);
    builder
        .r#match()
        .match_node(Some("d"), vec!["Person"])
        .where_eq("r", "since", 2020i64);
    builder
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_edge_after_unknown_clause(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut inner = QueryBuilder::new();
    let c = inner.match_node(Some("c"), vec!["Person"]).ident("c");
    inner.r#return().select_expr(c, Some("c"));
    builder.call_subquery(inner, Vec::new());
    builder
        .r#match()
        .match_node(Some("d"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r2"))
        .node(Some("e"), vec!["Person"])
        .where_eq("r2", "since", 2020i64);
    builder
        .field("a", "name", Some("an"))
        .field("e", "name", Some("en"));
}

fn build_mixed_conjunct(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"]);
    let since = builder.prop("r", "since");
    let year = builder.literal(2020i64);
    let left = builder.binary_expr(since, BinaryOp::Eq, year);
    let weight = builder.prop("r", "weight");
    let five = builder.literal(5i64);
    let right = builder.binary_expr(weight, BinaryOp::Gt, five);
    let predicate = builder.binary_expr(left, BinaryOp::And, right);
    builder
        .where_expr(predicate)
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_reversed(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"]);
    let since = builder.prop("r", "since");
    let year = builder.literal(2020i64);
    let predicate = builder.binary_expr(year, BinaryOp::Eq, since);
    builder.where_expr(predicate).field("a", "name", Some("an"));
}

fn assert_no_edge_report(changes: &[String]) {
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
            vec![OptimizerRule::EdgePredicatePushdown],
        );
        match (on, off) {
            (
                Ok((on_statement, on_parameters, on_changes)),
                Ok((off_statement, off_parameters, off_changes)),
            ) => {
                assert_eq!(
                    on_statement, off_statement,
                    "{dialect_name} {shape}: ineligible edge predicate must keep text"
                );
                assert_eq!(
                    on_parameters, off_parameters,
                    "{dialect_name} {shape}: ineligible edge predicate must keep parameters"
                );
                assert_no_edge_report(&on_changes);
                assert_no_edge_report(&off_changes);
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
fn golden_edge_pushdown_on_all_seven_dialects() {
    let cypher =
        "MATCH (a:Person)-[r:KNOWS {since: $__v0}]->(b:Person) RETURN a.name AS an, b.name AS bn";
    let age = "SELECT * FROM cypher('age_graph', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.since = $__v0 RETURN a.name AS an, b.name AS bn $$, %s) AS (\"an\" agtype, \"bn\" agtype)";
    let pgq = "SELECT * FROM GRAPH_TABLE (g MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\" WHERE \"r\".\"since\" = $__v0]-> (\"b\" IS \"Person\") COLUMNS (\"a\".\"name\" AS \"an\", \"b\".\"name\" AS \"bn\"))";
    for (name, dialect) in all_dialects() {
        let expected = match name {
            "cypher" | "cypher_25" | "falkordb" | "iso_gql" => cypher,
            "age" => age,
            "sql_pgq" | "duck_pgq" => pgq,
            other => panic!("unexpected dialect {other}"),
        };
        let (statement, parameters, changes) = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} compile failed: {error}"));
        assert_eq!(statement, expected, "{name}");
        assert_eq!(parameters.get("__v0"), Some(&LiteralValue::Int64(2020)));
        assert_eq!(changes, vec![REPORT_ENTRY.to_string()], "{name}");
        let off_expected = match name {
            "cypher" | "cypher_25" | "falkordb" | "iso_gql" => {
                "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.since = $__v0 RETURN a.name AS an, b.name AS bn"
            }
            "age" => age,
            "sql_pgq" | "duck_pgq" => {
                "SELECT * FROM GRAPH_TABLE (g MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"b\" IS \"Person\") WHERE \"r\".\"since\" = $__v0 COLUMNS (\"a\".\"name\" AS \"an\", \"b\".\"name\" AS \"bn\"))"
            }
            other => panic!("unexpected dialect {other}"),
        };
        let (off_statement, _, off_changes) = compile_with(
            build_positive,
            dialect,
            OptimizationLevel::Standard,
            vec![OptimizerRule::EdgePredicatePushdown],
        )
        .expect("disabled compile");
        assert_eq!(off_statement, off_expected, "{name} rule off");
        assert_no_edge_report(&off_changes);
    }
}

#[test]
fn rewrites_reversed_optional_and_mixed_conjuncts() {
    for (name, dialect) in all_dialects() {
        let (statement, _, changes) = compile_with(
            build_reversed,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} reversed: {error}"));
        assert!(
            statement.contains("since: $__v0")
                || statement.contains("\"since\" = $__v0")
                || statement.contains(".since = $__v0")
                || statement.contains("$__v0 = \"r\".\"since\""),
            "{name} reversed not rewritten: {statement}"
        );
        assert_eq!(changes.len(), 1, "{name} reversed changes: {changes:?}");
        assert!(changes[0].starts_with(REPORT_PREFIX));
    }

    let (optional, _, _) = compile_with(
        build_optional,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("optional compile");
    assert_eq!(
        optional,
        "MATCH (a:Person) OPTIONAL MATCH (a:Person)-[r:KNOWS {since: $__v0}]->(b:Person) RETURN a.name AS an, b.name AS bn"
    );

    let (mixed, _, changes) = compile_with(
        build_mixed_conjunct,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("mixed compile");
    assert_eq!(
        mixed,
        "MATCH (a:Person)-[r:KNOWS {since: $__v0}]->(b:Person) WHERE r.weight > $__v1 RETURN a.name AS an, b.name AS bn"
    );
    assert_eq!(changes, vec![REPORT_ENTRY.to_string()]);
}

#[test]
fn disabled_rule_restores_the_unoptimized_text() {
    for (name, dialect) in all_dialects() {
        let baseline = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::None,
            vec![],
        )
        .unwrap_or_else(|error| panic!("{name} baseline: {error}"));
        let disabled = compile_with(
            build_positive,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::EdgePredicatePushdown],
        )
        .unwrap_or_else(|error| panic!("{name} disabled: {error}"));
        assert_eq!(disabled.0, baseline.0, "{name} text");
        assert_eq!(disabled.1, baseline.1, "{name} parameters");
        assert_no_edge_report(&disabled.2);
    }
}

#[test]
fn never_rewrites_an_edge_bound_by_an_earlier_clause() {
    assert_rule_does_not_fire("previous match owns the edge", build_previous_match);
    assert_rule_does_not_fire(
        "optional match after earlier match owns the edge",
        build_edge_after_optional_match,
    );
    assert_rule_does_not_fire(
        "call subquery before later match",
        build_edge_after_unknown_clause,
    );
}

#[test]
fn never_rewrites_variable_length_edges() {
    assert_rule_does_not_fire("variable length edge", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .where_eq("r", "since", 2020i64);
        builder.field("a", "name", Some("an"));
    });
    assert_rule_does_not_fire("one to one quantified named edge", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 1)
            .node(Some("b"), vec!["Person"])
            .where_eq("r", "since", 2020i64);
        builder.field("a", "name", Some("an"));
    });
}

#[test]
fn never_rewrites_null_parameters_or_non_equality() {
    assert_rule_does_not_fire("null literal", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .where_eq("r", "since", LiteralValue::Null);
        builder.field("a", "name", Some("an"));
    });
    assert_rule_does_not_fire("named parameter", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let since = builder.prop("r", "since");
        let param = builder.param("since");
        let predicate = builder.binary_expr(since, BinaryOp::Eq, param);
        builder.where_expr(predicate);
        builder.field("a", "name", Some("an"));
    });
    for op in [
        BinaryOp::Neq,
        BinaryOp::Lt,
        BinaryOp::Lte,
        BinaryOp::Gt,
        BinaryOp::Gte,
        BinaryOp::In,
        BinaryOp::NotIn,
        BinaryOp::Add,
        BinaryOp::Concat,
    ] {
        assert_rule_does_not_fire("non-equality comparison", move |builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("r"))
                .node(Some("b"), vec!["Person"]);
            let since = builder.prop("r", "since");
            let value = if matches!(op, BinaryOp::In | BinaryOp::NotIn) {
                builder.literal(LiteralValue::List(vec![LiteralValue::Int64(2020)]))
            } else {
                builder.literal(2020i64)
            };
            let predicate = builder.binary_expr(since, op, value);
            builder.where_expr(predicate);
            builder.field("a", "name", Some("an"));
        });
    }
    assert_rule_does_not_fire("unary is null", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let since = builder.prop("r", "since");
        let predicate = builder.unary_expr(UnaryOp::IsNull, since);
        builder.where_expr(predicate);
        builder.field("a", "name", Some("an"));
    });
}

#[test]
fn never_rewrites_non_scalar_or_non_finite_values() {
    let non_scalar = [
        LiteralValue::List(vec![LiteralValue::Int64(1)]),
        LiteralValue::Map(vec![("a".to_string(), LiteralValue::Int64(1))]),
        LiteralValue::Date("2020-01-01".to_string()),
        LiteralValue::Point2D {
            srid: 4326,
            x: 1.0,
            y: 2.0,
        },
        LiteralValue::Float64(f64::NAN),
        LiteralValue::Float64(f64::INFINITY),
        LiteralValue::Float64(f64::NEG_INFINITY),
    ];
    for value in non_scalar {
        assert_rule_does_not_fire("non-scalar or non-finite value", move |builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("r"))
                .node(Some("b"), vec!["Person"])
                .where_eq("r", "since", value.clone());
            builder.field("a", "name", Some("an"));
        });
    }
    assert_rule_does_not_fire("unary negative value", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let since = builder.prop("r", "since");
        let param = builder.param("x");
        let negated = builder.unary_expr(UnaryOp::Neg, param);
        let predicate = builder.binary_expr(since, BinaryOp::Eq, negated);
        builder.where_expr(predicate);
        builder.field("a", "name", Some("an"));
    });
    assert_rule_does_not_fire("function value", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let since = builder.prop("r", "since");
        let year = builder.literal("2020");
        let call = builder.function("toInteger", vec![year]);
        let predicate = builder.binary_expr(since, BinaryOp::Eq, call);
        builder.where_expr(predicate);
        builder.field("a", "name", Some("an"));
    });
}

#[test]
fn never_rewrites_duplicate_property_key_or_edge_without_matching_variable() {
    assert_rule_does_not_fire("duplicate inline key", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], Some("r"), vec![("since", 2021i64)])
            .node(Some("b"), vec!["Person"])
            .where_eq("r", "since", 2020i64);
        builder.field("a", "name", Some("an"));
    });
    assert_rule_does_not_fire("target variable is another node", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .where_eq("b", "since", 2020i64);
        builder.field("a", "name", Some("an"));
    });
}

#[test]
fn edge_predicate_inside_subquery_is_not_rewritten_by_this_rule() {
    let build = |builder: &mut QueryBuilder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let body = builder.subquery(|sub| {
            sub.match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("r"))
                .node(Some("b"), vec!["Person"])
                .where_eq("r", "since", 2020i64);
        });
        let exists = builder.exists_subquery(body);
        builder.where_expr(exists);
        builder.field("a", "name", Some("an"));
    };
    for (name, dialect) in all_dialects() {
        let on = compile_with(
            build,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::SubqueryPredicatePushdown],
        );
        let off = compile_with(
            build,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![
                OptimizerRule::EdgePredicatePushdown,
                OptimizerRule::SubqueryPredicatePushdown,
            ],
        );
        match (on, off) {
            (
                Ok((on_statement, on_parameters, on_changes)),
                Ok((off_statement, off_parameters, _)),
            ) => {
                assert_eq!(on_statement, off_statement, "{name}");
                assert_eq!(on_parameters, off_parameters, "{name}");
                assert_no_edge_report(&on_changes);
            }
            (Err(on), Err(off)) => assert_eq!(on, off, "{name}"),
            (on, off) => panic!("{name}: outcome changed: {on:?} vs {off:?}"),
        }
    }
}
