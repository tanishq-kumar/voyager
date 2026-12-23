#![cfg(feature = "serde")]
//! FalkorDB compile guard for a UNION nested inside a CALL subquery.

use serde_json::{Value, json};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::spec::{SpecCompileOptions, compile as compile_spec, compile_with_report};

fn branch(alias: &str, value: i64) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let literal = builder.literal(LiteralValue::Int64(value));
    builder.r#return().select_expr(literal, Some(alias));
    builder
}

fn call_union(all: bool) -> QueryBuilder {
    let mut body = branch("v", 1);
    if all {
        body.union_all(branch("v", 2));
    } else {
        body.union(branch("v", 2));
    }
    let mut query = QueryBuilder::new();
    query.call_subquery(body, Vec::new());
    query.r#return().field("v", "", None::<&str>);
    query
}

fn nested_call_union(depth: usize) -> QueryBuilder {
    let mut body = branch("v", 1);
    body.union_all(branch("v", 2));
    for _ in 0..depth {
        let mut outer = QueryBuilder::new();
        outer.call_subquery(body, Vec::new());
        outer.r#return().field("v", "", None::<&str>);
        body = outer;
    }
    body
}

fn call_without_union() -> QueryBuilder {
    let body = branch("v", 1);
    let mut query = QueryBuilder::new();
    query.call_subquery(body, Vec::new());
    query.r#return().field("v", "", None::<&str>);
    query
}

fn top_level_union() -> QueryBuilder {
    let mut query = branch("v", 1);
    query.union_all(branch("v", 2));
    query
}

fn options(engine: Option<EngineTarget>, version: Option<&str>) -> CompileOptions {
    let mut options = CompileOptions::default();
    if let Some(engine) = engine {
        options = options.with_engine(engine);
    }
    if let Some(version) = version {
        options = options.with_engine_version(version);
    }
    options
}

fn assert_refused(
    builder: impl Into<QueryBuilder>,
    dialect: Dialect,
    version: Option<&str>,
    expected_version_text: &str,
) {
    let error = compile(
        builder.into(),
        dialect,
        &options(Some(EngineTarget::FalkorDb), version),
    )
    .expect_err("FalkorDB guard must refuse UNION inside CALL");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{error}");
    let message = error.to_string();
    assert!(message.contains("falkordb"), "{message}");
    assert!(message.contains("4.22.6"), "{message}");
    assert!(message.contains("UNION"), "{message}");
    assert!(message.contains("CALL"), "{message}");
    assert!(message.contains(expected_version_text), "{message}");
    assert!(message.contains("verified"), "{message}");
    assert!(message.contains("engine_version"), "{message}");
    assert!(
        matches!(&error, Error::UnsupportedFeature { dialect: d, feature }
            if d == "falkordb"
                && feature.contains("FalkorDB 4.22.6")
                && feature.contains("UNION inside a CALL")),
        "{error}"
    );
}

#[test]
fn union_and_union_all_inside_call_are_refused_on_affected_falkordb() {
    for all in [false, true] {
        for version in ["4.14.0", "4.22.5", "41600", "4.21.9"] {
            assert_refused(call_union(all), Dialect::FalkorDb, Some(version), version);
            assert_refused(call_union(all), Dialect::Cypher, Some(version), version);
        }
        assert_refused(call_union(all), Dialect::FalkorDb, None, "unknown");
        assert_refused(call_union(all), Dialect::FalkorDb, Some(""), "unknown");
        assert_refused(
            call_union(all),
            Dialect::FalkorDb,
            Some("not-a-version"),
            "not-a-version",
        );
        for version in ["5.0.0", "5.5.0"] {
            assert_refused(call_union(all), Dialect::FalkorDb, Some(version), version);
        }
    }
}

#[test]
fn rust_engine_6x_releases_are_allowed() {
    for dialect in [Dialect::Cypher, Dialect::FalkorDb, Dialect::Cypher25] {
        for builder in [call_union(false), call_union(true), nested_call_union(4)] {
            let baseline = compile(builder.clone(), dialect.clone(), &options(None, None))
                .expect("engine None compiles");
            for version in ["6.0.0", "6.0.4", "60004", "6.2.1", "6.4.0", "6.99.0"] {
                let compiled = compile(
                    builder.clone(),
                    dialect.clone(),
                    &options(Some(EngineTarget::FalkorDb), Some(version)),
                )
                .unwrap_or_else(|error| panic!("{dialect:?} {version}: {error}"));
                assert_eq!(compiled.statement, baseline.statement, "{version}");
                assert_eq!(compiled.parameters, baseline.parameters, "{version}");
            }
        }
    }
}

#[test]
fn unrecognized_falkordb_majors_fail_closed_with_override_hint() {
    for version in ["5.0.0", "5.5.0", "7.0.0", "8.10.2"] {
        assert_refused(call_union(false), Dialect::FalkorDb, Some(version), version);
        let error = compile(
            call_union(false),
            Dialect::FalkorDb,
            &options(Some(EngineTarget::FalkorDb), Some(version)),
        )
        .expect_err("unrecognized major must fail closed");
        let message = error.to_string();
        assert!(message.contains("6.0.0 <= v < 7.0.0"), "{message}");
        assert!(message.contains("verified"), "{message}");
        assert!(message.contains("engine_version"), "{message}");
    }
}

#[test]
fn fixed_4x_versions_compile_byte_identically_to_engine_none() {
    for dialect in [Dialect::Cypher, Dialect::FalkorDb, Dialect::Cypher25] {
        for builder in [call_union(false), call_union(true), nested_call_union(4)] {
            let baseline = compile(builder.clone(), dialect.clone(), &options(None, None))
                .expect("engine None compiles");
            for version in ["4.22.6", "4.22.7", "4.24.0", "4.24.1", "v4.22.6", "42206"] {
                let compiled = compile(
                    builder.clone(),
                    dialect.clone(),
                    &options(Some(EngineTarget::FalkorDb), Some(version)),
                )
                .unwrap_or_else(|error| panic!("{dialect:?} {version}: {error}"));
                assert_eq!(compiled.statement, baseline.statement, "{version}");
                assert_eq!(compiled.parameters, baseline.parameters, "{version}");
            }
        }
    }
}

#[test]
fn nested_call_union_depths_are_all_refused_on_affected_falkordb() {
    for depth in [1, 2, 4, 8, 32] {
        assert_refused(
            nested_call_union(depth),
            Dialect::FalkorDb,
            Some("4.14.0"),
            "4.14.0",
        );
    }
}

#[test]
fn cypher_25_call_form_is_refused_on_affected_falkordb() {
    let compiled = compile(
        call_union(false),
        Dialect::Cypher25,
        &options(Some(EngineTarget::FalkorDb), Some("4.22.6")),
    )
    .expect("fixed version compiles");
    assert!(
        compiled.statement.contains("CALL () {"),
        "{}",
        compiled.statement
    );
    assert_refused(
        call_union(false),
        Dialect::Cypher25,
        Some("4.14.0"),
        "4.14.0",
    );
}

#[test]
fn shapes_without_union_in_call_are_unchanged_for_unknown_versions() {
    for dialect in [Dialect::Cypher, Dialect::FalkorDb, Dialect::Cypher25] {
        for builder in [call_without_union(), top_level_union()] {
            let baseline = compile(builder.clone(), dialect.clone(), &options(None, None))
                .expect("engine None compiles");
            for version in [None, Some("4.14.0"), Some("bad")] {
                let compiled = compile(
                    builder.clone(),
                    dialect.clone(),
                    &options(Some(EngineTarget::FalkorDb), version),
                )
                .unwrap_or_else(|error| panic!("{dialect:?} {version:?}: {error}"));
                assert_eq!(compiled.statement, baseline.statement);
                assert_eq!(compiled.parameters, baseline.parameters);
            }
        }
    }
}

#[test]
fn other_engines_keep_union_in_call_byte_identical() {
    let baseline = compile(call_union(false), Dialect::Cypher, &options(None, None))
        .expect("engine None compiles");
    for engine in [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::Memgraph,
        EngineTarget::Postgres19,
        EngineTarget::DuckPgq,
        EngineTarget::Age,
    ] {
        for version in [None, Some("4.14.0"), Some("4.22.6")] {
            let compiled = compile(
                call_union(false),
                Dialect::Cypher,
                &options(Some(engine), version),
            )
            .unwrap_or_else(|error| panic!("{engine} {version:?}: {error}"));
            assert_eq!(compiled.statement, baseline.statement, "{engine}");
            assert_eq!(compiled.parameters, baseline.parameters, "{engine}");
        }
    }
}

#[test]
fn engine_guard_refuses_reports_the_falkordb_gate() {
    let refused = voyager_ogm::engine_guard_refuses(
        call_union(false),
        &Dialect::FalkorDb,
        &options(Some(EngineTarget::FalkorDb), Some("4.14.0")),
    );
    assert!(refused);
    let unknown = voyager_ogm::engine_guard_refuses(
        call_union(false),
        &Dialect::FalkorDb,
        &options(Some(EngineTarget::FalkorDb), None),
    );
    assert!(unknown);
    let fixed = voyager_ogm::engine_guard_refuses(
        call_union(false),
        &Dialect::FalkorDb,
        &options(Some(EngineTarget::FalkorDb), Some("4.22.6")),
    );
    assert!(!fixed);
    let rust_engine = voyager_ogm::engine_guard_refuses(
        call_union(false),
        &Dialect::FalkorDb,
        &options(Some(EngineTarget::FalkorDb), Some("6.0.4")),
    );
    assert!(!rust_engine);
    let unguarded = voyager_ogm::engine_guard_refuses(
        call_union(false),
        &Dialect::FalkorDb,
        &options(None, None),
    );
    assert!(!unguarded);
}

fn call_union_spec() -> Value {
    json!({
        "spec_version": 1,
        "spec_revision": 1,
        "pipeline": [
            {
                "call_subquery": {
                    "query": {
                        "spec_version": 1,
                        "spec_revision": 1,
                        "union_all": [
                            {
                                "spec_version": 1,
                                "spec_revision": 1,
                                "projections": [["expr", ["lit", 1], "v"]]
                            },
                            {
                                "spec_version": 1,
                                "spec_revision": 1,
                                "projections": [["expr", ["lit", 2], "v"]]
                            }
                        ]
                    },
                    "import": [],
                    "in_transactions": false,
                    "batch_size": null
                }
            },
            {
                "return": {
                    "projections": [["expr", ["ident", "v"], null]]
                }
            }
        ]
    })
}

fn spec_options(engine: Option<EngineTarget>, version: Option<&str>) -> SpecCompileOptions {
    SpecCompileOptions {
        use_cache: false,
        engine,
        engine_version: version.map(str::to_string),
        ..SpecCompileOptions::default()
    }
}

#[test]
fn spec_compile_options_apply_the_falkordb_union_in_call_guard() {
    let spec = call_union_spec();
    let baseline = compile_spec(&spec, "falkordb", &spec_options(None, None))
        .expect("engine-less spec compiles");
    assert!(baseline.compiled.statement.contains("UNION"));

    for version in [
        None,
        Some(""),
        Some("4.14.0"),
        Some("4.22.5"),
        Some("5.0.0"),
        Some("7.0.0"),
        Some("8.10.2"),
        Some("bad"),
    ] {
        let error = compile_spec(
            &spec,
            "falkordb",
            &spec_options(Some(EngineTarget::FalkorDb), version),
        )
        .expect_err("guarded spec must refuse");
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{version:?}");
        assert!(error.message().contains("4.22.6"), "{version:?}");
    }

    for version in ["4.22.6", "4.24.0", "6.0.0", "6.0.4", "60004"] {
        let compiled = compile_spec(
            &spec,
            "falkordb",
            &spec_options(Some(EngineTarget::FalkorDb), Some(version)),
        )
        .unwrap_or_else(|error| panic!("{version}: {error}"));
        assert_eq!(compiled.compiled.statement, baseline.compiled.statement);
        assert_eq!(compiled.compiled.parameters, baseline.compiled.parameters);
    }

    for engine in [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::Memgraph,
        EngineTarget::Postgres19,
        EngineTarget::DuckPgq,
        EngineTarget::Age,
    ] {
        let compiled = compile_spec(&spec, "cypher", &spec_options(Some(engine), Some("4.14.0")))
            .unwrap_or_else(|error| panic!("{engine}: {error}"));
        assert!(compiled.compiled.statement.contains("UNION"));
    }
}

#[test]
fn spec_compile_with_report_and_cache_distinguish_engine_version() {
    let spec = call_union_spec();
    let affected = SpecCompileOptions {
        use_cache: true,
        engine: Some(EngineTarget::FalkorDb),
        engine_version: Some("4.14.0".to_string()),
        ..SpecCompileOptions::default()
    };
    let error = compile_spec(&spec, "falkordb", &affected).expect_err("affected version refused");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    let fixed = SpecCompileOptions {
        use_cache: true,
        engine: Some(EngineTarget::FalkorDb),
        engine_version: Some("6.0.4".to_string()),
        ..SpecCompileOptions::default()
    };
    let compiled = compile_spec(&spec, "falkordb", &fixed).expect("fixed version allowed");
    assert!(compiled.compiled.statement.contains("UNION"));
    let unguarded = SpecCompileOptions {
        use_cache: true,
        ..SpecCompileOptions::default()
    };
    let baseline = compile_spec(&spec, "falkordb", &unguarded).expect("unguarded allowed");
    assert_eq!(compiled.compiled.statement, baseline.compiled.statement);

    let (_result, _report) = compile_with_report(&spec, "falkordb", &fixed)
        .expect("compile_with_report honors engine/version");
    let report_error = compile_with_report(&spec, "falkordb", &affected)
        .expect_err("compile_with_report refuses affected version");
    assert_eq!(report_error.code(), ErrorCode::UnsupportedFeature);
}
