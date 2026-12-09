//! Live checks for aggressive pruning of subquery and pattern-comprehension variables.
//!
//! The checked statements are built with [`QueryBuilder`] and compiled by Voyager at
//! [`OptimizationLevel::Aggressive`]; only the data-setup statements are written by
//! hand. Neo4j 5.26 and Memgraph are exercised through the `neo4j` Python driver in
//! the workspace virtualenv because this crate has no Bolt dependency. The test skips
//! when a port or the virtualenv is missing; `VOYAGER_LIVE_REQUIRED=1` turns a closed
//! port into a failure.
//!
//! Each test uses its own label and relationship names, so the tests can run in
//! parallel without deleting each other's fixtures.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::cypher::CypherEmitter;
use voyager_ogm::optimizer::{AstOptimizer, OptimizationLevel};
use voyager_ogm::visitor::AstVisitor;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const MEMGRAPH_PORT: u16 = 7688;

const EXISTS_LABEL: &str = "zz_opt1_ExistsPerson";
const EXISTS_REL: &str = "zz_opt1_EXISTS_KNOWS";
const EXISTS_CLEANUP: &str = "MATCH (n:zz_opt1_ExistsPerson) DETACH DELETE n";
const EXISTS_SETUP: [&str; 2] = [
    "CREATE (:zz_opt1_ExistsPerson {name: 'Alice'})-[:zz_opt1_EXISTS_KNOWS]->(:zz_opt1_ExistsPerson {name: 'Bob'})",
    "CREATE (:zz_opt1_ExistsPerson {name: 'Carol'})",
];

const COMPREHENSION_LABEL: &str = "zz_opt1_CompPerson";
const COMPREHENSION_REL: &str = "zz_opt1_COMP_KNOWS";
const COMPREHENSION_CLEANUP: &str = "MATCH (n:zz_opt1_CompPerson) DETACH DELETE n";
const COMPREHENSION_SETUP: [&str; 2] = [
    "CREATE (:zz_opt1_CompPerson {name: 'Alice'})-[:zz_opt1_COMP_KNOWS]->(:zz_opt1_CompPerson {name: 'Bob'})",
    "CREATE (:zz_opt1_CompPerson {name: 'Carol'})",
];

const LABEL_PERSON_LABEL: &str = "zz_fopt1_LabelPerson";
const LABEL_ADMIN_LABEL: &str = "zz_fopt1_Admin";
const LABEL_CLEANUP: &str = "MATCH (n:zz_fopt1_LabelPerson) DETACH DELETE n";
const LABEL_SETUP: [&str; 2] = [
    "CREATE (:zz_fopt1_LabelPerson:zz_fopt1_Admin {name: 'Alice'})",
    "CREATE (:zz_fopt1_LabelPerson {name: 'Bob'})",
];

const PYTHON: &str = r#"
import json
import sys
import time

try:
    from neo4j import GraphDatabase
except ImportError as exc:
    print(json.dumps({"skip": f"neo4j driver unavailable: {exc}"}))
    raise SystemExit(0)

payload = json.load(sys.stdin)
auth = payload.get("auth")
if auth:
    auth = tuple(auth)
driver = GraphDatabase.driver(payload["uri"], auth=auth)
started = time.monotonic()
try:
    with driver.session() as session:
        for statement in payload["cleanup"]:
            session.run(statement).consume()
        for statement in payload["setup"]:
            session.run(statement).consume()
        rows = [
            dict(row)
            for row in session.run(payload["query"], payload.get("parameters") or {})
        ]
    print(
        json.dumps(
            {"ok": True, "rows": rows, "elapsed": time.monotonic() - started}
        )
    )
finally:
    try:
        with driver.session() as session:
            for statement in payload["cleanup"]:
                session.run(statement).consume()
    finally:
        driver.close()
"#;

/// Returns whether the live port accepts a connection.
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

/// Runs one compiled statement through the Python driver and returns its rows.
fn run_live(
    port: u16,
    auth: Option<(&str, &str)>,
    setup: &[&str],
    cleanup: &str,
    query: &str,
    parameters: &HashMap<String, LiteralValue>,
) -> Result<Value, String> {
    let python =
        python_path().ok_or_else(|| "workspace .venv/bin/python is missing".to_string())?;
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
    let request = serde_json::json!({
        "uri": format!("bolt://{HOST}:{port}"),
        "auth": match auth {
            Some((user, password)) => serde_json::json!([user, password]),
            None => Value::Null,
        },
        "setup": setup,
        "cleanup": [cleanup],
        "query": query,
        "parameters": parameters_to_json(parameters),
    });
    let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    stdin.write_all(&body).map_err(|error| error.to_string())?;
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr).into_owned());
    }
    serde_json::from_slice(&output.stdout).map_err(|error| error.to_string())
}

fn aggressive_cypher(
    build: impl FnOnce(&mut QueryBuilder),
) -> (String, HashMap<String, LiteralValue>) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Aggressive)
        .optimize(&mut arena, root)
        .expect("aggressive optimization");
    let mut emitter = CypherEmitter::new();
    let compiled = emitter.visit_query(&arena, root).expect("cypher emission");
    (compiled.statement, compiled.parameters)
}

fn exists_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(|builder| {
        builder.match_node(Some("_p_0"), vec![EXISTS_LABEL]);
        let subquery = builder.subquery(|q| {
            q.node_var("_p_0")
                .to_types(vec![EXISTS_REL])
                .node(Some("b"), vec![EXISTS_LABEL]);
        });
        let exists = builder.exists_subquery(subquery);
        builder.where_expr(exists);
        let one = builder.literal(1i64);
        builder.custom_expr(one, Some("ok"));
    })
}

fn pattern_comprehension_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(|builder| {
        builder.match_node(Some("_u_0"), vec![COMPREHENSION_LABEL]);
        let path = builder.subquery(|q| {
            q.node_var("_u_0")
                .to_types(vec![COMPREHENSION_REL])
                .node(Some("f"), vec![COMPREHENSION_LABEL]);
        });
        let name = builder.prop("f", "name");
        let comprehension = builder.pattern_comprehension(path, None, name);
        builder.custom_expr(comprehension, Some("friends"));
    })
}

fn label_predicate_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(|builder| {
        builder.match_node(Some("_p"), vec![LABEL_PERSON_LABEL]);
        let predicate = builder.label_predicate("_p", vec![LABEL_ADMIN_LABEL.to_string()]);
        builder.where_predicate(predicate);
        let one = builder.literal(1i64);
        builder.custom_expr(one, Some("ok"));
    })
}

/// Returns rows sorted by their JSON text so storage order does not matter.
fn sorted_rows(value: &Value) -> Vec<Value> {
    let mut rows = value.as_array().cloned().unwrap_or_default();
    rows.sort_by_key(|row| serde_json::to_string(row).unwrap_or_default());
    rows
}

fn run_case(case: LiveCase<'_>) {
    let LiveCase {
        name,
        port,
        auth,
        setup,
        cleanup,
        statement,
        parameters,
        expected,
    } = case;
    if !port_open(port) {
        if live_required() {
            panic!("{name} is required but unreachable on {HOST}:{port}");
        }
        println!("[SKIP] {name} is not reachable on {HOST}:{port}");
        return;
    }
    let started = Instant::now();
    let result = match run_live(port, auth, setup, cleanup, statement, parameters) {
        Ok(result) => result,
        Err(error) => panic!("{name} live query failed: {error}"),
    };
    let elapsed = started.elapsed();
    if let Some(reason) = result["skip"].as_str() {
        println!("[SKIP] {name}: {reason}");
        return;
    }
    assert_eq!(
        sorted_rows(&result["rows"]),
        sorted_rows(&expected),
        "{name} returned unexpected rows: {}",
        result["rows"]
    );
    let server_elapsed = result["elapsed"].as_f64().unwrap_or_default();
    println!("[PASS] {name}: {elapsed:?} (server {server_elapsed:.3}s)");
}

/// One live statement plus its fixture and expected rows.
struct LiveCase<'a> {
    name: &'a str,
    port: u16,
    auth: Option<(&'a str, &'a str)>,
    setup: &'a [&'a str],
    cleanup: &'a str,
    statement: &'a str,
    parameters: &'a HashMap<String, LiteralValue>,
    expected: Value,
}

#[test]
fn live_aggressive_exists_keeps_correlated_variable() {
    let (statement, parameters) = exists_query();
    assert!(
        statement.starts_with("MATCH (_p_0:"),
        "the outer alias must survive aggressive pruning: {statement}"
    );
    let expected = serde_json::json!([{"ok": 1}]);
    run_case(LiveCase {
        name: "Neo4j 5.26 EXISTS correlation",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        setup: &EXISTS_SETUP,
        cleanup: EXISTS_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Memgraph EXISTS correlation",
        port: MEMGRAPH_PORT,
        auth: None,
        setup: &EXISTS_SETUP,
        cleanup: EXISTS_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected,
    });
}

#[test]
fn live_aggressive_pattern_comprehension_keeps_correlated_variable() {
    let (statement, parameters) = pattern_comprehension_query();
    assert!(
        statement.starts_with("MATCH (_u_0:"),
        "the outer alias must survive aggressive pruning: {statement}"
    );
    let rows = serde_json::json!([
        {"friends": []},
        {"friends": []},
        {"friends": ["Bob"]},
    ]);
    run_case(LiveCase {
        name: "Neo4j 5.26 pattern comprehension correlation",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        setup: &COMPREHENSION_SETUP,
        cleanup: COMPREHENSION_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected: rows.clone(),
    });
    run_case(LiveCase {
        name: "Memgraph pattern comprehension correlation",
        port: MEMGRAPH_PORT,
        auth: None,
        setup: &COMPREHENSION_SETUP,
        cleanup: COMPREHENSION_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected: rows,
    });
}

#[test]
fn live_aggressive_label_predicate_keeps_correlated_variable() {
    let (statement, parameters) = label_predicate_query();
    assert!(
        statement.starts_with("MATCH (_p:zz_fopt1_LabelPerson) WHERE _p:zz_fopt1_Admin"),
        "the outer alias must survive aggressive pruning: {statement}"
    );
    let expected = serde_json::json!([{"ok": 1}]);
    run_case(LiveCase {
        name: "Neo4j 5.26 label predicate correlation",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        setup: &LABEL_SETUP,
        cleanup: LABEL_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Memgraph label predicate correlation",
        port: MEMGRAPH_PORT,
        auth: None,
        setup: &LABEL_SETUP,
        cleanup: LABEL_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected,
    });
}
