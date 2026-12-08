//! Live UNION / UNION ALL tests.
//!
//! Every query under test is built with `QueryBuilder` and executed from the
//! compiled statement, never hand-written. Seeded data uses the `zz_u1543_`
//! prefix and is removed again.

use std::path::Path;
use std::process::Command;
use std::time::Instant;

use arrow_array::{Array, StringArray};
use voyager_drivers::CompiledQueryDriverExt;
use voyager_drivers::bolt::BoltConnection;
use voyager_drivers::config::ConnectionConfig;
use voyager_drivers::engine::{AsyncConnection, QueryResult};
use voyager_drivers::postgres::PostgresConnection;
use voyager_drivers::redis::RedisConnection;
use voyager_drivers::uri::ParsedUri;
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::Error;

const LABEL_A: &str = "ZzU1543Alpha";
const LABEL_B: &str = "ZzU1543Beta";
const LABEL_MUT: &str = "ZzU1543Mutation";
const GRAPH: &str = "zz_u1543_graph";
const PASSWORD: &str = "voyagerpass123";

fn seed_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .create()
        .node_with_props(
            Some("a"),
            vec![LABEL_A],
            vec![
                ("name", LiteralValue::String("Alice".into())),
                ("age", 30i64.into()),
            ],
        )
        .pattern()
        .node_with_props(
            Some("b"),
            vec![LABEL_A],
            vec![
                ("name", LiteralValue::String("Bob".into())),
                ("age", 40i64.into()),
            ],
        )
        .pattern()
        .node_with_props(
            Some("c"),
            vec![LABEL_B],
            vec![
                ("name", LiteralValue::String("Alice".into())),
                ("age", 35i64.into()),
            ],
        )
        .pattern()
        .node_with_props(
            Some("d"),
            vec![LABEL_B],
            vec![
                ("name", LiteralValue::String("Carol".into())),
                ("age", 25i64.into()),
            ],
        );
    builder
}

fn branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec![label])
        .where_property("p", "age", BinaryOp::Gt, 0i64)
        .field("p", "name", Some("name"));
    builder
}

fn threshold_branch(label: &str, threshold: i64) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec![label])
        .where_property("p", "age", BinaryOp::Gt, threshold)
        .field("p", "name", Some("name"));
    builder
}

fn per_branch_parameters_union() -> QueryBuilder {
    let mut left = threshold_branch(LABEL_A, 35);
    left.union_all(threshold_branch(LABEL_B, 30));
    left
}

fn pipeline_branch(label: &str, threshold: i64) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec![label])
        .where_property("p", "age", BinaryOp::Gt, threshold)
        .r#with()
        .field("p", "name", Some("name"))
        .r#return()
        .field("name", "", None::<String>);
    builder
}

fn pipeline_union() -> QueryBuilder {
    let mut left = pipeline_branch(LABEL_A, 30);
    left.union_all(branch(LABEL_B));
    left
}

fn null_branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec![label])
        .field("p", "nickname", Some("missing"));
    builder
}

fn null_union() -> QueryBuilder {
    let mut left = null_branch(LABEL_A);
    left.union_all(null_branch(LABEL_B));
    left
}

fn mutation_union() -> QueryBuilder {
    let mut left = QueryBuilder::new();
    left.create()
        .node_with_props(
            Some("m"),
            vec![LABEL_MUT],
            vec![("name", LiteralValue::String("Mutation".into()))],
        )
        .r#return()
        .field("m", "name", Some("name"));
    left.union_all(threshold_branch(LABEL_A, 35));
    left
}

fn union_builder(all: bool) -> QueryBuilder {
    let mut left = branch(LABEL_A);
    if all {
        left.union_all(branch(LABEL_B));
    } else {
        left.union(branch(LABEL_B));
    }
    left
}

fn ordered_union() -> QueryBuilder {
    let mut left = branch(LABEL_A);
    left.union(branch(LABEL_B));
    let output = left.ident("name");
    left.order_by(output, true).limit(2);
    left
}

fn compiled(query: &QueryBuilder, dialect: Dialect) -> voyager_ogm::visitor::CompiledQuery {
    compile(query, dialect, &CompileOptions::default()).expect("query should compile")
}

fn column_strings(result: &QueryResult, column: usize) -> Vec<String> {
    let mut values = Vec::new();
    for batch in &result.batches {
        let array = batch
            .column(column)
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("expected a string column");
        for row in 0..array.len() {
            if array.is_valid(row) {
                values.push(array.value(row).to_string());
            }
        }
    }
    values
}

fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values
}

fn null_counts(result: &QueryResult, column: usize) -> (usize, usize) {
    let mut rows = 0usize;
    let mut nulls = 0usize;
    for batch in &result.batches {
        let array = batch.column(column);
        for row in 0..array.len() {
            rows += 1;
            if array.is_null(row) {
                nulls += 1;
            }
        }
    }
    (rows, nulls)
}

fn literal_json(value: &LiteralValue) -> serde_json::Value {
    match value {
        LiteralValue::Null => serde_json::Value::Null,
        LiteralValue::Bool(value) => serde_json::json!(value),
        LiteralValue::Int64(value) => serde_json::json!(value),
        LiteralValue::Float64(value) => serde_json::json!(value),
        LiteralValue::String(value) => serde_json::json!(value),
        LiteralValue::ParameterRef(name) => panic!("unexpected parameter reference {name}"),
        LiteralValue::List(items) => {
            serde_json::Value::Array(items.iter().map(literal_json).collect())
        }
        LiteralValue::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), literal_json(value)))
                .collect(),
        ),
    }
}

async fn falkordb_rows(
    conn: &mut RedisConnection,
    graph: &str,
    query: &QueryBuilder,
) -> Vec<String> {
    column_strings(&falkordb_result(conn, graph, query).await, 0)
}

async fn falkordb_result(
    conn: &mut RedisConnection,
    graph: &str,
    query: &QueryBuilder,
) -> QueryResult {
    let compiled = compiled(query, Dialect::FalkorDb);
    let params = compiled.driver_params().expect("driver params");
    let result = conn
        .graph_query(graph, &compiled.statement, &params)
        .await
        .expect("FalkorDB union execution failed");
    result
        .to_query_result()
        .expect("FalkorDB result conversion failed")
}

async fn postgres_rows(
    conn: &mut PostgresConnection,
    query: &QueryBuilder,
    dialect: Dialect,
    options: &CompileOptions,
) -> Vec<String> {
    column_strings(&postgres_result(conn, query, dialect, options).await, 0)
}

async fn postgres_result(
    conn: &mut PostgresConnection,
    query: &QueryBuilder,
    dialect: Dialect,
    options: &CompileOptions,
) -> QueryResult {
    let compiled = compile(query, dialect, options).expect("query should compile");
    let params = compiled.driver_params().expect("driver params");
    conn.execute(&compiled.statement, &params)
        .await
        .expect("union execution failed")
}

async fn execute_bolt(
    conn: &mut BoltConnection,
    query: &QueryBuilder,
    dialect: Dialect,
) -> Vec<String> {
    column_strings(&execute_bolt_result(conn, query, dialect).await, 0)
}

async fn execute_bolt_result(
    conn: &mut BoltConnection,
    query: &QueryBuilder,
    dialect: Dialect,
) -> QueryResult {
    let compiled = compiled(query, dialect);
    let params = compiled.driver_params().expect("driver params");
    conn.execute(&compiled.statement, &params)
        .await
        .expect("union execution failed")
}

async fn cleanup_bolt(conn: &mut BoltConnection) {
    for label in [LABEL_A, LABEL_B, LABEL_MUT] {
        let mut cleanup = QueryBuilder::new();
        cleanup.match_node(Some("n"), vec![label]).delete(vec!["n"]);
        let compiled = compiled(&cleanup, Dialect::Cypher);
        let _ = conn
            .execute(&compiled.statement, &compiled.driver_params().unwrap())
            .await;
    }
}

async fn exercise_bolt(
    name: &str,
    uri: &str,
    auth: Option<(&str, &str)>,
    dialect: Dialect,
    run_outer_order: bool,
) -> bool {
    let started = Instant::now();
    let mut config = ConnectionConfig::from_uri(uri);
    if let Some((user, password)) = auth {
        config = config.with_auth(user, password);
    }
    let mut conn = match BoltConnection::connect(&config).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] {name} is not reachable at {uri}: {error:?}");
            return false;
        }
    };

    cleanup_bolt(&mut conn).await;
    let seed = compiled(&seed_builder(), Dialect::Cypher);
    conn.execute(&seed.statement, &seed.driver_params().unwrap())
        .await
        .expect("seed failed");

    let distinct = sorted(execute_bolt(&mut conn, &union_builder(false), dialect.clone()).await);
    assert_eq!(
        distinct,
        vec!["Alice", "Bob", "Carol"],
        "{name}: UNION distinct rows"
    );
    let all = sorted(execute_bolt(&mut conn, &union_builder(true), dialect.clone()).await);
    assert_eq!(
        all,
        vec!["Alice", "Alice", "Bob", "Carol"],
        "{name}: UNION ALL rows"
    );

    let per_branch =
        sorted(execute_bolt(&mut conn, &per_branch_parameters_union(), dialect.clone()).await);
    assert_eq!(
        per_branch,
        vec!["Alice", "Bob"],
        "{name}: each branch bounds its own parameter"
    );

    let pipeline = sorted(execute_bolt(&mut conn, &pipeline_union(), dialect.clone()).await);
    assert_eq!(
        pipeline,
        vec!["Alice", "Bob", "Carol"],
        "{name}: MATCH ... WITH ... RETURN branch"
    );

    let nulls = execute_bolt_result(&mut conn, &null_union(), dialect.clone()).await;
    assert_eq!(
        null_counts(&nulls, 0),
        (4, 4),
        "{name}: NULL projections keep their rows"
    );

    let mutation = sorted(execute_bolt(&mut conn, &mutation_union(), dialect.clone()).await);
    assert_eq!(
        mutation,
        vec!["Bob", "Mutation"],
        "{name}: mutation inside a union branch"
    );

    if run_outer_order {
        let rows = execute_bolt(&mut conn, &ordered_union(), dialect).await;
        assert_eq!(
            rows,
            vec!["Alice", "Bob"],
            "{name}: whole-union ORDER BY/LIMIT"
        );
    } else {
        match compile(ordered_union(), dialect, &CompileOptions::default()) {
            Err(Error::UnsupportedFeature { feature, .. }) => {
                assert!(
                    feature.contains("whole-UNION ORDER BY/SKIP/LIMIT"),
                    "{name}: unexpected feature message: {feature}"
                );
            }
            other => panic!("{name}: expected UNSUPPORTED_FEATURE, got {other:?}"),
        }
    }

    cleanup_bolt(&mut conn).await;
    let _ = conn.close().await;
    println!("{name}: ok in {:?}", started.elapsed());
    true
}

#[tokio::test]
async fn live_union_neo4j_526() {
    exercise_bolt(
        "Neo4j 5.26",
        "bolt://127.0.0.1:7687",
        Some(("neo4j", PASSWORD)),
        Dialect::Cypher,
        false,
    )
    .await;
}

#[tokio::test]
async fn live_union_neo4j_2026_04() {
    exercise_bolt(
        "Neo4j 2026.04",
        "bolt://127.0.0.1:7691",
        Some(("neo4j", PASSWORD)),
        Dialect::Cypher25,
        true,
    )
    .await;
}

#[tokio::test]
async fn live_union_memgraph() {
    exercise_bolt(
        "Memgraph",
        "bolt://127.0.0.1:7688",
        None,
        Dialect::Cypher,
        false,
    )
    .await;
}

#[tokio::test]
async fn live_union_falkordb() {
    let started = Instant::now();
    let uri = match ParsedUri::parse("redis://127.0.0.1:6379") {
        Ok(uri) => uri,
        Err(error) => {
            eprintln!("[SKIP] FalkorDB URI is invalid: {error:?}");
            return;
        }
    };
    let mut conn = match RedisConnection::connect(&uri).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] FalkorDB is not reachable on 127.0.0.1:6379: {error:?}");
            return;
        }
    };
    let _ = conn.graph_delete(GRAPH).await;

    let seed = compiled(&seed_builder(), Dialect::FalkorDb);
    conn.graph_query(GRAPH, &seed.statement, &seed.driver_params().unwrap())
        .await
        .expect("seed failed");

    assert_eq!(
        sorted(falkordb_rows(&mut conn, GRAPH, &union_builder(false)).await),
        vec!["Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(falkordb_rows(&mut conn, GRAPH, &union_builder(true)).await),
        vec!["Alice", "Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(falkordb_rows(&mut conn, GRAPH, &per_branch_parameters_union()).await),
        vec!["Alice", "Bob"],
        "FalkorDB: each branch bounds its own parameter"
    );
    assert_eq!(
        sorted(falkordb_rows(&mut conn, GRAPH, &pipeline_union()).await),
        vec!["Alice", "Bob", "Carol"],
        "FalkorDB: MATCH ... WITH ... RETURN branch"
    );
    let nulls = falkordb_result(&mut conn, GRAPH, &null_union()).await;
    assert_eq!(
        null_counts(&nulls, 0),
        (4, 4),
        "FalkorDB: NULL projections keep their rows"
    );
    assert_eq!(
        sorted(falkordb_rows(&mut conn, GRAPH, &mutation_union()).await),
        vec!["Bob", "Mutation"],
        "FalkorDB: mutation inside a union branch"
    );
    match compile(
        ordered_union(),
        Dialect::FalkorDb,
        &CompileOptions::default(),
    ) {
        Err(Error::UnsupportedFeature { feature, .. }) => assert!(
            feature.contains("whole-UNION ORDER BY/SKIP/LIMIT"),
            "unexpected feature message: {feature}"
        ),
        other => panic!("expected UNSUPPORTED_FEATURE on FalkorDB, got {other:?}"),
    }

    let _ = conn.graph_delete(GRAPH).await;
    let _ = conn.close().await;
    println!("FalkorDB: ok in {:?}", started.elapsed());
}

const AGE_URI: &str = "age://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph";

async fn age_connection() -> Option<PostgresConnection> {
    let parsed = ParsedUri::parse(AGE_URI).ok()?;
    match PostgresConnection::connect(&parsed).await {
        Ok(conn) => Some(conn),
        Err(error) => {
            eprintln!("[SKIP] Apache AGE is not reachable on 127.0.0.1:5455: {error:?}");
            None
        }
    }
}

#[tokio::test]
async fn live_union_apache_age() {
    let started = Instant::now();
    let Some(mut conn) = age_connection().await else {
        return;
    };
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{GRAPH}', true);"
        ))
        .await;
    conn.execute_simple(&format!(
        "SELECT * FROM ag_catalog.create_graph('{GRAPH}');"
    ))
    .await
    .expect("create graph failed");

    let dialect = Dialect::age(GRAPH);
    let seed = compiled(&seed_builder(), dialect.clone());
    conn.execute(&seed.statement, &seed.driver_params().unwrap())
        .await
        .expect("seed failed");

    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &union_builder(false),
                dialect.clone(),
                &CompileOptions::default()
            )
            .await
        ),
        vec!["Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &union_builder(true),
                dialect.clone(),
                &CompileOptions::default()
            )
            .await
        ),
        vec!["Alice", "Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &per_branch_parameters_union(),
                dialect.clone(),
                &CompileOptions::default()
            )
            .await
        ),
        vec!["Alice", "Bob"],
        "Apache AGE: each branch bounds its own parameter"
    );
    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &pipeline_union(),
                dialect.clone(),
                &CompileOptions::default()
            )
            .await
        ),
        vec!["Alice", "Bob", "Carol"],
        "Apache AGE: MATCH ... WITH ... RETURN branch"
    );
    let nulls = postgres_result(
        &mut conn,
        &null_union(),
        dialect.clone(),
        &CompileOptions::default(),
    )
    .await;
    assert_eq!(
        null_counts(&nulls, 0),
        (4, 4),
        "Apache AGE: NULL projections keep their rows"
    );
    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &mutation_union(),
                dialect.clone(),
                &CompileOptions::default()
            )
            .await
        ),
        vec!["Bob", "Mutation"],
        "Apache AGE: mutation inside a union branch"
    );
    let mut parameterised = union_builder(false);
    parameterised.limit_param("n");
    match compile(parameterised, dialect.clone(), &CompileOptions::default()) {
        Err(Error::UnsupportedFeature { feature, .. }) => assert!(
            feature.contains("parameterised whole-UNION SKIP/LIMIT"),
            "Apache AGE: unexpected feature message: {feature}"
        ),
        other => panic!("Apache AGE: expected UNSUPPORTED_FEATURE, got {other:?}"),
    }
    assert_eq!(
        postgres_rows(
            &mut conn,
            &ordered_union(),
            dialect,
            &CompileOptions::default()
        )
        .await,
        vec!["Alice", "Bob"],
        "AGE whole-union ORDER BY/LIMIT"
    );

    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{GRAPH}', true);"
        ))
        .await;
    println!("Apache AGE: ok in {:?}", started.elapsed());
}

const PG19_URI: &str = "postgresql://postgres:voyagerpass123@127.0.0.1:5456/voyager_graph";

#[tokio::test]
async fn live_union_postgres_19_sql_pgq() {
    let started = Instant::now();
    let parsed = match ParsedUri::parse(PG19_URI) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[SKIP] PostgreSQL 19 URI is invalid: {error:?}");
            return;
        }
    };
    let mut conn = match PostgresConnection::connect(&parsed).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] PostgreSQL 19 is not reachable on 127.0.0.1:5456: {error:?}");
            return;
        }
    };

    let ddl = [
        "DROP PROPERTY GRAPH IF EXISTS zz_u1543_graph",
        "DROP TABLE IF EXISTS zz_u1543_alpha",
        "DROP TABLE IF EXISTS zz_u1543_beta",
        "CREATE TABLE zz_u1543_alpha (id bigint PRIMARY KEY, name text, age integer, nickname text)",
        "CREATE TABLE zz_u1543_beta (id bigint PRIMARY KEY, name text, age integer, nickname text)",
        "INSERT INTO zz_u1543_alpha VALUES (1, 'Alice', 30, NULL), (2, 'Bob', 40, NULL)",
        "INSERT INTO zz_u1543_beta VALUES (1, 'Alice', 35, NULL), (2, 'Carol', 25, NULL)",
        "CREATE PROPERTY GRAPH zz_u1543_graph VERTEX TABLES (zz_u1543_alpha LABEL \"ZzU1543Alpha\", zz_u1543_beta LABEL \"ZzU1543Beta\")",
    ];
    for statement in ddl {
        conn.execute_simple(statement)
            .await
            .unwrap_or_else(|error| panic!("setup failed for {statement}: {error:?}"));
    }

    let options = CompileOptions {
        graph_name: Some(GRAPH.to_string()),
        ..Default::default()
    };
    assert_eq!(
        sorted(postgres_rows(&mut conn, &union_builder(false), Dialect::SqlPgq, &options,).await),
        vec!["Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(postgres_rows(&mut conn, &union_builder(true), Dialect::SqlPgq, &options).await),
        vec!["Alice", "Alice", "Bob", "Carol"]
    );
    assert_eq!(
        sorted(
            postgres_rows(
                &mut conn,
                &per_branch_parameters_union(),
                Dialect::SqlPgq,
                &options
            )
            .await
        ),
        vec!["Alice", "Bob"],
        "SQL/PGQ: each branch bounds its own parameter"
    );
    let nulls = postgres_result(&mut conn, &null_union(), Dialect::SqlPgq, &options).await;
    assert_eq!(
        null_counts(&nulls, 0),
        (4, 4),
        "SQL/PGQ: NULL projections keep their rows"
    );
    for (label, query) in [
        ("pipeline", pipeline_union()),
        ("mutation", mutation_union()),
    ] {
        match compile(query, Dialect::SqlPgq, &options) {
            Err(Error::UnsupportedFeature { .. }) => {}
            other => {
                panic!("SQL/PGQ: expected UNSUPPORTED_FEATURE for a {label} branch, got {other:?}")
            }
        }
    }
    assert_eq!(
        postgres_rows(&mut conn, &ordered_union(), Dialect::SqlPgq, &options).await,
        vec!["Alice", "Bob"],
        "SQL/PGQ whole-union ORDER BY/LIMIT"
    );

    for statement in [
        "DROP PROPERTY GRAPH IF EXISTS zz_u1543_graph",
        "DROP TABLE IF EXISTS zz_u1543_alpha",
        "DROP TABLE IF EXISTS zz_u1543_beta",
    ] {
        let _ = conn.execute_simple(statement).await;
    }
    println!("PostgreSQL 19 SQL/PGQ: ok in {:?}", started.elapsed());
}

#[test]
fn live_union_duckpgq_embedded() {
    let started = Instant::now();
    let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    if !python.exists() {
        eprintln!("[SKIP] .venv/bin/python is not available for the embedded DuckPGQ test");
        return;
    }

    let options = CompileOptions {
        graph_name: Some(GRAPH.to_string()),
        ..Default::default()
    };
    let distinct = compile(union_builder(false), Dialect::DuckPgq, &options).unwrap();
    let all = compile(union_builder(true), Dialect::DuckPgq, &options).unwrap();
    let ordered = compile(ordered_union(), Dialect::DuckPgq, &options).unwrap();
    let per_branch = compile(per_branch_parameters_union(), Dialect::DuckPgq, &options).unwrap();
    let nulls = compile(null_union(), Dialect::DuckPgq, &options).unwrap();
    for (label, query) in [
        ("pipeline", pipeline_union()),
        ("mutation", mutation_union()),
    ] {
        match compile(query, Dialect::DuckPgq, &options) {
            Err(Error::UnsupportedFeature { .. }) => {}
            other => {
                panic!("DuckPGQ: expected UNSUPPORTED_FEATURE for a {label} branch, got {other:?}")
            }
        }
    }

    let script = r#"
import json, sys
import duckdb
sql = sys.argv[1]
params = json.loads(sys.argv[2])
con = duckdb.connect(':memory:', config={'allow_unsigned_extensions': 'true'})
try:
    con.execute('LOAD duckpgq;')
    con.execute("SET active_grammar_extensions = ['duckpgq'];")
except Exception as exc:
    print(json.dumps({'skip': str(exc)}))
    raise SystemExit(0)
con.execute('CREATE TABLE zz_u1543_alpha (id BIGINT PRIMARY KEY, name VARCHAR, age INTEGER, nickname VARCHAR)')
con.execute('CREATE TABLE zz_u1543_beta (id BIGINT PRIMARY KEY, name VARCHAR, age INTEGER, nickname VARCHAR)')
con.execute("INSERT INTO zz_u1543_alpha VALUES (1, 'Alice', 30, NULL), (2, 'Bob', 40, NULL)")
con.execute("INSERT INTO zz_u1543_beta VALUES (1, 'Alice', 35, NULL), (2, 'Carol', 25, NULL)")
con.execute('CREATE PROPERTY GRAPH zz_u1543_graph VERTEX TABLES (zz_u1543_alpha LABEL "ZzU1543Alpha", zz_u1543_beta LABEL "ZzU1543Beta")')
rows = con.execute(sql, params).fetchall()
print(json.dumps({'rows': [row[0] for row in rows]}))
"#;

    let run_raw = |compiled: &voyager_ogm::visitor::CompiledQuery| -> Vec<Option<String>> {
        let params = serde_json::Value::Object(
            compiled
                .parameters
                .iter()
                .map(|(name, value)| (name.clone(), literal_json(value)))
                .collect(),
        );
        let params = serde_json::to_string(&params).unwrap();
        let output = Command::new(&python)
            .arg("-c")
            .arg(script)
            .arg(&compiled.statement)
            .arg(params)
            .output()
            .expect("failed to spawn the DuckPGQ subprocess");
        assert!(
            output.status.success(),
            "DuckPGQ subprocess failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("DuckPGQ subprocess returned no JSON");
        if let Some(skip) = payload.get("skip").and_then(|value| value.as_str()) {
            eprintln!("[SKIP] DuckPGQ extension is not available: {skip}");
            return Vec::new();
        }
        payload["rows"]
            .as_array()
            .expect("rows array")
            .iter()
            .map(|value| value.as_str().map(str::to_string))
            .collect()
    };
    let run = |compiled: &voyager_ogm::visitor::CompiledQuery| -> Vec<String> {
        run_raw(compiled).into_iter().flatten().collect()
    };

    let distinct_rows = run(&distinct);
    if distinct_rows.is_empty() {
        return;
    }
    assert_eq!(sorted(distinct_rows), vec!["Alice", "Bob", "Carol"]);
    assert_eq!(sorted(run(&all)), vec!["Alice", "Alice", "Bob", "Carol"]);
    assert_eq!(run(&ordered), vec!["Alice", "Bob"]);
    assert_eq!(
        sorted(run(&per_branch)),
        vec!["Alice", "Bob"],
        "DuckPGQ: each branch bounds its own parameter"
    );
    let null_rows = run_raw(&nulls);
    assert_eq!(
        null_rows.len(),
        4,
        "DuckPGQ: NULL projections keep their rows"
    );
    assert!(
        null_rows.iter().all(Option::is_none),
        "DuckPGQ: projected values are NULL"
    );
    println!("DuckPGQ embedded: ok in {:?}", started.elapsed());
}
