//! Unit, golden and negative tests for EXISTS/COUNT subquery predicate pushdown.

use std::collections::HashMap;

use voyager_ogm::ast::{AggregationFunc, BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile_with_report};
use voyager_ogm::optimizer::{OptimizationLevel, OptimizerRule};

const REPORT_PREFIX: &str = "subquery_predicate_pushdown:";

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

fn build_exists_local(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_exists_not(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let not = builder.unary_expr(voyager_ogm::ast::UnaryOp::Not, exists);
    builder.where_expr(not);
    builder.field("a", "name", Some("name"));
}

fn build_count_local(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let count = builder.count_subquery(body);
    let zero = builder.literal(0i64);
    let predicate = builder.binary_expr(count, BinaryOp::Gt, zero);
    builder.where_expr(predicate);
    builder.field("a", "name", Some("name"));
}

fn build_correlated(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.node_var("a")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"]);
        let city = sub.prop("b", "city");
        let nyc = sub.literal("NYC");
        let left = sub.binary_expr(city, BinaryOp::Eq, nyc);
        let b_name = sub.prop("b", "name");
        let a_name = sub.prop("a", "name");
        let right = sub.binary_expr(b_name, BinaryOp::Eq, a_name);
        let predicate = sub.binary_expr(left, BinaryOp::And, right);
        sub.where_expr(predicate);
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_two_match_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]);
        sub.r#match().match_node(Some("c"), vec!["Person"]);
        sub.where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_nested_exists(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]);
        let city = sub.prop("b", "city");
        let nyc = sub.literal("NYC");
        let city_eq = sub.binary_expr(city, BinaryOp::Eq, nyc);
        let inner_body = sub.subquery(|inner| {
            inner
                .match_node(Some("c"), vec!["Person"])
                .where_eq("c", "age", 30i64);
        });
        let inner_exists = sub.exists_subquery(inner_body);
        let predicate = sub.binary_expr(city_eq, BinaryOp::And, inner_exists);
        sub.where_expr(predicate);
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_outer_reference(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.node_var("a")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"])
            .where_eq("a", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_optional_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.optional_match()
            .node(Some("b"), vec!["Person"])
            .where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_union_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let mut left = QueryBuilder::new();
    left.match_node(Some("b"), vec!["Person"]).where_eq(
        "b",
        "city",
        LiteralValue::String("NYC".into()),
    );
    let b = left.ident("b");
    left.r#return().select_expr(b, Some("b"));
    let mut right = QueryBuilder::new();
    right.match_node(Some("b"), vec!["Person"]).where_eq(
        "b",
        "city",
        LiteralValue::String("LA".into()),
    );
    let b = right.ident("b");
    right.r#return().select_expr(b, Some("b"));
    left.union(right);
    let (sub_arena, sub_root) = left.build();
    let body = builder.import_subarena(sub_arena, sub_root);
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_with_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"])
            .r#with()
            .field("b", "", None::<&str>)
            .where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_param_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]);
        let city = sub.prop("b", "city");
        let param = sub.param("city");
        let predicate = sub.binary_expr(city, BinaryOp::Eq, param);
        sub.where_expr(predicate);
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_non_eq_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"])
            .where_gt("b", "age", 30i64);
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_return_order_by_alias(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("x"), vec!["Person"]).where_eq(
            "x",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let a = builder.ident("a");
    builder
        .r#return()
        .select_expr(a, Some("x"))
        .order_by(exists, true)
        .order_by_property("x", "name", true)
        .limit(1);
}

fn build_with_order_by_alias(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("x"), vec!["Person"]).where_eq(
            "x",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let a = builder.ident("a");
    builder
        .r#with()
        .select_expr(a, Some("x"))
        .order_by(exists, true)
        .order_by_property("x", "name", true)
        .limit(1)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_return_order_by_outer_var(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.node_var("a")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"])
            .where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    let a = builder.ident("a");
    builder
        .r#return()
        .select_expr(a, Some("x"))
        .order_by(exists, true)
        .limit(1);
}

fn build_duplicate_key_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.node_with_props(
            Some("b"),
            vec!["Person"],
            vec![("city", LiteralValue::String("LA".into()))],
        )
        .where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists);
    builder.field("a", "name", Some("name"));
}

fn build_with_distinct_drop_then_local(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let one = builder.literal(1i64);
    builder
        .r#with()
        .distinct(true)
        .select_expr(one, Some("z"))
        .where_expr(exists);
    let z = builder.ident("z");
    builder.r#return().select_expr(z, Some("z"));
}

fn build_with_agg_where_exists(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let name = builder.prop("a", "name");
    builder
        .r#with()
        .select_aggregate(name, AggregationFunc::Count, Some("c"))
        .where_expr(exists);
    let c = builder.ident("c");
    builder.r#return().select_expr(c, Some("c"));
}

fn build_with_distinct_where_and_projected(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let one = builder.literal(1i64);
    let z_ident = builder.ident("z");
    let one_cmp = builder.literal(1i64);
    let z_eq = builder.binary_expr(z_ident, BinaryOp::Eq, one_cmp);
    let predicate = builder.binary_expr(exists, BinaryOp::And, z_eq);
    builder
        .r#with()
        .distinct(true)
        .select_expr(one, Some("z"))
        .where_expr(predicate);
    let z = builder.ident("z");
    builder.r#return().select_expr(z, Some("z"));
}

fn build_with_distinct_alias_dropped_target(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let a_name = builder.prop("a", "name");
    builder
        .r#with()
        .distinct(true)
        .select_expr(a_name, Some("z"))
        .where_expr(exists);
    let z = builder.ident("z");
    builder.r#return().select_expr(z, Some("z"));
}

fn build_with_distinct_order_by_dropped(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let a_name = builder.prop("a", "name");
    builder
        .r#with()
        .distinct(true)
        .select_expr(a_name, Some("z"))
        .order_by(exists, true);
    let z = builder.ident("z");
    builder.r#return().select_expr(z, Some("z"));
}

fn build_with_agg_order_by_dropped(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("a"), vec!["Person"]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    let name = builder.prop("a", "name");
    builder
        .r#with()
        .select_aggregate(name, AggregationFunc::Count, Some("c"))
        .order_by(exists, true);
    let c = builder.ident("c");
    builder.r#return().select_expr(c, Some("c"));
}

fn build_body_name_shadows_return_alias(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists).field("a", "name", Some("b"));
}

fn build_body_name_shared_with_other_exists(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let first_body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let first_exists = builder.exists_subquery(first_body);
    let second_body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"])
            .where_eq("b", "age", 30i64);
    });
    let second_exists = builder.exists_subquery(second_body);
    let predicate = builder.binary_expr(first_exists, BinaryOp::And, second_exists);
    builder
        .where_expr(predicate)
        .field("a", "name", Some("name"));
}

fn build_body_name_shared_with_union_branch(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = builder.exists_subquery(body);
    builder.where_expr(exists).field("a", "name", Some("name"));
    let mut right = QueryBuilder::new();
    right.match_node(Some("a"), vec!["Person"]);
    let body = right.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("LA".into()),
        );
    });
    let exists = right.exists_subquery(body);
    right.where_expr(exists).field("a", "name", Some("name"));
    builder.union(right);
}

fn body_b_city(builder: &mut QueryBuilder) -> voyager_ogm::ast::NodeHandle {
    builder.subquery(|sub| {
        sub.match_node(Some("b"), vec!["Person"]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    })
}

fn build_outer_unwind_name(builder: &mut QueryBuilder) {
    builder.unwind_param("items", "b");
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_load_csv_name(builder: &mut QueryBuilder) {
    builder.load_csv("file:///people.csv", true, "b");
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_let_name(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let one = builder.literal(1i64);
    builder.let_("b", one);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("a", "name", Some("an"))
        .field("x", "name", Some("xn"));
}

fn build_outer_procedure_yield_name(builder: &mut QueryBuilder) {
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS b".to_string()]);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_call_import_name(builder: &mut QueryBuilder) {
    builder.match_node(Some("b"), vec!["Person"]);
    let mut inner = QueryBuilder::new();
    inner.match_node(Some("b"), vec!["Person"]);
    let city = inner.prop("b", "city");
    inner.r#return().select_expr(city, Some("bc"));
    builder.call_subquery(inner, vec!["b".to_string()]);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_call_output_name(builder: &mut QueryBuilder) {
    let mut inner = QueryBuilder::new();
    inner.match_node(Some("c"), vec!["Person"]);
    let name = inner.prop("c", "name");
    inner.r#return().select_expr(name, Some("b"));
    builder.call_subquery(inner, Vec::new());
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_create_name(builder: &mut QueryBuilder) {
    builder.create().node(Some("b"), vec!["Person"]);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .r#match()
        .node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_merge_name(builder: &mut QueryBuilder) {
    builder.merge().node(Some("b"), vec!["Person"]);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .r#match()
        .node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("x", "name", Some("name"));
}

fn build_outer_path_variable_name(builder: &mut QueryBuilder) {
    builder
        .r#match()
        .path_variable("b")
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<String>)
        .node(Some("c"), vec!["Person"]);
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .match_node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("a", "name", Some("an"))
        .field("x", "name", Some("xn"));
}

fn build_outer_list_comprehension_name(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let source = builder.literal(LiteralValue::List(vec![LiteralValue::Int64(1)]));
    let mapped = builder.literal(1i64);
    let comprehension = builder.list_comprehension("b", source, None, Some(mapped));
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .select_expr(comprehension, Some("vals"));
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .r#match()
        .node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("a", "name", Some("an"))
        .field("x", "name", Some("xn"));
}

fn build_outer_pattern_comprehension_name(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec!["Person"]);
    let path = builder.subquery(|sub| {
        sub.node_var("a")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"]);
    });
    let one = builder.literal(1i64);
    let comprehension = builder.pattern_comprehension(path, None, one);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .select_expr(comprehension, Some("names"));
    let body = body_b_city(builder);
    let exists = builder.exists_subquery(body);
    builder
        .r#match()
        .node(Some("x"), vec!["Person"])
        .where_expr(exists)
        .field("a", "name", Some("an"))
        .field("x", "name", Some("xn"));
}

fn assert_no_subquery_report(changes: &[String]) {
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
        let none = compile_with(&build, dialect.clone(), OptimizationLevel::None, vec![]);
        match (on, none) {
            (
                Ok((on_statement, on_parameters, on_changes)),
                Ok((off_statement, off_parameters, _)),
            ) => {
                assert_eq!(
                    on_statement, off_statement,
                    "{dialect_name} {shape}: ineligible subquery must keep text"
                );
                assert_eq!(
                    on_parameters, off_parameters,
                    "{dialect_name} {shape}: ineligible subquery must keep parameters"
                );
                assert_no_subquery_report(&on_changes);
            }
            (Err(on), Err(off)) => assert_eq!(
                on, off,
                "{dialect_name} {shape}: ineligible shape must fail identically"
            ),
            (on, off) => {
                panic!("{dialect_name} {shape}: changed compile outcome: on={on:?} none={off:?}")
            }
        }
    }
}

#[test]
fn golden_exists_pushdown_on_supported_dialects() {
    let inline =
        "MATCH (a:Person) WHERE EXISTS { MATCH (b:Person {city: $__v0}) } RETURN a.name AS name";
    let unoptimized = "MATCH (a:Person) WHERE EXISTS { MATCH (b:Person) WHERE b.city = $__v0 } RETURN a.name AS name";
    let age_inline = "SELECT * FROM cypher('age_graph', $$ MATCH (a:Person) WHERE EXISTS { MATCH (b:Person) WHERE b.city = $__v0 } RETURN a.name AS name $$, %s) AS (\"name\" agtype)";
    for (name, dialect) in all_dialects() {
        let on = compile_with(
            build_exists_local,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![],
        );
        let off = compile_with(
            build_exists_local,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::SubqueryPredicatePushdown],
        );
        match name {
            "cypher" | "cypher_25" | "iso_gql" => {
                let (statement, parameters, changes) = on.expect(name);
                assert_eq!(statement, inline, "{name}");
                assert_eq!(
                    parameters.get("__v0"),
                    Some(&LiteralValue::String("NYC".into()))
                );
                assert_eq!(
                    changes,
                    vec![
                        "subquery_predicate_pushdown: hoisted `b.city` equality into inline node pattern inside EXISTS subquery".to_string()
                    ]
                );
                let (off_statement, _, off_changes) = off.expect(name);
                assert_eq!(off_statement, unoptimized, "{name} off");
                assert_no_subquery_report(&off_changes);
            }
            "age" => {
                let (statement, _, changes) = on.expect(name);
                assert_eq!(statement, age_inline, "{name}");
                assert_eq!(changes.len(), 1);
                assert!(changes[0].starts_with(REPORT_PREFIX));
                let (off_statement, _, off_changes) = off.expect(name);
                assert_eq!(off_statement, age_inline, "{name} off");
                assert_no_subquery_report(&off_changes);
            }
            "falkordb" | "sql_pgq" | "duck_pgq" => {
                let on_error = on.expect_err(name);
                let off_error = off.expect_err(name);
                assert_eq!(on_error, off_error, "{name} unsupported error");
            }
            other => panic!("unexpected dialect {other}"),
        }
    }
}

#[test]
fn golden_count_pushdown_on_cypher_family_and_iso_gql() {
    let expected = "MATCH (a:Person) WHERE COUNT { MATCH (b:Person {city: $__v0}) } > $__v1 RETURN a.name AS name";
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::IsoGql] {
        let (statement, parameters, changes) = compile_with(
            build_count_local,
            dialect,
            OptimizationLevel::Standard,
            vec![],
        )
        .expect("COUNT compile");
        assert_eq!(statement, expected);
        assert_eq!(
            parameters.get("__v0"),
            Some(&LiteralValue::String("NYC".into()))
        );
        assert_eq!(parameters.get("__v1"), Some(&LiteralValue::Int64(0)));
        assert_eq!(
            changes,
            vec![
                "subquery_predicate_pushdown: hoisted `b.city` equality into inline node pattern inside COUNT subquery".to_string()
            ]
        );
    }
}

#[test]
fn never_rewrites_bodies_sharing_a_name_with_the_whole_statement() {
    assert_rule_does_not_fire(
        "WITH DISTINCT dropped prior name",
        build_with_distinct_drop_then_local,
    );
    assert_rule_does_not_fire(
        "WITH aggregation dropped prior name",
        build_with_agg_where_exists,
    );
    assert_rule_does_not_fire(
        "WITH DISTINCT where and projected predicate",
        build_with_distinct_where_and_projected,
    );
    assert_rule_does_not_fire(
        "WITH DISTINCT dropped target alias",
        build_with_distinct_alias_dropped_target,
    );
    assert_rule_does_not_fire(
        "WITH DISTINCT order by dropped name",
        build_with_distinct_order_by_dropped,
    );
    assert_rule_does_not_fire(
        "WITH aggregation order by dropped name",
        build_with_agg_order_by_dropped,
    );
    assert_rule_does_not_fire(
        "body name shadows later RETURN alias",
        build_body_name_shadows_return_alias,
    );
    assert_rule_does_not_fire(
        "body name shared with another EXISTS body",
        build_body_name_shared_with_other_exists,
    );
    assert_rule_does_not_fire(
        "body name shared with another UNION branch",
        build_body_name_shared_with_union_branch,
    );
    assert_rule_does_not_fire("outer name bound by UNWIND", build_outer_unwind_name);
    assert_rule_does_not_fire("outer name bound by LOAD CSV", build_outer_load_csv_name);
    assert_rule_does_not_fire("outer name bound by LET", build_outer_let_name);
    assert_rule_does_not_fire(
        "outer name bound by procedure YIELD",
        build_outer_procedure_yield_name,
    );
    assert_rule_does_not_fire(
        "outer name imported by CALL subquery",
        build_outer_call_import_name,
    );
    assert_rule_does_not_fire(
        "outer name output by CALL subquery",
        build_outer_call_output_name,
    );
    assert_rule_does_not_fire("outer name bound by CREATE", build_outer_create_name);
    assert_rule_does_not_fire("outer name bound by MERGE", build_outer_merge_name);
    assert_rule_does_not_fire(
        "outer name bound by path variable",
        build_outer_path_variable_name,
    );
    assert_rule_does_not_fire(
        "outer name bound by list comprehension",
        build_outer_list_comprehension_name,
    );
    assert_rule_does_not_fire(
        "outer name bound by pattern comprehension",
        build_outer_pattern_comprehension_name,
    );
}

type ShapeBuilder = fn(&mut QueryBuilder);

#[test]
fn outer_name_binding_shapes_compile_on_cypher_without_a_rewrite() {
    let shapes: Vec<(&str, ShapeBuilder)> = vec![
        ("UNWIND", build_outer_unwind_name),
        ("LOAD CSV", build_outer_load_csv_name),
        ("LET", build_outer_let_name),
        ("procedure YIELD", build_outer_procedure_yield_name),
        ("CALL subquery import", build_outer_call_import_name),
        ("CALL subquery output", build_outer_call_output_name),
        ("CREATE", build_outer_create_name),
        ("MERGE", build_outer_merge_name),
        ("path variable", build_outer_path_variable_name),
        ("list comprehension", build_outer_list_comprehension_name),
        (
            "pattern comprehension",
            build_outer_pattern_comprehension_name,
        ),
    ];
    for (name, build) in shapes {
        let (statement, _, changes) =
            compile_with(build, Dialect::Cypher, OptimizationLevel::Standard, vec![])
                .unwrap_or_else(|error| panic!("{name}: shape must compile on cypher: {error}"));
        assert!(statement.contains("EXISTS"), "{name}: {statement}");
        assert_no_subquery_report(&changes);
    }
}

#[test]
fn rewrites_not_exists_and_refuses_any_body_that_mentions_an_outer_name() {
    let (not_statement, _, changes) = compile_with(
        build_exists_not,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("NOT EXISTS compile");
    assert_eq!(
        not_statement,
        "MATCH (a:Person) WHERE NOT (EXISTS { MATCH (b:Person {city: $__v0}) }) RETURN a.name AS name"
    );
    assert_eq!(changes.len(), 1);
    assert!(changes[0].starts_with(REPORT_PREFIX));

    assert_rule_does_not_fire("correlated local predicate", build_correlated);
    assert_rule_does_not_fire(
        "RETURN ORDER BY projected alias",
        build_return_order_by_alias,
    );
    assert_rule_does_not_fire("WITH ORDER BY projected alias", build_with_order_by_alias);
    assert_rule_does_not_fire(
        "RETURN ORDER BY outer variable",
        build_return_order_by_outer_var,
    );
}

#[test]
fn rewrites_backward_and_nested_body_matches() {
    let (two_match, _, changes) = compile_with(
        build_two_match_body,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("two match compile");
    assert!(
        two_match.contains("MATCH (b:Person {city: $__v0}) MATCH (c:Person)"),
        "{two_match}"
    );
    assert_eq!(changes.len(), 1);
    assert!(changes[0].starts_with(REPORT_PREFIX));

    let (nested, _, changes) = compile_with(
        build_nested_exists,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("nested compile");
    assert!(
        nested.contains("MATCH (b:Person {city: $__v0})")
            && nested.contains("MATCH (c:Person {age: $__v1})"),
        "{nested}"
    );
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert!(
        changes
            .iter()
            .all(|change| change.starts_with(REPORT_PREFIX))
    );
}

#[test]
fn disabled_rule_restores_the_unoptimized_text() {
    for (name, dialect) in all_dialects() {
        let baseline = compile_with(
            build_exists_local,
            dialect.clone(),
            OptimizationLevel::None,
            vec![],
        );
        let disabled = compile_with(
            build_exists_local,
            dialect.clone(),
            OptimizationLevel::Standard,
            vec![OptimizerRule::SubqueryPredicatePushdown],
        );
        match (baseline, disabled) {
            (
                Ok((base_statement, base_parameters, _)),
                Ok((disabled_statement, disabled_parameters, disabled_changes)),
            ) => {
                assert_eq!(disabled_statement, base_statement, "{name} text");
                assert_eq!(disabled_parameters, base_parameters, "{name} parameters");
                assert_no_subquery_report(&disabled_changes);
            }
            (Err(base), Err(disabled)) => assert_eq!(base, disabled, "{name} error"),
            (baseline, disabled) => panic!(
                "{name}: changed compile outcome: baseline={baseline:?} disabled={disabled:?}"
            ),
        }
    }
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
        assert_rule_does_not_fire("non-scalar or non-finite body value", move |builder| {
            builder.match_node(Some("a"), vec!["Person"]);
            let body = builder.subquery(|sub| {
                sub.match_node(Some("b"), vec!["Person"])
                    .where_eq("b", "age", value.clone());
            });
            let exists = builder.exists_subquery(body);
            builder.where_expr(exists);
            builder.field("a", "name", Some("name"));
        });
    }
}

#[test]
fn never_rewrites_outer_variable_references() {
    assert_rule_does_not_fire("outer variable same pattern name", build_outer_reference);
}

#[test]
fn never_rewrites_optional_or_union_bodies() {
    assert_rule_does_not_fire("optional match body", build_optional_body);
    assert_rule_does_not_fire("union body", build_union_body);
}

#[test]
fn never_rewrites_ineligible_clause_or_predicate_bodies() {
    assert_rule_does_not_fire("with clause body", build_with_body);
    assert_rule_does_not_fire("named parameter", build_param_body);
    assert_rule_does_not_fire("non-equality predicate", build_non_eq_body);
    assert_rule_does_not_fire("duplicate property key", build_duplicate_key_body);
}

#[test]
fn never_enters_call_or_collect_subquery_bodies() {
    let build_call = |builder: &mut QueryBuilder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        let exists_body = body.subquery(|inner| {
            inner.match_node(Some("c"), vec!["Person"]).where_eq(
                "c",
                "city",
                LiteralValue::String("NYC".into()),
            );
        });
        let exists = body.exists_subquery(exists_body);
        body.match_node(Some("b"), vec!["Person"])
            .where_expr(exists);
        let b = body.ident("b");
        body.r#return().select_expr(b, Some("b"));
        builder.call_subquery(body, Vec::new());
        builder
            .r#return()
            .field("a", "name", Some("an"))
            .field("b", "", Some("b"));
    };
    let (statement, _, changes) = compile_with(
        build_call,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    )
    .expect("CALL body compile");
    assert!(statement.contains("CALL {"), "{statement}");
    assert_no_subquery_report(&changes);

    let build_collect = |builder: &mut QueryBuilder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let mut body = QueryBuilder::new();
        let exists_body = body.subquery(|inner| {
            inner.match_node(Some("c"), vec!["Person"]).where_eq(
                "c",
                "city",
                LiteralValue::String("NYC".into()),
            );
        });
        let exists = body.exists_subquery(exists_body);
        body.match_node(Some("b"), vec!["Person"])
            .where_expr(exists);
        let b = body.prop("b", "name");
        body.r#return().select_expr(b, Some("name"));
        let collect = builder.collect_subquery(body);
        builder.custom_expr(collect, Some("names"));
    };
    let on = compile_with(
        build_collect,
        Dialect::Cypher,
        OptimizationLevel::Standard,
        vec![],
    );
    let none = compile_with(
        build_collect,
        Dialect::Cypher,
        OptimizationLevel::None,
        vec![],
    );
    match (on, none) {
        (Ok((on_statement, _, on_changes)), Ok((off_statement, _, _))) => {
            assert_eq!(on_statement, off_statement);
            assert_no_subquery_report(&on_changes);
        }
        (Err(on), Err(off)) => assert_eq!(on, off),
        (on, off) => panic!("COLLECT body outcome changed: {on:?} vs {off:?}"),
    }
}
