//! Unit and golden tests for pass-through `WITH` predicate pushdown.

use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{
    CompileOptions, Dialect, compile, compile_with_report as compile_query_with_report,
};
use voyager_ogm::optimizer::{OptimizationLevel, OptimizerRule};

const REPORT_PREFIX: &str = "with_predicate_pushdown:";

fn compile_cypher(build: impl FnOnce(&mut QueryBuilder)) -> String {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("compile")
        .statement
}

fn compile_with_rules(
    build: impl FnOnce(&mut QueryBuilder),
    dialect: Dialect,
    options: &CompileOptions,
) -> Result<String, String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    compile(builder, dialect, options)
        .map(|compiled| compiled.statement)
        .map_err(|error| error.to_string())
}

fn without_rule() -> CompileOptions {
    CompileOptions::default().without_rule(OptimizerRule::WithPredicatePushdown)
}

fn assert_not_pushed(name: &str, build: impl FnOnce(&mut QueryBuilder) + Copy) {
    let with_rule = compile_cypher(build);
    let baseline = compile_with_rules(build, Dialect::Cypher, &without_rule()).unwrap();
    assert_eq!(
        with_rule, baseline,
        "{name}: ineligible WITH must compile byte-identically with the rule on and off"
    );
    let none = compile_with_rules(
        build,
        Dialect::Cypher,
        &CompileOptions::default().with_optimization_level(OptimizationLevel::None),
    )
    .unwrap();
    assert_eq!(
        with_rule, none,
        "{name}: ineligible WITH must compile byte-identically at OptimizationLevel::None"
    );
}

fn build_join_with_where(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"]);
    let age = builder.prop("b", "age");
    let minimum = builder.literal(LiteralValue::Int64(30));
    let predicate = builder.binary_expr(age, BinaryOp::Gt, minimum);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_join_with_unknown_param(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"]);
    let age = builder.prop("b", "age");
    let minimum = builder.param("min");
    let predicate = builder.binary_expr(age, BinaryOp::Gt, minimum);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

#[test]
fn pushes_predicate_into_preceding_match() {
    let statement = compile_cypher(build_join_with_where);
    assert_eq!(
        statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.age > $__v0 WITH a, b RETURN a.name AS a_name, b.name AS b_name"
    );
}

#[test]
fn push_keeps_literal_parameter_and_report_entry() {
    let mut builder = QueryBuilder::new();
    build_join_with_where(&mut builder);
    let options = CompileOptions::default().with_optimization_report(true);
    let (compiled, report) =
        compile_query_with_report(builder, Dialect::Cypher, &options).expect("compile");
    assert!(compiled.statement.contains("WHERE b.age > $__v0"));
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(30))
    );
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.starts_with(REPORT_PREFIX)),
        "{:?}",
        report.changes
    );
}

#[test]
fn unknown_named_parameter_is_never_pushed() {
    assert_not_pushed("unknown named parameter", build_join_with_unknown_param);
    let statement = compile_cypher(build_join_with_unknown_param);
    assert_eq!(
        statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.age > $min RETURN a.name AS a_name, b.name AS b_name"
    );
}

#[test]
fn disabled_rule_restores_the_with_filter() {
    let mut builder = QueryBuilder::new();
    build_join_with_where(&mut builder);
    let options = without_rule().with_optimization_report(true);
    let (compiled, report) =
        compile_query_with_report(builder, Dialect::Cypher, &options).expect("compile");
    assert_eq!(
        compiled.statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.age > $__v0 RETURN a.name AS a_name, b.name AS b_name"
    );
    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with(REPORT_PREFIX)),
        "{:?}",
        report.changes
    );
}

#[test]
fn never_fires_into_optional_match() {
    assert_not_pushed("optional match", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn never_fires_when_an_earlier_optional_match_precedes_the_target() {
    assert_not_pushed("optional match before target match", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node(Some("a"), Vec::<String>::new())
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#match()
            .match_node(Some("c"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .field("c", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"))
            .field("b", "name", Some("bn"))
            .field("c", "name", Some("cn"));
    });
}

#[test]
fn optional_match_before_a_previous_with_does_not_block_the_next_part() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node(Some("a"), Vec::<String>::new())
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .r#match()
            .match_node(Some("c"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("c", "", None::<&str>)
            .where_gt("c", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"))
            .field("c", "name", Some("cn"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person) OPTIONAL MATCH (a)-[r:KNOWS]->(b:Person) WITH a, b MATCH (c:Person) WHERE c.age > $__v0 WITH a, c RETURN a.name AS an, c.name AS cn"
    );
}

#[test]
fn never_fires_across_let_or_filter() {
    assert_not_pushed("let barrier", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
        let one = builder.literal(LiteralValue::Int64(1));
        let division = builder.math_expr(one, BinaryOp::Div, denominator);
        builder
            .let_("x", division)
            .r#with()
            .field("a", "", None::<&str>)
            .field("x", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"))
            .field("x", "", Some("x"));
    });
    assert_not_pushed("filter barrier", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let filter = builder.binary_expr(age, BinaryOp::Gt, twenty);
        builder
            .filter_(filter)
            .r#with()
            .field("a", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"));
    });
}

#[test]
fn pushes_into_nearest_match_with_an_earlier_match() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .r#match()
            .match_node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"))
            .field("b", "name", Some("bn"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person) MATCH (b:Person) WHERE b.age > $__v0 WITH a, b RETURN a.name AS an, b.name AS bn"
    );
}

#[test]
fn never_fires_across_aggregation() {
    assert_not_pushed("aggregation", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .select_property_aggregate(
                "b",
                "age",
                voyager_ogm::ast::AggregationFunc::Count,
                Some("c"),
            )
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn never_fires_across_distinct() {
    assert_not_pushed("distinct", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .distinct(true)
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn never_fires_across_pagination() {
    assert_not_pushed("order by", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .order_by_asc("b", "age")
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
    assert_not_pushed("skip", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .skip(1)
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
    assert_not_pushed("limit", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .limit(2)
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
}

#[test]
fn never_fires_with_renamed_or_new_variables() {
    assert_not_pushed("renamed projection", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "age", Some("b_age"))
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("alias introduced by WITH", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "age", Some("b_age"))
            .where_gt("b_age", "value", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("bare variable renamed", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", Some("c"))
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"))
            .field("c", "name", Some("cn"));
    });
}

#[test]
fn never_fires_with_computed_or_map_projection_items() {
    assert_not_pushed("computed arithmetic projection", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
        let one = builder.literal(LiteralValue::Int64(1));
        let division = builder.math_expr(one, BinaryOp::Div, denominator);
        let a = builder.ident("a");
        builder
            .r#with()
            .select_expr(a, None::<&str>)
            .select_expr(division, Some("x"))
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"))
            .field("x", "", Some("x"));
    });
    assert_not_pushed("nondeterministic projection", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let a = builder.ident("a");
        let random = builder.function("rand", Vec::new());
        builder
            .r#with()
            .select_expr(a, None::<&str>)
            .select_expr(random, Some("r"))
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"))
            .field("r", "", Some("r"));
    });
    assert_not_pushed("wildcard with extra projection", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .r#with()
            .select_wildcard()
            .field("a", "age", Some("extra_age"))
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("map projection item", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let a = builder.ident("a");
        let map = builder.map_projection(
            a,
            vec![voyager_ogm::ast::MapProjectionElement::Property(
                "age".to_string(),
            )],
        );
        builder
            .r#with()
            .select_expr(a, None::<&str>)
            .select_expr(map, Some("m"))
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"))
            .field("m", "", Some("m"));
    });
}

#[test]
fn never_fires_for_nondeterministic_functions() {
    for name in ["rand", "randomUUID", "timestamp", "datetime"] {
        assert_not_pushed(name, move |builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("r"))
                .node(Some("b"), vec!["Person"]);
            let score = builder.prop("b", "score");
            let call = builder.function(name, Vec::new());
            let predicate = builder.binary_expr(score, BinaryOp::Lt, call);
            builder
                .r#with()
                .field("a", "", None::<&str>)
                .field("b", "", None::<&str>)
                .where_expr(predicate)
                .r#return()
                .field("a", "name", Some("name"));
        });
    }
}

#[test]
fn never_fires_for_function_calls_even_when_deterministic() {
    for (name, expected_unchanged) in [
        (
            "id",
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.uid = id(a) RETURN a.name AS name",
        ),
        (
            "elementId",
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.uid = elementId(a) RETURN a.name AS name",
        ),
        (
            "toLower",
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.name = toLower(a.name) RETURN a.name AS name",
        ),
    ] {
        let statement = compile_cypher(|builder| {
            builder
                .match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("r"))
                .node(Some("b"), vec!["Person"]);
            let right = if name == "id" || name == "elementId" {
                let arg = builder.ident("a");
                builder.function(name, vec![arg])
            } else {
                let arg = builder.prop("a", "name");
                builder.function(name, vec![arg])
            };
            let property = if name == "toLower" { "name" } else { "uid" };
            let left = builder.prop("b", property);
            let predicate = builder.binary_expr(left, BinaryOp::Eq, right);
            builder
                .r#with()
                .field("a", "", None::<&str>)
                .field("b", "", None::<&str>)
                .where_expr(predicate)
                .r#return()
                .field("a", "name", Some("name"));
        });
        assert_eq!(statement, expected_unchanged, "{name}");
    }
}

#[test]
fn never_fires_for_null_sensitive_predicates() {
    assert_not_pushed("is null", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let age = builder.prop("b", "age");
        let predicate = builder.unary_expr(voyager_ogm::ast::UnaryOp::IsNull, age);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("not", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let active = builder.prop("b", "active");
        let predicate = builder.unary_expr(voyager_ogm::ast::UnaryOp::Not, active);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("coalesce", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let age = builder.prop("b", "age");
        let zero = builder.literal(LiteralValue::Int64(0));
        let coalesce = builder.function("coalesce", vec![age, zero]);
        let one = builder.literal(LiteralValue::Int64(1));
        let predicate = builder.binary_expr(coalesce, BinaryOp::Gt, one);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn never_fires_across_barriers() {
    assert_not_pushed("mutation barrier", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .set_property("a", "seen", 1i64)
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("unwind barrier", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .unwind_param("items", "item")
            .r#with()
            .field("a", "", None::<&str>)
            .field("item", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("load csv barrier", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .load_csv("file:///people.csv", true, "row")
            .r#with()
            .field("a", "", None::<&str>)
            .field("row", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("call subquery barrier", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        let name = body.prop("a", "name");
        body.select_expr(name, Some("n"));
        builder.call_subquery(body, vec!["a".to_string()]);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("n", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn with_wildcard_moves_predicate() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .select_wildcard()
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.age > $__v0 WITH * RETURN a.name AS a_name, b.name AS b_name"
    );
}

#[test]
fn mixed_predicates_move_nothing_all_or_nothing() {
    assert_not_pushed("partial conjuncts stay on WITH", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let age = builder.prop("b", "age");
        let minimum = builder.literal(LiteralValue::Int64(30));
        let age_pred = builder.binary_expr(age, BinaryOp::Gt, minimum);
        let name = builder.prop("b", "name");
        let not_null = builder.unary_expr(voyager_ogm::ast::UnaryOp::IsNotNull, name);
        let both = builder.binary_expr(age_pred, BinaryOp::And, not_null);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_expr(both)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn partial_conjunct_with_erroring_remaining_does_not_rewrite() {
    assert_not_pushed("coalesce division plus comparand", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
        let one = builder.literal(LiteralValue::Int64(1));
        let division = builder.math_expr(one, BinaryOp::Div, denominator);
        let zero = builder.literal(LiteralValue::Int64(0));
        let coalesce = builder.function("coalesce", vec![division, zero]);
        let left = builder.binary_expr(coalesce, BinaryOp::Gte, zero);
        let thirty = builder.literal(LiteralValue::Int64(30));
        let right = builder.binary_expr(age, BinaryOp::Gt, thirty);
        let predicate = builder.binary_expr(left, BinaryOp::And, right);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn existing_target_where_plus_erroring_pushed_predicate_does_not_rewrite() {
    assert_not_pushed("target where plus division", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let existing = builder.binary_expr(age, BinaryOp::Neq, twenty);
        builder.where_expr(existing);
        builder.r#with();
        builder.field("a", "", None::<&str>);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
        let one = builder.literal(LiteralValue::Int64(1));
        let division = builder.math_expr(one, BinaryOp::Div, denominator);
        let zero = builder.literal(LiteralValue::Int64(0));
        let predicate = builder.binary_expr(division, BinaryOp::Gt, zero);
        builder
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn existing_target_where_is_never_merged() {
    let build = |builder: &mut QueryBuilder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .where_gt("a", "age", LiteralValue::Int64(20))
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("name"));
    };
    assert_not_pushed("existing target where", build);
    assert_eq!(
        compile_cypher(build),
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.age > $__v0 WITH a, b WHERE b.age > $__v1 RETURN a.name AS name"
    );
}

#[test]
fn existing_target_where_never_merges_even_with_safe_pushed_atom() {
    assert_not_pushed("existing target where with simple atom", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
        let one = builder.literal(LiteralValue::Int64(1));
        let division = builder.math_expr(one, BinaryOp::Div, denominator);
        let zero = builder.literal(LiteralValue::Int64(0));
        let existing = builder.binary_expr(division, BinaryOp::Gt, zero);
        builder.where_expr(existing);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"));
    });
}

#[test]
fn non_entity_and_imported_variables_are_not_pushed() {
    assert_not_pushed("path variable property", |builder| {
        builder
            .path_variable("pv")
            .node_var("a")
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("pv", "", None::<&str>)
            .where_gt("pv", "age", LiteralValue::Int64(30))
            .r#return()
            .field("pv", "", Some("pv"));
    });
    assert_not_pushed("path variable label", |builder| {
        builder
            .path_variable("pv")
            .node_var("a")
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("pv", "", None::<&str>);
        let label = builder.label_predicate("pv", vec!["Person".to_string()]);
        builder
            .where_expr(label)
            .r#return()
            .field("pv", "", Some("pv"));
    });
    assert_not_pushed("unwind scalar property", |builder| {
        builder
            .unwind_param("vals", "x")
            .match_node(Some("a"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("x", "", None::<&str>)
            .where_gt("x", "foo", LiteralValue::Int64(0))
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("unwind scalar label", |builder| {
        builder
            .unwind_param("vals", "x")
            .match_node(Some("a"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("x", "", None::<&str>);
        let label = builder.label_predicate("x", vec!["Person".to_string()]);
        builder
            .where_expr(label)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("earlier match imported variable", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .r#match()
            .node(Some("a"), Vec::<String>::new())
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .where_gt("a", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("variable length relationship property", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("r", "", None::<&str>)
            .where_gt("r", "weight", LiteralValue::Int64(0))
            .r#return()
            .field("r", "weight", Some("w"));
    });
    assert_not_pushed("fixed-length relationship label", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .field("r", "", None::<&str>);
        let label = builder.label_predicate("r", vec!["KNOWS".to_string()]);
        builder
            .where_expr(label)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("variable length relationship label", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("r", "", None::<&str>);
        let label = builder.label_predicate("r", vec!["KNOWS".to_string()]);
        builder
            .where_expr(label)
            .r#return()
            .field("r", "weight", Some("w"));
    });
}

#[test]
fn non_boolean_and_string_and_in_parameter_atoms_are_not_pushed() {
    assert_not_pushed("bare parameter predicate", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let flag = builder.param("flag");
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(flag)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("non-boolean and operand", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let flag = builder.param("flag");
        let predicate = builder.binary_expr(age, BinaryOp::And, flag);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("or predicate", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let twenty = builder.literal(LiteralValue::Int64(20));
        let thirty = builder.literal(LiteralValue::Int64(30));
        let left = builder.binary_expr(age, BinaryOp::Lt, twenty);
        let age = builder.prop("a", "age");
        let right = builder.binary_expr(age, BinaryOp::Gt, thirty);
        let predicate = builder.binary_expr(left, BinaryOp::Or, right);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("starts with", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let name = builder.prop("a", "name");
        let prefix = builder.literal("A");
        let predicate = builder.binary_expr(name, BinaryOp::StartsWith, prefix);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_not_pushed("in parameter", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let name = builder.prop("a", "name");
        let names = builder.param("names");
        let predicate = builder.binary_expr(name, BinaryOp::In, names);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
}

#[test]
fn with_wildcard_and_extra_projection_does_not_move_predicate() {
    assert_not_pushed("wildcard plus extra projection", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .select_wildcard()
            .field("a", "age", Some("extra_age"))
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("a_name"));
    });
}

#[test]
fn unchanged_self_alias_is_still_a_pass_through() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#with()
            .field("a", "", Some("a"))
            .field("b", "", Some("b"))
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("a", "name", Some("a_name"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.age > $__v0 WITH a AS a, b AS b RETURN a.name AS a_name"
    );
}

#[test]
fn wildcard_extra_alias_is_not_moved_when_predicate_reads_it() {
    assert_not_pushed("wildcard extra alias", |builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let extra = builder.ident("extra_age");
        let threshold = builder.literal(LiteralValue::Int64(30));
        let predicate = builder.binary_expr(extra, BinaryOp::Gt, threshold);
        builder
            .r#with()
            .select_wildcard()
            .field("a", "age", Some("extra_age"))
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("a_name"));
    });
}

#[test]
fn never_fires_for_arithmetic_and_regex_operators() {
    for op in [
        BinaryOp::Add,
        BinaryOp::Sub,
        BinaryOp::Mul,
        BinaryOp::Div,
        BinaryOp::Mod,
        BinaryOp::RegexMatch,
    ] {
        assert_not_pushed("arithmetic or regex", move |builder| {
            builder.match_node(Some("a"), vec!["Person"]);
            let age = builder.prop("a", "age");
            let two = builder.literal(LiteralValue::Int64(2));
            let twenty = builder.literal(LiteralValue::Int64(20));
            let expr = builder.math_expr(age, op, two);
            let predicate = if op == BinaryOp::RegexMatch {
                let name = builder.prop("a", "name");
                let pattern = builder.literal("A.*");
                builder.binary_expr(name, op, pattern)
            } else {
                builder.binary_expr(expr, BinaryOp::Gt, twenty)
            };
            builder
                .r#with()
                .field("a", "", None::<&str>)
                .where_expr(predicate)
                .r#return()
                .field("a", "name", Some("name"));
        });
    }
    assert_not_pushed("string concatenation", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let name = builder.prop("a", "name");
        let suffix = builder.literal("!");
        let concat = builder.math_expr(name, BinaryOp::Concat, suffix);
        let expected = builder.literal("Bob!");
        let predicate = builder.binary_expr(concat, BinaryOp::Eq, expected);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn never_fires_for_excluded_expression_kinds() {
    assert_not_pushed("unary negation", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let negated = builder.unary_expr(voyager_ogm::ast::UnaryOp::Neg, age);
        let bound = builder.literal(LiteralValue::Int64(-50));
        let predicate = builder.binary_expr(negated, BinaryOp::Gt, bound);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("case expression", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let thirty = builder.literal(LiteralValue::Int64(30));
        let when = builder.binary_expr(age, BinaryOp::Gt, thirty);
        let then = builder.literal(LiteralValue::Bool(true));
        let otherwise = builder.literal(LiteralValue::Bool(false));
        let case = builder.case_when(None, vec![(when, then)], Some(otherwise));
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(case)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("list comprehension", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let source = builder.literal(LiteralValue::List(vec![LiteralValue::Int64(1)]));
        let item = builder.ident("x");
        let comprehension = builder.list_comprehension("x", source, None, Some(item));
        let expected = builder.literal(LiteralValue::List(vec![LiteralValue::Int64(1)]));
        let predicate = builder.binary_expr(comprehension, BinaryOp::Eq, expected);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("map projection", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let a = builder.ident("a");
        let projection = builder.map_projection(
            a,
            vec![voyager_ogm::ast::MapProjectionElement::Property(
                "name".to_string(),
            )],
        );
        let entry = builder.literal(LiteralValue::Map(vec![(
            "name".to_string(),
            LiteralValue::String("Alice".to_string()),
        )]));
        let predicate = builder.binary_expr(projection, BinaryOp::Eq, entry);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("exists subquery", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let body = builder.subquery(|sub| {
            sub.match_node(Some("q"), vec!["Person"]);
        });
        let exists = builder.exists_subquery(body);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(exists)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("count subquery", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let body = builder.subquery(|sub| {
            sub.match_node(Some("q"), vec!["Person"]);
        });
        let count = builder.count_subquery(body);
        let zero = builder.literal(LiteralValue::Int64(0));
        let predicate = builder.binary_expr(count, BinaryOp::Gt, zero);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("collect subquery", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        body.match_node(Some("q"), vec!["Person"]);
        body.r#return().field("q", "name", None::<&str>);
        let collect = builder.collect_subquery(body);
        let expected = builder.literal(LiteralValue::List(Vec::new()));
        let predicate = builder.binary_expr(collect, BinaryOp::Eq, expected);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("in over a variable list", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let name = builder.prop("a", "name");
        let other = builder.prop("a", "city");
        let list = builder.list_literal(vec![other]);
        let predicate = builder.binary_expr(name, BinaryOp::In, list);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_not_pushed("not in", |builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let name = builder.prop("a", "name");
        let list = builder.literal(LiteralValue::List(vec![LiteralValue::String(
            "Bob".to_string(),
        )]));
        let predicate = builder.binary_expr(name, BinaryOp::NotIn, list);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
}

#[test]
fn allowed_forms_move_into_match() {
    let statement = compile_cypher(|builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let label = builder.label_predicate("a", vec!["Person".to_string()]);
        let name = builder.prop("a", "name");
        let names = builder.literal(LiteralValue::List(vec![
            LiteralValue::String("Bob".to_string()),
            LiteralValue::String("Dave".to_string()),
        ]));
        let in_list = builder.binary_expr(name, BinaryOp::In, names);
        let predicate = builder.binary_expr(label, BinaryOp::And, in_list);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person) WHERE a:Person AND (a.name IN $__v0) WITH a RETURN a.name AS name"
    );
}

#[test]
fn positive_comparison_atoms_and_relationship_property_move() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let weight = builder.prop("r", "weight");
        let minimum = builder.literal(LiteralValue::Int64(5));
        let left = builder.binary_expr(weight, BinaryOp::Gte, minimum);
        let name = builder.prop("b", "name");
        let prefix = builder.literal(LiteralValue::String("B".to_string()));
        let right = builder.binary_expr(prefix, BinaryOp::Lt, name);
        let predicate = builder.binary_expr(left, BinaryOp::And, right);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .field("r", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_eq!(
        statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE (r.weight >= $__v0) AND ($__v1 < b.name) WITH a, b, r RETURN a.name AS an"
    );
}

#[test]
fn label_predicate_only_moves_for_node_bindings() {
    let relationship = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let label = builder.label_predicate("r", vec!["KNOWS".to_string()]);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .field("r", "", None::<&str>)
            .where_expr(label)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_eq!(
        relationship,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b, r WHERE r:KNOWS RETURN a.name AS an"
    );
    let node = compile_cypher(|builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let label = builder.label_predicate("a", vec!["Person".to_string()]);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(label)
            .r#return()
            .field("a", "name", Some("name"));
    });
    assert_eq!(
        node,
        "MATCH (a:Person) WHERE a:Person WITH a RETURN a.name AS name"
    );
    let relationship_property = compile_cypher(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let weight = builder.prop("r", "weight");
        let minimum = builder.literal(LiteralValue::Int64(5));
        let predicate = builder.binary_expr(weight, BinaryOp::Gte, minimum);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .field("b", "", None::<&str>)
            .field("r", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("an"));
    });
    assert_eq!(
        relationship_property,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.weight >= $__v0 WITH a, b, r RETURN a.name AS an"
    );
}

#[test]
fn call_subquery_body_is_not_optimized() {
    fn build(builder: &mut QueryBuilder) {
        builder.match_node(Some("a"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        body.match_node(Some("b"), vec!["Person"])
            .r#with()
            .field("b", "", None::<&str>)
            .where_gt("b", "age", LiteralValue::Int64(30))
            .r#return()
            .field("b", "name", Some("bn"));
        builder.call_subquery(body, Vec::new());
        builder
            .r#return()
            .field("a", "name", Some("an"))
            .field("bn", "", Some("bn"));
    }
    assert_not_pushed("CALL subquery body", build);
    assert_eq!(
        compile_cypher(build),
        "MATCH (a:Person) CALL { MATCH (b:Person) WITH b WHERE b.age > $__v0 RETURN b.name AS bn } RETURN a.name AS an, bn AS bn"
    );
}

#[test]
fn call_subquery_bodies_with_imports_are_not_optimized() {
    fn build(builder: &mut QueryBuilder) {
        builder.unwind_param("vals", "x");
        let mut body = QueryBuilder::new();
        body.match_node(Some("x"), vec!["Person"])
            .r#with()
            .field("x", "", None::<&str>)
            .where_gt("x", "age", LiteralValue::Int64(30))
            .r#return()
            .field("x", "name", Some("xn"));
        builder.call_subquery(body, vec!["x".to_string()]);
        builder.r#return().field("x", "name", Some("an"));
    }
    let legacy_on = compile_with_rules(build, Dialect::Cypher, &CompileOptions::default()).unwrap();
    let legacy_off = compile_with_rules(build, Dialect::Cypher, &without_rule()).unwrap();
    assert_eq!(legacy_on, legacy_off);
    assert!(
        legacy_on.contains("CALL { WITH x MATCH (x:Person) WITH x WHERE x.age > $__v0"),
        "{legacy_on}"
    );
    let modern_on =
        compile_with_rules(build, Dialect::Cypher25, &CompileOptions::default()).unwrap();
    let modern_off = compile_with_rules(build, Dialect::Cypher25, &without_rule()).unwrap();
    assert_eq!(modern_on, modern_off);
    assert!(
        modern_on.contains("CALL (x) { MATCH (x:Person) WITH x WHERE x.age > $__v0"),
        "{modern_on}"
    );
}

#[test]
fn union_branches_are_optimized() {
    let statement = compile_cypher(|builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let age = builder.prop("a", "age");
        let thirty = builder.literal(LiteralValue::Int64(30));
        let predicate = builder.binary_expr(age, BinaryOp::Gt, thirty);
        builder
            .r#with()
            .field("a", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("a", "name", Some("n"));
        let mut other = QueryBuilder::new();
        other.match_node(Some("b"), vec!["Person"]);
        let age = other.prop("b", "age");
        let thirty = other.literal(LiteralValue::Int64(30));
        let predicate = other.binary_expr(age, BinaryOp::Lt, thirty);
        other
            .r#with()
            .field("b", "", None::<&str>)
            .where_expr(predicate)
            .r#return()
            .field("b", "name", Some("n"));
        builder.union(other);
    });
    assert_eq!(
        statement,
        "MATCH (a:Person) WHERE a.age > $__v0 WITH a RETURN a.name AS n UNION MATCH (b:Person) WHERE b.age < $__v1 WITH b RETURN b.name AS n"
    );
}

fn assert_not_pushed_dialect(
    name: &str,
    build: impl Fn(&mut QueryBuilder) + Copy,
    dialect: Dialect,
) -> String {
    let mut on_builder = QueryBuilder::new();
    build(&mut on_builder);
    let on = compile(on_builder, dialect.clone(), &CompileOptions::default())
        .map(|compiled| compiled.statement)
        .expect("rule-on compile");
    let mut off_builder = QueryBuilder::new();
    build(&mut off_builder);
    let off = compile(off_builder, dialect, &without_rule())
        .map(|compiled| compiled.statement)
        .expect("rule-off compile");
    assert_eq!(
        on, off,
        "{name}: ineligible WITH must compile byte-identically with the rule on and off"
    );
    on
}

fn union_branch_returning_literal(alias: &str, value: i64) -> QueryBuilder {
    let mut branch = QueryBuilder::new();
    let literal = branch.literal(LiteralValue::Int64(value));
    branch.r#return().select_expr(literal, Some(alias));
    branch
}

fn union_branch_returning_node(alias: &str) -> QueryBuilder {
    let mut branch = QueryBuilder::new();
    branch.match_node(Some("q"), vec!["Person"]);
    let variable = branch.ident("q");
    branch.r#return().select_expr(variable, Some(alias));
    branch
}

fn build_call_union_scalar_property_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut body = union_branch_returning_literal("x", 1);
    body.union(union_branch_returning_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_union_all_scalar_property_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut body = union_branch_returning_literal("x", 1);
    body.union_all(union_branch_returning_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_union_scalar_label_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut body = union_branch_returning_literal("x", 1);
    body.union(union_branch_returning_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    let label = builder.label_predicate("x", vec!["Person".to_string()]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_union_node_property_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut body = union_branch_returning_node("x");
    body.union(union_branch_returning_node("x"));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_union_node_label_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut body = union_branch_returning_node("x");
    body.union(union_branch_returning_node("x"));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    let label = builder.label_predicate("x", vec!["Person".to_string()]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_plain_return_property_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder.call_subquery(union_branch_returning_literal("x", 1), Vec::new());
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_procedure_plain_before_target(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_procedure_yield_before_target(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS x".to_string()]);
    builder.match_node(Some("x"), vec!["Person"]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_call_procedure_yield_label_before_target(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS x".to_string()]);
    builder.match_node(Some("x"), vec!["Person"]);
    let label = builder.label_predicate("x", vec!["Person".to_string()]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("x", "name", Some("n"));
}

#[test]
fn call_union_scalar_property_reuse_is_not_pushed() {
    assert_not_pushed(
        "CALL UNION scalar return + property atom",
        build_call_union_scalar_property_reuse,
    );
    let modern = assert_not_pushed_dialect(
        "CALL () UNION scalar return + property atom",
        build_call_union_scalar_property_reuse,
        Dialect::Cypher25,
    );
    assert!(modern.contains("CALL () {"), "{modern}");
    assert!(modern.contains("UNION"), "{modern}");
}

#[test]
fn call_union_all_scalar_property_reuse_is_not_pushed() {
    assert_not_pushed(
        "CALL UNION ALL scalar return + property atom",
        build_call_union_all_scalar_property_reuse,
    );
    let modern = assert_not_pushed_dialect(
        "CALL () UNION ALL scalar return + property atom",
        build_call_union_all_scalar_property_reuse,
        Dialect::Cypher25,
    );
    assert!(modern.contains("CALL () {"), "{modern}");
    assert!(modern.contains("UNION ALL"), "{modern}");
}

#[test]
fn call_union_label_atoms_after_return_reuse_are_not_pushed() {
    assert_not_pushed(
        "CALL UNION scalar return + label atom",
        build_call_union_scalar_label_reuse,
    );
    assert_not_pushed(
        "CALL UNION node return + property atom",
        build_call_union_node_property_reuse,
    );
    assert_not_pushed(
        "CALL UNION node return + label atom",
        build_call_union_node_label_reuse,
    );
    assert_not_pushed_dialect(
        "CALL () UNION node return + label atom",
        build_call_union_node_label_reuse,
        Dialect::Cypher25,
    );
}

#[test]
fn plain_call_and_procedure_calls_before_target_are_not_pushed() {
    assert_not_pushed(
        "plain CALL return before target",
        build_call_plain_return_property_reuse,
    );
    assert_not_pushed(
        "procedure CALL without YIELD before target",
        build_call_procedure_plain_before_target,
    );
    assert_not_pushed(
        "procedure CALL YIELD before target",
        build_call_procedure_yield_before_target,
    );
    assert_not_pushed(
        "procedure CALL YIELD + label atom before target",
        build_call_procedure_yield_label_before_target,
    );
}

#[test]
fn hoisted_target_where_allows_rule_added_where() {
    let statement = compile_cypher(|builder| {
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_eq("p", "s", LiteralValue::String("Bob".to_string()))
            .r#with()
            .field("p", "", None::<&str>)
            .where_gt("p", "age", LiteralValue::Int64(30))
            .r#return()
            .field("p", "name", Some("n"));
    });
    assert_eq!(
        statement,
        "MATCH (p:Person {s: $__v0}) WHERE p.age > $__v1 WITH p RETURN p.name AS n"
    );
}

#[test]
fn golden_output_for_all_seven_dialects() {
    let dialects = [
        ("cypher", Dialect::Cypher),
        ("cypher_25", Dialect::Cypher25),
        ("falkordb", Dialect::FalkorDb),
        ("age", Dialect::age("age_graph")),
        ("iso_gql", Dialect::IsoGql),
        ("sql_pgq", Dialect::SqlPgq),
        ("duck_pgq", Dialect::DuckPgq),
    ];
    let cypher_golden = "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.age > $__v0 WITH a, b RETURN a.name AS a_name, b.name AS b_name";
    let age_golden = "SELECT * FROM cypher('age_graph', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE b.age > $__v0 WITH a, b RETURN a.name AS a_name, b.name AS b_name $$, %s) AS (\"a_name\" agtype, \"b_name\" agtype)";
    let with_unsupported = "Dialect 'sql_pgq' does not support feature: WITH clauses - SQL:PGQ GRAPH_TABLE operator does not support Cypher-style intermediate WITH projection pipelines";
    for (name, dialect) in dialects {
        let graph_name = if name == "age" { "age_graph" } else { "g" };
        let options = CompileOptions::default().with_graph_name(graph_name);
        let on = compile_with_rules(build_join_with_where, dialect.clone(), &options);
        let off = compile_with_rules(build_join_with_where, dialect.clone(), &without_rule());
        match name {
            "cypher" | "cypher_25" | "falkordb" | "iso_gql" => {
                assert_eq!(on.as_deref(), Ok(cypher_golden), "{name}");
                assert_eq!(
                    off.as_deref(),
                    Ok(
                        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.age > $__v0 RETURN a.name AS a_name, b.name AS b_name"
                    ),
                    "{name} off"
                );
            }
            "age" => {
                assert_eq!(on.as_deref(), Ok(age_golden), "{name}");
                assert_eq!(
                    off.as_deref(),
                    Ok(
                        "SELECT * FROM cypher('age_graph', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) WITH a, b WHERE b.age > $__v0 RETURN a.name AS a_name, b.name AS b_name $$, %s) AS (\"a_name\" agtype, \"b_name\" agtype)"
                    ),
                    "{name} off"
                );
            }
            "sql_pgq" | "duck_pgq" => {
                let expected_error = with_unsupported.replace("sql_pgq", name);
                assert_eq!(
                    on.as_deref().map_err(String::as_str),
                    Err(expected_error.as_str()),
                    "{name}"
                );
                assert_eq!(
                    off.as_deref().map_err(String::as_str),
                    Err(expected_error.as_str()),
                    "{name} off"
                );
            }
            other => panic!("unexpected dialect {other}"),
        }
    }
}
