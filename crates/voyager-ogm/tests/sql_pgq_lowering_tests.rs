#![cfg(feature = "serde")]
//! SQL/PGQ lowering of list literals, projection-only queries, multi-path MATCH
//! and integer AVG, plus pattern comprehension validation across dialects.
//!
//! Every statement asserted here was also run on PostgreSQL 19 SQL/PGQ and on
//! DuckDB with DuckPGQ while the lowering was designed.

use serde_json::{Value, json};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::spec::{SpecCompileOptions, compile};

fn options(dialect: &str) -> SpecCompileOptions {
    let graph_name = if dialect == "age" { "age_graph" } else { "g" };
    SpecCompileOptions::new()
        .with_graph_name(Some(graph_name.to_string()))
        .with_optimize(false)
        .with_use_cache(false)
}

fn statement(spec: &Value, dialect: &str) -> String {
    compile(spec, dialect, &options(dialect))
        .unwrap_or_else(|error| panic!("{dialect}: {}", error.message()))
        .compiled
        .statement
}

fn error_code(spec: &Value, dialect: &str) -> String {
    compile(spec, dialect, &options(dialect))
        .err()
        .unwrap_or_else(|| panic!("{dialect}: expected an error"))
        .code()
        .as_str()
        .to_string()
}

fn person_projection(expr: Value) -> Value {
    json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", expr, "xs"]]
    })
}

fn columns_of(stmt: &str) -> &str {
    let start = stmt.find("COLUMNS (").expect("COLUMNS clause") + "COLUMNS (".len();
    &stmt[start..stmt.len() - 2]
}

#[test]
fn list_literals_lower_to_typed_array_constructors() {
    let cases = [
        (
            json!(["list", [["lit", 1], ["lit", 2]]]),
            "ARRAY[CAST($__v0 AS BIGINT), CAST($__v1 AS BIGINT)] AS \"xs\"",
        ),
        (
            json!(["list", [["lit", 1], ["lit", 2.5]]]),
            "ARRAY[CAST($__v0 AS BIGINT), CAST($__v1 AS DOUBLE PRECISION)] AS \"xs\"",
        ),
        (
            json!(["list", [["lit", "a"], ["lit", "b"]]]),
            "ARRAY[CAST($__v0 AS TEXT), CAST($__v1 AS TEXT)] AS \"xs\"",
        ),
        (
            json!(["list", [["lit", true], ["lit", null]]]),
            "ARRAY[CAST($__v0 AS BOOLEAN), $__v1] AS \"xs\"",
        ),
        (
            json!(["list", [["prop", "p", "name"], ["lit", "x"]]]),
            "ARRAY[\"p\".\"name\", CAST($__v0 AS TEXT)] AS \"xs\"",
        ),
        (
            json!(["list", [["list", [["lit", 1]]], ["list", [["lit", 2]]]]]),
            "ARRAY[ARRAY[CAST($__v0 AS BIGINT)], ARRAY[CAST($__v1 AS BIGINT)]] AS \"xs\"",
        ),
    ];
    for (expr, expected) in cases {
        let spec = person_projection(expr);
        for dialect in ["sql_pgq", "duckpgq"] {
            let stmt = statement(&spec, dialect);
            assert_eq!(columns_of(&stmt), expected, "{dialect}: {stmt}");
        }
    }
}

#[test]
fn empty_list_literal_is_typed_on_postgres_and_bare_on_duckpgq() {
    let spec = person_projection(json!(["list", []]));
    assert_eq!(
        columns_of(&statement(&spec, "sql_pgq")),
        "ARRAY[]::TEXT[] AS \"xs\""
    );
    assert_eq!(columns_of(&statement(&spec, "duckpgq")), "[] AS \"xs\"");
}

#[test]
fn heterogeneous_list_literal_is_rejected_on_postgres_only() {
    for expr in [
        json!(["list", [["lit", 1], ["lit", "a"]]]),
        json!(["list", [["lit", true], ["lit", 1]]]),
        json!(["list", [["lit", "a"], ["list", [["lit", "b"]]]]]),
    ] {
        let spec = person_projection(expr);
        assert_eq!(error_code(&spec, "sql_pgq"), "UNSUPPORTED_FEATURE");
        statement(&spec, "duckpgq");
    }
}

#[test]
fn list_membership_still_uses_an_in_list() {
    let spec = json!({
        "spec_version": 1,
        "matches": [{
            "paths": [[["node", "p", ["Person"]]]],
            "where": ["bin", "in", ["prop", "p", "name"], ["list", [["lit", "a"], ["lit", "b"]]]]
        }],
        "projections": [["field", "p", "name", null]]
    });
    let stmt = statement(&spec, "sql_pgq");
    assert!(
        stmt.contains("WHERE \"p\".\"name\" IN ($__v0, $__v1)"),
        "{stmt}"
    );
}

#[test]
fn projection_only_spec_emits_a_plain_select() {
    let spec = json!({
        "spec_version": 1,
        "projections": [["expr", ["lit", 1], "x"], ["expr", ["lit", "a"], "y"]],
        "distinct": true,
        "order_by": [[["ident", "x"], false]],
        "skip": 1,
        "limit": 5
    });
    for dialect in ["sql_pgq", "duckpgq"] {
        assert_eq!(
            statement(&spec, dialect),
            "SELECT DISTINCT $__v0 AS \"x\", $__v1 AS \"y\" ORDER BY \"x\" DESC NULLS FIRST LIMIT 5 OFFSET 1",
            "{dialect}"
        );
    }
    let explain = json!({
        "spec_version": 1,
        "execution_mode": "explain",
        "projections": [["expr", ["lit", 1], null]]
    });
    assert_eq!(
        statement(&explain, "sql_pgq"),
        "EXPLAIN SELECT $__v0 AS \"col\""
    );
}

#[test]
fn projection_only_aggregate_uses_a_derived_table() {
    let spec = json!({
        "spec_version": 1,
        "projections": [["expr", ["fn", "avg", [["lit", 3]]], "a"]]
    });
    assert_eq!(
        statement(&spec, "sql_pgq"),
        "SELECT CAST(AVG(\"col_0\") AS DOUBLE PRECISION) AS \"a\" FROM (SELECT $__v0 AS \"col_0\") AS \"_q\""
    );
}

#[test]
fn multi_path_match_is_rejected_on_postgres_and_combined_on_duckpgq() {
    let spec = json!({
        "spec_version": 1,
        "matches": [
            {
                "paths": [[["node", "a", ["Person"]]]],
                "where": ["bin", "eq", ["prop", "a", "name"], ["lit", "Alice"]]
            },
            {
                "paths": [[["node", "b", ["Person"]]]],
                "where": ["bin", "eq", ["prop", "b", "name"], ["lit", "Bob"]]
            }
        ],
        "projections": [["field", "a", "name", "a_name"], ["field", "b", "name", "b_name"]]
    });
    assert_eq!(error_code(&spec, "sql_pgq"), "UNSUPPORTED_FEATURE");
    assert_eq!(
        statement(&spec, "duckpgq"),
        "SELECT * FROM GRAPH_TABLE (g MATCH (\"a\" IS \"Person\"), (\"b\" IS \"Person\") WHERE (\"a\".\"name\" = $__v0) AND (\"b\".\"name\" = $__v1) COLUMNS (\"a\".\"name\" AS \"a_name\", \"b\".\"name\" AS \"b_name\"))"
    );

    let one_clause_two_paths = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "a", ["Person"]]], [["node", "b", ["Person"]]]]}],
        "projections": [["field", "a", "name", "a_name"]]
    });
    assert_eq!(
        error_code(&one_clause_two_paths, "sql_pgq"),
        "UNSUPPORTED_FEATURE"
    );
    statement(&one_clause_two_paths, "duckpgq");
}

#[test]
fn avg_is_cast_to_double_precision_on_both_flavours() {
    let spec = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["agg", "p", "age", "avg", "avg_age"]]
    });
    for dialect in ["sql_pgq", "duckpgq"] {
        assert_eq!(
            statement(&spec, dialect),
            "SELECT CAST(AVG(\"age\") AS DOUBLE PRECISION) AS \"avg_age\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"age\" AS \"age\"))",
            "{dialect}"
        );
    }
}

fn pattern_comp_spec(path: Value) -> Value {
    json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", ["pattern_comp", path, null, ["prop", "f", "name"]], "names"]]
    })
}

#[test]
fn single_node_pattern_comprehension_is_rejected_everywhere() {
    let spec = pattern_comp_spec(json!([["node", "f", ["Person"]]]));
    for dialect in ["cypher", "age", "iso_gql", "sql_pgq", "duckpgq", "falkordb"] {
        let error = compile(&spec, dialect, &options(dialect))
            .err()
            .unwrap_or_else(|| panic!("{dialect}: expected an error"));
        assert_eq!(error.code().as_str(), "INVALID_SPEC", "{dialect}");
        assert_eq!(error.path(), Some("/projections/0/1/1"), "{dialect}");
    }
}

#[test]
fn relationship_pattern_comprehension_is_rejected_on_age_only() {
    let spec = pattern_comp_spec(json!([
        ["node", "p", []],
        ["edge", "outgoing", ["KNOWS"], null],
        ["node", "f", ["Person"]]
    ]));
    for dialect in ["cypher", "iso_gql", "falkordb"] {
        let stmt = statement(&spec, dialect);
        assert!(
            stmt.contains("[(p)-[:KNOWS]->(f:Person) | f.name] AS names"),
            "{dialect}: {stmt}"
        );
    }
    for dialect in ["age", "sql_pgq", "duckpgq"] {
        assert_eq!(
            error_code(&spec, dialect),
            "UNSUPPORTED_FEATURE",
            "{dialect}"
        );
    }
}

#[test]
fn fluent_single_node_pattern_comprehension_is_an_invalid_clause() {
    use voyager_ogm::builder::QueryBuilder;
    use voyager_ogm::emitters::CypherEmitter;
    use voyager_ogm::visitor::AstVisitor;

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let path = builder.subquery(|q| {
        q.node(Some("f"), vec!["Person"]);
    });
    let projection = builder.prop("f", "name");
    let comp = builder.pattern_comprehension(path, None, projection);
    builder.r#return().custom_expr(comp, Some("names"));
    let (arena, root) = builder.build();
    let error = CypherEmitter::new().visit_query(&arena, root).unwrap_err();
    assert_eq!(error.code().as_str(), "INVALID_CLAUSE");
}

#[test]
fn round_one_argument_uses_half_away_from_zero_on_postgres() {
    let spec = person_projection(json!(["fn", "round", [["lit", 2.5]]]));
    let stmt = statement(&spec, "sql_pgq");
    assert!(
        stmt.contains("CAST(ROUND(CAST($__v0 AS NUMERIC)) AS DOUBLE PRECISION)"),
        "{stmt}"
    );

    // DuckPGQ keeps its native ROUND, which also rounds half away from zero.
    let duck = statement(&spec, "duckpgq");
    assert!(duck.contains("ROUND($__v0)"), "{duck}");
}

#[test]
fn to_integer_and_to_float_match_cypher_conversions() {
    for (func, expect) in [("toInteger", "TRUNC"), ("toFloat", "DOUBLE PRECISION")] {
        let spec = person_projection(json!(["fn", func, [["prop", "p", "age"]]]));
        let stmt = statement(&spec, "sql_pgq");
        assert!(stmt.contains("CASE WHEN"), "{func}: {stmt}");
        assert!(stmt.contains(" ~ '"), "{func}: {stmt}");
        assert!(stmt.contains(expect), "{func}: {stmt}");
    }
    let invalid = person_projection(json!(["fn", "toInteger", [["lit", "abc"]]]));
    let stmt = statement(&invalid, "sql_pgq");
    assert!(stmt.contains("CAST(NULL AS BIGINT)"), "{stmt}");
}

#[test]
fn string_add_uses_concat_and_size_of_a_list_uses_cardinality() {
    let concat = person_projection(json!(["bin", "add", ["prop", "p", "name"], ["lit", "!"]]));
    let stmt = statement(&concat, "sql_pgq");
    assert!(stmt.contains("\"p\".\"name\" || $__v0"), "{stmt}");

    let list = person_projection(json!([
        "fn",
        "size",
        [["list", [["lit", 1], ["lit", 2], ["lit", 3]]]]
    ]));
    let stmt = statement(&list, "sql_pgq");
    assert!(stmt.contains("CARDINALITY(ARRAY["), "{stmt}");
}

#[test]
fn unaliased_aggregates_are_aliased_and_quoted_properties_keep_case() {
    let spec = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [
            ["agg", "p", "age", "count", null],
            ["agg", "p", "city", "count", null]
        ]
    });
    let stmt = statement(&spec, "sql_pgq");
    assert!(stmt.contains("AS \"count(p.age)\""), "{stmt}");
    assert!(stmt.contains("AS \"count(p.city)\""), "{stmt}");

    let property = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["field", "p", "Prénom", null]]
    });
    let stmt = statement(&property, "sql_pgq");
    assert!(stmt.contains("\"p\".\"Prénom\""), "{stmt}");
}

#[test]
fn generated_parameters_use_the_reserved_prefix() {
    let spec = json!({
        "spec_version": 1,
        "matches": [{
            "paths": [[["node", "p", ["Person"]]]],
            "where": ["bin", "and",
                ["bin", "eq", ["prop", "p", "name"], ["param", "p0"]],
                ["bin", "gt", ["prop", "p", "age"], ["lit", 30]]]
        }],
        "projections": [["field", "p", "name", null]]
    });
    for dialect in ["cypher", "age", "iso_gql", "sql_pgq", "duckpgq", "falkordb"] {
        let compiled = compile(&spec, dialect, &options(dialect))
            .unwrap_or_else(|error| panic!("{dialect}: {}", error.message()))
            .compiled;
        assert!(compiled.statement.contains("$p0"), "{dialect}");
        assert!(compiled.statement.contains("$__v0"), "{dialect}");
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::Int64(30)),
            "{dialect}"
        );
        assert!(!compiled.parameters.contains_key("p0"), "{dialect}");
    }
}
