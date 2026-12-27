//! End-to-end Rust tests: compile with `voyager_ogm::compile`, convert parameters
//! via `CompiledQueryDriverExt::driver_params()`, and execute on mock and live engines (#402).

use voyager_drivers::mock::MockConnection;
use voyager_drivers::{
    AsyncConnection, CompiledQueryDriverExt, ConnectionConfig, ParamValue, ResultMode, ResultValue,
};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::{CompileOptions, Dialect, compile};

#[tokio::test]
async fn test_compile_driver_params_and_execute_on_mock() {
    let mut builder = QueryBuilder::new();
    let tags = builder.literal(LiteralValue::List(vec![
        LiteralValue::String("rust".into()),
        LiteralValue::String("graph".into()),
    ]));
    let meta = builder.literal(LiteralValue::Map(vec![
        ("score".into(), LiteralValue::Float64(9.5)),
        ("active".into(), LiteralValue::Bool(true)),
        (
            "created_at".into(),
            LiteralValue::String("2026-12-03T12:00:00Z".into()),
        ),
    ]));
    let tags_prop = builder.prop("p", "tags");
    let meta_prop = builder.prop("p", "meta");
    let tags_eq = builder.binary_expr(tags_prop, voyager_ogm::BinaryOp::Eq, tags);
    let meta_eq = builder.binary_expr(meta_prop, voyager_ogm::BinaryOp::Eq, meta);

    builder
        .match_node(Some("p"), vec!["ZzCore401Person"])
        .where_eq("p", "name", "Alice")
        .where_gt("p", "age", 25i64)
        .where_expr(tags_eq)
        .where_expr(meta_eq)
        .field("p", "name", Some("name"));

    let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    let driver_params = compiled.driver_params().expect("convert compiled params");
    assert_eq!(driver_params.len(), compiled.parameters.len());

    let mut conn = MockConnection::new();
    let executed_log = conn.executed_queries.clone();
    conn.execute(&compiled.statement, &driver_params)
        .await
        .expect("mock execute");

    let recorded = executed_log.lock();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].0, compiled.statement);
    assert_eq!(recorded[0].1, driver_params);
    assert!(
        recorded[0]
            .1
            .values()
            .any(|v| matches!(v, ParamValue::Json(serde_json::Value::String(s)) if s == "Alice"))
    );
    assert!(
        recorded[0]
            .1
            .values()
            .any(|v| matches!(v, ParamValue::List(items) if items.len() == 2))
    );
    assert!(
        recorded[0]
            .1
            .values()
            .any(|v| matches!(v, ParamValue::Map(m) if m.contains_key("score")))
    );
}

#[tokio::test]
async fn test_compile_and_execute_live_neo4j() {
    let config = ConnectionConfig::try_from_uri("bolt://127.0.0.1:7687")
        .expect("config")
        .with_auth("neo4j", "voyagerpass123");
    let mut conn = match voyager_drivers::BoltConnection::connect(&config).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[SKIP] Live Neo4j unavailable on 127.0.0.1:7687: {e}");
            return;
        }
    };

    let cleanup_stmt = "MATCH (n:ZzCore401Person) DETACH DELETE n";
    let _ = conn
        .execute(cleanup_stmt, &std::collections::HashMap::new())
        .await;

    // 1. Compile CREATE query with mixed literal parameter types and execute via driver_params()
    let mut create_builder = QueryBuilder::new();
    create_builder
        .create()
        .node_with_props(
            Some("p"),
            vec!["ZzCore401Person"],
            vec![
                ("name", LiteralValue::String("Alice".into())),
                ("age", LiteralValue::Int64(31)),
                ("score", LiteralValue::Float64(98.5)),
                ("active", LiteralValue::Bool(true)),
                (
                    "tags",
                    LiteralValue::List(vec![
                        LiteralValue::String("rust".into()),
                        LiteralValue::String("ogm".into()),
                    ]),
                ),
            ],
        )
        .r#return()
        .field("p", "name", Some("name"));

    let compiled_create =
        compile(&create_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    let create_params = compiled_create.driver_params().unwrap();
    let create_res = conn
        .execute(&compiled_create.statement, &create_params)
        .await
        .expect("execute compiled CREATE on Neo4j");
    assert_eq!(create_res.row_count(), 1);

    // 2. Compile MATCH query (exercising Standard predicate pushdown) and execute via driver_params()
    let mut match_builder = QueryBuilder::new();
    match_builder
        .match_node(Some("p"), vec!["ZzCore401Person"])
        .where_eq("p", "name", "Alice")
        .where_eq("p", "active", true)
        .where_gt("p", "age", 25i64)
        .field("p", "name", Some("name"))
        .field("p", "age", Some("age"))
        .field("p", "score", Some("score"));

    let compiled_match =
        compile(&match_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert!(
        compiled_match.statement.contains("(p:ZzCore401Person {"),
        "expected Standard predicate pushdown, got: {}",
        compiled_match.statement
    );
    let match_params = compiled_match.driver_params().unwrap();
    let match_res = conn
        .execute_with_mode(&compiled_match.statement, &match_params, ResultMode::Rows)
        .await
        .expect("execute compiled MATCH on Neo4j");

    assert_eq!(match_res.row_count(), 1);
    let rows = match_res.result_rows.as_ref().expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("Alice".into()));
    assert_eq!(rows[0][1], ResultValue::Int(31));

    let _ = conn
        .execute(cleanup_stmt, &std::collections::HashMap::new())
        .await;
    let _ = conn.close().await;
}

#[tokio::test]
async fn test_compile_and_execute_live_postgres19() {
    let db = std::env::var("VOYAGER_TEST_PG_DB").unwrap_or_else(|_| "voyager_graph".to_string());
    let uri = format!("postgresql://postgres:voyagerpass123@127.0.0.1:5456/{db}");
    let parsed = voyager_drivers::ParsedUri::parse(&uri).unwrap();
    let mut conn = match voyager_drivers::PostgresConnection::connect(&parsed).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[SKIP] Live PostgreSQL 19 unavailable on 127.0.0.1:5456: {e}");
            return;
        }
    };

    let _ = conn
        .execute_simple("DROP PROPERTY GRAPH IF EXISTS zz_core_401_graph;")
        .await;
    let _ = conn
        .execute_simple("DROP TABLE IF EXISTS zz_core_401_person;")
        .await;

    conn.execute_simple(
        "CREATE TABLE zz_core_401_person (id BIGINT PRIMARY KEY, name TEXT, age BIGINT, active BOOLEAN, score DOUBLE PRECISION);",
    )
    .await
    .expect("create zz_core_401_person table");
    conn.execute_simple(
        "INSERT INTO zz_core_401_person VALUES (1, 'Alice', 31, true, 98.5), (2, 'Bob', 22, false, 70.0);",
    )
    .await
    .expect("insert zz_core_401_person rows");
    conn.execute_simple(
        "CREATE PROPERTY GRAPH zz_core_401_graph VERTEX TABLES (zz_core_401_person LABEL \"ZzCore401Person\");",
    )
    .await
    .expect("create zz_core_401_graph property graph");

    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["ZzCore401Person"])
        .where_eq("p", "name", "Alice")
        .where_eq("p", "active", true)
        .where_gt("p", "age", 25i64)
        .field("p", "name", Some("name"))
        .field("p", "age", Some("age"));

    let compiled = compile(
        &builder,
        Dialect::SqlPgq,
        &CompileOptions::default().with_graph_name("zz_core_401_graph"),
    )
    .unwrap();
    let params = compiled.driver_params().unwrap();
    let res = conn
        .execute_with_mode(&compiled.statement, &params, ResultMode::Rows)
        .await
        .expect("execute compiled SQL/PGQ query on PostgreSQL 19");

    assert_eq!(res.row_count(), 1);
    let rows = res.result_rows.as_ref().expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("Alice".into()));
    assert_eq!(rows[0][1], ResultValue::Int(31));

    let _ = conn
        .execute_simple("DROP PROPERTY GRAPH IF EXISTS zz_core_401_graph;")
        .await;
    let _ = conn
        .execute_simple("DROP TABLE IF EXISTS zz_core_401_person;")
        .await;
    let _ = conn.close().await;
}
