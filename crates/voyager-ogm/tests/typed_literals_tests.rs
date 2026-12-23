#![cfg(feature = "serde")]
//! Typed temporal and spatial literal tests: validation, lowering, and Query
//! Spec round trip.

use serde_json::json;
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::spec::export::spec_from_ast;
use voyager_ogm::{CompileOptions, Dialect, ErrorCode, compile};

#[test]
fn typed_literal_validation_accepts_valid_values() {
    for value in [
        LiteralValue::Date("2026-11-01".to_string()),
        LiteralValue::DateTime("2026-11-01T12:30:00Z".to_string()),
        LiteralValue::DateTime("2026-11-01T12:30:00.123456+02:00".to_string()),
        LiteralValue::LocalDateTime("2026-11-01T12:30:00".to_string()),
        LiteralValue::Time("12:30:00Z".to_string()),
        LiteralValue::LocalTime("12:30:00.5".to_string()),
        LiteralValue::Duration("P1Y2M3W4DT5H6M7.5S".to_string()),
        LiteralValue::Duration("-P3DT4H".to_string()),
        LiteralValue::Duration("P1M-2D".to_string()),
        LiteralValue::Duration("P1MT-1S".to_string()),
        LiteralValue::Duration("P-1M2D".to_string()),
        LiteralValue::DateTime("1950-01-01T12:00:00-00:44:30".to_string()),
        LiteralValue::Time("12:00:00-00:44:30".to_string()),
        LiteralValue::Point2D {
            srid: 4326,
            x: 2.35,
            y: 48.85,
        },
        LiteralValue::Point2D {
            srid: 7203,
            x: -1.0,
            y: 2.0,
        },
        LiteralValue::Point3D {
            srid: 4979,
            x: 2.35,
            y: 48.85,
            z: 35.0,
        },
        LiteralValue::Point3D {
            srid: 9157,
            x: 1.0,
            y: 2.0,
            z: 3.0,
        },
    ] {
        value
            .validate()
            .unwrap_or_else(|error| panic!("{value:?}: {error}"));
    }
}

#[test]
fn typed_literal_validation_rejects_bad_values() {
    for value in [
        LiteralValue::Date("2026-02-30".to_string()),
        LiteralValue::Date("2026-1-1".to_string()),
        LiteralValue::Date("+10000-01-01".to_string()),
        LiteralValue::DateTime("2026-11-01T12:30:00".to_string()),
        LiteralValue::DateTime("2026-11-01T25:00:00Z".to_string()),
        LiteralValue::LocalDateTime("2026-11-01T12:30:00Z".to_string()),
        LiteralValue::Time("12:30:00".to_string()),
        LiteralValue::LocalTime("12:30:00+02:00".to_string()),
        LiteralValue::LocalTime("12:30".to_string()),
        LiteralValue::Duration("1Y".to_string()),
        LiteralValue::Duration("P".to_string()),
        LiteralValue::Duration("P1DT".to_string()),
        LiteralValue::Duration("P1D2Y".to_string()),
        LiteralValue::Point2D {
            srid: 1234,
            x: 1.0,
            y: 2.0,
        },
        LiteralValue::Point2D {
            srid: 4979,
            x: 1.0,
            y: 2.0,
        },
        LiteralValue::Point3D {
            srid: 4326,
            x: 1.0,
            y: 2.0,
            z: 3.0,
        },
        LiteralValue::Point2D {
            srid: 4326,
            x: 181.0,
            y: 0.0,
        },
        LiteralValue::Point2D {
            srid: 4326,
            x: 0.0,
            y: 91.0,
        },
        LiteralValue::Point2D {
            srid: 7203,
            x: f64::NAN,
            y: 2.0,
        },
        LiteralValue::Point3D {
            srid: 9157,
            x: 1.0,
            y: 2.0,
            z: f64::INFINITY,
        },
    ] {
        assert!(
            value.validate().is_err(),
            "{value:?} should have been rejected"
        );
    }
}

#[test]
fn builder_typed_helpers_return_invalid_clause_for_bad_values() {
    let mut builder = QueryBuilder::new();
    for error in [
        builder.lit_date("2026-02-30").unwrap_err(),
        builder.lit_datetime("2026-11-01T12:30:00").unwrap_err(),
        builder.lit_duration("1Y").unwrap_err(),
        builder.lit_point_2d(1234, 1.0, 2.0).unwrap_err(),
        builder.lit_point_3d(4326, 1.0, 2.0, 3.0).unwrap_err(),
    ] {
        assert_eq!(error.code(), ErrorCode::InvalidClause);
    }
}

#[test]
fn cypher_lowers_every_typed_literal_to_a_constructor_and_string_or_map_parameter() {
    let mut builder = QueryBuilder::new();
    let date = builder.lit_date("2026-11-01").unwrap();
    let datetime = builder.lit_datetime("2026-11-01T12:30:00Z").unwrap();
    let localdatetime = builder.lit_localdatetime("2026-11-01T12:30:00").unwrap();
    let time = builder.lit_time("12:30:00Z").unwrap();
    let localtime = builder.lit_localtime("12:30:00").unwrap();
    let duration = builder.lit_duration("P1Y2M3DT4H5M6S").unwrap();
    let point2d = builder.lit_point_2d(4326, 2.35, 48.85).unwrap();
    let point3d = builder.lit_point_3d(9157, 1.5, 2.5, 3.5).unwrap();
    builder
        .r#return()
        .select_expr(date, Some("d"))
        .select_expr(datetime, Some("dt"))
        .select_expr(localdatetime, Some("ldt"))
        .select_expr(time, Some("t"))
        .select_expr(localtime, Some("lt"))
        .select_expr(duration, Some("dur"))
        .select_expr(point2d, Some("p2"))
        .select_expr(point3d, Some("p3"));

    let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default())
        .expect("typed literals compile on cypher");
    assert_eq!(
        compiled.statement,
        " RETURN date($__v0) AS d, datetime($__v1) AS dt, localdatetime($__v2) AS ldt, time($__v3) AS t, localtime($__v4) AS lt, duration($__v5) AS dur, point($__v6) AS p2, point($__v7) AS p3"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-11-01".to_string()))
    );
    assert_eq!(
        compiled.parameters.get("__v6"),
        Some(&LiteralValue::Map(vec![
            ("latitude".to_string(), LiteralValue::Float64(48.85)),
            ("longitude".to_string(), LiteralValue::Float64(2.35)),
        ]))
    );
    assert_eq!(
        compiled.parameters.get("__v7"),
        Some(&LiteralValue::Map(vec![
            ("x".to_string(), LiteralValue::Float64(1.5)),
            ("y".to_string(), LiteralValue::Float64(2.5)),
            ("z".to_string(), LiteralValue::Float64(3.5)),
        ]))
    );
}

#[test]
fn dialect_lowering_rejects_only_what_the_live_engine_rejects() {
    let compile_one = |build: &dyn Fn(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
                       dialect: Dialect| {
        let mut builder = QueryBuilder::new();
        let expression = build(&mut builder);
        builder.r#return().select_expr(expression, Some("v"));
        compile(&builder, dialect, &CompileOptions::default())
    };

    let point2d = |builder: &mut QueryBuilder| builder.lit_point_2d(4326, 2.35, 48.85).unwrap();
    let point3d =
        |builder: &mut QueryBuilder| builder.lit_point_3d(4979, 2.35, 48.85, 35.0).unwrap();
    let cartesian = |builder: &mut QueryBuilder| builder.lit_point_2d(7203, 1.5, 2.5).unwrap();
    let date = |builder: &mut QueryBuilder| builder.lit_date("2026-11-01").unwrap();
    let datetime =
        |builder: &mut QueryBuilder| builder.lit_datetime("2026-11-01T12:30:00Z").unwrap();
    let localdatetime =
        |builder: &mut QueryBuilder| builder.lit_localdatetime("2026-11-01T12:30:00").unwrap();
    let time = |builder: &mut QueryBuilder| builder.lit_time("12:30:00Z").unwrap();
    let localtime = |builder: &mut QueryBuilder| builder.lit_localtime("12:30:00").unwrap();
    let duration = |builder: &mut QueryBuilder| builder.lit_duration("P1DT2H").unwrap();

    // FalkorDB has no temporal type and stores temporals as strings in its
    // save/bulk path, so all six kinds bind as plain ISO strings; only WGS-84
    // 2D points keep a constructor.
    let compiled = compile_one(&point2d, Dialect::FalkorDb).unwrap();
    assert_eq!(compiled.statement, " RETURN point($__v0) AS v");
    let compiled = compile_one(&date, Dialect::FalkorDb).unwrap();
    assert_eq!(compiled.statement, " RETURN $__v0 AS v");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-11-01".to_string()))
    );
    let compiled = compile_one(&datetime, Dialect::FalkorDb).unwrap();
    assert_eq!(compiled.statement, " RETURN $__v0 AS v");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-11-01T12:30:00Z".to_string()))
    );
    for (build, iso) in [
        (
            &localdatetime as &dyn Fn(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
            "2026-11-01T12:30:00",
        ),
        (
            &time as &dyn Fn(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
            "12:30:00Z",
        ),
        (
            &localtime as &dyn Fn(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
            "12:30:00",
        ),
        (
            &duration as &dyn Fn(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
            "P1DT2H",
        ),
    ] {
        let compiled = compile_one(build, Dialect::FalkorDb).unwrap();
        assert_eq!(compiled.statement, " RETURN $__v0 AS v");
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String(iso.to_string()))
        );
    }
    for error in [
        compile_one(&point3d, Dialect::FalkorDb).unwrap_err(),
        compile_one(&cartesian, Dialect::FalkorDb).unwrap_err(),
    ] {
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
        assert!(error.to_string().contains("falkordb"));
    }

    // Apache AGE has none of these constructors, so temporals bind as plain ISO
    // strings; points still have no constructor at all.
    let compiled = compile_one(&date, Dialect::age("typed_literals")).unwrap();
    assert_eq!(
        compiled.statement,
        "SELECT * FROM cypher('typed_literals', $$  RETURN $__v0 AS v $$, %s) AS (\"v\" agtype)"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-11-01".to_string()))
    );
    let error = compile_one(&point2d, Dialect::age("typed_literals")).unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    assert!(error.to_string().contains("age"));

    // SQL/PGQ and DuckPGQ cast temporal values but have no spatial literal.
    let compiled = compile_one(&date, Dialect::SqlPgq).unwrap();
    assert_eq!(compiled.statement, "SELECT CAST($__v0 AS DATE) AS \"v\"");
    let compiled = compile_one(&datetime, Dialect::DuckPgq).unwrap();
    assert_eq!(
        compiled.statement,
        "SELECT CAST($__v0 AS TIMESTAMPTZ) AS \"v\""
    );
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let error = compile_one(&point2d, dialect).unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    }

    // ISO GQL casts temporal parameters and has no spatial literal.
    let compiled = compile_one(&date, Dialect::IsoGql).unwrap();
    assert_eq!(compiled.statement, " RETURN CAST($__v0 AS DATE) AS v");
    let compiled = compile_one(&datetime, Dialect::IsoGql).unwrap();
    assert_eq!(
        compiled.statement,
        " RETURN CAST($__v0 AS ZONED DATETIME) AS v"
    );
    let error = compile_one(&point2d, Dialect::IsoGql).unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
}

#[test]
fn postgres_and_duckpgq_durations_use_the_equivalent_sql_interval_spelling() {
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        for (iso, expected) in [
            (
                "-P1Y2M3DT4H5M6.5S",
                "-1 years -2 months -3 days -4 hours -5 minutes -6.5 seconds",
            ),
            ("-P1DT2H", "-1 days -2 hours"),
            ("P1M-2D", "1 months -2 days"),
            ("P1MT-1S", "1 months -1 seconds"),
            ("P-1M2D", "-1 months 2 days"),
        ] {
            let mut builder = QueryBuilder::new();
            let duration = builder.lit_duration(iso).unwrap();
            builder.r#return().select_expr(duration, Some("dur"));
            let compiled = compile(&builder, dialect.clone(), &CompileOptions::default())
                .unwrap_or_else(|error| panic!("{dialect:?} {iso}: {error}"));
            assert_eq!(
                compiled.statement,
                "SELECT CAST($__v0 AS INTERVAL) AS \"dur\""
            );
            assert_eq!(
                compiled.parameters.get("__v0"),
                Some(&LiteralValue::String(expected.to_string())),
                "{dialect:?} {iso}"
            );
        }
    }
}

#[test]
fn cypher_rewrites_a_leading_sign_duration_only_next_to_the_constructor() {
    let compile_one = |iso: &str, dialect: Dialect| {
        let mut builder = QueryBuilder::new();
        let duration = builder.lit_duration(iso).unwrap();
        builder.r#return().select_expr(duration, Some("dur"));
        compile(&builder, dialect, &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{iso}: {error}"))
    };

    // Memgraph rejects a leading `-P` inside duration(); Neo4j accepts both.
    let compiled = compile_one("-P1DT2H", Dialect::Cypher);
    assert_eq!(compiled.statement, " RETURN duration($__v0) AS dur");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("P-1DT-2H".to_string()))
    );
    let compiled = compile_one("-PT5M", Dialect::Cypher);
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("PT-5M".to_string()))
    );
    // A mixed-sign or per-component value is already in the constructor form.
    let compiled = compile_one("P1M-2D", Dialect::Cypher);
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("P1M-2D".to_string()))
    );
    let compiled = compile_one("P-1DT-2H", Dialect::Cypher);
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("P-1DT-2H".to_string()))
    );

    // A dialect that binds the ISO string as a plain parameter keeps main's
    // leading-sign bytes for save/bulk/ingest and typed predicates.
    for dialect in [Dialect::FalkorDb, Dialect::age("typed_literals")] {
        let compiled = compile_one("-P1DT2H", dialect.clone());
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("-P1DT2H".to_string())),
            "{dialect:?}"
        );
    }
}

#[test]
fn optimizer_does_not_fold_typed_literals() {
    let mut builder = QueryBuilder::new();
    let date = builder.lit_date("2026-11-01").unwrap();
    let one = builder.literal(1);
    let expression = builder.binary_expr(date, BinaryOp::Add, one);
    builder.r#return().select_expr(expression, Some("v"));
    let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default())
        .expect("typed literal expression compiles");
    assert_eq!(compiled.statement, " RETURN date($__v0) + $__v1 AS v");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-11-01".to_string()))
    );
}

#[test]
fn recursive_literal_validation_rejects_a_bad_nested_typed_literal() {
    let bad = LiteralValue::List(vec![
        LiteralValue::String("ok".to_string()),
        LiteralValue::Date("2026-02-30".to_string()),
    ]);
    assert!(bad.validate().is_err());
    let bad_map = LiteralValue::Map(vec![(
        "when".to_string(),
        LiteralValue::Duration("1Y".to_string()),
    )]);
    assert!(bad_map.validate().is_err());
}

#[test]
fn nested_typed_literals_export_as_plain_values() {
    let mut builder = QueryBuilder::new();
    let value = builder.literal(LiteralValue::List(vec![
        LiteralValue::Date("2026-11-01".to_string()),
        LiteralValue::Point2D {
            srid: 4326,
            x: 2.35,
            y: 48.85,
        },
    ]));
    builder.r#return().select_expr(value, Some("v"));
    let (arena, root) = builder.try_build().expect("query builds");
    let exported = spec_from_ast(&arena, root)
        .expect("nested typed literals export")
        .to_json_value();
    assert_eq!(
        exported["projections"][0][1],
        json!(["lit", ["2026-11-01", {"latitude": 48.85, "longitude": 2.35}]])
    );
}

#[test]
fn postgres_normalises_offsets_that_timestamptz_cannot_represent() {
    let mut builder = QueryBuilder::new();
    let datetime = builder.lit_datetime("2026-11-01T12:00:00+18:00").unwrap();
    builder.r#return().select_expr(datetime, Some("v"));
    let compiled =
        compile(&builder, Dialect::SqlPgq, &CompileOptions::default()).expect("offset normalises");
    assert_eq!(
        compiled.statement,
        "SELECT CAST($__v0 AS TIMESTAMPTZ) AS \"v\""
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-10-31T18:00:00Z".to_string()))
    );

    let mut builder = QueryBuilder::new();
    let datetime = builder
        .lit_datetime("1950-01-01T12:00:00-00:44:30")
        .unwrap();
    builder.r#return().select_expr(datetime, Some("v"));
    let compiled = compile(&builder, Dialect::SqlPgq, &CompileOptions::default())
        .expect("sub-minute offset normalises");
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("1950-01-01T12:44:30Z".to_string()))
    );
}

#[test]
fn postgres_rejects_a_timetz_offset_outside_the_engine_limit() {
    for value in ["12:00:00+18:00", "12:00:00-00:44:30"] {
        let mut builder = QueryBuilder::new();
        let time = builder.lit_time(value).unwrap();
        builder.r#return().select_expr(time, Some("v"));
        let error = compile(&builder, Dialect::SqlPgq, &CompileOptions::default())
            .expect_err("TIMETZ limit is enforced");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        assert!(error.to_string().contains(value));
    }
}

#[test]
fn cypher_normalises_sub_minute_and_wide_offsets_and_refuses_a_wide_time() {
    for (iso, expected) in [
        ("1950-01-01T12:00:00-00:44:30", "1950-01-01T12:44:30Z"),
        ("2026-11-01T12:00:00+19:00", "2026-10-31T17:00:00Z"),
        ("2026-11-01T12:00:00+18:59", "2026-10-31T17:01:00Z"),
    ] {
        let mut builder = QueryBuilder::new();
        let datetime = builder.lit_datetime(iso).unwrap();
        builder.r#return().select_expr(datetime, Some("v"));
        let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default())
            .expect("offset normalises on cypher");
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String(expected.to_string())),
            "{iso}"
        );
    }

    // Exactly +/-18:00 is inside the Neo4j/Memgraph range and keeps its offset.
    let mut builder = QueryBuilder::new();
    let datetime = builder.lit_datetime("2026-11-01T12:00:00+18:00").unwrap();
    builder.r#return().select_expr(datetime, Some("v"));
    let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String(
            "2026-11-01T12:00:00+18:00".to_string()
        ))
    );

    for value in ["12:00:00-00:44:30", "12:00:00+19:00"] {
        let mut builder = QueryBuilder::new();
        let time = builder.lit_time(value).unwrap();
        builder.r#return().select_expr(time, Some("v"));
        let error = compile(&builder, Dialect::Cypher, &CompileOptions::default())
            .expect_err("a zoned time outside the engine range is refused");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        assert!(error.to_string().contains(value));
    }
}

#[test]
fn iso_gql_normalises_the_same_offsets_as_cypher() {
    let mut builder = QueryBuilder::new();
    let datetime = builder.lit_datetime("2026-11-01T12:00:00+19:00").unwrap();
    builder.r#return().select_expr(datetime, Some("v"));
    let compiled = compile(&builder, Dialect::IsoGql, &CompileOptions::default()).unwrap();
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("2026-10-31T17:00:00Z".to_string()))
    );

    let mut builder = QueryBuilder::new();
    let time = builder.lit_time("12:00:00+19:00").unwrap();
    builder.r#return().select_expr(time, Some("v"));
    let error = compile(&builder, Dialect::IsoGql, &CompileOptions::default())
        .expect_err("a zoned time beyond +/-18:00 is refused");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
}

#[test]
fn query_spec_round_trips_every_typed_literal_descriptor() {
    let spec = json!({
        "spec_version": 1,
        "projections": [
            ["expr", ["lit_date", "2026-11-01"], "d"],
            ["expr", ["lit_datetime", "2026-11-01T12:30:00Z"], "dt"],
            ["expr", ["lit_localdatetime", "2026-11-01T12:30:00"], "ldt"],
            ["expr", ["lit_time", "12:30:00Z"], "t"],
            ["expr", ["lit_localtime", "12:30:00"], "lt"],
            ["expr", ["lit_duration", "P1Y2M3DT4H5M6S"], "dur"],
            ["expr", ["lit_point", [4326, 2.35, 48.85]], "p2"],
            ["expr", ["lit_point", [4979, 2.35, 48.85, 35.0]], "p3"]
        ]
    });
    let builder = voyager_ogm::spec::build_query(&spec).expect("spec imports");
    let (arena, root) = builder.try_build().expect("spec query builds");
    let exported = spec_from_ast(&arena, root)
        .expect("typed literals export")
        .to_json_value();
    assert_eq!(exported["projections"], spec["projections"]);
}
