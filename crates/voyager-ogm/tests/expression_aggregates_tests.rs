#![cfg(feature = "serde")]
//! Expression-level aggregates and `COLLECT(DISTINCT)`.

use voyager_ogm::ast::AggregationFunc;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::spec::export::spec_from_ast;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile as compile_spec};

fn arithmetic_query() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("r"), vec!["Review"]);
    let qty = builder.prop("r", "qty");
    let amount = builder.prop("r", "amount");
    let product = builder.binary_expr(amount, voyager_ogm::ast::BinaryOp::Mul, qty);
    builder.select_aggregate(product, AggregationFunc::Sum, Some("revenue"));
    builder
}

#[test]
fn expression_aggregate_compiles_on_every_cypher_family_dialect() {
    for (dialect, expected) in [
        (Dialect::Cypher, "SUM(r.amount * r.qty) AS revenue"),
        (Dialect::Cypher25, "SUM(r.amount * r.qty) AS revenue"),
        (Dialect::FalkorDb, "SUM(r.amount * r.qty) AS revenue"),
        (
            Dialect::age("age_graph"),
            "coalesce(sum(r.amount * r.qty), 0) AS revenue",
        ),
        (Dialect::IsoGql, "SUM(r.amount * r.qty) AS revenue"),
    ] {
        let compiled = arithmetic_query()
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            compiled.statement.contains(expected),
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn collect_distinct_lowers_per_dialect() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.select_property_aggregate(
        "p",
        "city",
        AggregationFunc::CollectDistinct,
        Some("cities"),
    );
    for dialect in [Dialect::Cypher, Dialect::Cypher25, Dialect::FalkorDb] {
        let compiled = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            compiled
                .statement
                .contains("COLLECT(DISTINCT p.city) AS cities"),
            "{dialect}: {}",
            compiled.statement
        );
    }
    let iso = builder
        .compile(Dialect::IsoGql, &CompileOptions::default())
        .expect("iso_gql collect_distinct");
    assert!(iso.statement.contains("COLLECT(DISTINCT p.city) AS cities"));
    let age = builder
        .compile(Dialect::age("age_graph"), &CompileOptions::default())
        .expect("age collect_distinct");
    assert!(
        age.statement.contains("COLLECT(DISTINCT p.city) AS cities"),
        "{}",
        age.statement
    );

    for (dialect, empty) in [(Dialect::SqlPgq, "'{}'"), (Dialect::DuckPgq, "[]")] {
        let compiled = builder
            .clone()
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        let expected = format!(
            "COALESCE(ARRAY_AGG(DISTINCT \"city\") FILTER (WHERE \"city\" IS NOT NULL), {empty}) AS \"cities\""
        );
        assert!(
            compiled.statement.contains(&expected),
            "{dialect}: {}",
            compiled.statement
        );
    }
}

#[test]
fn pgq_rejects_whole_entity_collect_distinct() {
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("n"), vec!["Person"]);
        let whole = builder.ident("n");
        builder.select_aggregate(whole, AggregationFunc::CollectDistinct, Some("all_people"));
        let error = builder
            .compile(dialect.clone(), &CompileOptions::default())
            .expect_err("whole-entity collect_distinct is unsupported");
        match error {
            Error::UnsupportedFeature { feature, .. } => assert!(
                feature.contains("COLLECT(DISTINCT n)"),
                "{dialect}: {feature}"
            ),
            other => panic!("{dialect}: expected UnsupportedFeature, got {other:?}"),
        }
    }
}

#[test]
fn nested_aggregate_via_typed_projection_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let inner = builder.prop("p", "age");
    let inner_count = builder.function("count", vec![inner]);
    builder.select_aggregate(inner_count, AggregationFunc::Sum, Some("nested"));
    let error = builder
        .try_build()
        .expect_err("nested aggregate is rejected");
    assert_eq!(error.code(), ErrorCode::InvalidClause, "{error}");
    assert!(error.to_string().contains("nested aggregation"), "{error}");
}

#[test]
fn nested_aggregate_via_function_call_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let inner = builder.prop("p", "age");
    let inner_count = builder.function("count", vec![inner]);
    let outer = builder.function("sum", vec![inner_count]);
    builder.select_expr(outer, Some("nested"));
    let error = builder
        .try_build()
        .expect_err("nested aggregate is rejected");
    assert_eq!(error.code(), ErrorCode::InvalidClause, "{error}");
    assert!(error.to_string().contains("nested aggregation"), "{error}");
}

#[test]
fn sibling_aggregates_are_allowed() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let age = builder.prop("p", "age");
    let sum = builder.function("sum", vec![age]);
    let p = builder.ident("p");
    let count = builder.function("count", vec![p]);
    let combined = builder.binary_expr(sum, voyager_ogm::ast::BinaryOp::Add, count);
    builder.select_expr(combined, Some("combined"));
    builder.try_build().expect("sibling aggregates are allowed");
}

#[test]
fn spec_expression_aggregate_round_trips_through_ast_and_compiles() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "r", ["Review"]]]]}],
        "projections": [
            ["agg", ["bin", "mul", ["prop", "r", "amount"], ["prop", "r", "qty"]], "sum", "revenue"],
            ["agg", "r", "city", "collect_distinct", "cities"]
        ]
    });
    let builder = build_query(&spec).expect("spec builds");
    let (arena, root) = builder.try_build().expect("spec validates");
    let exported = spec_from_ast(&arena, root).expect("export succeeds");
    let document = exported.to_json_value();
    assert_eq!(
        document["projections"],
        serde_json::json!([
            [
                "agg",
                ["bin", "mul", ["prop", "r", "amount"], ["prop", "r", "qty"]],
                "sum",
                "revenue"
            ],
            ["agg", "r", "city", "collect_distinct", "cities"]
        ])
    );

    let rebuilt = build_query(&document).expect("exported spec builds");
    let (rebuilt_arena, rebuilt_root) = rebuilt.try_build().expect("exported spec validates");
    let re_exported = spec_from_ast(&rebuilt_arena, rebuilt_root).expect("re-export succeeds");
    assert_eq!(re_exported.to_json_value(), document);

    for dialect in [
        "cypher",
        "cypher_25",
        "falkordb",
        "age",
        "iso_gql",
        "sql_pgq",
        "duck_pgq",
    ] {
        let from_spec = compile_spec(&document, dialect, &SpecCompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            from_spec.compiled.statement.contains("revenue"),
            "{dialect}: {}",
            from_spec.compiled.statement
        );
    }
    let from_ast = arithmetic_query()
        .compile(Dialect::Cypher, &CompileOptions::default())
        .expect("AST compiles");
    let from_spec =
        compile_spec(&document, "cypher", &SpecCompileOptions::default()).expect("spec compiles");
    assert!(
        from_spec
            .compiled
            .statement
            .contains("SUM(r.amount * r.qty) AS revenue")
    );
    assert!(
        from_ast
            .statement
            .contains("SUM(r.amount * r.qty) AS revenue")
    );
}

#[test]
fn legacy_property_aggregate_export_stays_five_elements() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["agg", "p", "city", "collect_distinct", "cities"],
            ["agg", "p", "*", "count", "total"]
        ]
    });
    let builder = build_query(&spec).expect("legacy spec builds");
    let (arena, root) = builder.try_build().expect("legacy spec validates");
    let exported = spec_from_ast(&arena, root)
        .expect("legacy export succeeds")
        .to_json_value();
    assert_eq!(exported["projections"], spec["projections"]);
}

#[test]
fn spec_rejects_a_four_element_aggregate_without_an_alias_in_with() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{
            "projections": [
                ["agg", ["bin", "mul", ["prop", "p", "age"], ["lit", 2]], "sum", null]
            ]
        }],
        "projections": [["field", "p", "name", null]]
    });
    let error = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
        .expect_err("unaliased aggregate in WITH is rejected");
    assert_eq!(error.code().as_str(), "INVALID_SPEC", "{error}");
    assert_eq!(error.path(), Some("/with_clauses/0/projections/0"));
}

#[test]
fn aggregate_order_by_alias_is_accepted_per_dialect() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let age = builder.prop("p", "age");
    builder.select_aggregate(age, AggregationFunc::CollectDistinct, Some("ages"));
    let alias = builder.ident("ages");
    builder.order_by(alias, false);
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::age("age_graph"),
        Dialect::IsoGql,
        Dialect::SqlPgq,
        Dialect::DuckPgq,
    ] {
        let compiled = builder
            .clone()
            .compile(dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect}: {error}"));
        assert!(
            compiled.statement.contains("ORDER BY \"ages\" DESC")
                || compiled.statement.contains("ORDER BY ages DESC"),
            "{dialect}: {}",
            compiled.statement
        );
    }
    let _ = compile(
        arithmetic_query(),
        Dialect::Cypher,
        &CompileOptions::default(),
    )
    .expect("smoke compile");
}

fn nested_error(builder: &QueryBuilder) -> Error {
    builder
        .clone()
        .try_build()
        .expect_err("nested aggregate must be rejected")
}

fn assert_nested_invalid_clause(error: Error) {
    assert_eq!(error.code(), ErrorCode::InvalidClause, "{error}");
    assert!(error.to_string().contains("nested aggregation"), "{error}");
}

#[test]
fn nested_aggregate_in_root_order_by_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("r"), vec!["Review"]);
    let name = builder.prop("r", "name");
    builder.select_expr(name, Some("name"));
    let age = builder.prop("r", "age");
    let inner = builder.function("count", vec![age]);
    let outer = builder.function("sum", vec![inner]);
    builder.order_by(outer, false);
    assert_nested_invalid_clause(nested_error(&builder));
}

#[test]
fn nested_aggregate_in_with_where_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("r"), vec!["Review"]);
    builder.r#with();
    builder.select_property("r", "name", Some("name"));
    let age = builder.prop("r", "age");
    let inner = builder.function("count", vec![age]);
    let outer = builder.function("sum", vec![inner]);
    let zero = builder.literal(0i64);
    let predicate = builder.binary_expr(outer, voyager_ogm::ast::BinaryOp::Gt, zero);
    builder.where_predicate(predicate);
    builder.r#return().select_property("name", "", Some("name"));
    assert_nested_invalid_clause(nested_error(&builder));
}

#[test]
fn nested_aggregate_in_set_value_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let age = builder.prop("p", "age");
    let inner = builder.function("count", vec![age]);
    let outer = builder.function("sum", vec![inner]);
    builder.set_property_expr("p", "score", outer);
    assert_nested_invalid_clause(nested_error(&builder));
}

#[test]
fn nested_aggregate_in_a_pattern_comprehension_path_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("outer"), vec!["Review"]);
    let path = builder.subquery(|q| {
        let x = q.param("x");
        let sum = q.function("sum", vec![x]);
        q.node_with_prop_exprs(Some("a"), vec!["A"], vec![("x", sum)])
            .to_types(vec!["R"])
            .node(Some("b"), vec!["B"]);
    });
    let name = builder.prop("b", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder.select_aggregate(
        comprehension,
        AggregationFunc::CollectDistinct,
        Some("names"),
    );
    assert_nested_invalid_clause(nested_error(&builder));
}

#[test]
fn nested_aggregate_in_create_pattern_is_rejected() {
    let mut builder = QueryBuilder::new();
    let x = builder.param("x");
    let count = builder.function("count", vec![x]);
    let sum = builder.function("sum", vec![count]);
    builder
        .create()
        .node_with_prop_exprs(Some("n"), vec!["Thing"], vec![("x", sum)]);
    assert_nested_invalid_clause(nested_error(&builder));
}

#[test]
fn later_stage_aggregating_an_earlier_alias_is_allowed() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.r#with();
    let age = builder.prop("p", "age");
    builder.select_aggregate(age, AggregationFunc::Sum, Some("total"));
    builder.r#return();
    let total = builder.ident("total");
    builder.select_aggregate(total, AggregationFunc::Sum, Some("grand"));
    builder
        .try_build()
        .expect("aggregating an earlier alias in a later stage is allowed");
}

#[test]
fn function_form_collect_distinct_is_not_an_aggregate() {
    for name in ["collect_distinct", "my_udf"] {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("r"), vec!["Review"]);
        let city = builder.prop("r", "city");
        let call = builder.function(name, vec![city]);
        builder.select_expr(call, Some("c"));
        builder.order_by_property("r", "name", true);
        let compiled = builder
            .compile(Dialect::Cypher, &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        assert!(
            compiled.statement.contains(&format!("{name}(r.city) AS c")),
            "{name}: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("ORDER BY r.name ASC"),
            "{name}: {}",
            compiled.statement
        );
        let pgq = builder
            .compile(Dialect::SqlPgq, &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{name} sql_pgq: {error}"));
        assert!(
            pgq.statement
                .contains(&format!("{name}(\"r\".\"city\") AS \"c\"")),
            "{name}: {}",
            pgq.statement
        );
        assert!(
            !pgq.statement.contains("ARRAY_AGG"),
            "{name}: {}",
            pgq.statement
        );
    }
}

#[test]
fn four_element_order_by_matcher_is_function_aware() {
    let accepted = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["agg", ["prop", "p", "age"], "sum", "total"]],
        "order_by": [[["fn", "sum", [["prop", "p", "age"]]], false]]
    });
    compile_spec(&accepted, "cypher", &SpecCompileOptions::default())
        .expect("ORDER BY repeating the aggregate function call is accepted");

    for function in ["sum", "collect_distinct"] {
        let four = serde_json::json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["agg", ["prop", "p", "age"], function, "ages"]],
            "order_by": [[["prop", "p", "age"]], false]
        });
        let five = serde_json::json!({
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["agg", "p", "age", function, "ages"]],
            "order_by": [[["prop", "p", "age"]], false]
        });
        let four_error = compile_spec(&four, "cypher", &SpecCompileOptions::default())
            .expect_err("ORDER BY cannot read the pre-aggregation variable");
        let five_error = compile_spec(&five, "cypher", &SpecCompileOptions::default())
            .expect_err("ORDER BY cannot read the pre-aggregation variable");
        assert_eq!(four_error.code().as_str(), "INVALID_SPEC", "{four_error}");
        assert_eq!(five_error.code().as_str(), "INVALID_SPEC", "{five_error}");
        assert_eq!(
            four_error.path(),
            five_error.path(),
            "{function}: {} vs {}",
            four_error,
            five_error
        );
        assert!(
            four_error
                .path()
                .is_some_and(|path| path.starts_with("/order_by/0")),
            "{function}: {four_error}"
        );
    }
}

#[test]
fn spec_nested_aggregate_in_order_by_and_with_where_is_invalid_spec() {
    let order_by_nested = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["field", "p", "name", "name"]],
        "order_by": [[["fn", "sum", [["fn", "count", [["prop", "p", "age"]]]]], false]]
    });
    let with_where_nested = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "with_clauses": [{
            "projections": [["field", "p", "name", "name"]],
            "where": ["bin", "gt", ["fn", "sum", [["fn", "count", [["prop", "p", "age"]]]]], ["lit", 0]]
        }],
        "projections": [["field", "name", "", null]]
    });
    for spec in [order_by_nested, with_where_nested] {
        let error = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
            .expect_err("nested aggregate is rejected through Query Spec");
        assert_eq!(error.code().as_str(), "INVALID_SPEC", "{error}");
        assert!(error.to_string().contains("nested aggregation"), "{error}");
    }
}

#[test]
fn wrong_arity_aggregate_names_both_shapes() {
    let cases = [
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["agg", ["prop", "p", "age"], "sum"]]
            }),
            "/projections/0",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [[
                    "agg", ["prop", "p", "age"], "sum", "total", "extra", "more"
                ]]
            }),
            "/projections/0/5",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [[
                    "agg", ["prop", "p", "age"], "sum", "total", "extra"
                ]]
            }),
            "/projections/0/1",
        ),
    ];
    for (spec, expected_path) in cases {
        let error = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
            .expect_err("wrong arity is rejected");
        assert_eq!(error.code().as_str(), "INVALID_SPEC", "{error}");
        assert_eq!(error.path(), Some(expected_path), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("[agg, expression, func, alias]")
                && message.contains("[agg, variable, property, func, alias]"),
            "{message}"
        );
    }
}

#[test]
fn nested_property_access_aggregate_falls_through_to_the_expression_exporter() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let mut nested_builder = QueryBuilder::new();
    let address = nested_builder.prop("p", "address");
    let mut nested_arena = nested_builder.into_arena();
    let nested = nested_arena.alloc(voyager_ogm::ast::AstNode::PropertyAccess {
        target: address,
        property: "city".to_string(),
    });
    let nested = builder.import_subarena(nested_arena, nested);
    builder.select_aggregate(nested, AggregationFunc::Sum, Some("total"));
    let (arena, root) = builder.build();
    let error = spec_from_ast(&arena, root)
        .expect_err("nested property access has no Query Spec expression tag");
    assert!(
        !error
            .to_string()
            .contains("an aggregation over a non-identifier expression"),
        "{error}"
    );
    assert!(
        error
            .to_string()
            .contains("property access on a target that is not an identifier"),
        "{error}"
    );
}
