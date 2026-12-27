#![cfg(feature = "serde")]
//! Live result-equivalence checks for pass-through `WITH` predicate pushdown.
//!
//! Every checked statement is built with [`QueryBuilder`] and compiled by Voyager
//! with the rule on and off; only graph fixtures are written by hand. The same
//! original and rewritten statements run on Neo4j 5.26, Neo4j 2026.04, Memgraph,
//! FalkorDB, Apache AGE and embedded Relate, and their row multisets must match.
//! A dedicated larger fixture measures original versus rewritten timings on
//! FalkorDB and Relate.
//!
//! Engines use the shared `zz_feat611_` prefix and clean up after themselves.
//! Tests skip when a port or vendor Python module is unavailable unless
//! `VOYAGER_LIVE_REQUIRED=1` is set.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::optimizer::OptimizerRule;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const NEO4J_2026_PORT: u16 = 7691;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;

const LABEL: &str = "zz_feat611_Person";
const REL: &str = "zz_feat611_KNOWS";
const AGE_GRAPH: &str = "zz_feat611_push_age";
const FALKORDB_GRAPH: &str = "zz_feat611_push_falkor";
const TIMING_LABEL: &str = "zz_feat611_BigPerson";
const TIMING_REL: &str = "zz_feat611_BIG_KNOWS";
const TIMING_FALKORDB_GRAPH: &str = "zz_feat611_push_timing_falkor";
const TIMING_NODES: usize = 300;
const TIMING_THRESHOLD: i64 = 285;

const REVIEW_LABEL: &str = "zz_feat611_OptPerson";
const REVIEW_REL: &str = "zz_feat611_OptKnows";
const REVIEW_FALKORDB_GRAPH: &str = "zz_feat611_opt_falkor";
const REVIEW_FIXTURE: &str = "CREATE (a:zz_feat611_OptPerson {name: 'Alice', age: 20, city: 'London'}), (b:zz_feat611_OptPerson {name: 'Bob', age: 35, city: 'Paris'}), (c:zz_feat611_OptPerson {name: 'Carol', age: 40}), (d:zz_feat611_OptPerson {name: 'Dave', age: 25}), (a)-[:zz_feat611_OptKnows {weight: 5}]->(b), (b)-[:zz_feat611_OptKnows {weight: 10}]->(c), (a)-[:zz_feat611_OptKnows {weight: 2}]->(d)";
const REVIEW_CLEANUP: &str = "MATCH (n:zz_feat611_OptPerson) DETACH DELETE n";

const LET_LABEL: &str = "zz_feat611_LetPerson";
const LET_FIXTURE: &str = "CREATE (a:zz_feat611_LetPerson {name: 'Alice', age: 20}), (b:zz_feat611_LetPerson {name: 'Bob', age: 25}), (c:zz_feat611_LetPerson {name: 'Carol', age: 35}), (d:zz_feat611_LetPerson {name: 'Dave', age: 40})";
const LET_CLEANUP: &str = "MATCH (n:zz_feat611_LetPerson) DETACH DELETE n";

const EQ_FIXTURE: &str = "CREATE (a:zz_feat611_Person {name: 'Alice', age: 20, city: 'London', score: 10}), (b:zz_feat611_Person {name: 'Bob', age: 25, city: 'Paris', score: 20}), (c:zz_feat611_Person {name: 'Carol', age: 30, city: 'London', score: 30}), (d:zz_feat611_Person {name: 'Dave', age: 35, city: 'Berlin', score: 40}), (e:zz_feat611_Person {name: 'Eve', age: 40, city: 'Paris', score: 50}), (f:zz_feat611_Person {name: 'Frank', age: 45, city: 'London', score: 60}) CREATE (a)-[:zz_feat611_KNOWS {weight: 5}]->(b), (a)-[:zz_feat611_KNOWS {weight: 5}]->(c), (a)-[:zz_feat611_KNOWS {weight: 5}]->(d), (b)-[:zz_feat611_KNOWS {weight: 5}]->(c), (b)-[:zz_feat611_KNOWS {weight: 5}]->(d), (c)-[:zz_feat611_KNOWS {weight: 5}]->(d), (c)-[:zz_feat611_KNOWS {weight: 5}]->(e), (d)-[:zz_feat611_KNOWS {weight: 5}]->(e), (d)-[:zz_feat611_KNOWS {weight: 5}]->(f), (e)-[:zz_feat611_KNOWS {weight: 5}]->(f)";
const EQ_CLEANUP: &str = "MATCH (n:zz_feat611_Person) DETACH DELETE n";
const TIMING_CLEANUP: &str = "MATCH (n:zz_feat611_BigPerson) DETACH DELETE n";

const PYTHON: &str = r#"
import json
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
                try:
                    result = session.run(query["statement"], query.get("parameters") or {})
                    columns = list(result.keys())
                    rows = [[record[column] for column in columns] for record in result]
                    error = None
                except Exception as exc:
                    rows = []
                    error = f"{type(exc).__name__}: {exc}"
                results[query["name"]] = {
                    "rows": rows,
                    "elapsed": time.monotonic() - started,
                    "error": error,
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
            try:
                rows = query(item["statement"], item.get("parameters") or {})
                columns = list(rows[0].keys()) if rows else []
                out_rows = [[row[column] for column in columns] for row in rows]
                error = None
            except Exception as exc:
                out_rows = []
                error = f"{type(exc).__name__}: {exc}"
            results[item["name"]] = {
                "rows": out_rows,
                "elapsed": time.monotonic() - started,
                "error": error,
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
            try:
                if "%s" in item["statement"]:
                    rows = query(item["statement"], item.get("parameters") or {})
                else:
                    rows = query(item["statement"])
                error = None
            except Exception as exc:
                rows = []
                error = f"{type(exc).__name__}: {exc}"
            results[item["name"]] = {
                "rows": rows,
                "elapsed": time.monotonic() - started,
                "error": error,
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
            try:
                cursor = (
                    connection.execute(item["statement"], parameters)
                    if parameters
                    else connection.execute(item["statement"])
                )
                rows = [list(row.values()) for row in cursor.fetchall()]
                error = None
            except Exception as exc:
                rows = []
                error = f"{type(exc).__name__}: {exc}"
            results[item["name"]] = {
                "rows": rows,
                "elapsed": time.monotonic() - started,
                "error": error,
            }
    finally:
        connection.close()
    return results


try:
    if engine == "falkordb":
        results = run_falkordb()
    elif engine == "age":
        results = run_age()
    elif engine == "relate":
        results = run_relate()
    else:
        results = run_bolt()
except ImportError as error:
    print(json.dumps({"ok": True, "skip": str(error)}))
    raise SystemExit(0)
print(json.dumps({"ok": True, "results": results}))
"#;

fn port_open(port: u16) -> bool {
    let address: SocketAddr = format!("{HOST}:{port}").parse().expect("socket address");
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

fn python_path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("VOYAGER_LIVE_PYTHON") {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    path.is_file().then_some(path)
}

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

fn parameters_to_json(parameters: &HashMap<String, LiteralValue>) -> Value {
    Value::Object(
        parameters
            .iter()
            .map(|(key, value)| (key.clone(), semantic_value(value)))
            .collect(),
    )
}

fn semantic_value(value: &LiteralValue) -> Value {
    match value {
        LiteralValue::Null => Value::Null,
        LiteralValue::Bool(value) => Value::Bool(*value),
        LiteralValue::Int64(value) => Value::Number((*value).into()),
        LiteralValue::Float64(value) => {
            serde_json::Number::from_f64(*value).map_or(Value::Null, Value::Number)
        }
        LiteralValue::String(value) | LiteralValue::ParameterRef(value) => {
            Value::String(value.clone())
        }
        LiteralValue::List(items) => Value::Array(items.iter().map(semantic_value).collect()),
        LiteralValue::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), semantic_value(value)))
                .collect(),
        ),
        LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => Value::String(value.clone()),
        LiteralValue::Point2D { x, y, .. } => serde_json::json!({"x": x, "y": y}),
        LiteralValue::Point3D { x, y, z, .. } => serde_json::json!({"x": x, "y": y, "z": z}),
        _ => Value::Null,
    }
}

#[derive(Clone, Debug)]
struct Query {
    name: String,
    statement: String,
    parameters: Value,
}

#[derive(Debug)]
struct QueryResult {
    rows: Vec<Vec<Value>>,
    elapsed: f64,
    error: Option<String>,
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
        let error = result["error"].as_str().map(ToOwned::to_owned);
        results.insert(
            name.clone(),
            QueryResult {
                rows,
                elapsed,
                error,
            },
        );
    }
    Ok(results)
}

struct SuiteRequest<'a> {
    name: &'a str,
    engine: &'a str,
    port: u16,
    auth: Option<(&'a str, &'a str)>,
    graph: &'a str,
    setup: &'a [String],
    cleanup: &'a [String],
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

#[derive(Clone, Copy, Debug)]
enum PatternKind {
    Single,
    Hop,
    TwoHop,
}

#[derive(Clone, Copy, Debug)]
enum WithKind {
    Explicit,
    Wildcard,
    WildcardExtra,
}

#[derive(Clone, Copy, Debug)]
enum PredicateKind {
    Eq,
    RangeAnd,
    Or,
    Arithmetic,
}

#[derive(Clone, Debug)]
enum ShapeBuild {
    Generated {
        pattern: PatternKind,
        with: WithKind,
        predicate: PredicateKind,
    },
    Extra(fn(&mut QueryBuilder)),
}

#[derive(Clone, Debug)]
struct ShapeSpec {
    name: String,
    build: ShapeBuild,
    runtime_parameters: fn() -> Value,
}

type ShapeBuilder = fn(&mut QueryBuilder);
type RuntimeParameters = fn() -> Value;

fn no_runtime_parameters() -> Value {
    Value::Object(serde_json::Map::new())
}

fn runtime_vals_one() -> Value {
    serde_json::json!({"vals": [1]})
}

fn runtime_names_five() -> Value {
    serde_json::json!({"names": 5})
}

fn runtime_flag_one() -> Value {
    serde_json::json!({"flag": 1})
}

fn runtime_flag_true() -> Value {
    serde_json::json!({"flag": true})
}

fn build_generated(
    builder: &mut QueryBuilder,
    pattern: PatternKind,
    with: WithKind,
    predicate: PredicateKind,
) {
    match pattern {
        PatternKind::Single => {
            builder.match_node(Some("a"), vec![LABEL]);
        }
        PatternKind::Hop => {
            builder
                .match_node(Some("a"), vec![LABEL])
                .to(vec![REL], Some("r"))
                .node(Some("b"), vec![LABEL]);
        }
        PatternKind::TwoHop => {
            builder
                .match_node(Some("a"), vec![LABEL])
                .to(vec![REL], Some("r"))
                .node(Some("b"), vec![LABEL])
                .to(vec![REL], Some("r2"))
                .node(Some("c"), vec![LABEL]);
        }
    }
    builder.r#with();
    match with {
        WithKind::Explicit => match pattern {
            PatternKind::Single => {
                builder.field("a", "", None::<&str>);
            }
            PatternKind::Hop => {
                builder
                    .field("a", "", None::<&str>)
                    .field("b", "", None::<&str>);
            }
            PatternKind::TwoHop => {
                builder
                    .field("a", "", None::<&str>)
                    .field("b", "", None::<&str>)
                    .field("c", "", None::<&str>);
            }
        },
        WithKind::Wildcard => {
            builder.select_wildcard();
        }
        WithKind::WildcardExtra => {
            builder
                .select_wildcard()
                .field("a", "age", Some("extra_age"));
        }
    }
    let target = match pattern {
        PatternKind::Single => "a",
        PatternKind::Hop | PatternKind::TwoHop => "b",
    };
    let age = builder.prop(target, "age");
    match predicate {
        PredicateKind::Eq => {
            let value = builder.literal(LiteralValue::Int64(30));
            let predicate = builder.binary_expr(age, BinaryOp::Eq, value);
            builder.where_expr(predicate);
        }
        PredicateKind::RangeAnd => {
            let lower = builder.literal(LiteralValue::Int64(25));
            let upper = builder.literal(LiteralValue::Int64(40));
            let left = builder.binary_expr(age, BinaryOp::Gte, lower);
            let right = builder.binary_expr(age, BinaryOp::Lte, upper);
            let predicate = builder.binary_expr(left, BinaryOp::And, right);
            builder.where_expr(predicate);
        }
        PredicateKind::Or => {
            let left_value = builder.literal(LiteralValue::Int64(20));
            let right_value = builder.literal(LiteralValue::Int64(40));
            let left = builder.binary_expr(age, BinaryOp::Eq, left_value);
            let right = builder.binary_expr(age, BinaryOp::Eq, right_value);
            let predicate = builder.binary_expr(left, BinaryOp::Or, right);
            builder.where_expr(predicate);
        }
        PredicateKind::Arithmetic => {
            let five = builder.literal(LiteralValue::Int64(5));
            let plus = builder.math_expr(age, BinaryOp::Add, five);
            let threshold = builder.literal(LiteralValue::Int64(35));
            let predicate = builder.binary_expr(plus, BinaryOp::Gte, threshold);
            builder.where_expr(predicate);
        }
    }
    builder.r#return();
    match pattern {
        PatternKind::Single => {
            builder.field("a", "name", Some("an"));
        }
        PatternKind::Hop => {
            builder
                .field("a", "name", Some("an"))
                .field("b", "name", Some("bn"));
        }
        PatternKind::TwoHop => {
            builder
                .field("a", "name", Some("an"))
                .field("b", "name", Some("bn"))
                .field("c", "name", Some("cn"));
        }
    }
}

fn build_extra_tolower(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let city = builder.prop("b", "city");
    let lower = builder.function("toLower", vec![city]);
    let paris = builder.literal("paris");
    let predicate = builder.binary_expr(lower, BinaryOp::Eq, paris);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_starts_with(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let name = builder.prop("b", "name");
    let prefix = builder.literal("B");
    let predicate = builder.binary_expr(name, BinaryOp::StartsWith, prefix);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_contains(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let city = builder.prop("b", "city");
    let fragment = builder.literal("on");
    let predicate = builder.binary_expr(city, BinaryOp::Contains, fragment);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_in_list(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let name = builder.prop("b", "name");
    let names = builder.literal(LiteralValue::List(vec![
        LiteralValue::String("Bob".to_string()),
        LiteralValue::String("Dave".to_string()),
    ]));
    let predicate = builder.binary_expr(name, BinaryOp::In, names);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_is_null(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let predicate = builder.unary_expr(voyager_ogm::ast::UnaryOp::IsNull, age);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_coalesce(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let zero = builder.literal(LiteralValue::Int64(0));
    let value = builder.function("coalesce", vec![age, zero]);
    let threshold = builder.literal(LiteralValue::Int64(30));
    let predicate = builder.binary_expr(value, BinaryOp::Gt, threshold);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_not(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let eq = builder.binary_expr(age, BinaryOp::Eq, twenty);
    let predicate = builder.unary_expr(voyager_ogm::ast::UnaryOp::Not, eq);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_distinct(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .distinct(true)
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_order_limit(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .order_by_asc("b", "age")
        .limit(3)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_renamed(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let b_age = builder.ident("b_age");
    let threshold = builder.literal(LiteralValue::Int64(25));
    let predicate = builder.binary_expr(b_age, BinaryOp::Gt, threshold);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "age", Some("b_age"))
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_optional(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .optional_match()
        .node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_multi_conjunct(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let lower = builder.literal(LiteralValue::Int64(25));
    let upper = builder.literal(LiteralValue::Int64(45));
    let p1 = builder.binary_expr(age, BinaryOp::Gt, lower);
    let p2 = builder.binary_expr(age, BinaryOp::Lt, upper);
    let a_name = builder.prop("a", "name");
    let z = builder.literal("Z");
    let p3 = builder.binary_expr(a_name, BinaryOp::Neq, z);
    let p12 = builder.binary_expr(p1, BinaryOp::And, p2);
    let combined = builder.binary_expr(p12, BinaryOp::And, p3);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(combined)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_reviewer_computed_erroring_projection(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let a = builder.ident("a");
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
    let one = builder.literal(LiteralValue::Int64(1));
    let division = builder.math_expr(one, BinaryOp::Div, denominator);
    builder
        .r#with()
        .select_expr(a, None::<&str>)
        .select_expr(division, Some("x"))
        .where_gt("a", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"))
        .field("x", "", Some("x"));
}

fn build_reviewer_partial_conjuncts_erroring_remaining(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
    let one = builder.literal(LiteralValue::Int64(1));
    let division = builder.math_expr(one, BinaryOp::Div, denominator);
    let zero = builder.literal(LiteralValue::Int64(0));
    let coalesce = builder.function("coalesce", vec![division, zero]);
    let left = builder.binary_expr(coalesce, BinaryOp::Gte, zero);
    let age = builder.prop("a", "age");
    let thirty = builder.literal(LiteralValue::Int64(30));
    let right = builder.binary_expr(age, BinaryOp::Gt, thirty);
    let predicate = builder.binary_expr(left, BinaryOp::And, right);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_target_where_erroring_push(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let existing = builder.binary_expr(age, BinaryOp::Neq, twenty);
    builder.where_expr(existing).r#with();
    builder.field("a", "", None::<&str>);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
    let one = builder.literal(LiteralValue::Int64(1));
    let division = builder.math_expr(one, BinaryOp::Div, denominator);
    let zero = builder.literal(LiteralValue::Int64(0));
    let predicate = builder.binary_expr(division, BinaryOp::Gt, zero);
    builder
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_computed_projection(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let a = builder.ident("a");
    let age = builder.prop("a", "age");
    let one = builder.literal(LiteralValue::Int64(1));
    let next_age = builder.math_expr(age, BinaryOp::Add, one);
    builder
        .r#with()
        .select_expr(a, None::<&str>)
        .select_expr(next_age, Some("next_age"))
        .where_gt("a", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"))
        .field("next_age", "", Some("next_age"));
}

fn build_extra_renamed_variable(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", Some("c"))
        .where_gt("b", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"))
        .field("c", "name", Some("cn"));
}

fn build_extra_partial_conjunct(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let left = builder.binary_expr(age, BinaryOp::Gt, twenty);
    let name = builder.prop("a", "name");
    let right = builder.unary_expr(voyager_ogm::ast::UnaryOp::IsNotNull, name);
    let predicate = builder.binary_expr(left, BinaryOp::And, right);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_mod_arithmetic(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let two = builder.literal(LiteralValue::Int64(2));
    let remainder = builder.math_expr(age, BinaryOp::Mod, two);
    let zero = builder.literal(LiteralValue::Int64(0));
    let predicate = builder.binary_expr(remainder, BinaryOp::Eq, zero);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_concat(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let suffix = builder.literal("!");
    let concat = builder.math_expr(name, BinaryOp::Concat, suffix);
    let expected = builder.literal("Bob!");
    let predicate = builder.binary_expr(concat, BinaryOp::Eq, expected);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_regex(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let pattern = builder.literal("A.*");
    let predicate = builder.binary_expr(name, BinaryOp::RegexMatch, pattern);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_function_id(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let a = builder.ident("a");
    let call = builder.function("id", vec![a]);
    let threshold = builder.literal(LiteralValue::Int64(0));
    let predicate = builder.binary_expr(call, BinaryOp::Gte, threshold);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_unary_neg(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let negated = builder.unary_expr(voyager_ogm::ast::UnaryOp::Neg, age);
    let bound = builder.literal(LiteralValue::Int64(-50));
    let predicate = builder.binary_expr(negated, BinaryOp::Gt, bound);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_case(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let thirty = builder.literal(LiteralValue::Int64(30));
    let when = builder.binary_expr(age, BinaryOp::Gt, thirty);
    let then = builder.literal(LiteralValue::Bool(true));
    let otherwise = builder.literal(LiteralValue::Bool(false));
    let case = builder.case_when(None, vec![(when, then)], Some(otherwise));
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(case)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_list_comprehension(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let source = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(1),
        LiteralValue::Int64(2),
    ]));
    let item = builder.ident("x");
    let comprehension = builder.list_comprehension("x", source, None, Some(item));
    let expected = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(1),
        LiteralValue::Int64(2),
    ]));
    let predicate = builder.binary_expr(comprehension, BinaryOp::Eq, expected);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_map_projection(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let a = builder.ident("a");
    let projection = builder.map_projection(
        a,
        vec![voyager_ogm::ast::MapProjectionElement::Property(
            "name".to_string(),
        )],
    );
    let value = builder.literal("Alice");
    let expected = builder.map_literal(vec![("name".to_string(), value)]);
    let predicate = builder.binary_expr(projection, BinaryOp::Eq, expected);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_exists_subquery(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("q"), vec![LABEL]);
    });
    let exists = builder.exists_subquery(body);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(exists)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_count_subquery(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let body = builder.subquery(|sub| {
        sub.match_node(Some("q"), vec![LABEL]);
    });
    let count = builder.count_subquery(body);
    let zero = builder.literal(LiteralValue::Int64(0));
    let predicate = builder.binary_expr(count, BinaryOp::Gt, zero);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_collect_subquery(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = QueryBuilder::new();
    body.match_node(Some("q"), vec![LABEL]);
    body.r#return().field("q", "name", None::<&str>);
    let collect = builder.collect_subquery(body);
    let expected = builder.literal(LiteralValue::List(Vec::new()));
    let predicate = builder.binary_expr(collect, BinaryOp::Eq, expected);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_pattern_comprehension(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let path = builder.subquery(|sub| {
        sub.node_var("a")
            .to_types(vec![REL])
            .node(Some("q"), vec![LABEL]);
    });
    let projection = builder.prop("q", "name");
    let comprehension = builder.pattern_comprehension(path, None, projection);
    let expected = builder.literal(LiteralValue::List(Vec::new()));
    let predicate = builder.binary_expr(comprehension, BinaryOp::Eq, expected);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_in_variable_list(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let city = builder.prop("a", "city");
    let list = builder.list_literal(vec![city]);
    let predicate = builder.binary_expr(name, BinaryOp::In, list);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_not_in(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let list = builder.literal(LiteralValue::List(vec![LiteralValue::String(
        "Bob".to_string(),
    )]));
    let predicate = builder.binary_expr(name, BinaryOp::NotIn, list);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_label_predicate(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let label = builder.label_predicate("a", vec![LABEL.to_string()]);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_ends_with(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let suffix = builder.literal("b");
    let predicate = builder.binary_expr(name, BinaryOp::EndsWith, suffix);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_xor(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let thirty = builder.literal(LiteralValue::Int64(30));
    let left = builder.binary_expr(age, BinaryOp::Gt, thirty);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let right = builder.binary_expr(age, BinaryOp::Lt, twenty);
    let predicate = builder.binary_expr(left, BinaryOp::Xor, right);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_self_alias(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    builder
        .r#with()
        .field("a", "", Some("a"))
        .where_gt("a", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_neq_name(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let z = builder.literal("Z");
    let predicate = builder.binary_expr(name, BinaryOp::Neq, z);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_age_lt(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let limit = builder.literal(LiteralValue::Int64(35));
    let predicate = builder.binary_expr(age, BinaryOp::Lt, limit);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_age_lte(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let limit = builder.literal(LiteralValue::Int64(30));
    let predicate = builder.binary_expr(age, BinaryOp::Lte, limit);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_age_gt(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let limit = builder.literal(LiteralValue::Int64(30));
    let predicate = builder.binary_expr(age, BinaryOp::Gt, limit);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_rel_type_predicate(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let label = builder.label_predicate("r", vec![REL.to_string()]);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("r", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_relationship_property(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let weight = builder.prop("r", "weight");
    let minimum = builder.literal(LiteralValue::Int64(5));
    let predicate = builder.binary_expr(weight, BinaryOp::Gte, minimum);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("r", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn live_union_branch_literal(alias: &str, value: i64) -> QueryBuilder {
    let mut branch = QueryBuilder::new();
    let literal = branch.literal(LiteralValue::Int64(value));
    branch.r#return().select_expr(literal, Some(alias));
    branch
}

fn live_union_branch_node(alias: &str) -> QueryBuilder {
    let mut branch = QueryBuilder::new();
    branch.match_node(Some("q"), vec![LABEL]);
    let variable = branch.ident("q");
    branch.r#return().select_expr(variable, Some(alias));
    branch
}

fn build_extra_call_union_scalar_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = live_union_branch_literal("x", 1);
    body.union(live_union_branch_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_union_all_scalar_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = live_union_branch_literal("x", 1);
    body.union_all(live_union_branch_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_union_scalar_label_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = live_union_branch_literal("x", 1);
    body.union(live_union_branch_literal("x", 2));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    let label = builder.label_predicate("x", vec![LABEL.to_string()]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_union_node_property_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = live_union_branch_node("x");
    body.union(live_union_branch_node("x"));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_union_node_label_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = live_union_branch_node("x");
    body.union(live_union_branch_node("x"));
    builder.call_subquery(body, Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    let label = builder.label_predicate("x", vec![LABEL.to_string()]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_expr(label)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_plain_return_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    builder.call_subquery(live_union_branch_literal("x", 1), Vec::new());
    builder.match_node(Some("x"), vec![LABEL]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_procedure_yield_reuse(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS x".to_string()]);
    builder.match_node(Some("x"), vec![LABEL]);
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .where_gt("x", "age", LiteralValue::Int64(30))
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_extra_call_subquery_body(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = QueryBuilder::new();
    body.match_node(Some("b"), vec![LABEL])
        .r#with()
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(30))
        .r#return()
        .field("b", "name", Some("bn"));
    builder.call_subquery(body, Vec::new());
    builder
        .r#return()
        .field("a", "name", Some("an"))
        .field("bn", "", Some("bn"));
}

fn build_extra_call_subquery_import(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = QueryBuilder::new();
    body.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(30))
        .r#return()
        .field("b", "name", Some("bn"));
    builder.call_subquery(body, vec!["a".to_string()]);
    builder
        .r#return()
        .field("a", "name", Some("an"))
        .field("bn", "", Some("bn"));
}

fn build_extra_call_in_transactions(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let mut body = QueryBuilder::new();
    body.match_node(Some("b"), vec![LABEL])
        .r#with()
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(30))
        .r#return()
        .field("b", "name", Some("bn"));
    builder.call_subquery_in_transactions(body, Vec::new(), Some(1));
    builder
        .r#return()
        .field("a", "name", Some("an"))
        .field("bn", "", Some("bn"));
}

fn build_extra_union_branches(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let minimum = builder.literal(LiteralValue::Int64(30));
    let predicate = builder.binary_expr(age, BinaryOp::Gt, minimum);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("n"));
    let mut other = QueryBuilder::new();
    other.match_node(Some("b"), vec![LABEL]);
    let age = other.prop("b", "age");
    let maximum = other.literal(LiteralValue::Int64(30));
    let predicate = other.binary_expr(age, BinaryOp::Lt, maximum);
    other
        .r#with()
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("b", "name", Some("n"));
    builder.union(other);
}

fn build_extra_reversed_comparison(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let minimum = builder.literal(LiteralValue::Int64(25));
    let predicate = builder.binary_expr(minimum, BinaryOp::Lt, age);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_reversed_eq(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let predicate = builder.binary_expr(twenty, BinaryOp::Eq, age);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_reversed_gt(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let maximum = builder.literal(LiteralValue::Int64(40));
    let predicate = builder.binary_expr(maximum, BinaryOp::Gt, age);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_in_list_ints(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let age = builder.prop("a", "age");
    let values = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(20),
        LiteralValue::Int64(30),
    ]));
    let predicate = builder.binary_expr(age, BinaryOp::In, values);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_in_list_mixed(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let name = builder.prop("a", "name");
    let values = builder.literal(LiteralValue::List(vec![
        LiteralValue::String("Alice".to_string()),
        LiteralValue::Int64(30),
    ]));
    let predicate = builder.binary_expr(name, BinaryOp::In, values);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_extra_float_comparison(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let score = builder.prop("a", "score");
    let minimum = builder.literal(LiteralValue::Float64(30.5));
    let predicate = builder.binary_expr(score, BinaryOp::Gte, minimum);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"));
}

fn build_review_target_existing_where_erroring(builder: &mut QueryBuilder) {
    builder.match_node(Some("p"), vec![LABEL]);
    let age = builder.prop("p", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
    let one = builder.literal(LiteralValue::Int64(1));
    let division = builder.math_expr(one, BinaryOp::Div, denominator);
    let zero = builder.literal(LiteralValue::Int64(0));
    let existing = builder.binary_expr(division, BinaryOp::Gt, zero);
    builder
        .where_expr(existing)
        .r#with()
        .field("p", "", None::<&str>)
        .where_gt("p", "age", LiteralValue::Int64(30))
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_unwind_property(builder: &mut QueryBuilder) {
    builder.unwind_param("vals", "x").r#match().node_with_props(
        Some("p"),
        vec![LABEL],
        vec![("age", LiteralValue::Int64(100))],
    );
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .field("p", "", None::<&str>)
        .where_gt("x", "foo", LiteralValue::Int64(0))
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_unwind_label(builder: &mut QueryBuilder) {
    builder.unwind_param("vals", "x").r#match().node_with_props(
        Some("p"),
        vec![LABEL],
        vec![("age", LiteralValue::Int64(100))],
    );
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .field("p", "", None::<&str>);
    let label = builder.label_predicate("x", vec![LABEL.to_string()]);
    builder
        .where_expr(label)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_path_property(builder: &mut QueryBuilder) {
    builder.path_variable("pv");
    builder
        .node_with_props(
            Some("p"),
            vec![LABEL],
            vec![("age", LiteralValue::Int64(100))],
        )
        .to(vec![REL], Some("r"))
        .node(Some("q"), vec![LABEL]);
    builder
        .r#with()
        .field("pv", "", None::<&str>)
        .field("p", "", None::<&str>)
        .where_gt("pv", "age", LiteralValue::Int64(0))
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_path_label(builder: &mut QueryBuilder) {
    builder.path_variable("pv");
    builder
        .node_with_props(
            Some("p"),
            vec![LABEL],
            vec![("age", LiteralValue::Int64(100))],
        )
        .to(vec![REL], Some("r"))
        .node(Some("q"), vec![LABEL]);
    builder
        .r#with()
        .field("pv", "", None::<&str>)
        .field("p", "", None::<&str>);
    let label = builder.label_predicate("pv", vec![LABEL.to_string()]);
    builder
        .where_expr(label)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_in_param(builder: &mut QueryBuilder) {
    builder.r#match().node_with_props(
        Some("p"),
        vec![LABEL],
        vec![("age", LiteralValue::Int64(100))],
    );
    let name = builder.prop("p", "name");
    let names = builder.param("names");
    let predicate = builder.binary_expr(name, BinaryOp::In, names);
    builder
        .r#with()
        .field("p", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_bare_param(builder: &mut QueryBuilder) {
    builder.r#match().node_with_props(
        Some("p"),
        vec![LABEL],
        vec![("age", LiteralValue::Int64(100))],
    );
    let flag = builder.param("flag");
    builder
        .r#with()
        .field("p", "", None::<&str>)
        .where_expr(flag)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_nonbool_and(builder: &mut QueryBuilder) {
    builder.r#match().node_with_props(
        Some("p"),
        vec![LABEL],
        vec![("age", LiteralValue::Int64(100))],
    );
    let age = builder.prop("p", "age");
    let flag = builder.param("flag");
    let predicate = builder.binary_expr(age, BinaryOp::And, flag);
    builder
        .r#with()
        .field("p", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_unwind_prop(builder: &mut QueryBuilder) {
    builder.unwind_param("vals", "x");
    builder
        .r#match()
        .match_node(Some("p"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .field("p", "", None::<&str>)
        .where_gt("x", "foo", LiteralValue::Int64(0))
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_unwind_label(builder: &mut QueryBuilder) {
    builder.unwind_param("vals", "x");
    builder
        .r#match()
        .match_node(Some("p"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    builder
        .r#with()
        .field("x", "", None::<&str>)
        .field("p", "", None::<&str>);
    let label = builder.label_predicate("x", vec![LABEL.to_string()]);
    builder
        .where_expr(label)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_path_prop(builder: &mut QueryBuilder) {
    builder.path_variable("pv");
    builder
        .match_node(Some("p"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("q"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    builder
        .r#with()
        .field("pv", "", None::<&str>)
        .field("p", "", None::<&str>)
        .where_gt("pv", "age", LiteralValue::Int64(0))
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_path_label(builder: &mut QueryBuilder) {
    builder.path_variable("pv");
    builder
        .match_node(Some("p"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("q"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    builder
        .r#with()
        .field("pv", "", None::<&str>)
        .field("p", "", None::<&str>);
    let label = builder.label_predicate("pv", vec![LABEL.to_string()]);
    builder
        .where_expr(label)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_in_param(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("p"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    let name = builder.prop("p", "name");
    let names = builder.param("names");
    let predicate = builder.binary_expr(name, BinaryOp::In, names);
    builder
        .r#with()
        .field("p", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_review_guarded_nonbool_and(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("p"), vec![LABEL])
        .where_gt("p", "age", LiteralValue::Int64(100));
    let age = builder.prop("p", "age");
    let flag = builder.param("flag");
    let predicate = builder.binary_expr(age, BinaryOp::And, flag);
    builder
        .r#with()
        .field("p", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("p", "name", Some("name"));
}

fn build_extra_optional_after_with(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .optional_match()
        .node(Some("b"), Vec::<String>::new())
        .to(vec![REL], Some("r2"))
        .node(Some("c"), vec![LABEL])
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_optional_before_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .optional_match()
        .node(Some("a"), Vec::<String>::new())
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_optional_before_match_c(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .optional_match()
        .node(Some("a"), Vec::<String>::new())
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("c", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_optional_before_match_a(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .optional_match()
        .node(Some("a"), Vec::<String>::new())
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("a", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_optional_before_with_boundary(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .optional_match()
        .node(Some("a"), Vec::<String>::new())
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .r#match()
        .match_node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("c", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("c", "name", Some("cn"));
}

fn build_extra_optional_after_match_before_with(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .optional_match()
        .node(Some("b"), Vec::<String>::new())
        .to(vec![REL], Some("r2"))
        .node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("a", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_let_deterministic(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let one = builder.literal(LiteralValue::Int64(1));
    let expression = builder.math_expr(age, BinaryOp::Add, one);
    builder
        .let_("x", expression)
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("x", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("x", "", Some("x"));
}

fn build_extra_filter_deterministic(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let age = builder.prop("b", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let predicate = builder.binary_expr(age, BinaryOp::Gt, twenty);
    builder
        .filter_(predicate)
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_extra_multiple_match_second(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("b"), Vec::<String>::new())
        .to(vec![REL], Some("r2"))
        .node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_multiple_match_first(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("b"), Vec::<String>::new())
        .to(vec![REL], Some("r2"))
        .node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("a", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_extra_multiple_match_cartesian(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .r#match()
        .match_node(Some("c"), vec![LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("c", "age", LiteralValue::Int64(25))
        .r#return()
        .field("a", "name", Some("an"))
        .field("c", "name", Some("cn"));
}

fn build_extra_multiple_match_or(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("b"), Vec::<String>::new())
        .to(vec![REL], Some("r2"))
        .node(Some("c"), vec![LABEL]);
    let a_age = builder.prop("a", "age");
    let thirty = builder.literal(LiteralValue::Int64(30));
    let left = builder.binary_expr(a_age, BinaryOp::Gt, thirty);
    let c_age = builder.prop("c", "age");
    let thirty_five = builder.literal(LiteralValue::Int64(35));
    let right = builder.binary_expr(c_age, BinaryOp::Gt, thirty_five);
    let predicate = builder.binary_expr(left, BinaryOp::Or, right);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_reviewer_optional_before_match(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![REVIEW_LABEL])
        .optional_match()
        .node(Some("a"), Vec::<String>::new())
        .to(vec![REVIEW_REL], Some("r"))
        .node(Some("b"), vec![REVIEW_LABEL])
        .r#match()
        .match_node(Some("c"), vec![REVIEW_LABEL])
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .field("c", "", None::<&str>)
        .where_gt("b", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_reviewer_let_division(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LET_LABEL]);
    let age = builder.prop("a", "age");
    let twenty = builder.literal(LiteralValue::Int64(20));
    let denominator = builder.math_expr(age, BinaryOp::Sub, twenty);
    let one = builder.literal(LiteralValue::Int64(1));
    let expression = builder.math_expr(one, BinaryOp::Div, denominator);
    builder
        .let_("x", expression)
        .r#with()
        .field("a", "", None::<&str>)
        .field("x", "", None::<&str>)
        .where_gt("a", "age", LiteralValue::Int64(30))
        .r#return()
        .field("a", "name", Some("an"))
        .field("x", "", Some("x"));
}

fn build_timing_query(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![TIMING_LABEL])
        .to(vec![TIMING_REL], Some("r"))
        .node(Some("b"), vec![TIMING_LABEL]);
    let age = builder.prop("b", "age");
    let threshold = builder.literal(LiteralValue::Int64(TIMING_THRESHOLD));
    let predicate = builder.binary_expr(age, BinaryOp::Gt, threshold);
    builder
        .r#with()
        .field("a", "", None::<&str>)
        .field("b", "", None::<&str>)
        .where_expr(predicate)
        .r#return()
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn shape_specs() -> Vec<ShapeSpec> {
    let mut specs = Vec::new();
    let patterns = [
        (PatternKind::Single, "single"),
        (PatternKind::Hop, "hop"),
        (PatternKind::TwoHop, "twohop"),
    ];
    let withs = [
        (WithKind::Explicit, "explicit"),
        (WithKind::Wildcard, "wildcard"),
        (WithKind::WildcardExtra, "wildcard_extra"),
    ];
    let predicates = [
        (PredicateKind::Eq, "eq"),
        (PredicateKind::RangeAnd, "range_and"),
        (PredicateKind::Or, "or"),
        (PredicateKind::Arithmetic, "arith"),
    ];
    for (pattern, pattern_name) in patterns {
        for (with, with_name) in withs {
            for (predicate, predicate_name) in predicates {
                specs.push(ShapeSpec {
                    name: format!("{pattern_name}_{with_name}_{predicate_name}"),
                    build: ShapeBuild::Generated {
                        pattern,
                        with,
                        predicate,
                    },
                    runtime_parameters: no_runtime_parameters,
                });
            }
        }
    }
    let extras: &[(&str, ShapeBuilder)] = &[
        ("extra_tolower", build_extra_tolower),
        ("extra_starts_with", build_extra_starts_with),
        ("extra_contains", build_extra_contains),
        ("extra_in_list", build_extra_in_list),
        ("extra_is_null", build_extra_is_null),
        ("extra_coalesce", build_extra_coalesce),
        ("extra_not", build_extra_not),
        ("extra_distinct", build_extra_distinct),
        ("extra_order_limit", build_extra_order_limit),
        ("extra_renamed", build_extra_renamed),
        ("extra_optional", build_extra_optional),
        ("extra_optional_after_with", build_extra_optional_after_with),
        (
            "extra_optional_before_match",
            build_extra_optional_before_match,
        ),
        (
            "extra_optional_before_match_c",
            build_extra_optional_before_match_c,
        ),
        (
            "extra_optional_before_match_a",
            build_extra_optional_before_match_a,
        ),
        (
            "extra_optional_before_with_boundary",
            build_extra_optional_before_with_boundary,
        ),
        (
            "extra_optional_after_match_before_with",
            build_extra_optional_after_match_before_with,
        ),
        ("extra_let_deterministic", build_extra_let_deterministic),
        (
            "extra_filter_deterministic",
            build_extra_filter_deterministic,
        ),
        (
            "extra_multiple_match_second",
            build_extra_multiple_match_second,
        ),
        (
            "extra_multiple_match_first",
            build_extra_multiple_match_first,
        ),
        (
            "extra_multiple_match_cartesian",
            build_extra_multiple_match_cartesian,
        ),
        ("extra_multiple_match_or", build_extra_multiple_match_or),
        ("extra_multi_conjunct", build_extra_multi_conjunct),
        (
            "reviewer_computed_erroring_projection",
            build_reviewer_computed_erroring_projection,
        ),
        (
            "reviewer_partial_conjuncts_erroring_remaining",
            build_reviewer_partial_conjuncts_erroring_remaining,
        ),
        (
            "extra_target_where_erroring_push",
            build_extra_target_where_erroring_push,
        ),
        ("extra_computed_projection", build_extra_computed_projection),
        ("extra_renamed_variable", build_extra_renamed_variable),
        ("extra_partial_conjunct", build_extra_partial_conjunct),
        ("extra_mod_arithmetic", build_extra_mod_arithmetic),
        ("extra_concat", build_extra_concat),
        ("extra_regex", build_extra_regex),
        ("extra_function_id", build_extra_function_id),
        ("extra_unary_neg", build_extra_unary_neg),
        ("extra_case", build_extra_case),
        ("extra_list_comprehension", build_extra_list_comprehension),
        ("extra_map_projection", build_extra_map_projection),
        ("extra_exists_subquery", build_extra_exists_subquery),
        ("extra_count_subquery", build_extra_count_subquery),
        ("extra_collect_subquery", build_extra_collect_subquery),
        (
            "extra_pattern_comprehension",
            build_extra_pattern_comprehension,
        ),
        ("extra_in_variable_list", build_extra_in_variable_list),
        ("extra_not_in", build_extra_not_in),
        ("extra_label_predicate", build_extra_label_predicate),
        ("extra_ends_with", build_extra_ends_with),
        ("extra_xor", build_extra_xor),
        ("extra_self_alias", build_extra_self_alias),
        ("extra_neq_name", build_extra_neq_name),
        ("extra_rel_type_predicate", build_extra_rel_type_predicate),
        (
            "extra_relationship_property",
            build_extra_relationship_property,
        ),
        (
            "extra_call_union_scalar_reuse",
            build_extra_call_union_scalar_reuse,
        ),
        (
            "extra_call_union_all_scalar_reuse",
            build_extra_call_union_all_scalar_reuse,
        ),
        (
            "extra_call_union_scalar_label_reuse",
            build_extra_call_union_scalar_label_reuse,
        ),
        (
            "extra_call_union_node_property_reuse",
            build_extra_call_union_node_property_reuse,
        ),
        (
            "extra_call_union_node_label_reuse",
            build_extra_call_union_node_label_reuse,
        ),
        (
            "extra_call_plain_return_reuse",
            build_extra_call_plain_return_reuse,
        ),
        (
            "extra_call_procedure_yield_reuse",
            build_extra_call_procedure_yield_reuse,
        ),
        ("extra_call_subquery_body", build_extra_call_subquery_body),
        (
            "extra_call_subquery_import",
            build_extra_call_subquery_import,
        ),
        (
            "extra_call_in_transactions",
            build_extra_call_in_transactions,
        ),
        ("extra_union_branches", build_extra_union_branches),
        ("extra_reversed_comparison", build_extra_reversed_comparison),
        ("extra_reversed_eq", build_extra_reversed_eq),
        ("extra_reversed_gt", build_extra_reversed_gt),
        ("extra_in_list_ints", build_extra_in_list_ints),
        ("extra_in_list_mixed", build_extra_in_list_mixed),
        ("extra_float_comparison", build_extra_float_comparison),
        ("extra_age_lt", build_extra_age_lt),
        ("extra_age_lte", build_extra_age_lte),
        ("extra_age_gt", build_extra_age_gt),
    ];
    for (name, build) in extras {
        specs.push(ShapeSpec {
            name: (*name).to_string(),
            build: ShapeBuild::Extra(*build),
            runtime_parameters: no_runtime_parameters,
        });
    }
    let runtime_extras: &[(&str, ShapeBuilder, RuntimeParameters)] = &[
        (
            "review_target_existing_where_erroring",
            build_review_target_existing_where_erroring,
            no_runtime_parameters,
        ),
        (
            "review_unwind_property",
            build_review_unwind_property,
            runtime_vals_one,
        ),
        (
            "review_unwind_label",
            build_review_unwind_label,
            runtime_vals_one,
        ),
        (
            "review_path_property",
            build_review_path_property,
            no_runtime_parameters,
        ),
        (
            "review_path_label",
            build_review_path_label,
            no_runtime_parameters,
        ),
        ("review_in_param", build_review_in_param, runtime_names_five),
        (
            "review_bare_param",
            build_review_bare_param,
            runtime_flag_one,
        ),
        (
            "review_nonbool_and",
            build_review_nonbool_and,
            runtime_flag_true,
        ),
        (
            "review_guarded_unwind_prop",
            build_review_guarded_unwind_prop,
            runtime_vals_one,
        ),
        (
            "review_guarded_unwind_label",
            build_review_guarded_unwind_label,
            runtime_vals_one,
        ),
        (
            "review_guarded_path_prop",
            build_review_guarded_path_prop,
            no_runtime_parameters,
        ),
        (
            "review_guarded_path_label",
            build_review_guarded_path_label,
            no_runtime_parameters,
        ),
        (
            "review_guarded_in_param",
            build_review_guarded_in_param,
            runtime_names_five,
        ),
        (
            "review_guarded_nonbool_and",
            build_review_guarded_nonbool_and,
            runtime_flag_true,
        ),
    ];
    for (name, build, runtime_parameters) in runtime_extras {
        specs.push(ShapeSpec {
            name: (*name).to_string(),
            build: ShapeBuild::Extra(*build),
            runtime_parameters: *runtime_parameters,
        });
    }
    specs
}

fn compile_shape(
    spec: ShapeSpec,
    dialect: Dialect,
    rule_enabled: bool,
) -> Result<(String, Value), String> {
    let ShapeSpec {
        name: _,
        build,
        runtime_parameters,
    } = spec;
    let mut builder = QueryBuilder::new();
    match build {
        ShapeBuild::Generated {
            pattern,
            with,
            predicate,
        } => build_generated(&mut builder, pattern, with, predicate),
        ShapeBuild::Extra(build) => build(&mut builder),
    }
    let options = if rule_enabled {
        CompileOptions::default()
    } else {
        CompileOptions::default().without_rule(OptimizerRule::WithPredicatePushdown)
    };
    compile(builder, dialect, &options)
        .map(|compiled| {
            let mut parameters = parameters_to_json(&compiled.parameters);
            if let (Some(target), Some(extra)) =
                (parameters.as_object_mut(), runtime_parameters().as_object())
            {
                for (key, value) in extra {
                    target.insert(key.clone(), value.clone());
                }
            }
            (compiled.statement, parameters)
        })
        .map_err(|error| error.to_string())
}

fn compile_timing(dialect: Dialect, rule_enabled: bool) -> Result<(String, Value), String> {
    let mut builder = QueryBuilder::new();
    build_timing_query(&mut builder);
    let options = if rule_enabled {
        CompileOptions::default()
    } else {
        CompileOptions::default().without_rule(OptimizerRule::WithPredicatePushdown)
    };
    compile(builder, dialect, &options)
        .map(|compiled| (compiled.statement, parameters_to_json(&compiled.parameters)))
        .map_err(|error| error.to_string())
}

fn sorted_rows(rows: &[Vec<Value>]) -> Vec<String> {
    let mut sorted: Vec<String> = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap_or_default())
        .collect();
    sorted.sort();
    sorted
}

#[derive(Clone, Debug)]
struct Comparison {
    name: String,
    rewritten: bool,
}

fn add_pair(
    queries: &mut Vec<Query>,
    comparisons: &mut Vec<Comparison>,
    name: &str,
    on: (String, Value),
    off: (String, Value),
) {
    let rewritten = on.0 != off.0;
    let on_name = format!("{name}__on");
    let off_name = format!("{name}__off");
    queries.push(Query {
        name: on_name.clone(),
        statement: on.0,
        parameters: on.1,
    });
    queries.push(Query {
        name: off_name,
        statement: off.0,
        parameters: off.1,
    });
    comparisons.push(Comparison {
        name: name.to_string(),
        rewritten,
    });
}

/// Normalizes an engine error to its wrapper type, engine error code and full
/// message, ignoring whitespace and line/column/offset positions so two
/// different engine failures with the same wrapper exception type do not count
/// as matching.
fn error_class(error: &str) -> String {
    let compact = error.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut without_positions = String::new();
    let mut rest = compact.as_str();
    while let Some(start) = rest.find("(line ") {
        without_positions.push_str(&rest[..start]);
        if let Some(end) = rest[start..].find(')') {
            rest = &rest[start + end + 1..];
        } else {
            rest = "";
            break;
        }
    }
    without_positions.push_str(rest);
    without_positions.trim().to_string()
}

fn compare_on_off(
    engine_name: &str,
    results: &HashMap<String, QueryResult>,
    comparisons: &[Comparison],
    changed: usize,
) {
    let mut checked = 0usize;
    let mut errored = 0usize;
    let mut rewritten_checked = 0usize;
    let mut identical_checked = 0usize;
    for comparison in comparisons {
        let name = &comparison.name;
        let on_name = format!("{name}__on");
        let off_name = format!("{name}__off");
        let on = results
            .get(&on_name)
            .unwrap_or_else(|| panic!("{engine_name} {name}: missing result for {on_name}"));
        let off = results
            .get(&off_name)
            .unwrap_or_else(|| panic!("{engine_name} {name}: missing result for {off_name}"));
        if comparison.rewritten {
            rewritten_checked += 1;
        } else {
            identical_checked += 1;
        }
        if comparison.rewritten && (on.error.is_some() || off.error.is_some()) {
            panic!(
                "{engine_name} {name}: rewritten shape must run, but rule-on error={:?} and rule-off error={:?}",
                on.error, off.error
            );
        }
        match (&on.error, &off.error) {
            (Some(on_error), Some(off_error)) => {
                let on_class = error_class(on_error);
                let off_class = error_class(off_error);
                assert_eq!(
                    on_class, off_class,
                    "{engine_name} {name}: both texts errored but with different engine error classes/messages: on={on_error:?} off={off_error:?}"
                );
                errored += 1;
            }
            (Some(on_error), None) => {
                panic!("{engine_name} {name}: rule-on errored but rule-off succeeded: {on_error}")
            }
            (None, Some(off_error)) => {
                panic!("{engine_name} {name}: rule-off errored but rule-on succeeded: {off_error}")
            }
            (None, None) => assert_eq!(
                sorted_rows(&on.rows),
                sorted_rows(&off.rows),
                "{engine_name} {name}: rule-on rows differ from rule-off rows"
            ),
        }
        checked += 1;
    }
    assert!(
        checked >= 60,
        "{engine_name}: expected at least 60 compared shapes, got {checked}"
    );
    assert!(
        changed >= 30,
        "{engine_name}: expected at least 30 rewritten shapes, got {changed}"
    );
    assert_eq!(
        rewritten_checked, changed,
        "{engine_name}: rewritten count must match the compiled on/off texts"
    );
    println!(
        "[SHAPES] {engine_name}: {checked} shapes compared ({rewritten_checked} rewritten, {identical_checked} text-identical), {errored} text-identical shapes rejected by both with matching engine error class/message"
    );
}

fn big_fixture() -> String {
    let mut fixture = String::from("CREATE ");
    let nodes = TIMING_NODES;
    for index in 0..nodes {
        if index > 0 {
            fixture.push_str(", ");
        }
        fixture.push_str(&format!(
            "(v{index}:{TIMING_LABEL} {{name: 'N{index}', age: {}}})",
            index % nodes
        ));
    }
    for index in 0..nodes {
        for step in 0..4usize {
            let target = (index * 7 + step * 17 + 3) % nodes;
            fixture.push_str(&format!(", (v{index})-[:{TIMING_REL}]->(v{target})"));
        }
    }
    fixture
}

fn eq_engine_queries(dialect: Dialect) -> (Vec<Query>, Vec<Comparison>, usize, Vec<String>) {
    let specs = shape_specs();
    assert!(
        specs.len() >= 60,
        "shape set must contain at least 60 shapes"
    );
    let mut queries = Vec::new();
    let mut comparisons = Vec::new();
    let mut changed = 0usize;
    let mut compile_rejected = Vec::new();
    for spec in &specs {
        let on_result = compile_shape(spec.clone(), dialect.clone(), true);
        let off_result = compile_shape(spec.clone(), dialect.clone(), false);
        let (on, off) = match (on_result, off_result) {
            (Ok(on), Ok(off)) => (on, off),
            (Err(on_error), Err(off_error)) if on_error == off_error => {
                compile_rejected.push(spec.name.clone());
                continue;
            }
            (Err(on_error), _) => panic!("{} compile on failed: {on_error}", spec.name),
            (_, Err(off_error)) => panic!("{} compile off failed: {off_error}", spec.name),
        };
        if on.0 != off.0 {
            changed += 1;
        }
        add_pair(&mut queries, &mut comparisons, &spec.name, on, off);
    }
    (queries, comparisons, changed, compile_rejected)
}

fn median(values: &[f64]) -> f64 {
    let mut sorted = values.to_vec();
    sorted.sort_by(|left, right| left.partial_cmp(right).unwrap_or(std::cmp::Ordering::Equal));
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[sorted.len() / 2]
}

struct EngineCase<'a> {
    name: &'a str,
    engine: &'a str,
    port: u16,
    probe_port: Option<u16>,
    auth: Option<(&'a str, &'a str)>,
    graph: &'a str,
    dialect: Dialect,
    setup: &'a [String],
    cleanup: &'a [String],
}

fn should_skip(case: &EngineCase<'_>) -> bool {
    case.probe_port
        .is_some_and(|port| skip_or_fail(case.name, port))
}

fn run_equivalence_for_engine(case: EngineCase<'_>) {
    if should_skip(&case) {
        return;
    }
    let EngineCase {
        name,
        engine,
        port,
        auth,
        graph,
        dialect,
        setup,
        cleanup,
        ..
    } = case;
    let (queries, comparisons, changed, compile_rejected) = eq_engine_queries(dialect);
    let results = execute_suite(SuiteRequest {
        name,
        engine,
        port,
        auth,
        graph,
        setup,
        cleanup,
        queries: &queries,
    });
    if results.is_empty() {
        return;
    }
    if !compile_rejected.is_empty() {
        println!(
            "[COMPILE] {name}: {} shapes rejected identically by both rule-on and rule-off compile: {}",
            compile_rejected.len(),
            compile_rejected.join(", ")
        );
    }
    compare_on_off(name, &results, &comparisons, changed);
}

fn run_timing_for_engine(case: EngineCase<'_>, repetitions: usize) {
    if should_skip(&case) {
        return;
    }
    let EngineCase {
        name,
        engine,
        port,
        graph,
        dialect,
        setup,
        cleanup,
        ..
    } = case;
    let on = compile_timing(dialect.clone(), true).expect("timing rule-on compile");
    let off = compile_timing(dialect, false).expect("timing rule-off compile");
    assert_ne!(
        on.0, off.0,
        "{name}: timing query must be rewritten by the rule"
    );
    let mut queries = Vec::new();
    for index in 0..repetitions {
        queries.push(Query {
            name: format!("timing_on_{index}"),
            statement: on.0.clone(),
            parameters: on.1.clone(),
        });
        queries.push(Query {
            name: format!("timing_off_{index}"),
            statement: off.0.clone(),
            parameters: off.1.clone(),
        });
    }
    let results = execute_suite(SuiteRequest {
        name: &format!("{name} timing"),
        engine,
        port,
        auth: None,
        graph,
        setup,
        cleanup,
        queries: &queries,
    });
    if results.is_empty() {
        return;
    }
    let mut on_times = Vec::new();
    let mut off_times = Vec::new();
    for index in 0..repetitions {
        let on_result = &results[&format!("timing_on_{index}")];
        let off_result = &results[&format!("timing_off_{index}")];
        if let Some(error) = &on_result.error {
            panic!("{name}: timing rule-on query failed: {error}");
        }
        if let Some(error) = &off_result.error {
            panic!("{name}: timing rule-off query failed: {error}");
        }
        assert_eq!(
            sorted_rows(&on_result.rows),
            sorted_rows(&off_result.rows),
            "{name}: timing query rows differ between rule on and off"
        );
        on_times.push(on_result.elapsed);
        off_times.push(off_result.elapsed);
    }
    let on_median = median(&on_times);
    let off_median = median(&off_times);
    println!(
        "[TIMING] {name}: rule-on median {on_median:.4}s, rule-off median {off_median:.4}s, speedup {:.2}x",
        off_median / on_median.max(1e-9)
    );
}

#[test]
fn live_rule_on_off_result_equivalence_and_timings() {
    let eq_fixture = EQ_FIXTURE.to_string();
    let eq_cleanup = EQ_CLEANUP.to_string();
    let age_setup = vec![
        format!("SELECT * FROM ag_catalog.create_graph('{AGE_GRAPH}')"),
        format!("SELECT * FROM cypher('{AGE_GRAPH}', $$ {EQ_FIXTURE} $$) AS (result agtype)"),
    ];
    let age_cleanup = vec![format!(
        "SELECT * FROM ag_catalog.drop_graph('{AGE_GRAPH}', true)"
    )];
    let bolt_setup = vec![eq_fixture.clone()];
    let bolt_cleanup = vec![eq_cleanup.clone()];
    let no_cleanup: [String; 0] = [];

    run_equivalence_for_engine(EngineCase {
        name: "Neo4j 5.26",
        engine: "bolt",
        port: NEO4J_PORT,
        probe_port: Some(NEO4J_PORT),
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        dialect: Dialect::Cypher,
        setup: &bolt_setup,
        cleanup: &bolt_cleanup,
    });
    run_equivalence_for_engine(EngineCase {
        name: "Neo4j 2026.04",
        engine: "bolt",
        port: NEO4J_2026_PORT,
        probe_port: Some(NEO4J_2026_PORT),
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        dialect: Dialect::Cypher25,
        setup: &bolt_setup,
        cleanup: &bolt_cleanup,
    });
    run_equivalence_for_engine(EngineCase {
        name: "Memgraph",
        engine: "bolt",
        port: MEMGRAPH_PORT,
        probe_port: Some(MEMGRAPH_PORT),
        auth: None,
        graph: "",
        dialect: Dialect::Cypher,
        setup: &bolt_setup,
        cleanup: &bolt_cleanup,
    });
    run_equivalence_for_engine(EngineCase {
        name: "FalkorDB",
        engine: "falkordb",
        port: FALKORDB_PORT,
        probe_port: Some(FALKORDB_PORT),
        auth: None,
        graph: FALKORDB_GRAPH,
        dialect: Dialect::FalkorDb,
        setup: &bolt_setup,
        cleanup: &bolt_cleanup,
    });
    run_equivalence_for_engine(EngineCase {
        name: "Apache AGE",
        engine: "age",
        port: AGE_PORT,
        probe_port: Some(AGE_PORT),
        auth: Some(("postgres", "voyagerpass123")),
        graph: AGE_GRAPH,
        dialect: Dialect::age(AGE_GRAPH),
        setup: &age_setup,
        cleanup: &age_cleanup,
    });
    run_equivalence_for_engine(EngineCase {
        name: "Relate",
        engine: "relate",
        port: 0,
        probe_port: None,
        auth: None,
        graph: "",
        dialect: Dialect::Cypher,
        setup: &bolt_setup,
        cleanup: &no_cleanup,
    });

    let big = big_fixture();
    let big_cleanup = TIMING_CLEANUP.to_string();
    let falkor_setup = vec![big.clone()];
    let falkor_cleanup = vec![big_cleanup];
    run_timing_for_engine(
        EngineCase {
            name: "FalkorDB",
            engine: "falkordb",
            port: FALKORDB_PORT,
            probe_port: Some(FALKORDB_PORT),
            auth: None,
            graph: TIMING_FALKORDB_GRAPH,
            dialect: Dialect::FalkorDb,
            setup: &falkor_setup,
            cleanup: &falkor_cleanup,
        },
        5,
    );
    let relate_setup = vec![big];
    run_timing_for_engine(
        EngineCase {
            name: "Relate",
            engine: "relate",
            port: 0,
            probe_port: None,
            auth: None,
            graph: "",
            dialect: Dialect::Cypher,
            setup: &relate_setup,
            cleanup: &no_cleanup,
        },
        5,
    );
}

#[test]
fn live_label_predicate_pushes_only_node_bindings() {
    let setup = vec![EQ_FIXTURE.to_string()];
    let cleanup = vec![EQ_CLEANUP.to_string()];
    let cases = [
        ("Memgraph", "bolt", MEMGRAPH_PORT, Dialect::Cypher, ""),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            Dialect::FalkorDb,
            FALKORDB_GRAPH,
        ),
    ];
    for (name, engine, port, dialect, graph) in cases {
        if skip_or_fail(name, port) {
            continue;
        }
        let node_spec = ShapeSpec {
            name: "live_node_label".to_string(),
            build: ShapeBuild::Extra(build_extra_label_predicate),
            runtime_parameters: no_runtime_parameters,
        };
        let rel_spec = ShapeSpec {
            name: "live_rel_label".to_string(),
            build: ShapeBuild::Extra(build_extra_rel_type_predicate),
            runtime_parameters: no_runtime_parameters,
        };
        let node_on = compile_shape(node_spec.clone(), dialect.clone(), true)
            .unwrap_or_else(|error| panic!("{name}: node label rule-on compile failed: {error}"));
        let node_off = compile_shape(node_spec, dialect.clone(), false)
            .unwrap_or_else(|error| panic!("{name}: node label rule-off compile failed: {error}"));
        assert_ne!(
            node_on.0, node_off.0,
            "{name}: a node label predicate must be pushed into the preceding MATCH"
        );
        let rel_on =
            compile_shape(rel_spec.clone(), dialect.clone(), true).unwrap_or_else(|error| {
                panic!("{name}: relationship label rule-on compile failed: {error}")
            });
        let rel_off = compile_shape(rel_spec, dialect, false).unwrap_or_else(|error| {
            panic!("{name}: relationship label rule-off compile failed: {error}")
        });
        assert_eq!(
            rel_on.0, rel_off.0,
            "{name}: a relationship label predicate must stay on the WITH"
        );
        let queries = vec![
            Query {
                name: "node_on".to_string(),
                statement: node_on.0,
                parameters: node_on.1,
            },
            Query {
                name: "node_off".to_string(),
                statement: node_off.0,
                parameters: node_off.1,
            },
            Query {
                name: "rel_on".to_string(),
                statement: rel_on.0,
                parameters: rel_on.1,
            },
            Query {
                name: "rel_off".to_string(),
                statement: rel_off.0,
                parameters: rel_off.1,
            },
        ];
        let results = execute_suite(SuiteRequest {
            name,
            engine,
            port,
            auth: None,
            graph,
            setup: &setup,
            cleanup: &cleanup,
            queries: &queries,
        });
        if results.is_empty() {
            continue;
        }
        let node_on_result = &results["node_on"];
        let node_off_result = &results["node_off"];
        assert!(
            node_on_result.error.is_none(),
            "{name}: rewritten node label predicate errored: {:?}",
            node_on_result.error
        );
        assert_eq!(
            sorted_rows(&node_on_result.rows),
            sorted_rows(&node_off_result.rows),
            "{name}: node label predicate rows differ between rule on and off"
        );
        let rel_on_result = &results["rel_on"];
        let rel_off_result = &results["rel_off"];
        let rel_on_error = rel_on_result.error.as_deref().unwrap_or_else(|| {
            panic!(
                "{name}: relationship label predicate unexpectedly ran with rows {:?}",
                rel_on_result.rows
            )
        });
        let rel_off_error = rel_off_result.error.as_deref().unwrap_or_else(|| {
            panic!(
                "{name}: relationship label predicate unexpectedly ran with rows {:?}",
                rel_off_result.rows
            )
        });
        assert_eq!(
            error_class(rel_on_error),
            error_class(rel_off_error),
            "{name}: relationship label predicate ON/OFF errors differ"
        );
    }
}

#[test]
fn live_reviewer_optional_before_match_regression() {
    let setup = vec![REVIEW_FIXTURE.to_string()];
    let cleanup = vec![REVIEW_CLEANUP.to_string()];
    let no_cleanup: [String; 0] = [];
    let cases = [
        EngineCase {
            name: "Neo4j 5.26 (optional-before-match)",
            engine: "bolt",
            port: NEO4J_PORT,
            probe_port: Some(NEO4J_PORT),
            auth: Some(("neo4j", "voyagerpass123")),
            graph: "",
            dialect: Dialect::Cypher,
            setup: &setup,
            cleanup: &cleanup,
        },
        EngineCase {
            name: "Neo4j 2026.04 (optional-before-match)",
            engine: "bolt",
            port: NEO4J_2026_PORT,
            probe_port: Some(NEO4J_2026_PORT),
            auth: Some(("neo4j", "voyagerpass123")),
            graph: "",
            dialect: Dialect::Cypher25,
            setup: &setup,
            cleanup: &cleanup,
        },
        EngineCase {
            name: "FalkorDB (optional-before-match)",
            engine: "falkordb",
            port: FALKORDB_PORT,
            probe_port: Some(FALKORDB_PORT),
            auth: None,
            graph: REVIEW_FALKORDB_GRAPH,
            dialect: Dialect::FalkorDb,
            setup: &setup,
            cleanup: &cleanup,
        },
        EngineCase {
            name: "Relate (optional-before-match)",
            engine: "relate",
            port: 0,
            probe_port: None,
            auth: None,
            graph: "",
            dialect: Dialect::Cypher,
            setup: &setup,
            cleanup: &no_cleanup,
        },
    ];
    for case in cases {
        if should_skip(&case) {
            continue;
        }
        let builder = ShapeSpec {
            name: "reviewer_optional_before_match".to_string(),
            build: ShapeBuild::Extra(build_reviewer_optional_before_match),
            runtime_parameters: no_runtime_parameters,
        };
        let on = compile_shape(builder.clone(), case.dialect.clone(), true)
            .expect("reviewer optional-before-match rule-on compile");
        let off = compile_shape(builder, case.dialect.clone(), false)
            .expect("reviewer optional-before-match rule-off compile");
        assert_eq!(
            on.0, off.0,
            "{}: any OPTIONAL MATCH before the WITH must keep the predicate on the WITH",
            case.name
        );
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        add_pair(
            &mut queries,
            &mut comparisons,
            "reviewer_optional_before_match",
            on,
            off,
        );
        let results = execute_suite(SuiteRequest {
            name: case.name,
            engine: case.engine,
            port: case.port,
            auth: case.auth,
            graph: case.graph,
            setup: case.setup,
            cleanup: case.cleanup,
            queries: &queries,
        });
        if results.is_empty() {
            continue;
        }
        for suffix in ["__on", "__off"] {
            let key = format!("reviewer_optional_before_match{suffix}");
            let result = results
                .get(&key)
                .unwrap_or_else(|| panic!("{}: missing result for {key}", case.name));
            if let Some(error) = &result.error {
                panic!("{}: {key} failed: {error}", case.name);
            }
            assert_eq!(
                result.rows.len(),
                8,
                "{}: expected the reviewer's 8 rows for {key}, got {}",
                case.name,
                result.rows.len()
            );
        }
    }
}

#[test]
fn live_reviewer_let_division_by_zero_regression() {
    if skip_or_fail("Neo4j 5.26 (LET division by zero)", NEO4J_PORT) {
        return;
    }
    let setup = vec![LET_FIXTURE.to_string()];
    let cleanup = vec![LET_CLEANUP.to_string()];
    let builder = ShapeSpec {
        name: "reviewer_let_division".to_string(),
        build: ShapeBuild::Extra(build_reviewer_let_division),
        runtime_parameters: no_runtime_parameters,
    };
    let on = compile_shape(builder.clone(), Dialect::Cypher, true)
        .expect("reviewer LET division rule-on compile");
    let off = compile_shape(builder, Dialect::Cypher, false)
        .expect("reviewer LET division rule-off compile");
    assert_eq!(
        on.0, off.0,
        "LET between MATCH and WITH must keep the predicate on the WITH"
    );
    assert!(
        on.0.contains("WITH a, x WHERE a.age >"),
        "expected the predicate to stay on the WITH, got: {}",
        on.0
    );
    let mut queries = Vec::new();
    let mut comparisons = Vec::new();
    add_pair(
        &mut queries,
        &mut comparisons,
        "reviewer_let_division",
        on,
        off,
    );
    let results = execute_suite(SuiteRequest {
        name: "Neo4j 5.26 (LET division by zero)",
        engine: "bolt",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &setup,
        cleanup: &cleanup,
        queries: &queries,
    });
    if results.is_empty() {
        return;
    }
    for suffix in ["__on", "__off"] {
        let key = format!("reviewer_let_division{suffix}");
        let result = results
            .get(&key)
            .unwrap_or_else(|| panic!("missing result for {key}"));
        let error = result.error.as_deref().unwrap_or_else(|| {
            panic!(
                "expected division-by-zero error for {key}, got rows {:?}",
                result.rows
            )
        });
        assert!(
            error.to_ascii_lowercase().contains("zero"),
            "expected a division-by-zero error for {key}, got: {error}"
        );
    }
}
