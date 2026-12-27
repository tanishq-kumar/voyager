//! Live process tests for `voyager exec --format json` `column_types`.

use std::io::Write as _;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use voyager_drivers::AsyncConnection as _;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::{CompileOptions, Dialect};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn is_reachable(port: u16) -> bool {
    let Ok(addresses) = (host().as_str(), port).to_socket_addrs() else {
        return false;
    };
    addresses
        .into_iter()
        .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok())
}

fn live_required() -> bool {
    matches!(
        std::env::var("VOYAGER_LIVE_REQUIRED")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn require_engine(port: u16, label: &str) -> bool {
    if is_reachable(port) {
        return true;
    }
    if live_required() {
        panic!(
            "VOYAGER_LIVE_REQUIRED is set: {label} is not reachable on {}:{port}",
            host()
        );
    }
    eprintln!("[live] SKIP {label} is not reachable on {}:{port}", host());
    false
}

fn compile_query(dialect: Dialect, build: impl FnOnce(&mut QueryBuilder)) -> (String, String) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let compiled = builder
        .compile(dialect, &CompileOptions::default())
        .expect("compile live query");
    let params = compiled
        .parameters
        .iter()
        .map(|(key, value)| (key.clone(), literal_to_json(value)))
        .collect::<serde_json::Map<_, _>>();
    (
        compiled.statement,
        serde_json::Value::Object(params).to_string(),
    )
}

fn literal_to_json(value: &LiteralValue) -> Value {
    match value {
        LiteralValue::Null => Value::Null,
        LiteralValue::Bool(value) => Value::Bool(*value),
        LiteralValue::Int64(value) => json!(value),
        LiteralValue::Float64(value) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        LiteralValue::String(value)
        | LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => Value::String(value.clone()),
        LiteralValue::List(items) => Value::Array(items.iter().map(literal_to_json).collect()),
        LiteralValue::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), literal_to_json(value)))
                .collect(),
        ),
        LiteralValue::Point2D { srid, x, y } => json!({"srid": srid, "x": x, "y": y}),
        LiteralValue::Point3D { srid, x, y, z } => {
            json!({"srid": srid, "x": x, "y": y, "z": z})
        }
        LiteralValue::ParameterRef(name) => Value::String(name.clone()),
        _ => Value::Null,
    }
}

fn run_exec_json(uri: &str, compiled: &(String, String)) -> Output {
    let mut child = Command::new(bin())
        .args([
            "exec",
            "-",
            "--uri",
            uri,
            "--format",
            "json",
            "--params",
            &compiled.1,
        ])
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn voyager exec");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(compiled.0.as_bytes())
        .expect("write statement");
    child.wait_with_output().expect("wait for voyager exec")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_column_types_are_last_key(raw: &str) {
    let columns_at = raw.find("\"columns\":").expect("columns key");
    let rows_at = raw.find("\"rows\":").expect("rows key");
    let warnings_at = raw.find("\"warnings\":").expect("warnings key");
    let types_at = raw.find("\"column_types\":").expect("column_types key");
    assert!(
        columns_at < rows_at && rows_at < warnings_at && warnings_at < types_at,
        "column_types must be the last key after rows and warnings: {raw}"
    );
    assert!(
        raw[types_at..].ends_with("]}\n"),
        "column_types must be the final field before the closing brace: {raw}"
    );
}

fn unique_fixture(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("zz_feat705_{tag}_{}x{nanos}", std::process::id())
}

fn run_exec_statement(uri: &str, statement: &str) -> Output {
    Command::new(bin())
        .args(["exec", "--uri", uri, statement])
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .expect("run voyager exec fixture statement")
}

fn delete_falkordb_graph(uri: &str, graph: &str) {
    let parsed = voyager_drivers::ParsedUri::parse(uri).expect("parse FalkorDB URI");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build FalkorDB cleanup runtime");
    runtime.block_on(async {
        if let Ok(mut connection) = voyager_drivers::RedisConnection::connect(&parsed).await {
            let _ = connection.execute_raw(&["GRAPH.DELETE", graph]).await;
            let _ = connection.close().await;
        }
    });
}

fn scalar_cypher_query(dialect: Dialect) -> (String, String) {
    compile_query(dialect, |b| {
        b.r#return();
        let i = b.literal(LiteralValue::Int64(42));
        b.select_expr(i, Some("i"));
        let f = b.literal(LiteralValue::Float64(1.5));
        b.select_expr(f, Some("f"));
        let s = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(s, Some("s"));
        let flag = b.literal(LiteralValue::Bool(true));
        b.select_expr(flag, Some("b"));
        let ints = b.literal(LiteralValue::List(vec![
            LiteralValue::Int64(1),
            LiteralValue::Int64(2),
        ]));
        b.select_expr(ints, Some("ints"));
        let mixed = b.literal(LiteralValue::List(vec![
            LiteralValue::Int64(1),
            LiteralValue::String("x".to_string()),
        ]));
        b.select_expr(mixed, Some("mixed"));
        let map = b.literal(LiteralValue::Map(vec![(
            "k".to_string(),
            LiteralValue::Int64(1),
        )]));
        b.select_expr(map, Some("map"));
        let missing = b.literal(LiteralValue::Null);
        b.select_expr(missing, Some("missing"));
    })
}

#[test]
fn live_exec_json_column_types_neo4j() {
    if !require_engine(7687, "Neo4j") {
        return;
    }
    let started = Instant::now();
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let statement = scalar_cypher_query(Dialect::Cypher);
    let output = run_exec_json(&uri, &statement);
    assert!(
        output.status.success(),
        "Neo4j exec JSON failed: {}",
        stderr(&output)
    );
    let raw = stdout(&output);
    assert_column_types_are_last_key(&raw);
    let payload: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("Neo4j exec JSON ({error}): {raw}"));
    assert_eq!(
        payload["column_types"],
        json!([
            "int",
            "float",
            "str",
            "bool",
            "list<int>",
            "list",
            "map",
            "unknown"
        ]),
        "{payload}"
    );
    let elapsed = started.elapsed();
    eprintln!("[live] Neo4j exec JSON column_types took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(2),
        "Neo4j live column_types test returned in {elapsed:?}, too fast to have reached the database"
    );
}

#[test]
fn live_exec_json_column_types_postgres19_uses_column_metadata() {
    if !require_engine(5456, "PostgreSQL 19") {
        return;
    }
    let started = Instant::now();
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    let statement = compile_query(Dialect::SqlPgq, |b| {
        b.r#return();
        let id = b.literal(LiteralValue::Int64(1));
        b.select_expr(id, Some("id"));
        let score = b.literal(LiteralValue::Float64(1.5));
        b.select_expr(score, Some("score"));
        let name = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(name, Some("name"));
        let active = b.literal(LiteralValue::Bool(true));
        b.select_expr(active, Some("active"));
        let born = b.lit_date("1815-12-10").expect("date literal");
        b.select_expr(born, Some("born"));
        let seen = b
            .lit_localdatetime("1815-12-10T12:30:00")
            .expect("local datetime literal");
        b.select_expr(seen, Some("seen"));
        b.limit(0);
    });
    let output = run_exec_json(&uri, &statement);
    assert!(
        output.status.success(),
        "PostgreSQL 19 exec JSON failed: {}",
        stderr(&output)
    );
    let raw = stdout(&output);
    assert_column_types_are_last_key(&raw);
    let payload: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("PostgreSQL 19 exec JSON ({error}): {raw}"));
    assert_eq!(payload["row_count"], 0, "{payload}");
    let types = payload["column_types"]
        .as_array()
        .unwrap_or_else(|| panic!("missing column_types: {payload}"));
    assert_eq!(types.len(), 6, "{payload}");
    assert_eq!(types[0], "int", "{payload}");
    assert!(
        matches!(types[1].as_str(), Some("decimal" | "float")),
        "unexpected PostgreSQL numeric type: {payload}"
    );
    assert_eq!(types[2], "str", "{payload}");
    assert_eq!(types[3], "bool", "{payload}");
    assert_eq!(types[4], "date", "{payload}");
    assert_eq!(types[5], "local_datetime", "{payload}");
    let elapsed = started.elapsed();
    eprintln!("[live] PostgreSQL 19 exec JSON column_types took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(2),
        "PostgreSQL 19 live column_types test returned in {elapsed:?}, too fast to have reached the database"
    );
}

#[test]
fn live_exec_json_unrecognized_postgres_types_keep_text_and_declared_names() {
    if !require_engine(5456, "PostgreSQL 19") {
        return;
    }
    let started = Instant::now();
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    let suffix = unique_fixture("pgtypes");
    let enum_ty = format!("zz_fix710_enum_{suffix}");
    let pair_ty = format!("zz_fix710_pair_{suffix}");
    let fn_bit = format!("zz_fix710_bit_{suffix}");
    let fn_zero = format!("zz_fix710_bit_zero_{suffix}");
    let fn_varbit = format!("zz_fix710_varbit_{suffix}");
    let fn_enum_true = format!("zz_fix710_enum_true_{suffix}");
    let fn_enum_ten = format!("zz_fix710_enum_ten_{suffix}");
    let fn_pair = format!("zz_fix710_pair_fn_{suffix}");
    let fn_arr = format!("zz_fix710_bit_arr_{suffix}");
    let fn_range = format!("zz_fix710_range_{suffix}");

    let setup = [
        format!("CREATE TYPE {enum_ty} AS ENUM ('true', '10')"),
        format!("CREATE TYPE {pair_ty} AS (a int, b text)"),
        format!(
            "CREATE FUNCTION {fn_bit}() RETURNS bit(4) LANGUAGE sql IMMUTABLE AS 'SELECT B''0101''::bit(4)'"
        ),
        format!(
            "CREATE FUNCTION {fn_zero}() RETURNS bit(4) LANGUAGE sql IMMUTABLE AS 'SELECT B''0000''::bit(4)'"
        ),
        format!(
            "CREATE FUNCTION {fn_varbit}() RETURNS varbit LANGUAGE sql IMMUTABLE AS 'SELECT repeat(''1'', 80)::varbit'"
        ),
        format!(
            "CREATE FUNCTION {fn_enum_true}() RETURNS {enum_ty} LANGUAGE sql IMMUTABLE AS 'SELECT ''true''::{enum_ty}'"
        ),
        format!(
            "CREATE FUNCTION {fn_enum_ten}() RETURNS {enum_ty} LANGUAGE sql IMMUTABLE AS 'SELECT ''10''::{enum_ty}'"
        ),
        format!(
            "CREATE FUNCTION {fn_pair}() RETURNS {pair_ty} LANGUAGE sql IMMUTABLE AS 'SELECT ROW(1, ''x'')::{pair_ty}'"
        ),
        format!(
            "CREATE FUNCTION {fn_arr}() RETURNS bit(4)[] LANGUAGE sql IMMUTABLE AS 'SELECT ARRAY[B''0101''::bit(4), B''0000''::bit(4)]'"
        ),
        format!(
            "CREATE FUNCTION {fn_range}() RETURNS int4range LANGUAGE sql IMMUTABLE AS 'SELECT int4range(1, 5)'"
        ),
    ];
    for statement in &setup {
        let output = run_exec_statement(&uri, statement);
        if !output.status.success() {
            eprintln!("setup failed for {statement}: {}", stderr(&output));
            let _ = run_exec_statement(
                &uri,
                &format!("DROP TYPE IF EXISTS {enum_ty}, {pair_ty} CASCADE"),
            );
            panic!("PostgreSQL 19 fixture setup failed: {statement}");
        }
    }

    let statement = compile_query(Dialect::SqlPgq, |b| {
        b.r#return();
        let functions = [
            (fn_bit.clone(), "bit"),
            (fn_zero.clone(), "bit_zero"),
            (fn_varbit.clone(), "varbit"),
            (fn_enum_true.clone(), "enum_true"),
            (fn_enum_ten.clone(), "enum_ten"),
            (fn_pair.clone(), "composite"),
            (fn_arr.clone(), "bit_array"),
            (fn_range.clone(), "range_value"),
        ];
        for (function, alias) in functions {
            let expr = b.function(function, Vec::new());
            b.select_expr(expr, Some(alias.to_string()));
        }
    });
    let output = run_exec_json(&uri, &statement);

    for function in [
        &fn_bit,
        &fn_zero,
        &fn_varbit,
        &fn_enum_true,
        &fn_enum_ten,
        &fn_pair,
        &fn_arr,
        &fn_range,
    ] {
        let drop = run_exec_statement(
            &uri,
            &format!("DROP FUNCTION IF EXISTS {function}() CASCADE"),
        );
        assert!(
            drop.status.success(),
            "DROP FUNCTION {function} failed: {}",
            stderr(&drop)
        );
    }
    let drop_types = run_exec_statement(
        &uri,
        &format!("DROP TYPE IF EXISTS {enum_ty}, {pair_ty} CASCADE"),
    );
    assert!(
        drop_types.status.success(),
        "DROP TYPE failed: {}",
        stderr(&drop_types)
    );

    assert!(
        output.status.success(),
        "PostgreSQL 19 exec JSON failed: {}",
        stderr(&output)
    );
    let raw = stdout(&output);
    assert_column_types_are_last_key(&raw);
    let payload: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("PostgreSQL 19 exec JSON ({error}): {raw}"));
    assert_eq!(payload["row_count"], 1, "{payload}");
    let row = &payload["rows"][0];
    assert_eq!(row["bit"], "0101", "{payload}");
    assert_eq!(row["bit_zero"], "0000", "{payload}");
    assert_eq!(row["varbit"], "1".repeat(80), "{payload}");
    assert_eq!(row["enum_true"], "true", "{payload}");
    assert_eq!(row["enum_ten"], "10", "{payload}");
    assert_eq!(row["composite"], "(1,x)", "{payload}");
    assert_eq!(row["bit_array"], json!(["0101", "0000"]), "{payload}");
    assert_eq!(row["range_value"], "[1,5)", "{payload}");
    assert_eq!(
        payload["column_types"],
        json!([
            "bit",
            "bit",
            "bit varying",
            enum_ty,
            enum_ty,
            pair_ty,
            "bit[]",
            "int4range"
        ]),
        "{payload}"
    );
    let elapsed = started.elapsed();
    eprintln!(
        "[live] PostgreSQL 19 unrecognised type decoding took {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= Duration::from_millis(2),
        "PostgreSQL 19 live unrecognised type test returned in {elapsed:?}, too fast to have reached the database"
    );
}

#[test]
fn live_exec_json_column_types_memgraph() {
    if !require_engine(7688, "Memgraph") {
        return;
    }
    let started = Instant::now();
    let uri = format!("bolt://{}:7688", host());
    let statement = scalar_cypher_query(Dialect::Cypher);
    let output = run_exec_json(&uri, &statement);
    assert!(
        output.status.success(),
        "Memgraph exec JSON failed: {}",
        stderr(&output)
    );
    let raw = stdout(&output);
    assert_column_types_are_last_key(&raw);
    let payload: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("Memgraph exec JSON ({error}): {raw}"));
    assert_eq!(
        payload["column_types"],
        json!([
            "int",
            "float",
            "str",
            "bool",
            "list<int>",
            "list",
            "map",
            "unknown"
        ]),
        "{payload}"
    );
    let elapsed = started.elapsed();
    eprintln!("[live] Memgraph exec JSON column_types took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(2),
        "Memgraph live column_types test returned in {elapsed:?}, too fast to have reached the database"
    );
}

#[test]
fn live_exec_json_column_types_falkordb() {
    if !require_engine(6379, "FalkorDB") {
        return;
    }
    let started = Instant::now();
    let graph = unique_fixture("falk");
    let uri = format!("falkordb://{}:6379?graph={graph}", host());
    let statement = scalar_cypher_query(Dialect::FalkorDb);
    let output = run_exec_json(&uri, &statement);
    delete_falkordb_graph(&uri, &graph);
    assert!(
        output.status.success(),
        "FalkorDB exec JSON failed: {}",
        stderr(&output)
    );
    let raw = stdout(&output);
    assert_column_types_are_last_key(&raw);
    let payload: Value = serde_json::from_str(&raw)
        .unwrap_or_else(|error| panic!("FalkorDB exec JSON ({error}): {raw}"));
    assert_eq!(
        payload["column_types"],
        json!([
            "int",
            "float",
            "str",
            "bool",
            "list<int>",
            "list",
            "map",
            "unknown"
        ]),
        "{payload}"
    );
    let elapsed = started.elapsed();
    eprintln!("[live] FalkorDB exec JSON column_types took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(2),
        "FalkorDB live column_types test returned in {elapsed:?}, too fast to have reached the database"
    );
}

#[test]
fn live_exec_json_column_types_age_including_zero_row_agtype() {
    if !require_engine(5455, "Apache AGE") {
        return;
    }
    let started = Instant::now();
    let graph = unique_fixture("age");
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    let setup = run_exec_statement(&uri, &format!("SELECT create_graph('{graph}')"));
    assert!(
        setup.status.success(),
        "Apache AGE create_graph failed: {}",
        stderr(&setup)
    );
    let rows_query = compile_query(Dialect::age(&graph), |b| {
        b.r#return();
        let id = b.literal(LiteralValue::Int64(1));
        b.select_expr(id, Some("id"));
        let name = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(name, Some("name"));
    });
    let rows_output = run_exec_json(&uri, &rows_query);
    let zero_query = compile_query(Dialect::age(&graph), |b| {
        b.r#return();
        let id = b.literal(LiteralValue::Int64(1));
        b.select_expr(id, Some("id"));
        let name = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(name, Some("name"));
        b.limit(0);
    });
    let zero_output = run_exec_json(&uri, &zero_query);
    let cleanup = run_exec_statement(&uri, &format!("SELECT drop_graph('{graph}', true)"));
    assert!(
        cleanup.status.success(),
        "Apache AGE drop_graph failed: {}",
        stderr(&cleanup)
    );
    assert!(
        rows_output.status.success(),
        "Apache AGE exec JSON failed: {}",
        stderr(&rows_output)
    );
    let rows_raw = stdout(&rows_output);
    assert_column_types_are_last_key(&rows_raw);
    let rows_payload: Value = serde_json::from_str(&rows_raw)
        .unwrap_or_else(|error| panic!("Apache AGE exec JSON ({error}): {rows_raw}"));
    assert_eq!(rows_payload["row_count"], 1, "{rows_payload}");
    assert_eq!(
        rows_payload["column_types"],
        json!(["int", "str"]),
        "{rows_payload}"
    );

    assert!(
        zero_output.status.success(),
        "Apache AGE zero-row exec JSON failed: {}",
        stderr(&zero_output)
    );
    let zero_raw = stdout(&zero_output);
    assert_column_types_are_last_key(&zero_raw);
    let zero_payload: Value = serde_json::from_str(&zero_raw)
        .unwrap_or_else(|error| panic!("Apache AGE zero-row exec JSON ({error}): {zero_raw}"));
    assert_eq!(zero_payload["row_count"], 0, "{zero_payload}");
    assert_eq!(
        zero_payload["column_types"],
        json!(["agtype", "agtype"]),
        "{zero_payload}"
    );
    let elapsed = started.elapsed();
    eprintln!("[live] Apache AGE exec JSON column_types took {elapsed:?}");
    assert!(
        elapsed >= Duration::from_millis(2),
        "Apache AGE live column_types test returned in {elapsed:?}, too fast to have reached the database"
    );
}
