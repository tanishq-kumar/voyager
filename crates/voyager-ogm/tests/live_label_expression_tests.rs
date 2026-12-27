#![cfg(feature = "serde")]
//! Live label-expression semantics on every reachable engine.
//!
//! Every statement under test is built with [`QueryBuilder`] and compiled by Voyager;
//! only the data-setup statements are written by hand. Results are executed through
//! the vendor Python clients in the workspace virtualenv because this crate has no
//! driver dependency. Each engine uses its own graph or label names with the
//! `zz_e291_` prefix and removes them in a `finally` block.
//!
//! The tests skip when a port, the workspace virtualenv, or a vendor Python module is
//! missing; `VOYAGER_LIVE_REQUIRED=1` turns any of those missing dependencies or a
//! closed port into a failure.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ast::{LabelExpression, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const NEO4J_2026_PORT: u16 = 7691;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;
const PG19_PORT: u16 = 5456;

const PYTHON: &str = r#"
import json
import re
import sys
import time

payload = json.load(sys.stdin)
engine = payload["engine"]
host = payload.get("host", "127.0.0.1")
port = payload["port"]
graph = payload.get("graph") or ""
auth = payload.get("auth")
if auth:
    auth = tuple(auth)


def decode_agtype(value):
    if not isinstance(value, str):
        return value
    try:
        return json.loads(value)
    except (TypeError, ValueError):
        return value


def decode_compact(value):
    if not isinstance(value, list) or not value:
        return value
    code = value[0]
    if code in (2, 3, 4):
        return value[1]
    if code == 5:
        return bool(value[1])
    if code == 6:
        return [decode_compact(item) for item in value[1]]
    return value


def cypher_literal(value):
    if value is None:
        return "null"
    if value is True:
        return "true"
    if value is False:
        return "false"
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, (int, float)):
        return json.dumps(value)
    if isinstance(value, list):
        return "[" + ", ".join(cypher_literal(item) for item in value) + "]"
    if isinstance(value, dict):
        entries = sorted(value.items())
        return "{" + ", ".join(
            f"{json.dumps(key)}: {cypher_literal(item)}" for key, item in entries
        ) + "}"
    return json.dumps(value)


def bind_pg_placeholders(statement, parameters):
    names = re.findall(r"\$__v(\d+)", statement)
    if not names:
        return statement, None
    statement = re.sub(r"\$__v\d+", "%s", statement)
    values = tuple(parameters.get(f"__v{int(name)}") for name in names)
    return statement, values


def bind_duck_placeholders(statement, parameters):
    names = re.findall(r"\$__v(\d+)", statement)
    if not names:
        return statement, None
    statement = re.sub(r"\$__v\d+", "?", statement)
    values = tuple(parameters.get(f"__v{int(name)}") for name in names)
    return statement, values


def run_bolt():
    from neo4j import GraphDatabase

    driver = GraphDatabase.driver(f"bolt://{host}:{port}", auth=auth)
    try:
        with driver.session() as session:
            for statement in payload["cleanup"]:
                session.run(statement).consume()
            for statement in payload["setup"]:
                session.run(statement).consume()
            results = {}
            for query in payload["queries"]:
                started = time.monotonic()
                result = session.run(query["statement"], query.get("parameters") or {})
                columns = list(result.keys())
                rows = [[record[column] for column in columns] for record in result]
                results[query["name"]] = {
                    "rows": rows,
                    "elapsed": time.monotonic() - started,
                }
    finally:
        try:
            with driver.session() as session:
                for statement in payload["cleanup"]:
                    try:
                        session.run(statement).consume()
                    except Exception:
                        pass
        finally:
            driver.close()
    return results


def run_falkordb():
    import redis

    client = redis.Redis(host=host, port=port, decode_responses=True)

    def query(statement, parameters=None):
        parameters = parameters or {}
        if parameters:
            prefix = " ".join(
                f"{key}={cypher_literal(value)}"
                for key, value in sorted(parameters.items())
            )
            statement = f"CYPHER {prefix} {statement}"
        reply = client.execute_command("GRAPH.QUERY", graph, statement, "--compact")
        if not isinstance(reply, list) or len(reply) < 2:
            return []
        header = reply[0]
        names = [
            column[1] if isinstance(column, list) and len(column) > 1 else str(column)
            for column in header
        ]
        return [
            {names[index]: decode_compact(value) for index, value in enumerate(row)}
            for row in reply[1]
        ]

    try:
        for statement in payload["cleanup"]:
            try:
                query(statement)
            except Exception:
                pass
        for statement in payload["setup"]:
            query(statement)
        results = {}
        for item in payload["queries"]:
            started = time.monotonic()
            rows = query(item["statement"], item.get("parameters") or {})
            columns = list(rows[0].keys()) if rows else []
            results[item["name"]] = {
                "rows": [[row[column] for column in columns] for row in rows],
                "elapsed": time.monotonic() - started,
            }
    finally:
        try:
            for statement in payload["cleanup"]:
                try:
                    query(statement)
                except Exception:
                    pass
            try:
                client.delete(graph)
            except Exception:
                pass
        finally:
            client.close()
    return results


def run_age():
    import psycopg

    user, password = auth if auth else ("postgres", "")
    connection = psycopg.connect(
        host=host,
        port=port,
        dbname="voyager_graph",
        user=user,
        password=password,
        connect_timeout=5,
        autocommit=True,
    )

    def execute(statement, parameters=None):
        with connection.cursor() as cursor:
            cursor.execute('SET search_path = ag_catalog, "$user", public')
            if "ag_catalog.drop_graph(" in statement:
                graph_name = statement.split("drop_graph('", 1)[1].split("'", 1)[0]
                cursor.execute(
                    "SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s",
                    (graph_name,),
                )
                if cursor.fetchone() is None:
                    return []
            if parameters is None:
                cursor.execute(statement)
            else:
                cursor.execute(statement, (json.dumps(parameters),))
            names = [column.name for column in cursor.description] if cursor.description else []
            return [
                {names[index]: decode_agtype(value) for index, value in enumerate(row)}
                for row in cursor.fetchall()
            ]

    def query(statement, parameters=None):
        rows = execute(statement, parameters)
        columns = list(rows[0].keys()) if rows else []
        return [[row[column] for column in columns] for row in rows]

    try:
        for statement in payload["cleanup"]:
            try:
                execute(statement)
            except Exception:
                pass
        for statement in payload["setup"]:
            execute(statement)
        results = {}
        for item in payload["queries"]:
            started = time.monotonic()
            if "%s" in item["statement"]:
                rows = query(item["statement"], item.get("parameters") or {})
            else:
                rows = query(item["statement"])
            results[item["name"]] = {
                "rows": rows,
                "elapsed": time.monotonic() - started,
            }
    finally:
        try:
            for statement in payload["cleanup"]:
                try:
                    execute(statement)
                except Exception:
                    pass
        finally:
            connection.close()
    return results


def run_pg19():
    import psycopg

    user, password = auth if auth else ("postgres", "")
    connection = psycopg.connect(
        host=host,
        port=port,
        dbname="voyager_graph",
        user=user,
        password=password,
        connect_timeout=5,
        autocommit=True,
    )
    try:
        with connection.cursor() as cursor:
            for statement in payload["cleanup"]:
                cursor.execute(statement)
            for statement in payload["setup"]:
                cursor.execute(statement)
            results = {}
            for item in payload["queries"]:
                statement, values = bind_pg_placeholders(
                    item["statement"], item.get("parameters") or {}
                )
                started = time.monotonic()
                cursor.execute(statement, values)
                columns = [column.name for column in cursor.description] if cursor.description else []
                rows = [list(row) for row in cursor.fetchall()] if cursor.description else []
                results[item["name"]] = {
                    "rows": rows,
                    "elapsed": time.monotonic() - started,
                }
    finally:
        try:
            with connection.cursor() as cursor:
                for statement in payload["cleanup"]:
                    try:
                        cursor.execute(statement)
                    except Exception:
                        pass
        finally:
            connection.close()
    return results


def run_duckpgq():
    import duckdb

    connection = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    try:
        try:
            connection.execute("LOAD 'duckpgq';")
        except Exception:
            connection.execute("INSTALL duckpgq FROM community;")
            connection.execute("LOAD 'duckpgq';")
        connection.execute("SET active_grammar_extensions = ['duckpgq'];")
        for statement in payload["setup"]:
            connection.execute(statement)
        results = {}
        for item in payload["queries"]:
            statement, values = bind_duck_placeholders(
                item["statement"], item.get("parameters") or {}
            )
            started = time.monotonic()
            cursor = (
                connection.execute(statement, values)
                if values
                else connection.execute(statement)
            )
            rows = [list(row) for row in cursor.fetchall()]
            results[item["name"]] = {
                "rows": rows,
                "elapsed": time.monotonic() - started,
            }
    finally:
        connection.close()
    return results


def run_relate():
    import relate

    connection = relate.connect(":memory:")
    try:
        for statement in payload["setup"]:
            connection.execute(statement)
        results = {}
        for item in payload["queries"]:
            started = time.monotonic()
            parameters = item.get("parameters") or {}
            cursor = (
                connection.execute(item["statement"], parameters)
                if parameters
                else connection.execute(item["statement"])
            )
            rows = [list(row.values()) for row in cursor.fetchall()]
            results[item["name"]] = {
                "rows": rows,
                "elapsed": time.monotonic() - started,
            }
    finally:
        connection.close()
    return results


try:
    if engine == "falkordb":
        results = run_falkordb()
    elif engine == "age":
        results = run_age()
    elif engine == "pg19":
        results = run_pg19()
    elif engine == "duckpgq":
        results = run_duckpgq()
    elif engine == "relate":
        results = run_relate()
    else:
        results = run_bolt()
except ImportError as error:
    print(json.dumps({"ok": True, "skip": str(error)}))
    raise SystemExit(0)
print(json.dumps({"ok": True, "results": results}))
"#;

/// Returns whether a live port accepts a connection.
fn port_open(port: u16) -> bool {
    let address: SocketAddr = format!("{HOST}:{port}").parse().expect("socket address");
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

/// Returns the workspace virtualenv interpreter, if it exists.
fn python_path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("VOYAGER_LIVE_PYTHON") {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    path.is_file().then_some(path)
}

/// Returns whether a closed port must fail instead of skipping.
fn live_required() -> bool {
    std::env::var("VOYAGER_LIVE_REQUIRED").as_deref() == Ok("1")
}

fn skip_or_fail(name: &str, port: u16) -> bool {
    if port_open(port) {
        return false;
    }
    if live_required() {
        panic!("{name} is required but unreachable on {HOST}:{port}");
    }
    println!("[SKIP] {name} is not reachable on {HOST}:{port}");
    true
}

/// Serialises a point with the same openCypher map shape as
/// `voyager_drivers::ParamValue` (`latitude`/`longitude` or `x`/`y`); this crate
/// does not depend on the driver crate.
fn point_json(srid: u32, x: f64, y: f64, z: Option<f64>) -> Value {
    let (x_key, y_key, z_key) = if matches!(srid, 4326 | 4979) {
        ("longitude", "latitude", "height")
    } else {
        ("x", "y", "z")
    };
    let mut map = serde_json::Map::new();
    map.insert(x_key.to_string(), serde_json::json!(x));
    map.insert(y_key.to_string(), serde_json::json!(y));
    if let Some(z) = z {
        map.insert(z_key.to_string(), serde_json::json!(z));
    }
    Value::Object(map)
}

fn literal_to_json(value: &LiteralValue) -> Value {
    match value {
        LiteralValue::Null => Value::Null,
        LiteralValue::Bool(value) => Value::Bool(*value),
        LiteralValue::Int64(value) => Value::Number((*value).into()),
        LiteralValue::Float64(value) => {
            serde_json::Number::from_f64(*value).map_or(Value::Null, Value::Number)
        }
        LiteralValue::String(value) => Value::String(value.clone()),
        LiteralValue::ParameterRef(name) => Value::String(name.clone()),
        LiteralValue::List(items) => Value::Array(items.iter().map(literal_to_json).collect()),
        LiteralValue::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), literal_to_json(value)))
                .collect(),
        ),
        LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => Value::String(value.clone()),
        LiteralValue::Point2D { srid, x, y } => point_json(*srid, *x, *y, None),
        LiteralValue::Point3D { srid, x, y, z } => point_json(*srid, *x, *y, Some(*z)),
        _ => Value::Null,
    }
}

fn parameters_to_json(parameters: &HashMap<String, LiteralValue>) -> Value {
    Value::Object(
        parameters
            .iter()
            .map(|(key, value)| (key.clone(), literal_to_json(value)))
            .collect(),
    )
}

/// One compiled statement and its parameters.
#[derive(Debug, Clone)]
struct Query {
    name: String,
    statement: String,
    parameters: Value,
}

/// Rows returned for one query plus the server-reported execution time.
#[derive(Debug)]
struct QueryResult {
    rows: Vec<Vec<Value>>,
    elapsed: f64,
}

fn run_python(request: &Value) -> Result<HashMap<String, QueryResult>, String> {
    let python =
        python_path().ok_or_else(|| "SKIP: workspace .venv/bin/python is missing".to_string())?;
    let mut command = Command::new(python);
    command
        .arg("-c")
        .arg(PYTHON)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child.stdin.take().ok_or("python stdin unavailable")?;
    let body = serde_json::to_vec(request).map_err(|error| error.to_string())?;
    stdin.write_all(&body).map_err(|error| error.to_string())?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    let value: Value = serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())?;
    if let Some(reason) = value["skip"].as_str() {
        return Err(format!("SKIP: {reason}"));
    }
    let mut results = HashMap::new();
    for (name, result) in value["results"]
        .as_object()
        .ok_or("python result is missing a results object")?
    {
        let rows = result["rows"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|row| row.as_array().cloned().unwrap_or_default())
            .collect();
        let elapsed = result["elapsed"].as_f64().unwrap_or_default();
        results.insert(name.clone(), QueryResult { rows, elapsed });
    }
    Ok(results)
}

struct SuiteRequest<'a> {
    name: &'a str,
    engine: &'a str,
    port: u16,
    auth: Option<(&'a str, &'a str)>,
    graph: &'a str,
    setup: &'a [&'a str],
    cleanup: &'a [&'a str],
    queries: &'a [Query],
}

fn execute_suite(request: SuiteRequest<'_>) -> HashMap<String, QueryResult> {
    let SuiteRequest {
        name,
        engine,
        port,
        auth,
        graph,
        setup,
        cleanup,
        queries,
    } = request;
    let request = serde_json::json!({
        "engine": engine,
        "host": HOST,
        "port": port,
        "auth": auth.map(|(user, password)| serde_json::json!([user, password])),
        "graph": graph,
        "setup": setup,
        "cleanup": cleanup,
        "queries": queries.iter().map(|query| serde_json::json!({
            "name": query.name,
            "statement": query.statement,
            "parameters": query.parameters,
        })).collect::<Vec<_>>(),
    });
    let started = Instant::now();
    let results = match run_python(&request) {
        Ok(results) => results,
        Err(error) => {
            if let Some(reason) = error.strip_prefix("SKIP: ") {
                if live_required() {
                    panic!("{name} is required but skipped: {reason}");
                }
                println!("[SKIP] {name}: {reason}");
                return HashMap::new();
            }
            panic!("{name} live run failed: {error}");
        }
    };
    if results.is_empty() {
        return results;
    }
    let elapsed = started.elapsed();
    let server_elapsed: f64 = results.values().map(|result| result.elapsed).sum();
    println!(
        "[PASS] {name}: {} queries, {elapsed:?} wall, {server_elapsed:.3}s server",
        results.len()
    );
    assert!(
        server_elapsed > 0.0,
        "{name} reports no server time; the connection silently did nothing"
    );
    results
}

// Label-expression live checks
// ---------------------------------------------------------------------------

const LBL_A: &str = "zz_e291_A";
const LBL_B: &str = "zz_e291_B";
const LBL_C: &str = "zz_e291_C";
const REL_T1: &str = "zz_e291_T1";
const REL_T2: &str = "zz_e291_T2";
const LABEL_MARKER: &str = "zz_e291";
const LABEL_AGE_GRAPH: &str = "zz_e291_live_age";
const LABEL_PG_GRAPH: &str = "zz_e291_live_pg";
const LABEL_DUCK_GRAPH: &str = "zz_e291_live_duck";
const LABEL_FALKOR_GRAPH: &str = "zz_e291_live_falkor";

const BOLT_LABEL_CLEANUP: &str = "MATCH (n) WHERE n.zz_e291 = true DETACH DELETE n";
const BOLT_LABEL_FIXTURE: &str = "CREATE (a:zz_e291_A {zz_e291: true, name: 'a'}), (b:zz_e291_B {zz_e291: true, name: 'b'}), (ab:zz_e291_A:zz_e291_B {zz_e291: true, name: 'ab'}), (c:zz_e291_C {zz_e291: true, name: 'c'}) CREATE (a)-[:zz_e291_T1 {zz_e291: true, name: 'e1'}]->(b), (b)-[:zz_e291_T2 {zz_e291: true, name: 'e2'}]->(ab), (ab)-[:zz_e291_T1 {zz_e291: true, name: 'e3'}]->(c)";
const AGE_LABEL_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_e291_live_age', true)";
const AGE_LABEL_SETUP: &[&str] = &[
    "SELECT * FROM ag_catalog.create_graph('zz_e291_live_age')",
    r#"SELECT * FROM cypher('zz_e291_live_age', $$ CREATE (a:zz_e291_A {zz_e291: true, name: 'a'}), (a2:zz_e291_A {zz_e291: true, name: 'a2'}), (b:zz_e291_B {zz_e291: true, name: 'b'}), (c:zz_e291_C {zz_e291: true, name: 'c'}) CREATE (a)-[:zz_e291_T1 {zz_e291: true, name: 'e1'}]->(b), (a2)-[:zz_e291_T1 {zz_e291: true, name: 'e2'}]->(c), (b)-[:zz_e291_T2 {zz_e291: true, name: 'e3'}]->(c) $$) AS (result agtype)"#,
];
const PG_LABEL_CLEANUP: &[&str] = &[
    "DROP PROPERTY GRAPH IF EXISTS zz_e291_live_pg",
    "DROP TABLE IF EXISTS zz_e291_live_t2 CASCADE",
    "DROP TABLE IF EXISTS zz_e291_live_t1 CASCADE",
    "DROP TABLE IF EXISTS zz_e291_live_b CASCADE",
    "DROP TABLE IF EXISTS zz_e291_live_a CASCADE",
];
const PG_LABEL_SETUP: &[&str] = &[
    "CREATE TABLE zz_e291_live_a (id INT PRIMARY KEY, name TEXT, zz_e291 BOOLEAN)",
    "CREATE TABLE zz_e291_live_b (id INT PRIMARY KEY, name TEXT, zz_e291 BOOLEAN)",
    "CREATE TABLE zz_e291_live_t1 (id INT PRIMARY KEY, src INT REFERENCES zz_e291_live_a(id), dst INT REFERENCES zz_e291_live_b(id), name TEXT, zz_e291 BOOLEAN)",
    "CREATE TABLE zz_e291_live_t2 (id INT PRIMARY KEY, src INT REFERENCES zz_e291_live_a(id), dst INT REFERENCES zz_e291_live_b(id), name TEXT, zz_e291 BOOLEAN)",
    "INSERT INTO zz_e291_live_a VALUES (1, 'a', true), (2, 'a2', true)",
    "INSERT INTO zz_e291_live_b VALUES (3, 'b', true)",
    "INSERT INTO zz_e291_live_t1 VALUES (1, 1, 3, 'e1', true), (2, 2, 3, 'e2', true)",
    "INSERT INTO zz_e291_live_t2 VALUES (3, 1, 3, 'e3', true)",
    "CREATE PROPERTY GRAPH zz_e291_live_pg VERTEX TABLES (zz_e291_live_a LABEL \"zz_e291_A\", zz_e291_live_b LABEL \"zz_e291_B\") EDGE TABLES (zz_e291_live_t1 SOURCE KEY (src) REFERENCES zz_e291_live_a (id) DESTINATION KEY (dst) REFERENCES zz_e291_live_b (id) LABEL \"zz_e291_T1\", zz_e291_live_t2 SOURCE KEY (src) REFERENCES zz_e291_live_a (id) DESTINATION KEY (dst) REFERENCES zz_e291_live_b (id) LABEL \"zz_e291_T2\")",
];
const DUCK_LABEL_SETUP: &[&str] = &[
    "CREATE TABLE zz_e291_live_duck_a (id INTEGER PRIMARY KEY, name VARCHAR, zz_e291 BOOLEAN)",
    "CREATE TABLE zz_e291_live_duck_t1 (id INTEGER, src INTEGER, dst INTEGER, name VARCHAR, zz_e291 BOOLEAN)",
    "INSERT INTO zz_e291_live_duck_a VALUES (1, 'a', true), (2, 'a2', true)",
    "INSERT INTO zz_e291_live_duck_t1 VALUES (1, 1, 2, 'e1', true), (2, 2, 1, 'e2', true)",
    "CREATE PROPERTY GRAPH zz_e291_live_duck VERTEX TABLES (zz_e291_live_duck_a LABEL \"zz_e291_A\") EDGE TABLES (zz_e291_live_duck_t1 SOURCE KEY (src) REFERENCES zz_e291_live_duck_a (id) DESTINATION KEY (dst) REFERENCES zz_e291_live_duck_a (id) LABEL \"zz_e291_T1\")",
];

fn compile_label_query(
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
    graph: &str,
) -> (String, Value) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = match dialect {
        Dialect::SqlPgq | Dialect::DuckPgq => CompileOptions::default().with_graph_name(graph),
        _ => CompileOptions::default(),
    };
    let compiled = compile(builder, dialect, &options).expect("label-expression query compiles");
    (compiled.statement, parameters_to_json(&compiled.parameters))
}

fn label_query(
    queries: &mut Vec<Query>,
    name: &str,
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
    graph: &str,
) {
    let (statement, parameters) = compile_label_query(build, dialect, graph);
    queries.push(Query {
        name: name.to_string(),
        statement,
        parameters,
    });
}

fn build_label_node_single(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(Some("n"), LabelExpression::label(LBL_A));
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_node_and(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(
        Some("n"),
        LabelExpression::and(LabelExpression::label(LBL_A), LabelExpression::label(LBL_B)),
    );
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_node_or(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(
        Some("n"),
        LabelExpression::or(LabelExpression::label(LBL_A), LabelExpression::label(LBL_B)),
    );
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_node_not(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(
        Some("n"),
        LabelExpression::not(LabelExpression::label(LBL_A)),
    );
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_node_wildcard(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(Some("n"), LabelExpression::wildcard());
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_node_nested(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node_expr(
        Some("n"),
        LabelExpression::and(
            LabelExpression::or(LabelExpression::label(LBL_A), LabelExpression::label(LBL_B)),
            LabelExpression::not(LabelExpression::label(LBL_C)),
        ),
    );
    builder.where_eq("n", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "n",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_edge_single(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to_expr(LabelExpression::label(REL_T1), Some("r"));
    builder.node(Some("b"), Vec::<String>::new());
    builder.where_eq("r", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "r",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_edge_or(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to_expr(
        LabelExpression::or(
            LabelExpression::label(REL_T1),
            LabelExpression::label(REL_T2),
        ),
        Some("r"),
    );
    builder.node(Some("b"), Vec::<String>::new());
    builder.where_eq("r", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "r",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_edge_not(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to_expr(
        LabelExpression::not(LabelExpression::label(REL_T1)),
        Some("r"),
    );
    builder.node(Some("b"), Vec::<String>::new());
    builder.where_eq("r", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "r",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_edge_and(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node(Some("a"), Vec::<String>::new());
    builder.to_expr(
        LabelExpression::and(
            LabelExpression::label(REL_T1),
            LabelExpression::label(REL_T2),
        ),
        Some("r"),
    );
    builder.node(Some("b"), Vec::<String>::new());
    builder.where_eq("r", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "r",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn build_label_edge_wildcard(builder: &mut QueryBuilder) {
    builder.r#match();
    builder.node(Some("a"), vec![LBL_A]);
    builder.to_expr(LabelExpression::wildcard(), Some("r"));
    builder.node(Some("b"), Vec::<String>::new());
    builder.where_eq("r", LABEL_MARKER, true);
    builder.select_property_aggregate(
        "r",
        "name",
        voyager_ogm::ast::AggregationFunc::Count,
        Some("c"),
    );
}

fn assert_label_counts(
    name: &str,
    results: &HashMap<String, QueryResult>,
    expected: &[(String, i64)],
) {
    for (query, count) in expected {
        let result = results
            .get(query)
            .unwrap_or_else(|| panic!("{name}: missing result for {query}"));
        assert_eq!(
            result.rows,
            vec![vec![Value::Number((*count).into())]],
            "{name} {query}: {}",
            result.rows.len()
        );
    }
}

#[test]
fn live_label_expressions_return_the_expected_rows_on_each_engine() {
    let engines = [
        (
            "Neo4j 5.26",
            "bolt",
            NEO4J_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher,
            "",
        ),
        (
            "Neo4j 2026.04",
            "bolt",
            NEO4J_2026_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher25,
            "",
        ),
        (
            "Memgraph",
            "bolt",
            MEMGRAPH_PORT,
            None,
            "",
            Dialect::Cypher,
            "",
        ),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            LABEL_FALKOR_GRAPH,
            Dialect::FalkorDb,
            "",
        ),
        (
            "Apache AGE",
            "age",
            AGE_PORT,
            Some(("postgres", "voyagerpass123")),
            LABEL_AGE_GRAPH,
            Dialect::age(LABEL_AGE_GRAPH),
            LABEL_AGE_GRAPH,
        ),
        (
            "PostgreSQL 19 SQL/PGQ",
            "pg19",
            PG19_PORT,
            Some(("postgres", "voyagerpass123")),
            LABEL_PG_GRAPH,
            Dialect::SqlPgq,
            LABEL_PG_GRAPH,
        ),
        (
            "DuckPGQ",
            "duckpgq",
            0,
            None,
            LABEL_DUCK_GRAPH,
            Dialect::DuckPgq,
            LABEL_DUCK_GRAPH,
        ),
        ("Relate", "relate", 0, None, "", Dialect::Cypher, ""),
    ];

    for (name, engine, port, auth, graph, dialect, compile_graph) in engines {
        if port != 0 && skip_or_fail(name, port) {
            continue;
        }
        let mut queries = Vec::new();
        let mut expected = Vec::new();
        let mut add = |query_name: &str, build: fn(&mut QueryBuilder), count: i64| {
            label_query(
                &mut queries,
                query_name,
                build,
                dialect.clone(),
                compile_graph,
            );
            expected.push((query_name.to_string(), count));
        };
        add("node_single", build_label_node_single, 2);
        match engine {
            "bolt" | "relate" => {
                add("node_and", build_label_node_and, 1);
                add("node_or", build_label_node_or, 3);
                add("node_not", build_label_node_not, 2);
                add("node_wildcard", build_label_node_wildcard, 4);
                add("node_nested", build_label_node_nested, 3);
                add("edge_single", build_label_edge_single, 2);
                if name == "Memgraph" {
                    // Memgraph accepts only a single type or a plain `|` on relationships.
                    add("edge_or", build_label_edge_or, 3);
                } else {
                    add("edge_or", build_label_edge_or, 3);
                    add("edge_not", build_label_edge_not, 1);
                    add("edge_and", build_label_edge_and, 0);
                    add("edge_wildcard", build_label_edge_wildcard, 2);
                }
            }
            "falkordb" => {
                add("node_and", build_label_node_and, 1);
                add("edge_single", build_label_edge_single, 2);
                add("edge_or", build_label_edge_or, 3);
            }
            "age" => {
                add("edge_single", build_label_edge_single, 2);
            }
            "pg19" => {
                add("node_or", build_label_node_or, 3);
                add("edge_single", build_label_edge_single, 2);
                add("edge_or", build_label_edge_or, 3);
            }
            "duckpgq" => {
                add("edge_single", build_label_edge_single, 2);
            }
            other => panic!("unknown live label-expression engine {other}"),
        }

        let (setup, cleanup): (Vec<&str>, Vec<&str>) = match engine {
            "age" => (AGE_LABEL_SETUP.to_vec(), vec![AGE_LABEL_CLEANUP]),
            "pg19" => (PG_LABEL_SETUP.to_vec(), PG_LABEL_CLEANUP.to_vec()),
            "duckpgq" => (DUCK_LABEL_SETUP.to_vec(), vec![]),
            _ => (
                vec![BOLT_LABEL_CLEANUP, BOLT_LABEL_FIXTURE],
                vec![BOLT_LABEL_CLEANUP],
            ),
        };
        let started = Instant::now();
        let results = execute_suite(SuiteRequest {
            name,
            engine,
            port,
            auth,
            graph,
            setup: &setup,
            cleanup: &cleanup,
            queries: &queries,
        });
        if results.is_empty() {
            println!("[SKIP] {name}: no label-expression query executed");
            continue;
        }
        let server_elapsed: f64 = results.values().map(|result| result.elapsed).sum();
        println!(
            "[PASS] {name} label expressions: {} queries, {:?} wall, {server_elapsed:.3}s server",
            results.len(),
            started.elapsed()
        );
        assert!(
            server_elapsed > 0.0,
            "{name} reports no server time; the connection silently did nothing"
        );
        assert_label_counts(name, &results, &expected);
    }
}
