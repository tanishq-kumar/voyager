#![cfg(feature = "serde")]
//! Live checks for aggressive pruning of subquery and pattern-comprehension variables.
//!
//! The checked statements are built with [`QueryBuilder`] and compiled by Voyager at
//! [`OptimizationLevel::Aggressive`]; only the data-setup statements are written by
//! hand. Neo4j 5.26 and Memgraph are exercised through the `neo4j` Python driver, Apache
//! AGE through `psycopg`, and FalkorDB through the `redis` client, all in the workspace
//! virtualenv because this crate has no driver dependency. The test skips when a port
//! or the virtualenv is missing; `VOYAGER_LIVE_REQUIRED=1` turns a closed port into a
//! failure.
//!
//! Each test uses its own label and relationship names, its own AGE graph, and its
//! own FalkorDB graph key, so the tests can run in parallel without deleting each
//! other's fixtures.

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
use voyager_ogm::emitters::cypher::CypherEmitter;
use voyager_ogm::optimizer::{AstOptimizer, OptimizationLevel};
use voyager_ogm::visitor::AstVisitor;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;
const FALKORDB_COMPREHENSION_GRAPH: &str = "zz_fixopt21_aggressive_comp";
const FALKORDB_LABEL_GRAPH: &str = "zz_fixopt21_aggressive_label";

const AGE_EXISTS_GRAPH: &str = "zz_fixopt21_age_exists";
const AGE_EXISTS_CLEANUP: &str =
    "SELECT * FROM ag_catalog.drop_graph('zz_fixopt21_age_exists', true)";

const AGE_COMPREHENSION_GRAPH: &str = "zz_fixopt21_age_comp";
const AGE_EDGE_GRAPH: &str = "zz_fixopt21_age_edge";
const AGE_EDGE_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_fixopt21_age_edge', true)";
const AGE_EDGE_LABEL: &str = "zz_fixopt21_AgeTagPerson";
const AGE_EDGE_REL: &str = "zz_fixopt21_AGE_TAGGED";

const AGE_OR_GRAPH: &str = "zz_fixopt22_age_or";
const AGE_OR_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_fixopt22_age_or', true)";
const OR_LABEL: &str = "zz_fixopt22_OrPerson";
const OR_BOLT_CLEANUP: &str = "MATCH (n:zz_fixopt22_OrPerson) DETACH DELETE n";
const OR_FIXTURE: &str = "CREATE (one:zz_fixopt22_OrPerson {name: 'match', a: false, b: true, p: false}), (two:zz_fixopt22_OrPerson {name: 'both-true', a: true, b: true, p: true}), (three:zz_fixopt22_OrPerson {name: 'wrong-p', a: true, b: false, p: false})";

const QUANTIFIED_EDGE_GRAPH: &str = "zz_fixopt23_age_quantified";
const QUANTIFIED_EDGE_CLEANUP: &str =
    "SELECT * FROM ag_catalog.drop_graph('zz_fixopt23_age_quantified', true)";
const QUANTIFIED_EDGE_LABEL: &str = "zz_fixopt23_QPerson";
const QUANTIFIED_EDGE_REL: &str = "zz_fixopt23_QKNOWS";
const QUANTIFIED_EDGE_BOLT_CLEANUP: &str = "MATCH (n:zz_fixopt23_QPerson) DETACH DELETE n";
const QUANTIFIED_EDGE_FIXTURE: &str = "CREATE (a:zz_fixopt23_QPerson {name: 'A'}), (b:zz_fixopt23_QPerson {name: 'B'}), (c:zz_fixopt23_QPerson {name: 'C'}) CREATE (a)-[:zz_fixopt23_QKNOWS {tags: ['a'], weight: 10}]->(b), (c)-[:zz_fixopt23_QKNOWS {tags: ['a', 'b'], weight: 10}]->(b), (b)-[:zz_fixopt23_QKNOWS {tags: ['a'], weight: 10}]->(c)";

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

payload = json.load(sys.stdin)
auth = payload.get("auth")
if auth:
    auth = tuple(auth)
engine = payload.get("engine", "bolt")
host = payload.get("host", "127.0.0.1")
port = payload.get("port")
started = time.monotonic()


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
    try:
        from neo4j import GraphDatabase
    except ImportError as exc:
        return {"skip": f"neo4j driver unavailable: {exc}"}
    driver = GraphDatabase.driver(payload["uri"], auth=auth)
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
    finally:
        try:
            with driver.session() as session:
                for statement in payload["cleanup"]:
                    session.run(statement).consume()
        finally:
            driver.close()
    return {"ok": True, "rows": rows, "elapsed": time.monotonic() - started}


def run_falkordb():
    try:
        import redis
    except ImportError as exc:
        return {"skip": f"redis driver unavailable: {exc}"}
    client = redis.Redis(host=host, port=port, decode_responses=True)
    graph = payload["graph"]

    def query(statement, parameters=None):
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
        rows = query(payload["query"], payload.get("parameters") or {})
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
    return {"ok": True, "rows": rows, "elapsed": time.monotonic() - started}


def run_age():
    try:
        import psycopg
    except ImportError as exc:
        return {"skip": f"psycopg driver unavailable: {exc}"}
    user, password = auth if auth else ("postgres", "")
    connection = psycopg.connect(
        host=host,
        port=port,
        dbname="voyager_graph",
        user=user,
        password=password,
        connect_timeout=5,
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
                    connection.commit()
                    return [], []
            if parameters is None:
                cursor.execute(statement)
            else:
                cursor.execute(statement, parameters)
            names = (
                [column.name for column in cursor.description]
                if cursor.description
                else []
            )
            rows = [
                {
                    names[index]: decode_agtype(value)
                    for index, value in enumerate(row)
                }
                for row in cursor.fetchall()
            ]
        connection.commit()
        return names, rows

    try:
        # Every AGE fixture starts by dropping and recreating its graph; the
        # existence check makes that drop safe on a fresh database.
        for statement in payload["setup"]:
            execute(statement)
        statement = payload["query"]
        if "%s" in statement:
            parameters = json.dumps(payload.get("parameters") or {}, sort_keys=True)
            _, rows = execute(statement, (parameters,))
        else:
            _, rows = execute(statement)
    finally:
        try:
            connection.rollback()
        except Exception:
            pass
        try:
            for statement in payload["cleanup"]:
                execute(statement)
        except Exception:
            connection.rollback()
        finally:
            connection.close()
    return {"ok": True, "rows": rows, "elapsed": time.monotonic() - started}


if engine == "falkordb":
    result = run_falkordb()
elif engine == "age":
    result = run_age()
else:
    result = run_bolt()
print(json.dumps(result))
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

/// Runs one compiled statement through the Python driver and returns its rows.
fn run_live(
    port: u16,
    auth: Option<(&str, &str)>,
    graph: &str,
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
    let (engine, graph) = if port == AGE_PORT {
        ("age", "")
    } else if port == FALKORDB_PORT {
        ("falkordb", graph)
    } else {
        ("bolt", "")
    };
    let request = serde_json::json!({
        "uri": format!("bolt://{HOST}:{port}"),
        "engine": engine,
        "graph": graph,
        "host": HOST,
        "port": port,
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

fn aggressive_for(
    build: impl FnOnce(&mut QueryBuilder),
    dialect: Dialect,
) -> Result<(String, HashMap<String, LiteralValue>), String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = CompileOptions::new().with_optimization_level(OptimizationLevel::Aggressive);
    compile(builder, dialect, &options)
        .map(|compiled| (compiled.statement, compiled.parameters))
        .map_err(|error| error.to_string())
}

fn build_exists(builder: &mut QueryBuilder) {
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
}

fn exists_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(build_exists)
}

fn exists_query_for(dialect: Dialect) -> Result<(String, HashMap<String, LiteralValue>), String> {
    aggressive_for(build_exists, dialect)
}

fn build_pattern_comprehension(builder: &mut QueryBuilder) {
    builder.match_node(Some("_u_0"), vec![COMPREHENSION_LABEL]);
    let path = builder.subquery(|q| {
        q.node_var("_u_0")
            .to_types(vec![COMPREHENSION_REL])
            .node(Some("f"), vec![COMPREHENSION_LABEL]);
    });
    let name = builder.prop("f", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder.custom_expr(comprehension, Some("friends"));
}

fn pattern_comprehension_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(build_pattern_comprehension)
}

fn pattern_comprehension_query_for(
    dialect: Dialect,
) -> Result<(String, HashMap<String, LiteralValue>), String> {
    aggressive_for(build_pattern_comprehension, dialect)
}

fn build_label_predicate(builder: &mut QueryBuilder) {
    builder.match_node(Some("_p"), vec![LABEL_PERSON_LABEL]);
    let predicate = builder.label_predicate("_p", vec![LABEL_ADMIN_LABEL.to_string()]);
    builder.where_predicate(predicate);
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("ok"));
}

fn label_predicate_query() -> (String, HashMap<String, LiteralValue>) {
    aggressive_cypher(build_label_predicate)
}

fn label_predicate_query_for(
    dialect: Dialect,
) -> Result<(String, HashMap<String, LiteralValue>), String> {
    aggressive_for(build_label_predicate, dialect)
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
        graph,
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
    let result = match run_live(port, auth, graph, setup, cleanup, statement, parameters) {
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
    /// FalkorDB graph key; empty for every other engine.
    graph: &'a str,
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
        graph: "",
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
        graph: "",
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
        graph: "",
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
        graph: "",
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
        graph: "",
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
        graph: "",
        setup: &LABEL_SETUP,
        cleanup: LABEL_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected,
    });
}

fn age_setup(graph: &str, create: &str) -> Vec<String> {
    vec![
        format!("SELECT * FROM ag_catalog.drop_graph('{graph}', true)"),
        format!("SELECT * FROM ag_catalog.create_graph('{graph}')"),
        format!("SELECT * FROM cypher('{graph}', $$ {create} $$) AS (v agtype)"),
    ]
}

fn setup_refs(setup: &[String]) -> Vec<&str> {
    setup.iter().map(String::as_str).collect()
}

#[test]
fn live_aggressive_exists_on_age_with_falkordb_compile_rejection() {
    let expected = serde_json::json!([{"ok": 1}]);

    let falkordb_error = exists_query_for(Dialect::FalkorDb)
        .expect_err("FalkorDB must reject EXISTS { MATCH ... } at compile time");
    assert!(
        falkordb_error.contains("EXISTS { MATCH ... }"),
        "unexpected FalkorDB rejection: {falkordb_error}"
    );

    let (statement, parameters) = exists_query_for(Dialect::age(AGE_EXISTS_GRAPH))
        .expect("AGE must compile EXISTS { MATCH ... }");
    let setup = age_setup(
        AGE_EXISTS_GRAPH,
        "CREATE (:zz_opt1_ExistsPerson {name: 'Alice'})-[:zz_opt1_EXISTS_KNOWS]->(:zz_opt1_ExistsPerson {name: 'Bob'}), (:zz_opt1_ExistsPerson {name: 'Carol'})",
    );
    let setup = setup_refs(&setup);
    run_case(LiveCase {
        name: "Apache AGE EXISTS correlation",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: "",
        setup: &setup,
        cleanup: AGE_EXISTS_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected,
    });
}

#[test]
fn live_aggressive_pattern_comprehension_on_falkordb() {
    let rows = serde_json::json!([
        {"friends": []},
        {"friends": []},
        {"friends": ["Bob"]},
    ]);

    let (statement, parameters) = pattern_comprehension_query_for(Dialect::FalkorDb)
        .expect("FalkorDB must compile a pattern comprehension");
    run_case(LiveCase {
        name: "FalkorDB pattern comprehension correlation",
        port: FALKORDB_PORT,
        auth: None,
        graph: FALKORDB_COMPREHENSION_GRAPH,
        setup: &COMPREHENSION_SETUP,
        cleanup: COMPREHENSION_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected: rows,
    });

    let age_error = pattern_comprehension_query_for(Dialect::age(AGE_COMPREHENSION_GRAPH))
        .expect_err("AGE must reject pattern comprehensions at compile time");
    assert!(
        age_error.contains("Pattern comprehension"),
        "unexpected AGE rejection: {age_error}"
    );
}

#[test]
fn live_aggressive_label_predicate_on_falkordb() {
    let expected = serde_json::json!([{"ok": 1}]);

    let (statement, parameters) = label_predicate_query_for(Dialect::FalkorDb)
        .expect("FalkorDB must compile a label predicate");
    run_case(LiveCase {
        name: "FalkorDB label predicate correlation",
        port: FALKORDB_PORT,
        auth: None,
        graph: FALKORDB_LABEL_GRAPH,
        setup: &LABEL_SETUP,
        cleanup: LABEL_CLEANUP,
        statement: &statement,
        parameters: &parameters,
        expected,
    });

    // AGE has no two-label vertices, so the fixture behind this query cannot be built
    // there; its label predicate compiles to `label(x) = 'Y'`, which the emitter test
    // covers. This test therefore exercises FalkorDB only.
}

const AGE_EDGE_FIXTURE: &str = "CREATE (a:zz_fixopt21_AgeTagPerson {name: 'Alice', tags: ['a']}), (b:zz_fixopt21_AgeTagPerson {name: 'Bob', tags: ['a', 'b']}), (c:zz_fixopt21_AgeTagPerson {name: 'Carol'}) CREATE (a)-[:zz_fixopt21_AGE_TAGGED {tags: ['a']}]->(b), (c)-[:zz_fixopt21_AGE_TAGGED {tags: ['a', 'b']}]->(b)";
const AGE_EDGE_BOLT_CLEANUP: &str = "MATCH (n:zz_fixopt21_AgeTagPerson) DETACH DELETE n";

fn inline_edge_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec![AGE_EDGE_LABEL])
        .to_with_props(
            vec![AGE_EDGE_REL],
            Some("r"),
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
            )],
        )
        .node(Some("b"), vec![AGE_EDGE_LABEL])
        .field("a", "name", Some("name"));
    builder
}

fn inline_node_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node_with_props(
            Some("a"),
            vec![AGE_EDGE_LABEL],
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
            )],
        )
        .field("a", "name", Some("name"));
    builder
}

fn compile_inline(
    builder: QueryBuilder,
    dialect: Dialect,
) -> (String, HashMap<String, LiteralValue>) {
    let compiled = compile(builder, dialect, &CompileOptions::default())
        .expect("inline property query should compile");
    (compiled.statement, compiled.parameters)
}

#[test]
fn live_age_inline_node_and_edge_maps_use_equality() {
    // Both queries start from user-written inline maps: `to_with_props` for the edge
    // and `node_with_props` for the node. AGE's `@>` containment would return two
    // rows for each; equality returns one. Neo4j already uses equality, so the same
    // query compiled for Cypher is the parity control.
    let (age_edge_statement, age_edge_parameters) =
        compile_inline(inline_edge_builder(), Dialect::age(AGE_EDGE_GRAPH));
    assert!(
        age_edge_statement.contains("WHERE r.tags = $__v0"),
        "AGE must move the inline edge map to a WHERE equality: {age_edge_statement}"
    );
    assert!(
        !age_edge_statement.contains("{tags:"),
        "AGE must not use a containment map for the inline edge property: {age_edge_statement}"
    );
    let (cypher_edge_statement, cypher_edge_parameters) =
        compile_inline(inline_edge_builder(), Dialect::Cypher);
    assert!(
        cypher_edge_statement.contains("{tags: $__v0}"),
        "Cypher keeps the inline edge map as the parity control: {cypher_edge_statement}"
    );

    let (age_node_statement, age_node_parameters) =
        compile_inline(inline_node_builder(), Dialect::age(AGE_EDGE_GRAPH));
    assert!(
        age_node_statement.contains("WHERE a.tags = $__v0"),
        "AGE must move the inline node map to a WHERE equality: {age_node_statement}"
    );
    assert!(
        !age_node_statement.contains("{tags:"),
        "AGE must not use a containment map for the inline node property: {age_node_statement}"
    );
    let (cypher_node_statement, cypher_node_parameters) =
        compile_inline(inline_node_builder(), Dialect::Cypher);
    assert!(
        cypher_node_statement.contains("{tags: $__v0}"),
        "Cypher keeps the inline node map as the parity control: {cypher_node_statement}"
    );

    let expected = serde_json::json!([{"name": "Alice"}]);
    let age_setup_statements = age_setup(AGE_EDGE_GRAPH, AGE_EDGE_FIXTURE);
    let age_setup_statements = setup_refs(&age_setup_statements);
    run_case(LiveCase {
        name: "Apache AGE inline list-valued edge equality",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: "",
        setup: &age_setup_statements,
        cleanup: AGE_EDGE_CLEANUP,
        statement: &age_edge_statement,
        parameters: &age_edge_parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Neo4j 5.26 inline list-valued edge equality",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[AGE_EDGE_FIXTURE],
        cleanup: AGE_EDGE_BOLT_CLEANUP,
        statement: &cypher_edge_statement,
        parameters: &cypher_edge_parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Apache AGE inline list-valued node equality",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: "",
        setup: &age_setup_statements,
        cleanup: AGE_EDGE_CLEANUP,
        statement: &age_node_statement,
        parameters: &age_node_parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Neo4j 5.26 inline list-valued node equality",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[AGE_EDGE_FIXTURE],
        cleanup: AGE_EDGE_BOLT_CLEANUP,
        statement: &cypher_node_statement,
        parameters: &cypher_node_parameters,
        expected,
    });
}

fn or_expression_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    let left = builder.prop("n", "a");
    let right = builder.prop("n", "b");
    let value = builder.binary_expr(left, BinaryOp::Or, right);
    builder
        .r#match()
        .node_with_prop_exprs(Some("n"), vec![OR_LABEL], vec![("p", value)])
        .field("n", "name", Some("name"));
    builder
}

#[test]
fn live_age_inline_map_expression_value_keeps_parentheses() {
    // The inline map `{p: n.a OR n.b}` evaluates the OR as the whole value on
    // Neo4j. Inline on AGE it parsed as `(p = n.a) OR n.b` and returned two rows;
    // moving it must keep the value parenthesised and return Neo4j's single row.
    let (age_statement, age_parameters) =
        compile_inline(or_expression_builder(), Dialect::age(AGE_OR_GRAPH));
    assert!(
        age_statement.contains("WHERE n.p = (n.a OR n.b)"),
        "AGE must parenthesise a non-atom moved value: {age_statement}"
    );
    let (cypher_statement, cypher_parameters) =
        compile_inline(or_expression_builder(), Dialect::Cypher);
    assert!(
        cypher_statement.contains("{p: n.a OR n.b}"),
        "Cypher keeps the inline map as the parity control: {cypher_statement}"
    );

    let expected = serde_json::json!([{"name": "both-true"}]);
    let age_setup_statements = age_setup(AGE_OR_GRAPH, OR_FIXTURE);
    let age_setup_statements = setup_refs(&age_setup_statements);
    run_case(LiveCase {
        name: "Apache AGE inline map OR value precedence",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: "",
        setup: &age_setup_statements,
        cleanup: AGE_OR_CLEANUP,
        statement: &age_statement,
        parameters: &age_parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Neo4j 5.26 inline map OR value precedence",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[OR_FIXTURE],
        cleanup: OR_BOLT_CLEANUP,
        statement: &cypher_statement,
        parameters: &cypher_parameters,
        expected,
    });
}

fn quantified_edge_builder() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec![QUANTIFIED_EDGE_LABEL])
        .to_with_props(
            vec![QUANTIFIED_EDGE_REL],
            Some("r"),
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
            )],
        )
        .hops(1, 3)
        .node(Some("b"), vec![QUANTIFIED_EDGE_LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
    builder
}

#[test]
fn live_age_quantified_edge_map_matches_neo4j() {
    // The query starts from a user-written inline map on a variable-length edge.
    // Main kept that map inline and AGE recovered 7 paths; the equality the map means
    // is Neo4j's 3 paths, which the size-comprehension rewrite reproduces.
    let (age_statement, age_parameters) = compile_inline(
        quantified_edge_builder(),
        Dialect::age(QUANTIFIED_EDGE_GRAPH),
    );
    assert!(
        age_statement.contains("size([__age_c0 IN r WHERE __age_c0.tags = $__v0]) = size(r)"),
        "AGE must move a quantified edge map to a size predicate: {age_statement}"
    );
    assert!(
        !age_statement.contains("{tags:"),
        "AGE must not leave the quantified edge map inline: {age_statement}"
    );
    let (cypher_statement, cypher_parameters) =
        compile_inline(quantified_edge_builder(), Dialect::Cypher);
    assert!(
        cypher_statement.contains("{tags: $__v0}"),
        "Cypher keeps the inline map as the parity control: {cypher_statement}"
    );

    let expected = serde_json::json!([
        {"a_name": "A", "b_name": "B"},
        {"a_name": "A", "b_name": "C"},
        {"a_name": "B", "b_name": "C"},
    ]);
    let age_setup_statements = age_setup(QUANTIFIED_EDGE_GRAPH, QUANTIFIED_EDGE_FIXTURE);
    let age_setup_statements = setup_refs(&age_setup_statements);
    run_case(LiveCase {
        name: "Apache AGE quantified edge inline map",
        port: AGE_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: "",
        setup: &age_setup_statements,
        cleanup: QUANTIFIED_EDGE_CLEANUP,
        statement: &age_statement,
        parameters: &age_parameters,
        expected: expected.clone(),
    });
    run_case(LiveCase {
        name: "Neo4j 5.26 quantified edge inline map",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[QUANTIFIED_EDGE_FIXTURE],
        cleanup: QUANTIFIED_EDGE_BOLT_CLEANUP,
        statement: &cypher_statement,
        parameters: &cypher_parameters,
        expected,
    });
}
