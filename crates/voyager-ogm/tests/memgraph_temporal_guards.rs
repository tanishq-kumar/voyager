#![cfg(feature = "serde")]
//! Memgraph temporal compile guards: zoned time and year/month duration literals.

use voyager_ogm::ast::{BinaryOp, LiteralValue, MapProjectionElement, NodeHandle};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::schema_diff::EngineTarget;

type LiteralMaker = fn(&mut QueryBuilder) -> NodeHandle;

fn time_query(value: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let time = builder.lit_time(value).expect("valid zoned time");
    builder.r#return().select_expr(time, Some("t"));
    builder
}

fn local_time_query(value: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let time = builder.lit_localtime(value).expect("valid local time");
    builder.r#return().select_expr(time, Some("t"));
    builder
}

fn duration_query(value: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let duration = builder.lit_duration(value).expect("valid duration");
    builder.r#return().select_expr(duration, Some("d"));
    builder
}

fn compile_with(
    builder: QueryBuilder,
    engine: Option<EngineTarget>,
) -> voyager_ogm::Result<voyager_ogm::CompiledQuery> {
    let options = match engine {
        Some(engine) => CompileOptions::default().with_engine(engine),
        None => CompileOptions::default(),
    };
    compile(builder, Dialect::Cypher, &options)
}

fn memgraph_options() -> CompileOptions {
    CompileOptions::default().with_engine(EngineTarget::Memgraph)
}

fn time_literal(builder: &mut QueryBuilder) -> NodeHandle {
    builder.lit_time("12:30:00Z").expect("valid zoned time")
}

fn duration_literal(builder: &mut QueryBuilder) -> NodeHandle {
    builder.lit_duration("P1M").expect("valid duration")
}

fn assert_fluent_refused(case: &str, build: impl Fn(&mut QueryBuilder, LiteralMaker)) {
    for (label, make, expected_kind) in [
        ("zoned_time", time_literal as LiteralMaker, "zoned time"),
        (
            "duration",
            duration_literal as LiteralMaker,
            "duration literal",
        ),
    ] {
        let mut builder = QueryBuilder::new();
        build(&mut builder, make);
        let error = compile(builder, Dialect::Cypher, &memgraph_options())
            .expect_err("guarded literal must be refused on Memgraph");
        assert_eq!(
            error.code(),
            ErrorCode::UnsupportedFeature,
            "{case}/{label}: {error}"
        );
        let message = error.to_string();
        assert!(message.contains(expected_kind), "{case}/{label}: {message}");
        assert!(message.contains("memgraph"), "{case}/{label}: {message}");
    }
}

fn build_subquery(builder: &mut QueryBuilder, body: QueryBuilder) -> NodeHandle {
    let (sub_arena, sub_handle) = body.build();
    builder.import_subarena(sub_arena, sub_handle)
}

#[test]
fn zoned_time_is_refused_on_memgraph_and_compiles_elsewhere() {
    let baseline = compile_with(time_query("12:30:00Z"), None).expect("engine None compiles");
    for engine in [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::FalkorDb,
    ] {
        let compiled = compile_with(time_query("12:30:00Z"), Some(engine))
            .unwrap_or_else(|error| panic!("{engine}: {error:?}"));
        assert_eq!(compiled.statement, baseline.statement);
        assert_eq!(compiled.parameters, baseline.parameters);
    }

    let error = compile_with(time_query("12:30:00Z"), Some(EngineTarget::Memgraph))
        .expect_err("a zoned time literal must be refused for Memgraph");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    assert!(
        matches!(&error, Error::UnsupportedFeature { dialect, feature }
            if dialect == "memgraph"
                && feature.contains("zoned time")
                && feature.contains("memgraph")),
        "{error}"
    );
    assert!(error.to_string().contains("zoned time"), "{error}");
}

#[test]
fn year_month_duration_is_refused_on_memgraph_and_compiles_elsewhere() {
    let baseline =
        compile_with(duration_query("P1Y2M3DT4H5M6S"), None).expect("engine None compiles");
    for engine in [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::FalkorDb,
    ] {
        let compiled = compile_with(duration_query("P1Y2M3DT4H5M6S"), Some(engine))
            .unwrap_or_else(|error| panic!("{engine}: {error:?}"));
        assert_eq!(compiled.statement, baseline.statement);
        assert_eq!(compiled.parameters, baseline.parameters);
    }

    let error = compile_with(
        duration_query("P1Y2M3DT4H5M6S"),
        Some(EngineTarget::Memgraph),
    )
    .expect_err("a year/month duration literal must be refused for Memgraph");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    assert!(
        matches!(&error, Error::UnsupportedFeature { dialect, feature }
            if dialect == "memgraph"
                && feature.contains("duration literal")
                && feature.contains("memgraph")),
        "{error}"
    );
    assert!(error.to_string().contains("duration literal"), "{error}");
}

#[test]
fn memgraph_refuses_every_date_part_duration_designator() {
    for value in [
        "P1Y", "P2M", "P1Y2M", "P-1M", "P0Y1M", "-P1Y", "P0.5M", "P1.5Y", "P0Y2D", "P0M3D",
        "P0Y0M1D", "P0M1D", "P-0M2D", "P-0Y2D", "P1W", "P0W2D",
    ] {
        let error = compile_with(duration_query(value), Some(EngineTarget::Memgraph))
            .expect_err("date-part duration must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::UnsupportedFeature,
            "{value}: {error}"
        );
        assert!(
            error.to_string().contains("duration literal"),
            "{value}: {error}"
        );
    }
}

#[test]
fn allowed_temporal_shapes_still_compile_on_memgraph() {
    for value in ["12:30:00", "00:00:00.123456"] {
        let compiled = compile_with(local_time_query(value), Some(EngineTarget::Memgraph))
            .unwrap_or_else(|error| panic!("localtime {value}: {error}"));
        assert_eq!(compiled.statement, " RETURN localtime($__v0) AS t");
    }
    for value in ["P1D", "PT2H", "P1DT2H3M", "-P1DT2H", "PT1M", "P1.5D"] {
        let compiled = compile_with(duration_query(value), Some(EngineTarget::Memgraph))
            .unwrap_or_else(|error| panic!("duration {value}: {error}"));
        assert_eq!(compiled.statement, " RETURN duration($__v0) AS d");
    }

    let mut builder = QueryBuilder::new();
    let date = builder.lit_date("2026-11-01").unwrap();
    let datetime = builder.lit_datetime("2026-11-01T12:30:00Z").unwrap();
    let localdatetime = builder.lit_localdatetime("2026-11-01T12:30:00").unwrap();
    builder
        .r#return()
        .select_expr(date, Some("d"))
        .select_expr(datetime, Some("dt"))
        .select_expr(localdatetime, Some("ldt"));
    compile_with(builder, Some(EngineTarget::Memgraph))
        .expect("date, zoned datetime and local datetime stay allowed on Memgraph");
}

#[test]
fn zero_only_duration_designators_are_checked_after_the_emitted_rewrite() {
    for value in ["P0Y", "P0M", "P0W", "P0Y0M0W0D", "-P0M", "P0.0M"] {
        let compiled = compile_with(duration_query(value), Some(EngineTarget::Memgraph))
            .unwrap_or_else(|error| panic!("{value}: {error}"));
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("PT0S".to_string())),
            "{value}"
        );
    }
}

#[test]
fn guard_walks_predicates() {
    assert_fluent_refused("match_where", |builder, make_lit| {
        builder.r#match().node(Some("p"), vec!["Person"]);
        let age = builder.prop("p", "age");
        let lit = make_lit(builder);
        let predicate = builder.binary_expr(age, BinaryOp::Eq, lit);
        builder.where_predicate(predicate);
        let name = builder.prop("p", "name");
        builder.r#return().select_expr(name, None::<String>);
    });
}

#[test]
fn guard_walks_every_expression_position_fluent() {
    assert_fluent_refused("with_where_and_skip_limit", |builder, make_lit| {
        let one = builder.literal(LiteralValue::Int64(1));
        builder.r#with().select_expr(one, Some("x"));
        builder.skip(1);
        builder.limit(2);
        let x = builder.ident("x");
        let lit = make_lit(builder);
        let predicate = builder.binary_expr(x, BinaryOp::Eq, lit);
        builder.where_predicate(predicate);
        let x = builder.ident("x");
        builder.r#return().select_expr(x, Some("x"));
    });

    assert_fluent_refused("with_order_by", |builder, make_lit| {
        let one = builder.literal(LiteralValue::Int64(1));
        builder.r#with().select_expr(one, Some("x"));
        let lit = make_lit(builder);
        builder.order_by(lit, true);
        let x = builder.ident("x");
        builder.r#return().select_expr(x, Some("x"));
    });

    assert_fluent_refused("return_order_by", |builder, make_lit| {
        let one = builder.literal(LiteralValue::Int64(1));
        builder.r#return().select_expr(one, Some("x"));
        let lit = make_lit(builder);
        builder.order_by(lit, true);
    });

    assert_fluent_refused("set_property", |builder, make_lit| {
        builder.r#match().node(Some("p"), vec!["Person"]);
        let lit = make_lit(builder);
        builder.set_property_expr("p", "x", lit);
    });

    assert_fluent_refused("create_properties", |builder, make_lit| {
        let lit = make_lit(builder);
        builder
            .create()
            .node_with_prop_exprs(Some("p"), vec!["Person"], vec![("born", lit)]);
    });

    assert_fluent_refused("merge_properties", |builder, make_lit| {
        let lit = make_lit(builder);
        builder
            .merge()
            .node_with_prop_exprs(Some("p"), vec!["Person"], vec![("born", lit)]);
    });

    assert_fluent_refused("merge_on_create_set", |builder, make_lit| {
        builder.merge().node(Some("p"), vec!["Person"]);
        let lit = make_lit(builder);
        builder.on_create_set_expr("p", "born", lit);
    });

    assert_fluent_refused("merge_on_match_set", |builder, make_lit| {
        builder.merge().node(Some("p"), vec!["Person"]);
        let lit = make_lit(builder);
        builder.on_match_set_expr("p", "seen", lit);
    });

    assert_fluent_refused("unwind", |builder, make_lit| {
        let lit = make_lit(builder);
        builder.unwind(lit, "x");
        let x = builder.ident("x");
        builder.r#return().select_expr(x, Some("x"));
    });

    assert_fluent_refused("return_projection", |builder, make_lit| {
        let lit = make_lit(builder);
        builder.r#return().select_expr(lit, Some("t"));
    });

    assert_fluent_refused("call_subquery_body", |builder, make_lit| {
        let mut body = QueryBuilder::new();
        let lit = make_lit(&mut body);
        body.r#return().select_expr(lit, Some("v"));
        let handle = build_subquery(builder, body);
        builder.call_subquery_handle(handle, Vec::new());
        let v = builder.ident("v");
        builder.r#return().select_expr(v, Some("v"));
    });

    assert_fluent_refused("collect_subquery_body", |builder, make_lit| {
        let mut body = QueryBuilder::new();
        let lit = make_lit(&mut body);
        body.r#return().select_expr(lit, Some("v"));
        let handle = build_subquery(builder, body);
        let collect = builder.collect_subquery_handle(handle);
        builder.r#return().select_expr(collect, Some("c"));
    });

    assert_fluent_refused("exists_subquery_body", |builder, make_lit| {
        let mut body = QueryBuilder::new();
        body.r#match().node(Some("q"), vec!["Person"]);
        let lit = make_lit(&mut body);
        let qx = body.prop("q", "x");
        let predicate = body.binary_expr(qx, BinaryOp::Eq, lit);
        body.where_predicate(predicate);
        let handle = build_subquery(builder, body);
        let exists = builder.exists_subquery(handle);
        builder.r#return().select_expr(exists, Some("e"));
    });

    assert_fluent_refused("count_subquery_body", |builder, make_lit| {
        let mut body = QueryBuilder::new();
        body.r#match().node(Some("q"), vec!["Person"]);
        let lit = make_lit(&mut body);
        let qx = body.prop("q", "x");
        let predicate = body.binary_expr(qx, BinaryOp::Eq, lit);
        body.where_predicate(predicate);
        let handle = build_subquery(builder, body);
        let count = builder.count_subquery(handle);
        builder.r#return().select_expr(count, Some("c"));
    });

    assert_fluent_refused("union_branch", |builder, make_lit| {
        let one = builder.literal(LiteralValue::Int64(1));
        builder.r#return().select_expr(one, Some("v"));
        let mut other = QueryBuilder::new();
        let lit = make_lit(&mut other);
        other.r#return().select_expr(lit, Some("v"));
        builder.union(other);
    });

    assert_fluent_refused("let_clause", |builder, make_lit| {
        builder.r#match().node(Some("p"), vec!["Person"]);
        let lit = make_lit(builder);
        builder.let_("x", lit);
        let x = builder.ident("x");
        builder.r#return().select_expr(x, Some("x"));
    });

    assert_fluent_refused("pattern_property_map", |builder, make_lit| {
        let lit = make_lit(builder);
        builder
            .r#match()
            .node_with_prop_exprs(Some("p"), vec!["Person"], vec![("born", lit)]);
        let born = builder.prop("p", "born");
        builder.r#return().select_expr(born, Some("born"));
    });

    assert_fluent_refused("list_nesting", |builder, make_lit| {
        let lit = make_lit(builder);
        let list = builder.list_literal(vec![lit]);
        builder.r#return().select_expr(list, Some("xs"));
    });

    assert_fluent_refused("map_nesting", |builder, make_lit| {
        let lit = make_lit(builder);
        let map = builder.map_literal(vec![("k".to_string(), lit)]);
        builder.r#return().select_expr(map, Some("m"));
    });

    assert_fluent_refused("case_nesting", |builder, make_lit| {
        let condition = builder.literal(LiteralValue::Bool(true));
        let lit = make_lit(builder);
        let case = builder.case_when(None, vec![(condition, lit)], None);
        builder.r#return().select_expr(case, Some("c"));
    });

    assert_fluent_refused("map_projection_entry", |builder, make_lit| {
        builder.r#match().node(Some("p"), vec!["Person"]);
        let target = builder.ident("p");
        let lit = make_lit(builder);
        let projection = builder.map_projection(
            target,
            vec![MapProjectionElement::Entry {
                key: "k".to_string(),
                expression: lit,
            }],
        );
        builder
            .r#return()
            .select_expr(projection, Some("projection"));
    });

    assert_fluent_refused("list_comprehension", |builder, make_lit| {
        let one = builder.literal(LiteralValue::Int64(1));
        let source = builder.list_literal(vec![one]);
        let lit = make_lit(builder);
        let comprehension = builder.list_comprehension("x", source, None, Some(lit));
        builder
            .r#return()
            .select_expr(comprehension, Some("values"));
    });

    assert_fluent_refused("function_and_binary_nesting", |builder, make_lit| {
        let lit = make_lit(builder);
        let one = builder.literal(LiteralValue::Int64(1));
        let sum = builder.binary_expr(one, BinaryOp::Add, lit);
        let call = builder.function("coalesce", vec![sum, one]);
        builder.r#return().select_expr(call, Some("value"));
    });
}

#[cfg(feature = "serde")]
mod spec_positions {
    use super::*;
    use serde_json::{Value, json};

    fn assert_spec_refused(case: &str, build: impl Fn(Value) -> Value) {
        for (label, expression, expected_kind) in [
            ("zoned_time", json!(["lit_time", "12:30:00Z"]), "zoned time"),
            (
                "duration",
                json!(["lit_duration", "P1M"]),
                "duration literal",
            ),
        ] {
            let spec = build(expression);
            let builder = voyager_ogm::spec::build_query(&spec)
                .unwrap_or_else(|error| panic!("{case}/{label}: invalid spec: {error}"));
            let error = compile(builder, Dialect::Cypher, &memgraph_options())
                .expect_err("spec literal must be refused on Memgraph");
            assert_eq!(
                error.code(),
                ErrorCode::UnsupportedFeature,
                "{case}/{label}: {error}"
            );
            let message = error.to_string();
            assert!(message.contains(expected_kind), "{case}/{label}: {message}");
            assert!(message.contains("memgraph"), "{case}/{label}: {message}");
        }
    }

    #[test]
    fn guard_walks_every_expression_position_query_spec() {
        assert_spec_refused("with_where_and_skip_limit", |expr| {
            json!({
                "spec_version": 1,
                "with_clauses": [{
                    "projections": [["expr", ["lit", 1], "x"]],
                    "skip": 1,
                    "limit": 2,
                    "where": ["bin", "eq", ["ident", "x"], expr],
                }],
                "projections": [["expr", ["ident", "x"], "x"]],
            })
        });

        assert_spec_refused("with_order_by", |expr| {
            json!({
                "spec_version": 1,
                "with_clauses": [{
                    "projections": [["expr", ["lit", 1], "x"]],
                    "order_by": [[expr, true]],
                }],
                "projections": [["expr", ["ident", "x"], "x"]],
            })
        });

        assert_spec_refused("return_order_by", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["lit", 1], "x"]],
                "order_by": [[expr, true]],
            })
        });

        assert_spec_refused("set_property", |expr| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "mutations": [["set", "p", "x", expr]],
                "projections": [["expr", ["lit", 1], "ok"]],
            })
        });

        assert_spec_refused("create_properties", |expr| {
            json!({
                "spec_version": 1,
                "mutations": [["create", [[["node", "p", ["Person"], {"born": expr}]]]]],
                "projections": [["expr", ["lit", 1], "ok"]],
            })
        });

        assert_spec_refused("merge_properties", |expr| {
            json!({
                "spec_version": 1,
                "mutations": [["merge", [["node", "p", ["Person"], {"born": expr}]], [], []]],
                "projections": [["expr", ["lit", 1], "ok"]],
            })
        });

        assert_spec_refused("merge_on_create_set", |expr| {
            json!({
                "spec_version": 1,
                "mutations": [["merge", [["node", "p", ["Person"]]], [["p", "born", expr]], []]],
                "projections": [["expr", ["lit", 1], "ok"]],
            })
        });

        assert_spec_refused("merge_on_match_set", |expr| {
            json!({
                "spec_version": 1,
                "mutations": [["merge", [["node", "p", ["Person"]]], [], [["p", "seen", expr]]]],
                "projections": [["expr", ["lit", 1], "ok"]],
            })
        });

        assert_spec_refused("unwind", |expr| {
            json!({
                "spec_version": 1,
                "pipeline": [
                    {"unwind": [expr, "x"]},
                    {"return": {"projections": [["expr", ["ident", "x"], "x"]]}},
                ],
            })
        });

        assert_spec_refused("return_projection", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", expr, "t"]],
            })
        });

        assert_spec_refused("call_subquery_body", |expr| {
            json!({
                "spec_version": 1,
                "pipeline": [
                    {"call_subquery": {"query": {
                        "spec_version": 1,
                        "projections": [["expr", expr, "v"]],
                    }}},
                    {"return": {"projections": [["expr", ["ident", "v"], "v"]]}},
                ],
            })
        });

        assert_spec_refused("collect_subquery_body", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["collect_subquery", {
                    "spec_version": 1,
                    "projections": [["expr", expr, "v"]],
                }], "c"]],
            })
        });

        assert_spec_refused("exists_subquery_body", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["exists", {
                    "spec_version": 1,
                    "matches": [{
                        "paths": [[["node", "q", ["Person"]]]],
                        "where": ["bin", "eq", ["prop", "q", "x"], expr],
                    }],
                }], "e"]],
            })
        });

        assert_spec_refused("count_subquery_body", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["count", {
                    "spec_version": 1,
                    "matches": [{
                        "paths": [[["node", "q", ["Person"]]]],
                        "where": ["bin", "eq", ["prop", "q", "x"], expr],
                    }],
                }], "c"]],
            })
        });

        assert_spec_refused("union_branch", |expr| {
            json!({
                "spec_version": 1,
                "union": [
                    {"spec_version": 1, "projections": [["expr", expr, "v"]]},
                    {"spec_version": 1, "projections": [["expr", ["lit", 1], "v"]]},
                ],
            })
        });

        assert_spec_refused("let_clause", |expr| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "linear_clauses": [["let", "x", expr]],
                "projections": [["expr", ["ident", "x"], "x"]],
            })
        });

        assert_spec_refused("pattern_property_map", |expr| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"], {"born": expr}]]]}],
                "projections": [["field", "p", "born", null]],
            })
        });

        assert_spec_refused("list_nesting", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["list", [expr]], "xs"]],
            })
        });

        assert_spec_refused("map_nesting", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["map", [["k", expr]]], "m"]],
            })
        });

        assert_spec_refused("case_nesting", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["case", null, [[["lit", true], expr]], null], "c"]],
            })
        });

        assert_spec_refused("map_projection_entry", |expr| {
            json!({
                "spec_version": 1,
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
                "projections": [["expr", ["map_proj", ["ident", "p"], [["entry", "k", expr]]], "m"]],
            })
        });

        assert_spec_refused("list_comprehension", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["list_comp", "x", ["list", [["lit", 1]]], null, expr], "values"]],
            })
        });

        assert_spec_refused("function_and_binary_nesting", |expr| {
            json!({
                "spec_version": 1,
                "projections": [["expr", ["fn", "coalesce", [["bin", "add", ["lit", 1], expr], ["lit", 1]]], "value"]],
            })
        });
    }
}

#[test]
fn nested_literal_containers_are_not_typed_constructors() {
    // LiteralValue::List/Map degrade nested temporals to plain values on every
    // emitter and driver path, so Memgraph must not refuse them as zoned time.
    let mut list_query = QueryBuilder::new();
    let nested = list_query.literal(LiteralValue::List(vec![
        LiteralValue::String("ok".to_string()),
        LiteralValue::Time("12:30:00Z".to_string()),
        LiteralValue::Duration("P1M".to_string()),
    ]));
    list_query.r#return().select_expr(nested, Some("values"));
    let compiled = compile_with(list_query, Some(EngineTarget::Memgraph))
        .expect("nested typed values bind as plain ISO strings");
    assert_eq!(compiled.statement, " RETURN $__v0 AS values");
}

#[test]
fn guard_is_scoped_to_memgraph_with_the_cypher_dialect() {
    let options = CompileOptions::default().with_engine(EngineTarget::Memgraph);
    let cypher_25 = compile(time_query("12:30:00Z"), Dialect::Cypher25, &options)
        .expect("cypher_25 is outside the guard scope");
    assert!(cypher_25.statement.contains("time("));
    let falkordb = compile(time_query("12:30:00Z"), Dialect::FalkorDb, &options)
        .expect("falkordb is a different dialect");
    assert!(falkordb.statement.contains("$__v0"));
    let memgraph_alias = compile(
        time_query("12:30:00Z"),
        "memgraph".parse::<Dialect>().expect("alias"),
        &options,
    );
    assert_eq!(
        memgraph_alias
            .expect_err("memgraph is an alias of cypher")
            .code(),
        ErrorCode::UnsupportedFeature
    );
}

#[test]
fn memgraph_duration_allowlist_refuses_only_shapes_memgraph_rejects() {
    for value in [
        "P1.5DT2H",
        "P0.5DT1.5H",
        "P0.0DT1H",
        "P-0.0DT1H",
        "P1DT1.5H30M",
        "PT1.5H30M",
        "PT1H0.5M0S",
        "PT1.5M30S",
    ] {
        let error = compile_with(duration_query(value), Some(EngineTarget::Memgraph))
            .expect_err("duration outside Memgraph grammar must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::UnsupportedFeature,
            "{value}: {error}"
        );
        assert!(
            error.to_string().contains("duration literal"),
            "{value}: {error}"
        );
    }
    for value in [
        "P1.5D",
        "P1DT0.5H",
        "PT1.5H",
        "PT1H30.5M",
        "PT1H30M0.5S",
        "P-1DT-0.5H",
        "P1000000D",
    ] {
        compile_with(duration_query(value), Some(EngineTarget::Memgraph))
            .unwrap_or_else(|error| panic!("duration {value}: {error}"));
    }
}

#[test]
fn memgraph_localtime_allowlist_accepts_only_live_shapes() {
    for value in [
        "00:00:00",
        "12:30:00",
        "23:59:59",
        "12:30:00.123",
        "12:30:00.123456",
    ] {
        compile_with(local_time_query(value), Some(EngineTarget::Memgraph))
            .unwrap_or_else(|error| panic!("localtime {value}: {error}"));
    }
    for value in [
        "12:30:00.1",
        "12:30:00.11",
        "12:30:00.1234",
        "12:30:00.12345",
        "12:30:00.1234567",
        "12:30:00.12345678",
        "12:30:00.123456789",
    ] {
        let error = compile_with(local_time_query(value), Some(EngineTarget::Memgraph))
            .expect_err("localtime fractional length outside Memgraph grammar must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::UnsupportedFeature,
            "{value}: {error}"
        );
        assert!(
            error.to_string().contains("time literal"),
            "{value}: {error}"
        );
    }
}

#[test]
fn deep_nesting_is_walked_without_a_depth_cutoff() {
    for level in [260usize, 300] {
        for optimize_none in [false, true] {
            let mut builder = QueryBuilder::new();
            let mut expr = builder.lit_time("12:30:00Z").expect("valid zoned time");
            let zero = builder.literal(LiteralValue::Int64(0));
            for _ in 0..level {
                expr = builder.function("coalesce", vec![expr, zero]);
            }
            builder.r#return().select_expr(expr, Some("t"));
            let mut options = memgraph_options();
            if optimize_none {
                options = options.without_optimization();
            }
            let error = compile(builder, Dialect::Cypher, &options)
                .expect_err("deep coalesce must still be refused");
            assert_eq!(error.code(), ErrorCode::UnsupportedFeature);

            let mut builder = QueryBuilder::new();
            let mut expr = builder.lit_duration("P1M").expect("valid duration");
            let one = builder.literal(LiteralValue::Int64(1));
            for _ in 0..level {
                expr = builder.binary_expr(expr, BinaryOp::Add, one);
            }
            builder.r#return().select_expr(expr, Some("d"));
            let mut options = memgraph_options();
            if optimize_none {
                options = options.without_optimization();
            }
            let error = compile(builder, Dialect::Cypher, &options)
                .expect_err("deep binary nesting must still be refused");
            assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn compile_options_deserializes_without_engine_field() {
    let mut value = serde_json::to_value(CompileOptions::default()).expect("serialize options");
    let object = value.as_object_mut().expect("options object");
    object.remove("engine");
    let options: CompileOptions =
        serde_json::from_value(value.clone()).expect("deserialize options without engine");
    assert!(options.engine.is_none());

    let object = value.as_object_mut().expect("options object");
    object.insert("engine".to_string(), serde_json::json!("memgraph"));
    let with_engine: CompileOptions =
        serde_json::from_value(value).expect("deserialize options with engine");
    assert_eq!(with_engine.engine, Some(EngineTarget::Memgraph));
}
