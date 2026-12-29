#![cfg(feature = "serde")]
//! Unit tests for AGE, FalkorDB, and Spec JSON non-finite float fixes.

use std::collections::HashMap;

use serde_json::{Value, json};
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::ErrorCode;
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::spec::export::{SpecExportError, SpecValue, spec_from_ast};
use voyager_ogm::spec::{SpecCompileOptions, compile as compile_spec};

#[test]
fn age_not_in_and_in_empty_list_inline_empty_list() {
    for (op, expected_fragment) in [
        (BinaryOp::NotIn, "NOT (p.name IN [])"),
        (BinaryOp::In, "p.name IN []"),
    ] {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_property("p", "name", op, LiteralValue::List(vec![]))
            .field("p", "name", None::<String>);
        let compiled = compile(
            &builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap();
        assert!(
            compiled.statement.contains(expected_fragment),
            "{}",
            compiled.statement
        );
        assert!(compiled.parameters.is_empty(), "{:?}", compiled.parameters);
    }
}

#[test]
fn age_set_merge_inlines_map_and_refuses_parameter_map() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("w"), vec!["Person"])
        .set_merge(
            "w",
            LiteralValue::Map(vec![
                (
                    "city".to_string(),
                    LiteralValue::String("Berlin".to_string()),
                ),
                ("age".to_string(), LiteralValue::Int64(31)),
            ]),
        )
        .field("w", "name", None::<String>);
    let compiled = compile(
        &builder,
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .unwrap();
    assert!(
        compiled
            .statement
            .contains("SET w += {`city`: $__v0, `age`: $__v1}"),
        "{}",
        compiled.statement
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("Berlin".to_string()))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::Int64(31))
    );

    let mut empty_builder = QueryBuilder::new();
    empty_builder
        .match_node(Some("w"), vec!["Person"])
        .set_merge("w", LiteralValue::Map(vec![]))
        .field("w", "name", None::<String>);
    let empty_compiled = compile(
        &empty_builder,
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .unwrap();
    assert!(
        empty_compiled.statement.contains("SET w += {}"),
        "{}",
        empty_compiled.statement
    );

    let mut param_builder = QueryBuilder::new();
    param_builder.match_node(Some("w"), vec!["Person"]);
    let p = param_builder.param("props");
    param_builder.set_merge_expr("w", p);
    param_builder.r#return().field("w", "name", None::<String>);
    let err = compile(
        &param_builder,
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .expect_err("parameter map merge must be refused on AGE");
    assert_eq!(err.code(), ErrorCode::UnsupportedFeature);
}

#[test]
fn falkordb_refuses_multi_argument_round_and_allows_single_argument() {
    let mut one_arg = QueryBuilder::new();
    one_arg.match_node(Some("p"), vec!["Person"]);
    let score = one_arg.prop("p", "score");
    let rounded = one_arg.function("round", vec![score]);
    one_arg.r#return().select_expr(rounded, Some("r"));
    let ok = compile(&one_arg, Dialect::FalkorDb, &CompileOptions::default()).unwrap();
    assert!(
        ok.statement.contains("round(p.score) AS r"),
        "{}",
        ok.statement
    );

    let mut two_arg = QueryBuilder::new();
    two_arg.match_node(Some("p"), vec!["Person"]);
    let score = two_arg.prop("p", "score");
    let prec = two_arg.literal(2i64);
    let rounded = two_arg.function("round", vec![score, prec]);
    two_arg.r#return().select_expr(rounded, Some("r"));

    for (dialect, opts) in [
        (Dialect::FalkorDb, CompileOptions::default()),
        (
            Dialect::Cypher,
            CompileOptions::default().with_engine(EngineTarget::FalkorDb),
        ),
    ] {
        let err = compile(&two_arg, dialect, &opts).expect_err("2-arg round refused");
        assert_eq!(err.code(), ErrorCode::UnsupportedFeature);
        assert!(err.to_string().to_lowercase().contains("falkordb"), "{err}");
    }
}

#[test]
fn spec_value_serialises_nonfinite_floats_losslessly_and_roundtrips() {
    let mut builder = QueryBuilder::new();
    let nan_lit = builder.literal(f64::NAN);
    let inf_lit = builder.literal(f64::INFINITY);
    let ninf_lit = builder.literal(f64::NEG_INFINITY);
    builder
        .r#return()
        .select_expr(nan_lit, Some("nan_v"))
        .select_expr(inf_lit, Some("inf_v"))
        .select_expr(ninf_lit, Some("ninf_v"));

    let (arena, root) = builder.clone().try_build().unwrap();
    let exported = spec_from_ast(&arena, root).unwrap();

    let json_val = exported.to_json_value();
    let json_str = exported.to_json_string().unwrap();
    let reparsed: Value = serde_json::from_str(&json_str).unwrap();
    assert_eq!(reparsed, json_val);

    let projections = json_val["projections"].as_array().unwrap();
    assert_eq!(projections[0][1], json!(["lit", {"$voyager_float": "NaN"}]));
    assert_eq!(
        projections[1][1],
        json!(["lit", {"$voyager_float": "Infinity"}])
    );
    assert_eq!(
        projections[2][1],
        json!(["lit", {"$voyager_float": "-Infinity"}])
    );

    let compiled_from_spec = compile_spec(&reparsed, "cypher", &SpecCompileOptions::default())
        .unwrap()
        .compiled;
    let compiled_direct = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_from_spec.statement, compiled_direct.statement);
    assert_eq!(compiled_from_spec.parameters, compiled_direct.parameters);

    assert_eq!(
        SpecValue::Float(f64::NAN).to_json_value(),
        json!({"$voyager_float": "NaN"})
    );
    assert_eq!(
        SpecValue::Float(f64::INFINITY).to_json_string().unwrap(),
        r#"{"$voyager_float":"Infinity"}"#
    );
    assert_eq!(
        SpecValue::Float(f64::NEG_INFINITY)
            .to_json_string()
            .unwrap(),
        r#"{"$voyager_float":"-Infinity"}"#
    );
    let _unused: HashMap<String, LiteralValue> = compiled_from_spec.parameters;
}

#[test]
fn spec_export_refuses_literal_map_whose_only_key_is_reserved_float_key() {
    for value in [
        LiteralValue::Map(vec![(
            "$voyager_float".to_string(),
            LiteralValue::String("NaN".to_string()),
        )]),
        LiteralValue::List(vec![LiteralValue::Map(vec![(
            "$voyager_float".to_string(),
            LiteralValue::String("Infinity".to_string()),
        )])]),
        LiteralValue::Map(vec![(
            "a".to_string(),
            LiteralValue::Map(vec![(
                "$voyager_float".to_string(),
                LiteralValue::String("NaN".to_string()),
            )]),
        )]),
        LiteralValue::Map(vec![(
            "$voyager_float".to_string(),
            LiteralValue::String("hello".to_string()),
        )]),
        LiteralValue::Map(vec![("$voyager_float".to_string(), LiteralValue::Int64(1))]),
    ] {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(value);
        builder.r#return().select_expr(literal, Some("v"));
        let (arena, root) = builder.clone().try_build().unwrap();
        let err = spec_from_ast(&arena, root).expect_err("reserved key must be refused");
        assert!(matches!(err, SpecExportError::InvalidInput(_)), "{err:?}");
        assert!(err.to_string().contains("$voyager_float"), "{err}");
    }
}

#[test]
fn reserved_float_key_map_compiles_but_spec_export_refuses() {
    let reserved = LiteralValue::Map(vec![(
        "$voyager_float".to_string(),
        LiteralValue::String("NaN".to_string()),
    )]);
    let mut builder = QueryBuilder::new();
    let inner = builder.literal(reserved.clone());
    let outer = builder.map_literal(vec![("a".to_string(), inner)]);
    builder.r#return().select_expr(outer, Some("v"));
    let (arena, root) = builder.clone().try_build().unwrap();
    for dialect in [Dialect::Cypher, Dialect::SqlPgq] {
        let compiled = compile(&builder, dialect, &CompileOptions::default()).unwrap();
        assert!(!compiled.statement.is_empty());
    }
    let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert!(
        compiled
            .parameters
            .values()
            .any(|parameter| parameter == &reserved),
        "{:?}",
        compiled.parameters
    );
    let err = spec_from_ast(&arena, root).expect_err("reserved key must be refused");
    assert!(matches!(err, SpecExportError::InvalidInput(_)), "{err:?}");
    assert!(err.to_string().contains("$voyager_float"), "{err}");
}

#[test]
fn spec_export_keeps_float_suffix_key_and_nested_ordinary_map() {
    for value in [
        LiteralValue::Map(vec![(
            "$voyager_floatx".to_string(),
            LiteralValue::String("NaN".to_string()),
        )]),
        LiteralValue::Map(vec![(
            "a".to_string(),
            LiteralValue::Map(vec![
                (
                    "$voyager_float".to_string(),
                    LiteralValue::String("NaN".to_string()),
                ),
                ("b".to_string(), LiteralValue::Int64(2)),
            ]),
        )]),
    ] {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(value.clone());
        builder.r#return().select_expr(literal, Some("v"));
        let (arena, root) = builder.clone().try_build().unwrap();
        let exported = spec_from_ast(&arena, root).unwrap();
        let json_val = exported.to_json_value();
        let compiled_from_spec = compile_spec(&json_val, "cypher", &SpecCompileOptions::default())
            .unwrap()
            .compiled;
        let compiled_direct =
            compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
        assert_eq!(compiled_from_spec.statement, compiled_direct.statement);
        assert_eq!(compiled_from_spec.parameters, compiled_direct.parameters);
        assert!(
            compiled_from_spec
                .parameters
                .values()
                .any(|parameter| parameter == &value),
            "{:?}",
            compiled_from_spec.parameters
        );
    }
}

#[test]
fn spec_export_keeps_two_key_map_containing_reserved_float_key() {
    let value = LiteralValue::Map(vec![
        (
            "$voyager_float".to_string(),
            LiteralValue::String("NaN".to_string()),
        ),
        ("other".to_string(), LiteralValue::Int64(1)),
    ]);
    let mut builder = QueryBuilder::new();
    let literal = builder.literal(value.clone());
    builder.r#return().select_expr(literal, Some("v"));
    let (arena, root) = builder.clone().try_build().unwrap();
    let exported = spec_from_ast(&arena, root).unwrap();
    let json_val = exported.to_json_value();
    assert_eq!(
        json_val["projections"][0][1],
        json!(["lit", {"$voyager_float": "NaN", "other": 1}])
    );
    let compiled_from_spec = compile_spec(&json_val, "cypher", &SpecCompileOptions::default())
        .unwrap()
        .compiled;
    let compiled_direct = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_from_spec.statement, compiled_direct.statement);
    assert_eq!(compiled_from_spec.parameters, compiled_direct.parameters);
    assert!(
        compiled_from_spec
            .parameters
            .values()
            .any(|parameter| parameter == &value),
        "{:?}",
        compiled_from_spec.parameters
    );
}
