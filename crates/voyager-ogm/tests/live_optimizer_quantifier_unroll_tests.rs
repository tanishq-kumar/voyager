#![cfg(feature = "serde")]
//! Live equivalence checks for anonymous `*1..1` unrolling.
//!
//! Every statement under test is built with [`QueryBuilder`] and compiled by Voyager
//! with the rule on and off; only the data-setup statements are written by hand.
//! Statements are executed through the vendor Python clients in the workspace
//! virtualenv because this crate has no driver dependency. Neo4j 5.26, Memgraph,
//! FalkorDB and Apache AGE compare the rule-on row multiset with the rule-off row
//! multiset; PostgreSQL 19 compares the rule-on rows with Neo4j's and accepts that
//! the rule-off text is rejected. The tests skip when a port, the workspace
//! virtualenv, or a vendor Python module is missing; `VOYAGER_LIVE_REQUIRED=1`
//! turns any of those missing dependencies or a closed port into a failure.
//!
//! Each engine uses its own graph or label names with the `zz_fixopt31_` prefix and
//! removes them in a `finally` block.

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
use voyager_ogm::optimizer::OptimizerRule;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const NEO4J_2026_PORT: u16 = 7691;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;
const PG19_PORT: u16 = 5456;

const LABEL: &str = "zz_fixopt31_QuPerson";
const REL: &str = "zz_fixopt31_QU_KNOWS";
const REL2: &str = "zz_fixopt31_QU_LIKES";
const AGE_GRAPH: &str = "zz_fixopt31_qu_age";
const FALKORDB_GRAPH: &str = "zz_fixopt31_qu_falkor";
const PG_GRAPH: &str = "zz_fixopt31_qu_graph";

const BOLT_CLEANUP: &str = "MATCH (n:zz_fixopt31_QuPerson) DETACH DELETE n";
const BOLT_FIXTURE: &str = "CREATE (a:zz_fixopt31_QuPerson {name: 'A', since: 2020, tags: ['pa']}), (b:zz_fixopt31_QuPerson {name: 'B', since: 2020, tags: ['pb']}), (c:zz_fixopt31_QuPerson {name: 'C', since: 2021, tags: ['pc']}), (d:zz_fixopt31_QuPerson {name: 'D', since: 2021, tags: ['pd']}), (e:zz_fixopt31_QuPerson {name: 'E', since: 2022, tags: ['pe']}) CREATE (a)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['x']}]->(b), (a)-[:zz_fixopt31_QU_KNOWS {since: 2021, tags: ['y']}]->(b), (b)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['x']}]->(b), (b)-[:zz_fixopt31_QU_KNOWS {since: 2021, tags: ['y']}]->(c), (c)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['y']}]->(b), (a)-[:zz_fixopt31_QU_KNOWS {since: 2022, tags: ['y']}]->(c), (c)-[:zz_fixopt31_QU_LIKES {since: 2023, tags: ['y']}]->(d)";

const AGE_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_fixopt31_qu_age', true)";
const AGE_SETUP: &[&str] = &[
    "SELECT * FROM ag_catalog.create_graph('zz_fixopt31_qu_age')",
    r#"SELECT * FROM cypher('zz_fixopt31_qu_age', $$ CREATE (a:zz_fixopt31_QuPerson {name: 'A', since: 2020, tags: ['pa']}), (b:zz_fixopt31_QuPerson {name: 'B', since: 2020, tags: ['pb']}), (c:zz_fixopt31_QuPerson {name: 'C', since: 2021, tags: ['pc']}), (d:zz_fixopt31_QuPerson {name: 'D', since: 2021, tags: ['pd']}), (e:zz_fixopt31_QuPerson {name: 'E', since: 2022, tags: ['pe']}) CREATE (a)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['x']}]->(b), (a)-[:zz_fixopt31_QU_KNOWS {since: 2021, tags: ['y']}]->(b), (b)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['x']}]->(b), (b)-[:zz_fixopt31_QU_KNOWS {since: 2021, tags: ['y']}]->(c), (c)-[:zz_fixopt31_QU_KNOWS {since: 2020, tags: ['y']}]->(b), (a)-[:zz_fixopt31_QU_KNOWS {since: 2022, tags: ['y']}]->(c), (c)-[:zz_fixopt31_QU_LIKES {since: 2023, tags: ['y']}]->(d) $$) AS (result agtype)"#,
];

const PG19_CLEANUP: &[&str] = &[
    "DROP PROPERTY GRAPH IF EXISTS zz_fixopt31_qu_graph",
    "DROP TABLE IF EXISTS zz_fixopt31_qu_likes CASCADE",
    "DROP TABLE IF EXISTS zz_fixopt31_qu_knows CASCADE",
    "DROP TABLE IF EXISTS zz_fixopt31_qu_person CASCADE",
];
const PG19_SETUP: &[&str] = &[
    "CREATE TABLE zz_fixopt31_qu_person (id INT PRIMARY KEY, name TEXT NOT NULL, since INT NOT NULL, tags TEXT[] NOT NULL)",
    "CREATE TABLE zz_fixopt31_qu_knows (id INT PRIMARY KEY, from_id INT REFERENCES zz_fixopt31_qu_person(id), to_id INT REFERENCES zz_fixopt31_qu_person(id), since INT NOT NULL, tags TEXT[] NOT NULL)",
    "CREATE TABLE zz_fixopt31_qu_likes (id INT PRIMARY KEY, from_id INT REFERENCES zz_fixopt31_qu_person(id), to_id INT REFERENCES zz_fixopt31_qu_person(id), since INT NOT NULL, tags TEXT[] NOT NULL)",
    "INSERT INTO zz_fixopt31_qu_person VALUES (1, 'A', 2020, '{pa}'), (2, 'B', 2020, '{pb}'), (3, 'C', 2021, '{pc}'), (4, 'D', 2021, '{pd}'), (5, 'E', 2022, '{pe}')",
    "INSERT INTO zz_fixopt31_qu_knows VALUES (1, 1, 2, 2020, '{x}'), (2, 1, 2, 2021, '{y}'), (3, 2, 2, 2020, '{x}'), (4, 2, 3, 2021, '{y}'), (5, 3, 2, 2020, '{y}'), (6, 1, 3, 2022, '{y}')",
    "INSERT INTO zz_fixopt31_qu_likes VALUES (1, 3, 4, 2023, '{y}')",
    "CREATE PROPERTY GRAPH zz_fixopt31_qu_graph VERTEX TABLES (zz_fixopt31_qu_person LABEL \"zz_fixopt31_QuPerson\" PROPERTIES (name, since, tags)) EDGE TABLES (zz_fixopt31_qu_knows SOURCE KEY (from_id) REFERENCES zz_fixopt31_qu_person (id) DESTINATION KEY (to_id) REFERENCES zz_fixopt31_qu_person (id) LABEL \"zz_fixopt31_QU_KNOWS\" PROPERTIES (since, tags), zz_fixopt31_qu_likes SOURCE KEY (from_id) REFERENCES zz_fixopt31_qu_person (id) DESTINATION KEY (to_id) REFERENCES zz_fixopt31_qu_person (id) LABEL \"zz_fixopt31_QU_LIKES\" PROPERTIES (since, tags))",
];
const DUCKPGQ_SETUP: &[&str] = &[
    "CREATE TABLE zz_fixopt31_qu_person (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL, since INTEGER NOT NULL, tags VARCHAR[] NOT NULL)",
    "CREATE TABLE zz_fixopt31_qu_knows (id INTEGER, from_id INTEGER, to_id INTEGER, since INTEGER NOT NULL, tags VARCHAR[] NOT NULL)",
    "CREATE TABLE zz_fixopt31_qu_likes (id INTEGER, from_id INTEGER, to_id INTEGER, since INTEGER NOT NULL, tags VARCHAR[] NOT NULL)",
    "INSERT INTO zz_fixopt31_qu_person VALUES (1, 'A', 2020, ['pa']), (2, 'B', 2020, ['pb']), (3, 'C', 2021, ['pc']), (4, 'D', 2021, ['pd']), (5, 'E', 2022, ['pe'])",
    "INSERT INTO zz_fixopt31_qu_knows VALUES (1, 1, 2, 2020, ['x']), (2, 1, 2, 2021, ['y']), (3, 2, 2, 2020, ['x']), (4, 2, 3, 2021, ['y']), (5, 3, 2, 2020, ['y']), (6, 1, 3, 2022, ['y'])",
    "INSERT INTO zz_fixopt31_qu_likes VALUES (1, 3, 4, 2023, ['y'])",
    "CREATE PROPERTY GRAPH zz_fixopt31_qu_graph VERTEX TABLES (zz_fixopt31_qu_person LABEL \"zz_fixopt31_QuPerson\") EDGE TABLES (zz_fixopt31_qu_knows SOURCE KEY (from_id) REFERENCES zz_fixopt31_qu_person (id) DESTINATION KEY (to_id) REFERENCES zz_fixopt31_qu_person (id) LABEL \"zz_fixopt31_QU_KNOWS\", zz_fixopt31_qu_likes SOURCE KEY (from_id) REFERENCES zz_fixopt31_qu_person (id) DESTINATION KEY (to_id) REFERENCES zz_fixopt31_qu_person (id) LABEL \"zz_fixopt31_QU_LIKES\")",
];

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

fn compile_query(
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
    rule_enabled: bool,
) -> Result<(String, Value), String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = if rule_enabled {
        CompileOptions::default()
    } else {
        CompileOptions::default().without_rule(OptimizerRule::QuantifierUnrollSingleHop)
    };
    let options = if matches!(dialect, Dialect::SqlPgq | Dialect::DuckPgq) {
        options.with_graph_name(PG_GRAPH)
    } else {
        options
    };
    compile(builder, dialect, &options)
        .map(|compiled| (compiled.statement, parameters_to_json(&compiled.parameters)))
        .map_err(|error| error.to_string())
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

/// Runs DuckPGQ statements in an in-memory connection, recording a per-statement error.
const DUCKPGQ_PROBE_PYTHON: &str = r#"
import json
import re
import sys
import time

try:
    import duckdb
except ImportError as error:
    print(json.dumps({"skip": str(error)}))
    raise SystemExit(0)

payload = json.load(sys.stdin)
connection = duckdb.connect(config={"allow_unsigned_extensions": "true"})
results = {}
try:
    try:
        connection.execute("LOAD 'duckpgq';")
    except Exception:
        connection.execute("INSTALL duckpgq FROM community;")
        connection.execute("LOAD 'duckpgq';")
    connection.execute("SET active_grammar_extensions = ['duckpgq'];")
    for statement in payload["setup"]:
        connection.execute(statement)
    for item in payload["queries"]:
        statement = item["statement"]
        parameters = item.get("parameters") or {}
        names = re.findall(r"\$__v(\d+)", statement)
        values = tuple(parameters[f"__v{name}"] for name in names) if names else None
        if names:
            statement = re.sub(r"\$__v\d+", "?", statement)
        started = time.monotonic()
        try:
            cursor = (
                connection.execute(statement, values)
                if values
                else connection.execute(statement)
            )
            rows = [list(row) for row in cursor.fetchall()]
            results[item["name"]] = {
                "rows": rows,
                "error": None,
                "elapsed": time.monotonic() - started,
            }
        except Exception as error:
            results[item["name"]] = {
                "rows": [],
                "error": f"{type(error).__name__}: {error}",
                "elapsed": time.monotonic() - started,
            }
finally:
    connection.close()
print(json.dumps({"results": results}))
"#;

/// One DuckPGQ statement result, with the server error kept instead of aborting the run.
struct DuckProbeResult {
    rows: Vec<Vec<Value>>,
    error: Option<String>,
    elapsed: f64,
}

fn run_duckpgq_probe(
    setup: &[&str],
    queries: &[(&str, &str, Value)],
) -> Result<HashMap<String, DuckProbeResult>, String> {
    let python =
        python_path().ok_or_else(|| "SKIP: workspace .venv/bin/python is missing".to_string())?;
    let request = serde_json::json!({
        "setup": setup,
        "queries": queries.iter().map(|(name, statement, parameters)| serde_json::json!({
            "name": name,
            "statement": statement,
            "parameters": parameters,
        })).collect::<Vec<_>>(),
    });
    let mut command = Command::new(python);
    command
        .arg("-c")
        .arg(DUCKPGQ_PROBE_PYTHON)
        .env("PYTHONUNBUFFERED", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| error.to_string())?;
    let mut stdin = child.stdin.take().ok_or("python stdin unavailable")?;
    let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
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
        let error = result["error"].as_str().map(str::to_string);
        let elapsed = result["elapsed"].as_f64().unwrap_or_default();
        results.insert(
            name.clone(),
            DuckProbeResult {
                rows,
                error,
                elapsed,
            },
        );
    }
    Ok(results)
}

fn sorted_rows(rows: &[Vec<Value>]) -> Vec<String> {
    let mut sorted: Vec<String> = rows
        .iter()
        .map(|row| serde_json::to_string(row).unwrap_or_default())
        .collect();
    sorted.sort();
    sorted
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

/// Builds a single anonymous `*1..1` hop followed by a projection.
fn build_positive(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds an `OPTIONAL MATCH` with an anonymous `*1..1` hop.
fn build_optional(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    builder
        .optional_match()
        .node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL]);
    builder
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds a chain that mixes an anonymous `*1..1` edge with a plain edge.
fn build_mixed_chain(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .node(Some("c"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("c", "name", Some("c_name"));
}

/// Builds an anonymous `*1..1` edge with an inline property map.
fn build_inline_map(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_with_props(vec![REL], None::<String>, vec![("since", 2020i64)])
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds `WHERE EXISTS { MATCH (a)-[:REL*1..1]->(b) }`.
fn build_exists(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec![REL])
            .hops(1, 1)
            .node(Some("b"), vec![LABEL]);
    });
    let exists = builder.exists_subquery(path);
    builder.where_expr(exists);
    builder.field("a", "name", Some("a_name"));
}

fn build_inline_list(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_with_props(
            vec![REL],
            None::<String>,
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("x".to_string())]),
            )],
        )
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_inline_null(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_with_props(
            vec![REL],
            None::<String>,
            vec![("tags", LiteralValue::Null)],
        )
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds an anonymous start node with an inline scalar property map.
fn build_inline_start_node_map(builder: &mut QueryBuilder) {
    builder
        .node_with_props(None::<String>, vec![LABEL], vec![("since", 2020i64)])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("b", "name", Some("b_name"));
}

/// Builds an anonymous start node with an inline list property map.
fn build_inline_start_node_list(builder: &mut QueryBuilder) {
    builder
        .node_with_props(
            None::<String>,
            vec![LABEL],
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("pa".to_string())]),
            )],
        )
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("b", "name", Some("b_name"));
}

/// Builds an anonymous target node with an inline scalar property map.
fn build_inline_target_node_map(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node_with_props(None::<String>, vec![LABEL], vec![("since", 2020i64)])
        .field("a", "name", Some("a_name"));
}

/// Builds an anonymous target node with an inline list property map.
fn build_inline_target_node_list(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node_with_props(
            None::<String>,
            vec![LABEL],
            vec![(
                "tags",
                LiteralValue::List(vec![LiteralValue::String("pc".to_string())]),
            )],
        )
        .field("a", "name", Some("a_name"));
}

fn build_count(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec![REL])
            .hops(1, 1)
            .node(Some("b"), vec![LABEL]);
    });
    let count = builder.count_subquery(path);
    let zero = builder.literal(0i64);
    let at_least_one = builder.binary_expr(count, voyager_ogm::ast::BinaryOp::Gt, zero);
    builder.where_expr(at_least_one);
    builder.field("a", "name", Some("a_name"));
}

fn build_two_patterns(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL]);
    builder
        .node(Some("b"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("c"), vec![LABEL]);
    builder
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"))
        .field("c", "name", Some("c_name"));
}

fn build_directed_self_loop(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("a"), vec![LABEL])
        .field("a", "name", Some("a_name"));
}

fn build_undirected_self_loop(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .edge(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("a"), vec![LABEL])
        .field("a", "name", Some("a_name"));
}

fn build_undirected(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .edge(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_reciprocal(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("a"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_edge_disjunction(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_expr(
            LabelExpression::or(LabelExpression::label(REL), LabelExpression::label(REL2)),
            None::<String>,
        )
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_edge_negation(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_expr(
            LabelExpression::Not(Box::new(LabelExpression::label(REL))),
            None::<String>,
        )
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_edge_wildcard(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_expr(LabelExpression::Wildcard, None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_pattern_comprehension_guard(builder: &mut QueryBuilder) {
    builder.match_node(Some("a"), vec![LABEL]);
    let path = builder.subquery(|subquery| {
        subquery
            .node_var("a")
            .to_types(vec![REL])
            .hops(1, 1)
            .node(Some("b"), vec![LABEL]);
    });
    let name = builder.prop("b", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder.custom_expr(comprehension, Some("friends"));
    builder.field("a", "name", Some("a_name"));
}

fn build_named_edge(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .hops(1, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_path_variable(builder: &mut QueryBuilder) {
    builder
        .r#match()
        .path_variable("p")
        .node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 1)
        .node(Some("b"), vec![LABEL]);
    builder
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_zero_to_one(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(0, 1)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_one_to_two(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(1, 2)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_two_to_two(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops(2, 2)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

fn build_unbounded(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], None::<String>)
        .hops_opt(Some(1), None::<u32>)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds an anonymous edge with an inline map and a quantifier above one hop.
fn build_quantified_edge_map_anonymous(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_with_props(vec![REL], None::<String>, vec![("since", 2020i64)])
        .hops(1, 2)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

/// Builds a user-named edge with an inline map and a quantifier above one hop.
fn build_quantified_edge_map_named(builder: &mut QueryBuilder) {
    builder
        .match_node(Some("a"), vec![LABEL])
        .to_with_props(vec![REL], Some("e0"), vec![("since", 2020i64)])
        .hops(1, 2)
        .node(Some("b"), vec![LABEL])
        .field("a", "name", Some("a_name"))
        .field("b", "name", Some("b_name"));
}

type ShapeBuilder = fn(&mut QueryBuilder);

const POSITIVE_SHAPES: &[(&str, ShapeBuilder)] = &[
    ("positive", build_positive),
    ("optional", build_optional),
    ("mixed_chain", build_mixed_chain),
    ("inline_map", build_inline_map),
    ("inline_list", build_inline_list),
    ("inline_null", build_inline_null),
    ("inline_start_node_map", build_inline_start_node_map),
    ("inline_start_node_list", build_inline_start_node_list),
    ("inline_target_node_map", build_inline_target_node_map),
    ("inline_target_node_list", build_inline_target_node_list),
    ("exists", build_exists),
    ("count", build_count),
    ("two_patterns", build_two_patterns),
    ("directed_self_loop", build_directed_self_loop),
    ("undirected_self_loop", build_undirected_self_loop),
    ("undirected", build_undirected),
    ("reciprocal", build_reciprocal),
    ("edge_disjunction", build_edge_disjunction),
    ("edge_negation", build_edge_negation),
    ("edge_wildcard", build_edge_wildcard),
];

const NEGATIVE_SHAPES: &[(&str, ShapeBuilder)] = &[
    ("named_edge", build_named_edge),
    ("path_variable", build_path_variable),
    ("zero_to_one", build_zero_to_one),
    ("one_to_two", build_one_to_two),
    ("two_to_two", build_two_to_two),
    ("unbounded", build_unbounded),
    ("pattern_comprehension", build_pattern_comprehension_guard),
];

/// Adds one rule-on and one rule-off query per shape that both sides can compile.
fn add_comparison_queries(
    queries: &mut Vec<Query>,
    comparisons: &mut Vec<String>,
    name: &str,
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
) {
    let on = compile_query(build, dialect.clone(), true);
    let off = compile_query(build, dialect, false);
    match (on, off) {
        (Ok((on_statement, on_parameters)), Ok((off_statement, off_parameters))) => {
            let on_name = format!("{name}__on");
            let off_name = format!("{name}__off");
            queries.push(Query {
                name: on_name.clone(),
                statement: on_statement,
                parameters: on_parameters,
            });
            queries.push(Query {
                name: off_name,
                statement: off_statement,
                parameters: off_parameters,
            });
            comparisons.push(on_name);
        }
        (Ok((on_statement, on_parameters)), Err(_)) => {
            let on_name = format!("{name}__on");
            queries.push(Query {
                name: on_name.clone(),
                statement: on_statement,
                parameters: on_parameters,
            });
            comparisons.push(on_name);
        }
        (Err(on), Err(off)) => {
            println!("[SKIP] {name}: engine rejects both texts ({on} | {off})");
        }
        (Err(error), Ok(_)) => {
            panic!("{name}: the rule broke a query the disabled run accepted: {error}")
        }
    }
}

/// Adds one rule-on query for a shape whose rule-off text the server rejects.
fn add_rule_on_query(
    queries: &mut Vec<Query>,
    comparisons: &mut Vec<String>,
    name: &str,
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
) {
    match compile_query(build, dialect, true) {
        Ok((statement, parameters)) => {
            let on_name = format!("{name}__on");
            queries.push(Query {
                name: on_name.clone(),
                statement,
                parameters,
            });
            comparisons.push(on_name);
        }
        Err(error) => println!("[SKIP] {name}: the rule-on text does not compile ({error})"),
    }
}

fn assert_pattern_comprehensions_stay_quantified(queries: &[Query]) {
    for query in queries.iter().filter(|query| {
        query.name.contains("pattern_comprehension__on")
            || query.name.contains("pattern_comprehension__off")
    }) {
        assert!(
            query.statement.contains("*1..1")
                || query.statement.contains("{1,1}")
                || query.statement.contains("{1, 1}"),
            "{}: a pattern comprehension must keep its quantifier: {}",
            query.name,
            query.statement
        );
    }
}

fn shape_from_on_name(on_name: &str) -> &str {
    let name = on_name.strip_suffix("__on").unwrap_or(on_name);
    name.split_once('_').map_or(name, |(_, shape)| shape)
}

/// Pinned PostgreSQL 19 rule-on row counts.
///
/// PostgreSQL 19 uses walk semantics, so `mixed_chain` (a self-loop in a mixed
/// chain) and `reciprocal` (a repeated edge in two hops) return one more row than
/// Neo4j's trail semantics. Both counts are pinned; the other shapes must match
/// Neo4j row-for-row.
fn expected_pg19_rows(shape: &str) -> Option<usize> {
    match shape {
        "positive" => Some(6),
        "mixed_chain" => Some(10),
        "inline_map" => Some(3),
        "inline_list" => Some(2),
        "inline_null" => Some(0),
        "inline_start_node_map" => Some(5),
        "inline_start_node_list" => Some(3),
        "inline_target_node_map" => Some(4),
        "inline_target_node_list" => Some(2),
        "directed_self_loop" => Some(1),
        "undirected_self_loop" => Some(1),
        "undirected" => Some(11),
        "reciprocal" => Some(3),
        "edge_disjunction" => Some(7),
        _ => None,
    }
}

/// Pinned raw row counts per engine and shape: `(rule-on, rule-off)`.
///
/// The fixture has a self-loop and reciprocal edges, so Memgraph's
/// variable-length expansion returns extra rows for the undirected shapes while
/// the unrolled plain hop matches Neo4j. Those documented divergences are pinned
/// here instead of being compared row-for-row.
fn expected_counts(engine: &str, shape: &str) -> Option<(usize, Option<usize>)> {
    let neo4j_compatible = match shape {
        "positive" => (6, Some(6)),
        "optional" => (8, Some(8)),
        "mixed_chain" => (9, Some(9)),
        "inline_map" => (3, Some(3)),
        "inline_list" => (2, Some(2)),
        "inline_null" => (0, Some(0)),
        "inline_start_node_map" => (5, Some(5)),
        "inline_start_node_list" => (3, Some(3)),
        "inline_target_node_map" => (4, Some(4)),
        "inline_target_node_list" => (2, Some(2)),
        "exists" => (3, Some(3)),
        "count" => (3, Some(3)),
        "two_patterns" => (10, Some(10)),
        "directed_self_loop" => (1, Some(1)),
        "undirected_self_loop" => (1, Some(1)),
        "undirected" => (11, Some(11)),
        "reciprocal" => (2, Some(2)),
        "edge_disjunction" => (7, Some(7)),
        "named_edge" => (6, Some(6)),
        "path_variable" => (6, Some(6)),
        "zero_to_one" => (11, Some(11)),
        "one_to_two" => (15, Some(15)),
        "two_to_two" => (9, Some(9)),
        "unbounded" => (29, Some(29)),
        "pattern_comprehension" => (5, Some(5)),
        _ => return None,
    };

    match engine {
        "Neo4j 5.26" => Some(neo4j_compatible),
        "Neo4j 2026.04" => match shape {
            "edge_negation" => Some((1, None)),
            "edge_wildcard" => Some((7, None)),
            _ => Some(neo4j_compatible),
        },
        "Memgraph" => match shape {
            "undirected_self_loop" => Some((1, Some(2))),
            "undirected" => Some((11, Some(12))),
            _ => Some(neo4j_compatible),
        },
        "Relate" => Some(neo4j_compatible),
        "Apache AGE" => match shape {
            "edge_disjunction" | "pattern_comprehension" => None,
            _ => Some(neo4j_compatible),
        },
        "FalkorDB" => match shape {
            "positive" => Some((5, Some(5))),
            "optional" => Some((7, Some(7))),
            "mixed_chain" => Some((8, Some(8))),
            "inline_map" => Some((3, Some(3))),
            "inline_list" => Some((2, Some(2))),
            "inline_null" => Some((0, Some(0))),
            "inline_start_node_map" => Some((4, Some(4))),
            "inline_start_node_list" => Some((2, Some(2))),
            "inline_target_node_map" => Some((3, Some(3))),
            "inline_target_node_list" => Some((2, Some(2))),
            "two_patterns" => Some((8, Some(8))),
            "directed_self_loop" => Some((1, Some(1))),
            "undirected_self_loop" => Some((1, Some(1))),
            "undirected" => Some((9, Some(9))),
            "reciprocal" => Some((3, Some(3))),
            "edge_disjunction" => Some((6, Some(6))),
            "named_edge" => Some((5, Some(5))),
            "path_variable" => Some((6, Some(6))),
            "zero_to_one" => Some((11, Some(11))),
            "one_to_two" => Some((15, Some(15))),
            "two_to_two" => Some((9, Some(9))),
            "unbounded" => Some((29, Some(29))),
            "pattern_comprehension" => Some((5, Some(5))),
            _ => None,
        },
        "DuckPGQ" => match shape {
            "positive" => Some((6, Some(6))),
            "mixed_chain" => Some((10, Some(10))),
            "inline_map" => Some((3, Some(3))),
            "inline_list" => Some((2, Some(2))),
            "inline_null" => Some((0, Some(0))),
            "inline_start_node_map" => Some((5, Some(5))),
            "inline_start_node_list" => Some((3, Some(3))),
            "inline_target_node_map" => Some((4, Some(4))),
            "inline_target_node_list" => Some((2, Some(2))),
            "two_patterns" => Some((10, Some(10))),
            "directed_self_loop" => Some((1, Some(1))),
            "undirected_self_loop" => Some((1, Some(1))),
            "undirected" => Some((11, Some(11))),
            "reciprocal" => Some((3, Some(3))),
            "named_edge" => Some((6, Some(6))),
            "zero_to_one" => Some((6, Some(6))),
            "one_to_two" => Some((6, Some(6))),
            "two_to_two" => Some((6, Some(6))),
            _ => None,
        },
        _ => None,
    }
}

fn compare_rule_on_off(
    name: &str,
    results: &HashMap<String, QueryResult>,
    comparisons: &[String],
    neo4j_reference: Option<&HashMap<String, QueryResult>>,
) {
    for on_name in comparisons {
        let off_name = on_name.replace("__on", "__off");
        let shape = shape_from_on_name(on_name);
        let Some(on) = results.get(on_name) else {
            panic!("{name}: missing {on_name} result");
        };
        if let Some((on_expected, _)) = expected_counts(name, shape) {
            assert_eq!(
                on.rows.len(),
                on_expected,
                "{name} {on_name}: unexpected rule-on row count"
            );
        }
        let Some(off) = results.get(&off_name) else {
            println!("[COUNT] {name}|{on_name}: on={}", on.rows.len());
            // The rule-off text did not compile; the rule fixed an engine error.
            continue;
        };
        println!(
            "[COUNT] {name}|{on_name}: on={} off={}",
            on.rows.len(),
            off.rows.len()
        );
        if let Some((_, Some(off_expected))) = expected_counts(name, shape) {
            assert_eq!(
                off.rows.len(),
                off_expected,
                "{name} {on_name}: unexpected rule-off row count"
            );
        }
        if name == "Memgraph" && matches!(shape, "undirected" | "undirected_self_loop") {
            let reference = neo4j_reference
                .and_then(|reference| reference.get(on_name))
                .unwrap_or_else(|| {
                    panic!("{name} {on_name}: missing Neo4j reference rows for the divergence")
                });
            assert_eq!(
                sorted_rows(&on.rows),
                sorted_rows(&reference.rows),
                "{name} {on_name}: rule-on rows must match Neo4j"
            );
            continue;
        }
        assert_eq!(
            sorted_rows(&on.rows),
            sorted_rows(&off.rows),
            "{name} {on_name}: rule-on rows differ from rule-off rows"
        );
    }
}

#[test]
fn live_anonymous_single_hop_matches_the_unoptimized_rows() {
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
        ("Memgraph", "bolt", MEMGRAPH_PORT, None, "", Dialect::Cypher),
        (
            "FalkorDB",
            "falkordb",
            FALKORDB_PORT,
            None,
            FALKORDB_GRAPH,
            Dialect::FalkorDb,
        ),
        (
            "Apache AGE",
            "age",
            AGE_PORT,
            Some(("postgres", "voyagerpass123")),
            AGE_GRAPH,
            Dialect::age(AGE_GRAPH),
        ),
    ];

    let mut neo4j_reference: Option<HashMap<String, QueryResult>> = None;
    for (name, engine, port, auth, graph, dialect) in engines {
        if skip_or_fail(name, port) {
            continue;
        }
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        for (shape, build) in POSITIVE_SHAPES.iter().chain(NEGATIVE_SHAPES) {
            if matches!(*shape, "edge_negation" | "edge_wildcard") {
                if dialect != Dialect::Cypher25 {
                    println!(
                        "[SKIP] {engine} {shape}: only Cypher 25 supports that type expression"
                    );
                    continue;
                }
                // The server rejects the quantified type expression, so only the
                // unrolled text is executed; that is the positive case for the rule.
                add_rule_on_query(
                    &mut queries,
                    &mut comparisons,
                    &format!("{engine}_{shape}"),
                    *build,
                    dialect.clone(),
                );
                continue;
            }
            add_comparison_queries(
                &mut queries,
                &mut comparisons,
                &format!("{engine}_{shape}"),
                *build,
                dialect.clone(),
            );
        }
        assert_pattern_comprehensions_stay_quantified(&queries);

        let (setup, cleanup): (Vec<&str>, Vec<&str>) = match engine {
            "age" => (AGE_SETUP.to_vec(), vec![AGE_CLEANUP]),
            _ => (vec![BOLT_FIXTURE], vec![BOLT_CLEANUP]),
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
            println!("[SKIP] {name}: no queries executed");
            continue;
        }
        let is_neo4j_reference = name == "Neo4j 5.26";
        compare_rule_on_off(name, &results, &comparisons, neo4j_reference.as_ref());
        if is_neo4j_reference {
            neo4j_reference = Some(results);
        }
    }

    check_pg19_against_neo4j();
    check_embedded_engines();
}

#[test]
fn live_duckpgq_rejects_quantified_edge_maps_above_one_hop() {
    for build in [
        build_quantified_edge_map_anonymous,
        build_quantified_edge_map_named,
    ] {
        let error = compile_query(build, Dialect::DuckPgq, true).unwrap_err();
        assert!(
            error.contains("inline property map"),
            "the compile error must name the shape: {error}"
        );
        assert!(
            error.contains("DuckPGQ"),
            "the compile error must name the engine: {error}"
        );
        assert!(
            error.contains("single hop") && error.contains("MATCH ... WHERE"),
            "the compile error must name a workaround: {error}"
        );
        assert!(
            error.contains("does not support feature"),
            "the compile error must be the unsupported-feature variant: {error}"
        );
    }

    // The pre-fix emitter text from the review probe. Sent verbatim to show that
    // the engine rejects a property reference to an element declared inside a
    // quantified edge above one hop; current Voyager refuses the shape instead.
    let old_anonymous = format!(
        "SELECT * FROM GRAPH_TABLE ({PG_GRAPH} MATCH (\"a\" IS \"{LABEL}\") -[\"__pgq_e0\" IS \"{REL}\" WHERE \"__pgq_e0\".\"since\" = $__v0]->{{1,2}} (\"b\" IS \"{LABEL}\") COLUMNS (\"a\".\"name\" AS \"an\", \"b\".\"name\" AS \"bn\"))"
    );
    let old_named = format!(
        "SELECT * FROM GRAPH_TABLE ({PG_GRAPH} MATCH (\"a\" IS \"{LABEL}\") -[\"e0\" IS \"{REL}\" WHERE \"e0\".\"since\" = $__v0]->{{1,2}} (\"b\" IS \"{LABEL}\") COLUMNS (\"a\".\"name\" AS \"an\"))"
    );

    let (plain, plain_parameters) =
        compile_query(build_one_to_two, Dialect::DuckPgq, true).unwrap();
    let (single_hop_map, single_hop_parameters) =
        compile_query(build_inline_map, Dialect::DuckPgq, false).unwrap();
    assert!(plain.contains("]->{1,2} "), "{plain}");
    assert!(!plain.contains(" WHERE "), "{plain}");
    assert!(single_hop_map.contains("]->{1,1} "), "{single_hop_map}");
    assert!(
        single_hop_map.contains("\"__pgq_e0\".\"since\""),
        "{single_hop_map}"
    );

    let queries = vec![
        (
            "old_anonymous_map",
            old_anonymous.as_str(),
            serde_json::json!({"__v0": 2020}),
        ),
        (
            "old_named_map",
            old_named.as_str(),
            serde_json::json!({"__v0": 2020}),
        ),
        ("map_less_quantified", plain.as_str(), plain_parameters),
        (
            "single_hop_map",
            single_hop_map.as_str(),
            single_hop_parameters,
        ),
    ];

    let started = Instant::now();
    let results = match run_duckpgq_probe(DUCKPGQ_SETUP, &queries) {
        Ok(results) => results,
        Err(error) => {
            if let Some(reason) = error.strip_prefix("SKIP: ") {
                if live_required() {
                    panic!("DuckPGQ is required but skipped: {reason}");
                }
                println!("[SKIP] DuckPGQ quantified edge map: {reason}");
                return;
            }
            panic!("DuckPGQ quantified edge map probe failed: {error}");
        }
    };
    let wall = started.elapsed();
    let server_elapsed: f64 = results.values().map(|result| result.elapsed).sum();
    println!(
        "[PASS] DuckPGQ quantified edge map: {} queries, {wall:?} wall, {server_elapsed:.3}s server",
        results.len()
    );
    assert!(
        server_elapsed > 0.0,
        "DuckPGQ reports no server time; the connection silently did nothing"
    );

    let old_anonymous = results
        .get("old_anonymous_map")
        .expect("missing old_anonymous_map result");
    assert!(
        old_anonymous
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Referenced table \"__pgq_e0\" not found")),
        "the pre-fix anonymous text must fail with the reported engine error: {:?}",
        old_anonymous.error
    );

    let old_named = results
        .get("old_named_map")
        .expect("missing old_named_map result");
    assert!(
        old_named
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Referenced table \"e0\" not found")),
        "the pre-fix user-named text must fail with the reported engine error: {:?}",
        old_named.error
    );

    let plain = results
        .get("map_less_quantified")
        .expect("missing map_less_quantified result");
    assert!(
        plain.error.is_none(),
        "map-less text failed: {:?}",
        plain.error
    );
    assert_eq!(plain.rows.len(), 6, "map-less quantified edge row count");

    let single_hop = results
        .get("single_hop_map")
        .expect("missing single_hop_map result");
    assert!(
        single_hop.error.is_none(),
        "single-hop map text failed: {:?}",
        single_hop.error
    );
    assert_eq!(single_hop.rows.len(), 3, "single-hop map row count");
}

#[test]
fn live_duckpgq_multi_hop_path_warns_without_running_the_crashing_form() {
    type BuildPath = fn(&mut QueryBuilder);
    let cases: [(&str, BuildPath, &str); 2] = [
        ("one_to_two", build_one_to_two, "{1,2}"),
        ("two_to_two", build_two_to_two, "{2,2}"),
    ];
    for (name, build, quantifier) in cases {
        let mut builder = QueryBuilder::new();
        build(&mut builder);
        let options = CompileOptions::default().with_graph_name(PG_GRAPH);
        let compiled = compile(builder, Dialect::DuckPgq, &options).unwrap();
        assert!(
            compiled.statement.contains(&format!("]->{quantifier} ")),
            "{name}: the emitted quantifier must stay unchanged: {}",
            compiled.statement
        );
        assert_eq!(
            compiled.warnings.len(),
            1,
            "{name}: expected exactly one DuckPGQ warning: {:?}",
            compiled.warnings
        );
        let warning = &compiled.warnings[0];
        for expected in [
            "duck_pgq",
            quantifier,
            "crash",
            "Recreate the property graph",
            "fresh connection",
            "{1,1}",
        ] {
            assert!(
                warning.contains(expected),
                "{name}: warning must mention {expected:?}: {warning}"
            );
        }
    }

    let mut builder = QueryBuilder::new();
    build_named_edge(&mut builder);
    let single_hop_compiled = compile(
        builder,
        Dialect::DuckPgq,
        &CompileOptions::default().with_graph_name(PG_GRAPH),
    )
    .unwrap();
    assert!(
        single_hop_compiled.warnings.is_empty(),
        "a single hop must not warn: {:?}",
        single_hop_compiled.warnings
    );
    assert!(
        single_hop_compiled.statement.contains("]->{1,1} "),
        "{}",
        single_hop_compiled.statement
    );

    // Only the single-hop form is executed. The multi-hop form is deliberately
    // never sent to DuckPGQ: it can abort the host process after table writes.
    let (statement, parameters) = compile_query(build_named_edge, Dialect::DuckPgq, true).unwrap();
    let started = Instant::now();
    let results = match run_duckpgq_probe(
        DUCKPGQ_SETUP,
        &[("single_hop", statement.as_str(), parameters)],
    ) {
        Ok(results) => results,
        Err(error) => {
            if let Some(reason) = error.strip_prefix("SKIP: ") {
                if live_required() {
                    panic!("DuckPGQ is required but skipped: {reason}");
                }
                println!("[SKIP] DuckPGQ variable-length warning: {reason}");
                return;
            }
            panic!("DuckPGQ variable-length warning probe failed: {error}");
        }
    };
    let wall = started.elapsed();
    let server_elapsed: f64 = results.values().map(|result| result.elapsed).sum();
    println!(
        "[PASS] DuckPGQ variable-length warning: {} query, {wall:?} wall, {server_elapsed:.3}s server",
        results.len()
    );
    assert!(
        server_elapsed > 0.0,
        "DuckPGQ reports no server time; the connection silently did nothing"
    );
    let single_hop = results
        .get("single_hop")
        .expect("missing single_hop result");
    assert!(
        single_hop.error.is_none(),
        "the single-hop text failed: {:?}",
        single_hop.error
    );
    assert_eq!(single_hop.rows.len(), 6, "single-hop row count");
}

fn check_pg19_against_neo4j() {
    if skip_or_fail("Neo4j 5.26", NEO4J_PORT) || skip_or_fail("PostgreSQL 19", PG19_PORT) {
        return;
    }

    let mut neo4j_queries = Vec::new();
    let mut pg19_queries = Vec::new();
    let mut comparisons = Vec::new();
    for (shape, build) in POSITIVE_SHAPES.iter().chain(NEGATIVE_SHAPES) {
        if matches!(*shape, "edge_negation" | "edge_wildcard") {
            println!(
                "[SKIP] PostgreSQL 19 {shape}: SQL/PGQ does not support that relationship type expression"
            );
            continue;
        }
        let name = format!("pg19_{shape}");
        let on = compile_query(*build, Dialect::Cypher, true);
        let off = compile_query(*build, Dialect::Cypher, false);
        if let (Ok((on_statement, on_parameters)), Ok(_)) = (&on, &off) {
            neo4j_queries.push(Query {
                name: format!("{name}__on"),
                statement: on_statement.clone(),
                parameters: on_parameters.clone(),
            });
        }

        let on = compile_query(*build, Dialect::SqlPgq, true);
        let off = compile_query(*build, Dialect::SqlPgq, false);
        match (on, off) {
            (Ok((on_statement, on_parameters)), Ok((off_statement, off_parameters))) => {
                pg19_queries.push(Query {
                    name: format!("{name}__on"),
                    statement: on_statement,
                    parameters: on_parameters,
                });
                pg19_queries.push(Query {
                    name: format!("{name}__off"),
                    statement: off_statement,
                    parameters: off_parameters,
                });
                comparisons.push(format!("{name}__on"));
            }
            (Ok((on_statement, on_parameters)), Err(_)) => {
                pg19_queries.push(Query {
                    name: format!("{name}__on"),
                    statement: on_statement,
                    parameters: on_parameters,
                });
                comparisons.push(format!("{name}__on"));
            }
            (Err(on), Err(off)) => {
                println!("[SKIP] PostgreSQL 19 {shape}: rejects both texts ({on} | {off})");
            }
            (Err(error), Ok(_)) => {
                panic!(
                    "PostgreSQL 19 {shape}: the rule broke a query the disabled run accepted: {error}"
                )
            }
        }
    }

    let neo4j_results = execute_suite(SuiteRequest {
        name: "Neo4j 5.26 reference",
        engine: "bolt",
        port: NEO4J_PORT,
        auth: Some(("neo4j", "voyagerpass123")),
        graph: "",
        setup: &[BOLT_FIXTURE],
        cleanup: &[BOLT_CLEANUP],
        queries: &neo4j_queries,
    });
    let pg19_results = execute_suite(SuiteRequest {
        name: "PostgreSQL 19",
        engine: "pg19",
        port: PG19_PORT,
        auth: Some(("postgres", "voyagerpass123")),
        graph: PG_GRAPH,
        setup: PG19_SETUP,
        cleanup: PG19_CLEANUP,
        queries: &pg19_queries,
    });
    if neo4j_results.is_empty() || pg19_results.is_empty() {
        println!("[SKIP] PostgreSQL 19 comparison: one side executed no queries");
        return;
    }

    for name in comparisons {
        let Some(pg19) = pg19_results.get(&name) else {
            continue;
        };
        let Some(neo4j) = neo4j_results.get(&name) else {
            continue;
        };
        let shape = shape_from_on_name(&name);
        if let Some(expected) = expected_pg19_rows(shape) {
            assert_eq!(
                pg19.rows.len(),
                expected,
                "PostgreSQL 19 {name}: unexpected rule-on row count"
            );
        }
        println!(
            "[PG19COUNT] {name}: pg19={} neo4j={}",
            pg19.rows.len(),
            neo4j.rows.len()
        );
        if matches!(shape, "mixed_chain" | "reciprocal") {
            // Walk semantics allow a self-loop or a repeated edge that trail
            // semantics rejects, so these rows are pinned instead of compared.
            continue;
        }
        assert_eq!(
            sorted_rows(&pg19.rows),
            sorted_rows(&neo4j.rows),
            "PostgreSQL 19 {name}: rows differ from Neo4j"
        );
    }
}

fn check_embedded_engines() {
    let embedded = [
        ("DuckPGQ", "duckpgq", Dialect::DuckPgq, DUCKPGQ_SETUP),
        ("Relate", "relate", Dialect::Cypher, &[BOLT_FIXTURE][..]),
    ];

    for (name, engine, dialect, setup) in embedded {
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        for (shape, build) in POSITIVE_SHAPES.iter().chain(NEGATIVE_SHAPES) {
            if matches!(
                *shape,
                "edge_negation" | "edge_wildcard" | "edge_disjunction"
            ) {
                println!(
                    "[SKIP] {name} {shape}: {name} does not support that relationship type expression"
                );
                continue;
            }
            add_comparison_queries(
                &mut queries,
                &mut comparisons,
                &format!("{engine}_{shape}"),
                *build,
                dialect.clone(),
            );
        }
        let results = execute_suite(SuiteRequest {
            name,
            engine,
            port: 0,
            auth: None,
            graph: PG_GRAPH,
            setup,
            cleanup: &[],
            queries: &queries,
        });
        if results.is_empty() {
            continue;
        }
        compare_rule_on_off(name, &results, &comparisons, None);
    }
}
