#![cfg(feature = "serde")]
//! Live `COLLECT { ... }` and anonymous `CALL { ... }` subqueries.
//!
//! Every statement under test is built with [`QueryBuilder`] and compiled by
//! Voyager; only fixture setup and cleanup statements are written by hand. The
//! compiled text runs through a Voyager `Session` on each engine that supports
//! the construct, and the returned rows (or the write count for a unit call) are
//! compared with the expected rows.
//!
//! FalkorDB supports the legacy `CALL { WITH ... }` form but not `COLLECT { }`,
//! `CALL ( ... )` or `IN TRANSACTIONS`; Apache AGE supports neither. Those
//! constructs are checked through the compiler so an unsupported form never
//! reaches an engine that would reject it.
//!
//! The live tests skip when a port, the workspace virtualenv or a vendor Python
//! module is missing; `VOYAGER_LIVE_REQUIRED=1` turns any of those into a
//! failure. Every passing suite prints its wall time so a silently dead
//! connection cannot look like a pass.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ErrorCode;
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const NEO4J_2026_PORT: u16 = 7691;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;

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

from voyager_ogm import CompiledQuery, Session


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
        return "{" + ", ".join(
            f"{json.dumps(key)}: {cypher_literal(item)}"
            for key, item in sorted(value.items())
        ) + "}"
    return json.dumps(value)


def run_session(session):
    try:
        for statement in payload["cleanup"]:
            try:
                session.execute(statement)
            except Exception:
                pass
        for statement in payload["setup"]:
            session.execute(statement)
        results = {}
        for item in payload["queries"]:
            started = time.monotonic()
            result = session.execute(
                CompiledQuery(
                    statement=item["statement"],
                    parameters=item.get("parameters") or {},
                )
            )
            columns = list(result.columns)
            results[item["name"]] = {
                "rows": [
                    [record.get(column) for column in columns] for record in result
                ],
                "elapsed": time.monotonic() - started,
            }
    finally:
        for statement in payload["cleanup"]:
            try:
                session.execute(statement)
            except Exception:
                pass
    return results


def run_bolt():
    user, password = auth if auth else ("", "")
    credentials = f"{user}:{password}@" if auth else ""
    uri = f"bolt://{credentials}{host}:{port}"
    session = Session(
        uri,
        dialect=payload.get("dialect", "cypher"),
        backend="native",
        pool_size=1,
    )
    try:
        return run_session(session)
    finally:
        session.close()


def run_falkordb():
    session = Session(
        f"redis://{host}:{port}/{graph}",
        dialect="falkordb",
        backend="native",
        pool_size=1,
    )
    try:
        return run_session(session)
    finally:
        session.close()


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

    def execute_sql(statement):
        with connection.cursor() as cursor:
            cursor.execute('SET search_path = ag_catalog, "$user", public')
            if "ag_catalog.drop_graph(" in statement:
                graph_name = statement.split("drop_graph('", 1)[1].split("'", 1)[0]
                cursor.execute(
                    "SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s",
                    (graph_name,),
                )
                if cursor.fetchone() is None:
                    return
            cursor.execute(statement)

    session = Session(
        f"postgresql://{user}:{password}@{host}:{port}/voyager_graph",
        dialect="age",
        backend="native",
        graph_name=graph,
        pool_size=1,
    )
    try:
        for statement in payload["cleanup"]:
            try:
                execute_sql(statement)
            except Exception:
                pass
        for statement in payload["setup"]:
            execute_sql(statement)
        results = {}
        for item in payload["queries"]:
            started = time.monotonic()
            result = session.execute(
                CompiledQuery(
                    statement=item["statement"],
                    parameters=item.get("parameters") or {},
                )
            )
            columns = list(result.columns)
            results[item["name"]] = {
                "rows": [
                    [record.get(column) for column in columns] for record in result
                ],
                "elapsed": time.monotonic() - started,
            }
    finally:
        try:
            for statement in payload["cleanup"]:
                try:
                    execute_sql(statement)
                except Exception:
                    pass
        finally:
            session.close()
            connection.close()
    return results


try:
    if engine == "falkordb":
        results = run_falkordb()
    elif engine == "age":
        results = run_age()
    else:
        results = run_bolt()
except ImportError as error:
    print(json.dumps({"ok": True, "skip": str(error)}))
    raise SystemExit(0)
print(json.dumps({"ok": True, "results": results}))
"#;

const CREATED_LABEL: &str = "zz_g153_sub_Created";
const BATCHED_LABEL: &str = "zz_g153_sub_Batched";
const SOURCE_LABEL: &str = "zz_g153_sub_Source";
const FALKOR_GRAPH: &str = "zz_g153_sub_falkor";
const BOLT_CLEANUP: &str = "MATCH (n) WHERE n.zz_g153_sub = true DETACH DELETE n";
const BOLT_SETUP: &str = "CREATE (:zz_g153_sub_Source {zz_g153_sub: true, n: 1}), (:zz_g153_sub_Source {zz_g153_sub: true, n: 2})";
const FALKOR_CLEANUP: &str = "MATCH (n) WHERE n.zz_g153_sub = true DETACH DELETE n";
const EMPTY_SETUP: &str = "RETURN 1";
const CREATED_CLEANUP: &str = "MATCH (n:zz_g153_sub_Created) DETACH DELETE n";
const BATCHED_CLEANUP: &str = "MATCH (n:zz_g153_sub_Batched) DETACH DELETE n";
const FILTERED_LABEL: &str = "zz_g153_sub_Filtered";
const FILTERED_CLEANUP: &str = "MATCH (n:zz_g153_sub_Filtered) DETACH DELETE n";
const WHERE_SOURCE_LABEL: &str = "zz_g153_sub_WhereSource";
const WHERE_SETUP: &str = "CREATE (:zz_g153_sub_WhereSource {zz_g153_where: true, n: 1}), (:zz_g153_sub_WhereSource {zz_g153_where: true, n: 2})";
const WHERE_CLEANUP: &str = "MATCH (n:zz_g153_sub_WhereSource) DETACH DELETE n";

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
        LiteralValue::Point2D { srid, x, y } => {
            serde_json::json!({"srid": srid, "x": x, "y": y})
        }
        LiteralValue::Point3D { srid, x, y, z } => {
            serde_json::json!({"srid": srid, "x": x, "y": y, "z": z})
        }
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

#[derive(Debug, Clone)]
struct Query {
    name: String,
    statement: String,
    parameters: Value,
}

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
    dialect: &'a str,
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
        dialect,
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
        "dialect": dialect,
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
    assert!(
        elapsed >= Duration::from_millis(20),
        "{name} finished in {elapsed:?}, which is too fast for a real round trip"
    );
    results
}

fn compiled_query(build: &dyn Fn(&mut QueryBuilder), dialect: Dialect) -> (String, Value) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let compiled = compile(builder, dialect, &CompileOptions::default()).expect("query compiles");
    (compiled.statement, parameters_to_json(&compiled.parameters))
}

fn push_query(
    queries: &mut Vec<Query>,
    name: &str,
    build: &dyn Fn(&mut QueryBuilder),
    dialect: Dialect,
) {
    let (statement, parameters) = compiled_query(build, dialect);
    queries.push(Query {
        name: name.to_string(),
        statement,
        parameters,
    });
}

fn push_query_with_rows(
    queries: &mut Vec<Query>,
    name: &str,
    build: &dyn Fn(&mut QueryBuilder),
    dialect: Dialect,
) {
    push_query(queries, name, build, dialect);
    if let Some(query) = queries.last_mut()
        && let Value::Object(parameters) = &mut query.parameters
    {
        parameters.insert("rows".to_string(), serde_json::json!([1, 2]));
    }
}

fn assert_rows(name: &str, results: &HashMap<String, QueryResult>, query: &str, expected: Value) {
    let result = results
        .get(query)
        .unwrap_or_else(|| panic!("{name}: missing result for {query}"));
    let expected: Vec<Vec<Value>> =
        serde_json::from_value(expected).expect("expected rows are a JSON array of arrays");
    assert_eq!(result.rows, expected, "{name} {query}");
}

fn collect_query() {
    let dialect = Dialect::Cypher;
    let mut queries = Vec::new();
    push_query(
        &mut queries,
        "collect_correlated",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![SOURCE_LABEL]);
            builder.order_by_asc("n", "n");
            builder.r#return();
            let n = builder.ident("n.n");
            builder.select_expr(n, Some("n"));
            let mut body = QueryBuilder::new();
            body.r#match().node(Some("m"), vec![SOURCE_LABEL]);
            body.where_property("m", "n", BinaryOp::Lt, LiteralValue::Int64(3));
            let value = body.ident("m.n");
            body.select_expr(value, Some("v"));
            body.order_by_desc("v", "");
            body.limit(1);
            let body = body.build();
            let body = builder.import_subarena(body.0, body.1);
            let collect = builder.collect_subquery_handle(body);
            builder.select_expr(collect, Some("top"));
        },
        dialect.clone(),
    );
    let results = execute_suite(SuiteRequest {
        name: "Neo4j 5.26 COLLECT subquery",
        engine: "bolt",
        dialect: "cypher",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[BOLT_SETUP],
        cleanup: &[BOLT_CLEANUP],
        queries: &queries,
    });
    assert_rows(
        "Neo4j 5.26",
        &results,
        "collect_correlated",
        serde_json::json!([[1, [2]], [2, [2]]]),
    );
}

#[test]
fn live_collect_subquery_on_neo4j_5() {
    if skip_or_fail("Neo4j 5.26", NEO4J_PORT) {
        return;
    }
    collect_query();
}

#[test]
fn live_collect_subquery_on_neo4j_2026() {
    if skip_or_fail("Neo4j 2026.04", NEO4J_2026_PORT) {
        return;
    }
    let mut queries = Vec::new();
    push_query(
        &mut queries,
        "collect",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![SOURCE_LABEL]);
            builder.order_by_asc("n", "n");
            builder.r#return();
            let n = builder.ident("n.n");
            builder.select_expr(n, Some("n"));
            let mut body = QueryBuilder::new();
            body.r#match().node(Some("m"), vec![SOURCE_LABEL]);
            body.where_property("m", "n", BinaryOp::Lt, LiteralValue::Int64(3));
            let value = body.ident("m.n");
            body.select_expr(value, Some("v"));
            body.order_by_desc("v", "");
            body.limit(1);
            let body = body.build();
            let body = builder.import_subarena(body.0, body.1);
            let collect = builder.collect_subquery_handle(body);
            builder.select_expr(collect, Some("top"));
        },
        Dialect::Cypher25,
    );
    let results = execute_suite(SuiteRequest {
        name: "Neo4j 2026.04 COLLECT subquery",
        engine: "bolt",
        dialect: "cypher",
        port: NEO4J_2026_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[BOLT_SETUP],
        cleanup: &[BOLT_CLEANUP],
        queries: &queries,
    });
    assert_rows(
        "Neo4j 2026.04",
        &results,
        "collect",
        serde_json::json!([[1, [2]], [2, [2]]]),
    );
}

#[test]
fn live_collect_subquery_on_memgraph() {
    if skip_or_fail("Memgraph", MEMGRAPH_PORT) {
        return;
    }
    let mut queries = Vec::new();
    push_query_with_rows(
        &mut queries,
        "collect",
        &|builder: &mut QueryBuilder| {
            builder.unwind_param("rows", "x");
            builder.r#return();
            let x = builder.ident("x");
            builder.select_expr(x, Some("n"));
            let body = builder.subquery(|sub| {
                let value = sub.ident("x");
                sub.select_expr(value, Some("v"));
            });
            let collect = builder.collect_subquery_handle(body);
            builder.select_expr(collect, Some("top"));
        },
        Dialect::Cypher,
    );
    let results = execute_suite(SuiteRequest {
        name: "Memgraph COLLECT subquery",
        engine: "bolt",
        dialect: "cypher",
        port: MEMGRAPH_PORT,
        auth: None,
        graph: "",
        setup: &[EMPTY_SETUP],
        cleanup: &[],
        queries: &queries,
    });
    assert_rows(
        "Memgraph",
        &results,
        "collect",
        serde_json::json!([[1, [1]], [2, [2]]]),
    );
}

#[test]
fn live_call_subquery_on_neo4j_memgraph_and_falkordb() {
    let engines = [
        (
            "Neo4j 5.26",
            "bolt",
            NEO4J_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher,
            EMPTY_SETUP,
            EMPTY_SETUP,
        ),
        (
            "Neo4j 2026.04",
            "bolt",
            NEO4J_2026_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher25,
            EMPTY_SETUP,
            EMPTY_SETUP,
        ),
        (
            "Memgraph",
            "bolt",
            MEMGRAPH_PORT,
            None,
            "",
            Dialect::Cypher,
            EMPTY_SETUP,
            EMPTY_SETUP,
        ),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            FALKOR_GRAPH,
            Dialect::FalkorDb,
            EMPTY_SETUP,
            FALKOR_CLEANUP,
        ),
    ];
    for (name, engine, port, auth, graph, dialect, setup, cleanup) in engines {
        if skip_or_fail(name, port) {
            continue;
        }
        let mut queries = Vec::new();
        push_query_with_rows(
            &mut queries,
            "returning_import",
            &|builder: &mut QueryBuilder| {
                builder.unwind_param("rows", "r");
                let mut body = QueryBuilder::new();
                let r = body.ident("r");
                let two = body.literal(LiteralValue::Int64(2));
                let doubled = body.binary_expr(r, BinaryOp::Mul, two);
                body.select_expr(doubled, Some("doubled"));
                let body = body.build();
                let body = builder.import_subarena(body.0, body.1);
                builder.call_subquery_handle(body, vec!["r".to_string()]);
                builder.r#return();
                let r = builder.ident("r");
                builder.select_expr(r, Some("r"));
                let doubled = builder.ident("doubled");
                builder.select_expr(doubled, None::<String>);
            },
            dialect.clone(),
        );
        push_query_with_rows(
            &mut queries,
            "returning_union",
            &|builder: &mut QueryBuilder| {
                builder.unwind_param("rows", "r");
                // Build the union inside one builder so the imported name stays
                // visible in both branches.
                let mut branch_one = QueryBuilder::new();
                let r = branch_one.ident("r");
                branch_one.select_expr(r, Some("v"));
                let mut branch_two = QueryBuilder::new();
                let constant = branch_two.literal(LiteralValue::Int64(99));
                branch_two.select_expr(constant, Some("v"));
                let mut union = branch_one;
                union.union_all(branch_two);
                let union = union.build();
                let union = builder.import_subarena(union.0, union.1);
                builder.call_subquery_handle(union, vec!["r".to_string()]);
                builder.r#return();
                let v = builder.ident("v");
                builder.select_expr(v, None::<String>);
            },
            dialect.clone(),
        );
        push_query(
            &mut queries,
            "outer_and_body_literal",
            &|builder: &mut QueryBuilder| {
                let one = builder.literal(LiteralValue::Int64(1));
                let list = builder.list_literal(vec![one]);
                builder.unwind(list, "a");
                let mut body = QueryBuilder::new();
                let two = body.literal(LiteralValue::Int64(2));
                body.select_expr(two, Some("b"));
                builder.call_subquery(body, Vec::new());
                builder.r#return();
                let a = builder.ident("a");
                builder.select_expr(a, None::<String>);
                let b = builder.ident("b");
                builder.select_expr(b, None::<String>);
            },
            dialect.clone(),
        );
        push_query_with_rows(
            &mut queries,
            "returning_union_literals",
            &|builder: &mut QueryBuilder| {
                builder.unwind_param("rows", "r");
                let mut branch_one = QueryBuilder::new();
                let r = branch_one.ident("r");
                let one = branch_one.literal(LiteralValue::Int64(1));
                let first = branch_one.binary_expr(r, BinaryOp::Add, one);
                branch_one.select_expr(first, Some("v"));
                let mut branch_two = QueryBuilder::new();
                let r = branch_two.ident("r");
                let two = branch_two.literal(LiteralValue::Int64(2));
                let second = branch_two.binary_expr(r, BinaryOp::Add, two);
                branch_two.select_expr(second, Some("v"));
                let mut union = branch_one;
                union.union_all(branch_two);
                builder.call_subquery(union, vec!["r".to_string()]);
                builder.r#return();
                let v = builder.ident("v");
                builder.select_expr(v, None::<String>);
                builder.order_by_asc("v", "");
            },
            dialect.clone(),
        );
        let results = execute_suite(SuiteRequest {
            name,
            engine,
            dialect: "cypher",
            port,
            auth,
            graph,
            setup: &[setup],
            cleanup: &[cleanup],
            queries: &queries,
        });
        assert_rows(
            name,
            &results,
            "returning_import",
            serde_json::json!([[1, 2], [2, 4]]),
        );
        assert_rows(
            name,
            &results,
            "returning_union",
            serde_json::json!([[1], [99], [2], [99]]),
        );
        assert_rows(
            name,
            &results,
            "outer_and_body_literal",
            serde_json::json!([[1, 2]]),
        );
        assert_rows(
            name,
            &results,
            "returning_union_literals",
            serde_json::json!([[2], [3], [3], [4]]),
        );
    }
}

#[test]
fn live_unit_call_and_in_transactions_write_through_session() {
    if skip_or_fail("Neo4j 5.26", NEO4J_PORT) {
        return;
    }
    let mut queries = Vec::new();
    push_query_with_rows(
        &mut queries,
        "unit_write",
        &|builder: &mut QueryBuilder| {
            builder.unwind_param("rows", "r");
            let mut body = QueryBuilder::new();
            let source = body.ident("r");
            body.create().node_with_prop_exprs(
                None::<String>,
                vec![CREATED_LABEL],
                vec![("source", source)],
            );
            let body = body.build();
            let body = builder.import_subarena(body.0, body.1);
            builder.call_subquery_handle(body, vec!["r".to_string()]);
        },
        Dialect::Cypher,
    );
    push_query(
        &mut queries,
        "count_created",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![CREATED_LABEL]);
            let source = builder.prop("n", "source");
            builder.select_expr(source, None::<String>);
        },
        Dialect::Cypher,
    );
    push_query_with_rows(
        &mut queries,
        "in_transactions_write",
        &|builder: &mut QueryBuilder| {
            builder.unwind_param("rows", "r");
            let mut body = QueryBuilder::new();
            let source = body.ident("r");
            body.create().node_with_prop_exprs(
                None::<String>,
                vec![BATCHED_LABEL],
                vec![("source", source)],
            );
            let body = body.build();
            let body = builder.import_subarena(body.0, body.1);
            builder.call_subquery_in_transactions_handle(body, vec!["r".to_string()], Some(1));
        },
        Dialect::Cypher,
    );
    push_query(
        &mut queries,
        "count_batched",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![BATCHED_LABEL]);
            let source = builder.prop("n", "source");
            builder.select_expr(source, None::<String>);
        },
        Dialect::Cypher,
    );
    let results = execute_suite(SuiteRequest {
        name: "Neo4j 5.26 unit CALL subquery",
        engine: "bolt",
        dialect: "cypher",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[EMPTY_SETUP],
        cleanup: &[CREATED_CLEANUP, BATCHED_CLEANUP],
        queries: &queries,
    });
    let created = results.get("count_created").expect("created rows");
    assert_eq!(created.rows.len(), 2, "unit CALL wrote one node per row");
    let batched = results.get("count_batched").expect("batched rows");
    assert_eq!(
        batched.rows.len(),
        2,
        "IN TRANSACTIONS wrote one node per row"
    );
}

#[test]
fn live_where_after_call_subquery_filters_the_write_on_neo4j() {
    if skip_or_fail("Neo4j 5.26", NEO4J_PORT) {
        return;
    }
    let mut queries = Vec::new();
    push_query(
        &mut queries,
        "filtered_write",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("p"), vec![WHERE_SOURCE_LABEL]);
            let mut body = QueryBuilder::new();
            let age = body.prop("p", "n");
            body.select_expr(age, Some("v"));
            builder.call_subquery(body, vec!["p".to_string()]);
            builder.where_property("p", "n", BinaryOp::Gt, LiteralValue::Int64(1));
            let source = builder.prop("p", "n");
            builder.create().node_with_prop_exprs(
                Some("x"),
                vec![FILTERED_LABEL],
                vec![("source", source)],
            );
        },
        Dialect::Cypher,
    );
    push_query(
        &mut queries,
        "count_filtered",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![FILTERED_LABEL]);
            let source = builder.prop("n", "source");
            builder.select_expr(source, None::<String>);
        },
        Dialect::Cypher,
    );
    let results = execute_suite(SuiteRequest {
        name: "Neo4j 5.26 CALL WHERE write filter",
        engine: "bolt",
        dialect: "cypher",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[WHERE_SETUP],
        cleanup: &[WHERE_CLEANUP, FILTERED_CLEANUP],
        queries: &queries,
    });
    assert_rows(
        "Neo4j 5.26 CALL WHERE",
        &results,
        "count_filtered",
        serde_json::json!([[2]]),
    );
}

#[test]
fn live_age_and_falkordb_compile_refusals() {
    if skip_or_fail("Apache AGE", AGE_PORT) {
        return;
    }
    let age = Dialect::age("age_graph");
    let mut collect = QueryBuilder::new();
    let body = collect.subquery(|sub| {
        let value = sub.literal(LiteralValue::Int64(1));
        sub.select_expr(value, Some("v"));
    });
    let collect_expr = collect.collect_subquery_handle(body);
    collect.select_expr(collect_expr, Some("c"));
    let error = compile(collect, age.clone(), &CompileOptions::default()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);

    let mut call = QueryBuilder::new();
    let body = call.subquery(|sub| {
        let value = sub.literal(LiteralValue::Int64(1));
        sub.select_expr(value, Some("v"));
    });
    call.call_subquery_handle(body, Vec::new());
    call.r#return();
    let v = call.ident("v");
    call.select_expr(v, None::<String>);
    let error = compile(call, age, &CompileOptions::default()).unwrap_err();
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);

    if !skip_or_fail("FalkorDB", FALKORDB_PORT) {
        let mut collect = QueryBuilder::new();
        let body = collect.subquery(|sub| {
            let value = sub.literal(LiteralValue::Int64(1));
            sub.select_expr(value, Some("v"));
        });
        let collect_expr = collect.collect_subquery_handle(body);
        collect.select_expr(collect_expr, Some("c"));
        let error = compile(collect, Dialect::FalkorDb, &CompileOptions::default()).unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    }
}
