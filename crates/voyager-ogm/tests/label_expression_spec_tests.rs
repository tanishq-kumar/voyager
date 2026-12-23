#![cfg(feature = "serde")]
//! Query Spec `LabelExpr` forms, label-expression export, and dialect guards.

use serde_json::{Value, json};
use voyager_ogm::ast::{LabelExpression, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect};
use voyager_ogm::error::Error;
use voyager_ogm::spec::export::spec_from_ast;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile as compile_spec};

fn compile_builder(builder: &mut QueryBuilder, dialect: Dialect) -> Result<String, Error> {
    builder
        .compile(dialect, &CompileOptions::default())
        .map(|compiled| compiled.statement)
}

fn exported(spec: &Value) -> Value {
    let builder = build_query(spec).expect("spec builds");
    let (arena, root) = builder.try_build().expect("spec validates");
    spec_from_ast(&arena, root)
        .expect("spec exports")
        .to_json_value()
}

fn node_spec(label_field: Value) -> Value {
    json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "n", label_field]]]}],
        "projections": [["field", "n", "name", null]]
    })
}

fn edge_spec(type_field: Value) -> Value {
    json!({
        "spec_version": 1,
        "matches": [{"paths": [[
            ["node", "a", []],
            ["edge", "outgoing", type_field, "r"],
            ["node", "b", []]
        ]]}],
        "projections": [["field", "a", "name", null]]
    })
}

#[test]
fn label_expression_spec_round_trips_through_export() {
    for (field, expected) in [
        (json!({"label": "A"}), json!(["A"])),
        (
            json!({"and": [{"label": "A"}, {"label": "B"}]}),
            json!(["A", "B"]),
        ),
        (
            json!({"or": [{"label": "A"}, {"label": "B"}]}),
            json!({"or": [{"label": "A"}, {"label": "B"}]}),
        ),
        (
            json!({"not": {"label": "A"}}),
            json!({"not": {"label": "A"}}),
        ),
        (json!({"wildcard": true}), json!({"wildcard": true})),
        (
            json!({"and": [{"or": [{"label": "A"}, {"label": "B"}]}, {"not": {"label": "C"}}]}),
            json!({"and": [{"or": [{"label": "A"}, {"label": "B"}]}, {"not": {"label": "C"}}]}),
        ),
    ] {
        assert_eq!(
            exported(&node_spec(field.clone()))["matches"][0]["paths"][0][0][2],
            expected
        );
    }

    for (field, expected) in [
        (json!({"label": "T1"}), json!(["T1"])),
        (
            json!({"or": [{"label": "T1"}, {"label": "T2"}]}),
            json!(["T1", "T2"]),
        ),
        (
            json!({"and": [{"label": "T1"}, {"label": "T2"}]}),
            json!({"and": [{"label": "T1"}, {"label": "T2"}]}),
        ),
        (
            json!({"not": {"label": "T1"}}),
            json!({"not": {"label": "T1"}}),
        ),
        (json!({"wildcard": true}), json!({"wildcard": true})),
    ] {
        assert_eq!(
            exported(&edge_spec(field.clone()))["matches"][0]["paths"][0][1][2],
            expected
        );
    }
}

#[test]
fn exported_label_expressions_recompile_to_the_same_statement() {
    let specs = [
        node_spec(json!({"or": [{"label": "A"}, {"label": "B"}]})),
        node_spec(json!({"not": {"label": "A"}})),
        node_spec(json!({"wildcard": true})),
        node_spec(
            json!({"and": [{"or": [{"label": "A"}, {"label": "B"}]}, {"not": {"label": "C"}}]}),
        ),
        edge_spec(json!({"or": [{"label": "T1"}, {"label": "T2"}]})),
        edge_spec(json!({"not": {"label": "T1"}})),
        edge_spec(json!({"wildcard": true})),
    ];
    for spec in specs {
        let document = exported(&spec);
        for dialect in [
            "cypher",
            "cypher_25",
            "falkordb",
            "iso_gql",
            "sql_pgq",
            "duckpgq",
            "age",
        ] {
            let original = compile_spec(&spec, dialect, &SpecCompileOptions::default());
            let round_trip = compile_spec(&document, dialect, &SpecCompileOptions::default());
            match (original, round_trip) {
                (Ok(original), Ok(round_trip)) => assert_eq!(
                    original.compiled.statement, round_trip.compiled.statement,
                    "{dialect} {spec}"
                ),
                (Err(original), Err(round_trip)) => {
                    assert_eq!(original.code(), round_trip.code(), "{dialect} {spec}")
                }
                (original, round_trip) => panic!(
                    "{dialect} changed support after export: {original:?} vs {round_trip:?} for {spec}"
                ),
            }
        }
    }
}

#[test]
fn legacy_string_arrays_keep_their_exact_export_shape() {
    let node = node_spec(json!(["Person", "Employee"]));
    assert_eq!(
        exported(&node)["matches"][0]["paths"][0][0][2],
        json!(["Person", "Employee"])
    );
    let edge = edge_spec(json!(["KNOWS", "LIKES"]));
    assert_eq!(
        exported(&edge)["matches"][0]["paths"][0][1][2],
        json!(["KNOWS", "LIKES"])
    );
    let empty = node_spec(json!([]));
    assert_eq!(exported(&empty)["matches"][0]["paths"][0][0][2], json!([]));
}

#[test]
fn invalid_label_names_are_rejected_inside_nested_label_expressions() {
    for payload in ["$$", "a`b", "a\"b", "a\\b", "a\nb", "Bad Label"] {
        let spec = node_spec(json!({"and": [
            {"label": "A"},
            {"or": [{"label": "B"}, {"label": payload}]}
        ]}));
        let error = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
            .expect_err("invalid nested label must be rejected");
        assert_eq!(error.code().as_str(), "INVALID_SPEC", "{payload:?}");
        assert_eq!(
            error.path(),
            Some("/matches/0/paths/0/0/2/and/1/or/1/label"),
            "{payload:?}"
        );

        let legacy = node_spec(json!([payload]));
        let error = compile_spec(&legacy, "cypher", &SpecCompileOptions::default())
            .expect_err("invalid legacy label must be rejected");
        assert_eq!(error.code().as_str(), "INVALID_SPEC", "{payload:?}");
        assert_eq!(error.path(), Some(""), "{payload:?}");
    }

    let spec = edge_spec(json!({"not": {"label": "a`b"}}));
    let error = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
        .expect_err("invalid nested relationship type must be rejected");
    assert_eq!(error.path(), Some("/matches/0/paths/0/1/2/not/label"));
}

fn node_expr_query(expr: LabelExpression) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.r#match();
    builder.node_expr(Some("n"), expr);
    builder.field("n", "name", None::<String>);
    builder
}

fn edge_expr_query(expr: LabelExpression) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to_expr(expr, Some("r"));
    builder.node(Some("b"), Vec::<String>::new());
    builder.field("a", "name", None::<String>);
    builder
}

fn falkordb_refusal(expr: LabelExpression, is_node: bool) -> String {
    let mut builder = if is_node {
        node_expr_query(expr)
    } else {
        edge_expr_query(expr)
    };
    match compile_builder(&mut builder, Dialect::FalkorDb) {
        Err(Error::UnsupportedFeature { dialect, feature }) => {
            assert_eq!(dialect, "falkordb");
            feature
        }
        other => panic!("expected a falkordb UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn falkordb_guards_allow_only_the_forms_it_parses() {
    assert_eq!(
        compile_builder(
            &mut node_expr_query(LabelExpression::and(
                LabelExpression::label("A"),
                LabelExpression::label("B"),
            )),
            Dialect::FalkorDb,
        )
        .expect("node conjunction is supported"),
        "MATCH (n:A:B) RETURN n.name"
    );
    assert_eq!(
        compile_builder(
            &mut edge_expr_query(LabelExpression::or(
                LabelExpression::label("T1"),
                LabelExpression::label("T2"),
            )),
            Dialect::FalkorDb,
        )
        .expect("edge disjunction is supported"),
        "MATCH (a)-[r:T1|T2]->(b) RETURN a.name"
    );

    let node_or = falkordb_refusal(
        LabelExpression::or(LabelExpression::label("A"), LabelExpression::label("B")),
        true,
    );
    assert!(node_or.contains("disjunction"), "{node_or}");
    let node_not = falkordb_refusal(LabelExpression::not(LabelExpression::label("A")), true);
    assert!(node_not.contains("negation"), "{node_not}");
    let node_wildcard = falkordb_refusal(LabelExpression::wildcard(), true);
    assert!(node_wildcard.contains("wildcard"), "{node_wildcard}");

    let edge_and = falkordb_refusal(
        LabelExpression::and(LabelExpression::label("T1"), LabelExpression::label("T2")),
        false,
    );
    assert!(edge_and.contains("conjunction"), "{edge_and}");
    let edge_not = falkordb_refusal(LabelExpression::not(LabelExpression::label("T1")), false);
    assert!(edge_not.contains("negation"), "{edge_not}");
    let edge_wildcard = falkordb_refusal(LabelExpression::wildcard(), false);
    assert!(edge_wildcard.contains("wildcard"), "{edge_wildcard}");
}

#[test]
fn duckpgq_rejects_disjunctions_it_cannot_parse() {
    assert_eq!(
        compile_builder(
            &mut node_expr_query(LabelExpression::label("Person")),
            Dialect::DuckPgq,
        )
        .expect("single node label"),
        "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"name\"))"
    );
    assert_eq!(
        compile_builder(
            &mut edge_expr_query(LabelExpression::label("KNOWS")),
            Dialect::DuckPgq,
        )
        .expect("single relationship type"),
        "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"a\") -[\"r\" IS \"KNOWS\"]-> (\"b\") COLUMNS (\"a\".\"name\"))"
    );

    for (expr, is_node, needle) in [
        (
            LabelExpression::or(LabelExpression::label("A"), LabelExpression::label("B")),
            true,
            "disjunction",
        ),
        (
            LabelExpression::and(LabelExpression::label("A"), LabelExpression::label("B")),
            true,
            "multiple labels",
        ),
        (
            LabelExpression::or(LabelExpression::label("T1"), LabelExpression::label("T2")),
            false,
            "alternation",
        ),
        (
            LabelExpression::not(LabelExpression::label("T1")),
            false,
            "negation",
        ),
        (LabelExpression::wildcard(), false, "wildcard"),
    ] {
        let mut builder = if is_node {
            node_expr_query(expr)
        } else {
            edge_expr_query(expr)
        };
        match compile_builder(&mut builder, Dialect::DuckPgq) {
            Err(Error::UnsupportedFeature { dialect, feature }) => {
                assert_eq!(dialect, "duck_pgq");
                assert!(feature.contains(needle), "{feature}");
            }
            other => panic!("expected a DuckPGQ UnsupportedFeature, got {other:?}"),
        }
    }
}

#[test]
fn sql_pgq_accepts_disjunctions_and_rejects_the_rest() {
    let mut node_or = node_expr_query(LabelExpression::or(
        LabelExpression::label("Person"),
        LabelExpression::label("Company"),
    ));
    assert_eq!(
        compile_builder(&mut node_or, Dialect::SqlPgq).expect("node disjunction"),
        "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"n\" IS \"Person\" | \"Company\") COLUMNS (\"n\".\"name\"))"
    );
    let mut edge_or = edge_expr_query(LabelExpression::or(
        LabelExpression::label("KNOWS"),
        LabelExpression::label("LIKES"),
    ));
    assert_eq!(
        compile_builder(&mut edge_or, Dialect::SqlPgq).expect("edge disjunction"),
        "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"a\") -[\"r\" IS \"KNOWS\" | \"LIKES\"]-> (\"b\") COLUMNS (\"a\".\"name\"))"
    );

    for (expr, is_node) in [
        (LabelExpression::not(LabelExpression::label("A")), true),
        (LabelExpression::wildcard(), true),
        (
            LabelExpression::and(LabelExpression::label("A"), LabelExpression::label("B")),
            false,
        ),
    ] {
        let mut builder = if is_node {
            node_expr_query(expr)
        } else {
            edge_expr_query(expr)
        };
        let result = compile_builder(&mut builder, Dialect::SqlPgq);
        assert!(
            matches!(result, Err(Error::UnsupportedFeature { .. })),
            "{result:?}"
        );
    }
}

#[test]
fn iso_gql_emits_the_typed_label_expressions() {
    for (expr, expected) in [
        (
            LabelExpression::or(LabelExpression::label("A"), LabelExpression::label("B")),
            "MATCH (n:(A|B)) RETURN n.name",
        ),
        (
            LabelExpression::and(LabelExpression::label("A"), LabelExpression::label("B")),
            "MATCH (n:A&B) RETURN n.name",
        ),
        (
            LabelExpression::not(LabelExpression::label("A")),
            "MATCH (n:!A) RETURN n.name",
        ),
        (LabelExpression::wildcard(), "MATCH (n:%) RETURN n.name"),
    ] {
        assert_eq!(
            compile_builder(&mut node_expr_query(expr), Dialect::IsoGql).expect("ISO GQL"),
            expected
        );
    }
}

#[test]
fn label_expr_with_property_exprs_emits_node_and_edge_predicates() {
    let mut node = QueryBuilder::new();
    node.r#match();
    let node_value = node.literal(LiteralValue::String("x".to_string()));
    node.node_expr_with_prop_exprs(
        Some("n"),
        LabelExpression::label("A"),
        vec![("name", node_value)],
    );
    node.field("n", "name", None::<String>);
    assert_eq!(
        compile_builder(&mut node, Dialect::Cypher).expect("node with props"),
        "MATCH (n:A {name: $__v0}) RETURN n.name"
    );

    let expr = || LabelExpression::or(LabelExpression::label("T1"), LabelExpression::label("T2"));
    for (method, expected) in [
        (
            "to_expr_with_prop_exprs",
            "MATCH (a)-[r:T1|T2 {name: $__v0}]->(b) RETURN a.name",
        ),
        (
            "from_expr_with_prop_exprs",
            "MATCH (a)<-[r:T1|T2 {name: $__v0}]-(b) RETURN a.name",
        ),
        (
            "edge_expr_with_prop_exprs",
            "MATCH (a)-[r:T1|T2 {name: $__v0}]-(b) RETURN a.name",
        ),
    ] {
        let mut builder = QueryBuilder::new();
        builder.r#match();
        builder.node(Some("a"), Vec::<String>::new());
        let value = builder.literal(LiteralValue::String("x".to_string()));
        match method {
            "to_expr_with_prop_exprs" => {
                builder.to_expr_with_prop_exprs(expr(), Some("r"), vec![("name", value)]);
            }
            "from_expr_with_prop_exprs" => {
                builder.from_expr_with_prop_exprs(expr(), Some("r"), vec![("name", value)]);
            }
            "edge_expr_with_prop_exprs" => {
                builder.edge_expr_with_prop_exprs(expr(), Some("r"), vec![("name", value)]);
            }
            other => panic!("unknown builder method {other}"),
        }
        builder.node(Some("b"), Vec::<String>::new());
        builder.field("a", "name", None::<String>);
        assert_eq!(
            compile_builder(&mut builder, Dialect::Cypher).expect(method),
            expected,
            "{method}"
        );
    }
}

#[test]
fn duckpgq_rejects_a_legacy_two_type_list() {
    let mut builder = QueryBuilder::new();
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to(vec!["T1", "T2"], Some("r"));
    builder.node(Some("b"), Vec::<String>::new());
    builder.field("a", "name", None::<String>);
    match compile_builder(&mut builder, Dialect::DuckPgq) {
        Err(Error::UnsupportedFeature { dialect, feature }) => {
            assert_eq!(dialect, "duck_pgq");
            assert!(feature.contains("alternation"), "{feature}");
        }
        other => panic!("expected a DuckPGQ UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn long_label_lists_compile_instead_of_overflowing_the_stack() {
    // 75,000 was the measured crash threshold for the previous left-nested
    // tree (a flat list between 74,000 and 75,000 names aborted the process),
    // in both the legacy array and the typed object form.
    const COUNT: usize = 75_000;
    let labels: Vec<String> = (0..COUNT).map(|_| "A".to_string()).collect();
    let mut builder = QueryBuilder::new();
    builder.r#match();
    builder.node(Some("n"), labels);
    builder.field("n", "name", None::<String>);
    let legacy = compile_builder(&mut builder, Dialect::Cypher).expect("legacy labels compile");
    assert_eq!(legacy.matches(":A").count(), COUNT);
    assert!(legacy.starts_with("MATCH (n:A:A"));
    assert!(legacy.ends_with(" RETURN n.name"));

    let items: Vec<Value> = (0..COUNT).map(|_| json!({"label": "A"})).collect();
    let spec = node_spec(json!({"and": items}));
    let object = compile_spec(&spec, "cypher", &SpecCompileOptions::default())
        .expect("object label expression compiles");
    assert_eq!(object.compiled.statement, legacy);
    assert!(object.compiled.parameters.is_empty());
}
