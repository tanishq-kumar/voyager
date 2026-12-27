#![cfg(feature = "serde")]
//! Live procedure-call semantics on every engine that supports `CALL`.
//!
//! Every statement under test is built with [`QueryBuilder`] and compiled by
//! Voyager; only the fixture setup statements are written by hand. Because the
//! test databases are shared, every query filters on a value this test owns (the
//! `zz_f291_proc_A` label it creates, or the `mg.procedures` name Memgraph always
//! ships), so the expected rows are stable whatever else lives in the database.
//!
//! Apache AGE runs `CALL` as a PostgreSQL function call inside its `cypher()`
//! wrapper, so its suite executes the compiled text through a Voyager `Session`.
//! PostgreSQL 19 SQL/PGQ and DuckPGQ have no procedure call, so they are checked
//! through the compiler: the same builder shapes must fail with
//! `UNSUPPORTED_FEATURE` and never produce statement text.
//!
//! The live tests skip when a port, the workspace virtualenv or a vendor Python
//! module is missing; `VOYAGER_LIVE_REQUIRED=1` turns any of those into a
//! failure. Every passing suite prints its wall and server time so a silently
//! dead connection cannot look like a pass.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ErrorCode;
use voyager_ogm::ast::{AggregationFunc, BinaryOp, LiteralValue};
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
        return "{" + ", ".join(
            f"{json.dumps(key)}: {cypher_literal(item)}"
            for key, item in sorted(value.items())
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
    from voyager_ogm import Session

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
            result = session.execute(item["statement"], item.get("parameters") or {})
            columns = list(result.columns)
            results[item["name"]] = {
                "rows": [[record.get(column) for column in columns] for record in result],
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

const NODE_LABEL_A: &str = "zz_f291_proc_A";
const AGE_GRAPH: &str = "zz_f291_proc_age";
const AGE_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_f291_proc_age', true)";
const AGE_SETUP: &[&str] = &[
    "SELECT * FROM ag_catalog.create_graph('zz_f291_proc_age')",
    r#"SELECT * FROM cypher('zz_f291_proc_age', $$ CREATE (a:zz_f291_proc_A {zz_f291_proc: true, name: 'a'}), (b:zz_f291_proc_A {zz_f291_proc: true, name: 'b'}), (c:zz_f291_proc_B {zz_f291_proc: true, name: 'c'}) $$) AS (result agtype)"#,
];
const FALKOR_GRAPH: &str = "zz_f291_proc_falkor";
const BOLT_CLEANUP: &str = "MATCH (n) WHERE n.zz_f291_proc = true DETACH DELETE n";
const BOLT_SETUP: &str = "CREATE (a:zz_f291_proc_A {zz_f291_proc: true, name: 'a'}), (b:zz_f291_proc_A {zz_f291_proc: true, name: 'b'}), (c:zz_f291_proc_B {zz_f291_proc: true, name: 'c'})";
const FALKOR_CLEANUP: &str = "MATCH (n) WHERE n.zz_f291_proc = true DETACH DELETE n";
const FALKOR_SETUP: &str = "CREATE (a:zz_f291_proc_A {zz_f291_proc: true, name: 'a'}), (b:zz_f291_proc_A {zz_f291_proc: true, name: 'b'}), (c:zz_f291_proc_B {zz_f291_proc: true, name: 'c'})";

// The two-call suite owns its own labels so it never races the suite above on
// the shared databases when the tests run in parallel.
const NODE_LABEL_C: &str = "zz_f291_proc2_A";
const NODE_LABEL_D: &str = "zz_f291_proc2_B";
const FALKOR_GRAPH_TWO: &str = "zz_f291_proc_falkor2";
const BOLT_TWO_CLEANUP: &str = "MATCH (n) WHERE n.zz_f291_proc2 = true DETACH DELETE n";
const BOLT_TWO_SETUP: &str =
    "CREATE (a:zz_f291_proc2_A {zz_f291_proc2: true}), (b:zz_f291_proc2_B {zz_f291_proc2: true})";
const FALKOR_TWO_CLEANUP: &str = "MATCH (n) WHERE n.zz_f291_proc2 = true DETACH DELETE n";
const FALKOR_TWO_SETUP: &str =
    "CREATE (a:zz_f291_proc2_A {zz_f291_proc2: true}), (b:zz_f291_proc2_B {zz_f291_proc2: true})";

// The mutation suite proves the call filter is emitted before the write.
const NODE_LABEL_MUT: &str = "zz_f291_proc_mut_A";
const CREATED_LABEL_MUT: &str = "zz_f291_proc_mut_Created";
const FALKOR_GRAPH_MUT: &str = "zz_f291_proc_falkor_mut";
const BOLT_MUT_CLEANUP: &str = "MATCH (n) WHERE n.zz_f291_proc_mut = true DETACH DELETE n";
const BOLT_MUT_SETUP: &str = "CREATE (a:zz_f291_proc_mut_A {zz_f291_proc_mut: true})";
const FALKOR_MUT_CLEANUP: &str = BOLT_MUT_CLEANUP;
const FALKOR_MUT_SETUP: &str = BOLT_MUT_SETUP;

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
    assert!(
        elapsed >= Duration::from_millis(20),
        "{name} finished in {elapsed:?}, which is too fast for a real round trip"
    );
    results
}

/// Compiles one builder closure for `dialect` and returns its text and parameters.
fn compiled_query(build: &dyn Fn(&mut QueryBuilder), dialect: Dialect) -> (String, Value) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let compiled =
        compile(builder, dialect, &CompileOptions::default()).expect("procedure query compiles");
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

fn assert_rows(name: &str, results: &HashMap<String, QueryResult>, query: &str, expected: Value) {
    let result = results
        .get(query)
        .unwrap_or_else(|| panic!("{name}: missing result for {query}"));
    let expected: Vec<Vec<Value>> =
        serde_json::from_value(expected).expect("expected rows are a JSON array of arrays");
    assert_eq!(result.rows, expected, "{name} {query}");
}

#[test]
fn live_procedure_calls_return_the_expected_rows() {
    let engines = [
        (
            "Neo4j 5.26",
            "bolt",
            NEO4J_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher,
            "db.labels",
            "label",
        ),
        (
            "Neo4j 2026.04",
            "bolt",
            NEO4J_2026_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher25,
            "db.labels",
            "label",
        ),
        (
            "Memgraph",
            "bolt",
            MEMGRAPH_PORT,
            None,
            "",
            Dialect::Cypher,
            "mg.procedures",
            "name",
        ),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            FALKOR_GRAPH,
            Dialect::FalkorDb,
            "db.labels",
            "label",
        ),
    ];

    for (name, engine, port, auth, graph, dialect, procedure, field) in engines {
        if skip_or_fail(name, port) {
            continue;
        }
        let wanted = if procedure == "mg.procedures" {
            "mg.procedures"
        } else {
            NODE_LABEL_A
        };
        let mut queries = Vec::new();
        push_query(
            &mut queries,
            "standalone",
            &|builder: &mut QueryBuilder| {
                builder.call_procedure(procedure, vec![]);
                builder.yield_items(vec![field.to_string()]);
                builder.where_property(field, "", BinaryOp::Eq, wanted);
                let yielded = builder.ident(field);
                builder.select_expr(yielded, None::<String>);
            },
            dialect.clone(),
        );
        push_query(
            &mut queries,
            "standalone_aliased",
            &|builder: &mut QueryBuilder| {
                builder.call_procedure(procedure, vec![]);
                builder.yield_items(vec![format!("{field} AS l")]);
                builder.where_property("l", "", BinaryOp::Eq, wanted);
                let yielded = builder.ident("l");
                builder.select_expr(yielded, None::<String>);
            },
            dialect.clone(),
        );
        push_query(
            &mut queries,
            "after_match",
            &|builder: &mut QueryBuilder| {
                builder.r#match().node(Some("p"), vec![NODE_LABEL_A]);
                builder.call_procedure(procedure, vec![]);
                builder.yield_items(vec![field.to_string()]);
                builder.where_property(field, "", BinaryOp::Eq, wanted);
                builder.select_property_aggregate("p", "name", AggregationFunc::Count, Some("c"));
            },
            dialect.clone(),
        );
        push_query(
            &mut queries,
            "with_after_call",
            &|builder: &mut QueryBuilder| {
                builder.r#match().node(Some("p"), vec![NODE_LABEL_A]);
                builder.call_procedure(procedure, vec![]);
                builder.yield_items(vec![field.to_string()]);
                builder.r#with();
                let p = builder.ident("p");
                builder.select_expr(p, Some("p"));
                let yielded = builder.ident(field);
                builder.select_expr(yielded, Some(field));
                builder.where_property(field, "", BinaryOp::Eq, wanted);
                builder.r#return();
                builder.select_property_aggregate("p", "name", AggregationFunc::Count, Some("c"));
            },
            dialect,
        );

        let (setup, cleanup): (Vec<&str>, Vec<&str>) = if engine == "falkordb" {
            (vec![FALKOR_SETUP], vec![FALKOR_CLEANUP])
        } else {
            (vec![BOLT_SETUP], vec![BOLT_CLEANUP])
        };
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
            continue;
        }

        assert_rows(name, &results, "standalone", serde_json::json!([[wanted]]));
        assert_rows(
            name,
            &results,
            "standalone_aliased",
            serde_json::json!([[wanted]]),
        );
        // Two fixture nodes carry the label, so a read after CALL keeps its
        // bindings and counts each of them once per matching procedure row.
        assert_rows(name, &results, "after_match", serde_json::json!([[2]]));
        assert_rows(name, &results, "with_after_call", serde_json::json!([[2]]));
    }
}

#[test]
fn live_two_calls_in_one_pipeline_return_one_row() {
    let engines = [
        (
            "Neo4j 5.26",
            "bolt",
            NEO4J_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher,
        ),
        (
            "Neo4j 2026.04",
            "bolt",
            NEO4J_2026_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher25,
        ),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            FALKOR_GRAPH_TWO,
            Dialect::FalkorDb,
        ),
    ];
    for (name, engine, port, auth, graph, dialect) in engines {
        if skip_or_fail(name, port) {
            continue;
        }
        let mut queries = Vec::new();
        push_query(
            &mut queries,
            "two_calls",
            &|builder: &mut QueryBuilder| {
                builder.call_procedure("db.labels", vec![]);
                builder.yield_items(vec!["label".to_string()]);
                builder.call_procedure("db.labels", vec![]);
                builder.yield_items(vec!["label AS l2".to_string()]);
                builder.where_property("label", "", BinaryOp::Eq, NODE_LABEL_C);
                builder.where_property("l2", "", BinaryOp::Eq, NODE_LABEL_D);
                let label = builder.ident("label");
                builder.select_expr(label, Some("label"));
                let l2 = builder.ident("l2");
                builder.select_expr(l2, Some("l2"));
            },
            dialect,
        );
        let (setup, cleanup): (Vec<&str>, Vec<&str>) = if engine == "falkordb" {
            (vec![FALKOR_TWO_SETUP], vec![FALKOR_TWO_CLEANUP])
        } else {
            (vec![BOLT_TWO_SETUP], vec![BOLT_TWO_CLEANUP])
        };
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
            continue;
        }
        assert_rows(
            name,
            &results,
            "two_calls",
            serde_json::json!([[NODE_LABEL_C, NODE_LABEL_D]]),
        );
    }
}

/// A `WHERE` written after a call is emitted before the next mutation, so only
/// the filtered call rows trigger the write. The fixture label exists exactly
/// once in each engine (Neo4j may hold hundreds of other labels), so a filter
/// applied after the write would create one node per label instead of one.
#[test]
fn live_where_after_call_filters_before_the_write() {
    let engines = [
        (
            "Neo4j 5.26",
            "bolt",
            NEO4J_PORT,
            Some(("neo4j", "voyagerpass123")),
            "",
            Dialect::Cypher,
        ),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            FALKOR_GRAPH_MUT,
            Dialect::FalkorDb,
        ),
    ];
    for (name, engine, port, auth, graph, dialect) in engines {
        if skip_or_fail(name, port) {
            continue;
        }
        let mut queries = Vec::new();
        push_query(
            &mut queries,
            "filtered_write",
            &|builder: &mut QueryBuilder| {
                builder.call_procedure("db.labels", vec![]);
                builder.yield_items(vec!["label".to_string()]);
                builder.where_property("label", "", BinaryOp::Eq, NODE_LABEL_MUT);
                builder.create().node_with_props(
                    Some("n"),
                    vec![CREATED_LABEL_MUT],
                    vec![("zz_f291_proc_mut", LiteralValue::Bool(true))],
                );
                let yielded = builder.ident("label");
                builder.select_expr(yielded, None::<String>);
            },
            dialect.clone(),
        );
        push_query(
            &mut queries,
            "created_count",
            &|builder: &mut QueryBuilder| {
                builder.match_node(Some("n"), vec![CREATED_LABEL_MUT]);
                builder.select_property_aggregate(
                    "n",
                    "zz_f291_proc_mut",
                    AggregationFunc::Count,
                    Some("c"),
                );
            },
            dialect,
        );
        let (setup, cleanup): (Vec<&str>, Vec<&str>) = if engine == "falkordb" {
            (vec![FALKOR_MUT_SETUP], vec![FALKOR_MUT_CLEANUP])
        } else {
            (vec![BOLT_MUT_SETUP], vec![BOLT_MUT_CLEANUP])
        };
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
            continue;
        }
        assert_rows(name, &results, "created_count", serde_json::json!([[1]]));
    }
}

/// Apache AGE runs a PostgreSQL function call inside its `cypher()` wrapper, so
/// the compiled standalone call and mid-pipeline call both return rows through a
/// Voyager `Session`.
#[test]
fn live_age_procedure_calls_through_a_session() {
    let name = "Apache AGE";
    if skip_or_fail(name, AGE_PORT) {
        return;
    }
    let dialect = Dialect::age(AGE_GRAPH);
    let mut queries = Vec::new();
    push_query(
        &mut queries,
        "standalone",
        &|builder: &mut QueryBuilder| {
            builder.call_procedure("pg_catalog.pi", vec![]);
            builder.yield_items(vec!["pi".to_string()]);
        },
        dialect.clone(),
    );
    push_query(
        &mut queries,
        "after_match",
        &|builder: &mut QueryBuilder| {
            builder.r#match().node(Some("n"), vec![NODE_LABEL_A]);
            builder.call_procedure("pg_catalog.pi", vec![]);
            builder.yield_items(vec!["pi".to_string()]);
            builder.field("n", "name", Some("name"));
            builder.field("pi", "", Some("pi"));
        },
        dialect,
    );
    let results = execute_suite(SuiteRequest {
        name,
        engine: "age",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: AGE_GRAPH,
        setup: AGE_SETUP,
        cleanup: &[AGE_CLEANUP],
        queries: &queries,
    });
    if results.is_empty() {
        return;
    }

    let pi = std::f64::consts::PI;
    assert_rows(name, &results, "standalone", serde_json::json!([[pi]]));
    assert_rows(
        name,
        &results,
        "after_match",
        serde_json::json!([["a", pi], ["b", pi]]),
    );
}

/// Every dialect without a procedure call refuses it at compile time, standalone
/// and inside a pipeline, with `UNSUPPORTED_FEATURE` and no statement text.
#[test]
fn procedure_calls_are_refused_on_sql_pgq_and_duck_pgq() {
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let options = match dialect {
            Dialect::SqlPgq | Dialect::DuckPgq => {
                CompileOptions::default().with_graph_name("zz_f291_proc_sql")
            }
            _ => CompileOptions::default(),
        };
        for shape in ["standalone", "pipeline"] {
            let mut builder = QueryBuilder::new();
            if shape == "pipeline" {
                builder.r#match().node(Some("p"), vec![NODE_LABEL_A]);
            }
            builder.call_procedure("db.labels", vec![]);
            builder.yield_items(vec!["label".to_string()]);
            if shape == "pipeline" {
                let yielded = builder.ident("label");
                builder.select_expr(yielded, None::<String>);
            }
            match compile(builder, dialect.clone(), &options) {
                Ok(compiled) => panic!(
                    "{dialect:?} {shape}: expected a refusal, got {:?}",
                    compiled.statement
                ),
                Err(error) => assert_eq!(
                    error.code(),
                    ErrorCode::UnsupportedFeature,
                    "{dialect:?} {shape}: {error}"
                ),
            }
        }
    }
}
