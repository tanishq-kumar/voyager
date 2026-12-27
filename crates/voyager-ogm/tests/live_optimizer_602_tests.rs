#![cfg(feature = "serde")]
//! Live rule-on/rule-off equivalence checks for `SubqueryPredicatePushdown` and
//! `EdgePredicatePushdown`.
//!
//! Every query under test is built with [`QueryBuilder`] and compiled with the
//! rule enabled and disabled; only the graph/table fixtures are written by hand.
//! The same compiled texts are executed through the vendor Python clients on
//! Neo4j 5.26, Neo4j 2026.04, Memgraph, FalkorDB, Apache AGE, PostgreSQL 19,
//! embedded DuckPGQ and embedded Relate. A dedicated raw type matrix stores each
//! supported property type under a per-type relationship label and compares the
//! rule-on and rule-off rows.
//!
//! Tests skip when a port, the workspace virtualenv, or a vendor Python module is
//! unavailable unless `VOYAGER_LIVE_REQUIRED=1` is set. Fixtures use the
//! `zz_feat602_` prefix and are cleaned up in a `finally` block.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ast::{AggregationFunc, BinaryOp, LiteralValue, UnaryOp};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile_with_report};
use voyager_ogm::optimizer::OptimizerRule;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const NEO4J_2026_PORT: u16 = 7691;
const MEMGRAPH_PORT: u16 = 7688;
const FALKORDB_PORT: u16 = 6379;
const AGE_PORT: u16 = 5455;
const PG19_PORT: u16 = 5456;

const LABEL: &str = "zz_feat602_Person";
const REL: &str = "zz_feat602_KNOWS";
const MATRIX_NODE: &str = "zz_feat602_TN";
const AGE_GRAPH: &str = "zz_feat602_rules_age";
const FALKORDB_GRAPH: &str = "zz_feat602_rules_falkor";
const PG_GRAPH: &str = "zz_feat602_rules_graph";
const AGE_MATRIX_GRAPH: &str = "zz_feat602_type_age";
const FALKORDB_MATRIX_GRAPH: &str = "zz_feat602_type_falkor";
const PG_MATRIX_GRAPH: &str = "zz_feat602_type_graph";

const BOLT_CLEANUP: &str = "MATCH (n:zz_feat602_Person) DETACH DELETE n";
const BOLT_FIXTURE: &str = "CREATE (a:zz_feat602_Person {name: 'A', city: 'NYC', age: 20}), (b:zz_feat602_Person {name: 'B', city: 'LA', age: 35}), (c:zz_feat602_Person {name: 'C', city: 'NYC', age: 40}), (d:zz_feat602_Person {name: 'D', age: 25}), (e:zz_feat602_Person {name: 'E', age: 30}) CREATE (a)-[:zz_feat602_KNOWS {since: 2020, tags: ['x'], weight: 5}]->(b), (a)-[:zz_feat602_KNOWS {since: 2021, tags: ['y'], weight: 5}]->(c), (b)-[:zz_feat602_KNOWS {since: 2020, tags: ['x'], weight: 5}]->(b), (b)-[:zz_feat602_KNOWS {since: 2020, tags: ['z'], weight: 10}]->(c), (c)-[:zz_feat602_KNOWS {since: 2020, weight: 5}]->(d), (d)-[:zz_feat602_KNOWS {since: 2022, tags: ['x'], weight: 5}]->(e), (e)-[:zz_feat602_KNOWS {tags: ['x'], weight: 5}]->(a)";

const AGE_CLEANUP: &str = "SELECT * FROM ag_catalog.drop_graph('zz_feat602_rules_age', true)";
const AGE_SETUP: &[&str] = &[
    "SELECT * FROM ag_catalog.create_graph('zz_feat602_rules_age')",
    r#"SELECT * FROM cypher('zz_feat602_rules_age', $$ CREATE (a:zz_feat602_Person {name: 'A', city: 'NYC', age: 20}), (b:zz_feat602_Person {name: 'B', city: 'LA', age: 35}), (c:zz_feat602_Person {name: 'C', city: 'NYC', age: 40}), (d:zz_feat602_Person {name: 'D', age: 25}), (e:zz_feat602_Person {name: 'E', age: 30}) CREATE (a)-[:zz_feat602_KNOWS {since: 2020, tags: ['x'], weight: 5}]->(b), (a)-[:zz_feat602_KNOWS {since: 2021, tags: ['y'], weight: 5}]->(c), (b)-[:zz_feat602_KNOWS {since: 2020, tags: ['x'], weight: 5}]->(b), (b)-[:zz_feat602_KNOWS {since: 2020, tags: ['z'], weight: 10}]->(c), (c)-[:zz_feat602_KNOWS {since: 2020, weight: 5}]->(d), (d)-[:zz_feat602_KNOWS {since: 2022, tags: ['x'], weight: 5}]->(e), (e)-[:zz_feat602_KNOWS {tags: ['x'], weight: 5}]->(a) $$) AS (result agtype)"#,
];

const PG19_CLEANUP: &[&str] = &[
    "DROP PROPERTY GRAPH IF EXISTS zz_feat602_rules_graph",
    "DROP TABLE IF EXISTS zz_feat602_knows CASCADE",
    "DROP TABLE IF EXISTS zz_feat602_person CASCADE",
];
const PG19_SETUP: &[&str] = &[
    "CREATE TABLE zz_feat602_person (id INT PRIMARY KEY, name TEXT NOT NULL, city TEXT, age INT NOT NULL)",
    "CREATE TABLE zz_feat602_knows (id INT PRIMARY KEY, from_id INT REFERENCES zz_feat602_person(id), to_id INT REFERENCES zz_feat602_person(id), since INT, tags TEXT[], weight INT NOT NULL)",
    "INSERT INTO zz_feat602_person VALUES (1, 'A', 'NYC', 20), (2, 'B', 'LA', 35), (3, 'C', 'NYC', 40), (4, 'D', NULL, 25), (5, 'E', NULL, 30)",
    "INSERT INTO zz_feat602_knows VALUES (1, 1, 2, 2020, '{x}', 5), (2, 1, 3, 2021, '{y}', 5), (3, 2, 2, 2020, '{x}', 5), (4, 2, 3, 2020, '{z}', 10), (5, 3, 4, 2020, NULL, 5), (6, 4, 5, 2022, '{x}', 5), (7, 5, 1, NULL, '{x}', 5)",
    "CREATE PROPERTY GRAPH zz_feat602_rules_graph VERTEX TABLES (zz_feat602_person LABEL \"zz_feat602_Person\" PROPERTIES (name, city, age)) EDGE TABLES (zz_feat602_knows SOURCE KEY (from_id) REFERENCES zz_feat602_person (id) DESTINATION KEY (to_id) REFERENCES zz_feat602_person (id) LABEL \"zz_feat602_KNOWS\" PROPERTIES (since, tags, weight))",
];
const DUCKPGQ_SETUP: &[&str] = &[
    "CREATE TABLE zz_feat602_person (id INTEGER PRIMARY KEY, name VARCHAR NOT NULL, city VARCHAR, age INTEGER NOT NULL)",
    "CREATE TABLE zz_feat602_knows (id INTEGER, from_id INTEGER, to_id INTEGER, since INTEGER, tags VARCHAR[], weight INTEGER NOT NULL)",
    "INSERT INTO zz_feat602_person VALUES (1, 'A', 'NYC', 20), (2, 'B', 'LA', 35), (3, 'C', 'NYC', 40), (4, 'D', NULL, 25), (5, 'E', NULL, 30)",
    "INSERT INTO zz_feat602_knows VALUES (1, 1, 2, 2020, ['x'], 5), (2, 1, 3, 2021, ['y'], 5), (3, 2, 2, 2020, ['x'], 5), (4, 2, 3, 2020, ['z'], 10), (5, 3, 4, 2020, NULL, 5), (6, 4, 5, 2022, ['x'], 5), (7, 5, 1, NULL, ['x'], 5)",
    "CREATE PROPERTY GRAPH zz_feat602_rules_graph VERTEX TABLES (zz_feat602_person LABEL \"zz_feat602_Person\") EDGE TABLES (zz_feat602_knows SOURCE KEY (from_id) REFERENCES zz_feat602_person (id) DESTINATION KEY (to_id) REFERENCES zz_feat602_person (id) LABEL \"zz_feat602_KNOWS\")",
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
        return "{" + ", ".join(
            f"{json.dumps(key)}: {cypher_literal(item)}" for key, item in sorted(value.items())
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
                try:
                    session.run(statement).consume()
                except Exception:
                    pass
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
            try:
                client.delete(f"telemetry{{{graph}}}")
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
                try:
                    cursor.execute(statement)
                except Exception:
                    pass
            for statement in payload["setup"]:
                cursor.execute(statement)
            results = {}
            for item in payload["queries"]:
                statement, values = bind_pg_placeholders(
                    item["statement"], item.get("parameters") or {}
                )
                started = time.monotonic()
                try:
                    if values is None:
                        cursor.execute(statement)
                    else:
                        cursor.execute(statement, values)
                    columns = [column.name for column in cursor.description] if cursor.description else []
                    rows = [list(row) for row in cursor.fetchall()] if cursor.description else []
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
            try:
                cursor = (
                    connection.execute(statement, values)
                    if values is not None
                    else connection.execute(statement)
                )
                rows = [list(row) for row in cursor.fetchall()]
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


def matrix_cypher_expr(key):
    if engine == "falkordb" and key == "point":
        return "point({latitude: 2.0, longitude: 1.0})"
    if engine == "age":
        overrides = {
            "float_nan": "toFloat('NaN')",
            "float_pos_inf": "toFloat('Infinity')",
            "float_neg_inf": "toFloat('-Infinity')",
        }
        if key in overrides:
            return overrides[key]
    return MATRIX_CYPHER[key]


def matrix_setup_dynamic(execute):
    status = {}
    execute(f"CREATE (n:{payload['matrix_node']} {{name: 'outer'}})")

    def create(rel_label, key, expr):
        property_name = "v_" + key
        predicate = "" if expr is None else "{" + property_name + ": " + expr + "}"
        statement = (
            f"CREATE (a:{payload['matrix_node']} {{name: 'a_{rel_label}'}})"
            f"-[:{rel_label} {predicate}]->"
            f"(b:{payload['matrix_node']} {{name: 'b_{rel_label}'}})"
        )
        execute(statement)
        node_prop = "" if expr is None else ", " + property_name + ": " + expr
        execute(
            f"CREATE (n:{payload['matrix_node']} {{name: 'n_{key}'{node_prop}}})"
        )

    for key in payload["matrix_keys"]:
        try:
            create(f"zz_feat602_TE_{key}", key, matrix_cypher_expr(key))
            status[key] = "ok"
        except Exception as exc:
            status[key] = f"setup-error: {type(exc).__name__}: {str(exc)[:160]}"
    return status


def run_matrix():
    status = {}
    results = {}
    if engine in ("bolt", "falkordb", "age", "relate"):
        if engine == "bolt":
            from neo4j import GraphDatabase

            driver = GraphDatabase.driver(f"bolt://{host}:{port}", auth=auth)

            def execute_setup(statement):
                with driver.session() as session:
                    session.run(statement).consume()

            def execute_cleanup(statement):
                with driver.session() as session:
                    session.run(statement).consume()

            def execute_query(item):
                with driver.session() as session:
                    result = session.run(item["statement"], item.get("parameters") or {})
                    columns = list(result.keys())
                    return [[record[column] for column in columns] for record in result]

            try:
                for statement in payload["cleanup"]:
                    try:
                        execute_cleanup(statement)
                    except Exception:
                        pass
                status = matrix_setup_dynamic(execute_setup)
                for item in payload["queries"]:
                    started = time.monotonic()
                    try:
                        rows = execute_query(item)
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
                            execute_cleanup(statement)
                        except Exception:
                            pass
                except Exception:
                    pass
                driver.close()
        elif engine == "falkordb":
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
                status = matrix_setup_dynamic(lambda s: query(s))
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
                    try:
                        client.delete(f"telemetry{{{graph}}}")
                    except Exception:
                        pass
                finally:
                    client.close()
        elif engine == "age":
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

            def execute_setup(statement):
                execute(statement)

            try:
                for statement in payload["cleanup"]:
                    try:
                        execute(statement)
                    except Exception:
                        pass
                for statement in payload["setup"]:
                    execute(statement)
                status = {}
                execute(
                    f"SELECT * FROM cypher('{payload['matrix_graph']}', $$ CREATE (n:{payload['matrix_node']} {{name: 'outer'}}) $$) AS (result agtype)"
                )
                for key in payload["matrix_keys"]:
                    rel = f"zz_feat602_TE_{key}"
                    expr = matrix_cypher_expr(key)
                    property_name = "v_" + key
                    prop = "" if expr is None else "{" + property_name + ": " + expr + "}"
                    node_prop = "" if expr is None else ", " + property_name + ": " + expr
                    create = (
                        f"CREATE (a:{payload['matrix_node']} {{name: 'a_{rel}'}})"
                        f"-[:{rel} {prop}]->"
                        f"(b:{payload['matrix_node']} {{name: 'b_{rel}'}})"
                    )
                    create_node = (
                        f"CREATE (n:{payload['matrix_node']} {{name: 'n_{key}'{node_prop}}})"
                    )
                    try:
                        execute(
                            f"SELECT * FROM cypher('{payload['matrix_graph']}', $$ {create} $$) AS (result agtype)"
                        )
                        execute(
                            f"SELECT * FROM cypher('{payload['matrix_graph']}', $$ {create_node} $$) AS (result agtype)"
                        )
                        status[key] = "ok"
                    except Exception as exc:
                        status[key] = f"setup-error: {type(exc).__name__}: {str(exc)[:160]}"
                for item in payload["queries"]:
                    started = time.monotonic()
                    try:
                        rows = execute(item["statement"], item.get("parameters") or {})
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
                            execute(statement)
                        except Exception:
                            pass
                finally:
                    connection.close()
        elif engine == "relate":
            import relate

            connection = relate.connect(":memory:")
            try:
                status = matrix_setup_dynamic(lambda s: connection.execute(s))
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
    elif engine in ("pg19", "duckpgq"):
        for_duck = engine == "duckpgq"
        prefix = "zz_feat602_matrix"
        edge_tables = []
        if engine == "pg19":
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
            cursor = connection.cursor()
        else:
            import duckdb

            connection = duckdb.connect(config={"allow_unsigned_extensions": "true"})
            try:
                connection.execute("LOAD 'duckpgq';")
            except Exception:
                connection.execute("INSTALL duckpgq FROM community;")
                connection.execute("LOAD 'duckpgq';")
            connection.execute("SET active_grammar_extensions = ['duckpgq'];")
            cursor = connection

        try:
            decls = SQL_DUCK if for_duck else SQL_PG
            vals = SQL_DUCK_VALUES if for_duck else SQL_PG_VALUES
            node_columns = "".join(
                f", v_{key} {decls[key]}" for key in payload["matrix_keys"]
            )
            cursor.execute(
                f"CREATE TABLE {prefix}_tn (id INT PRIMARY KEY, name TEXT NOT NULL{node_columns})"
            )
            node_values = ", ".join(vals[key] for key in payload["matrix_keys"])
            cursor.execute(
                f"INSERT INTO {prefix}_tn VALUES (1, 'outer', {node_values})"
            )
            for key in payload["matrix_keys"]:
                rel = f"zz_feat602_TE_{key}"
                table = f"{prefix}_te_{key}"
                property_name = "v_" + key
                try:
                    cursor.execute(
                        f"CREATE TABLE {table} (id INT PRIMARY KEY, from_id INT, to_id INT, {property_name} {decls[key]})"
                    )
                    cursor.execute(
                        f"INSERT INTO {table} VALUES (1, 1, 1, {vals[key]})"
                    )
                    edge_tables.append((table, rel, property_name))
                    status[key] = "ok"
                except Exception as exc:
                    status[key] = f"setup-error: {type(exc).__name__}: {str(exc)[:160]}"
            edge_sql = ", ".join(
                f"{table} SOURCE KEY (from_id) REFERENCES {prefix}_tn (id) "
                f"DESTINATION KEY (to_id) REFERENCES {prefix}_tn (id) LABEL \"{rel}\""
                + ("" if for_duck else f" PROPERTIES ({property_name})")
                for table, rel, property_name in edge_tables
            )
            vertex_properties = (
                ""
                if for_duck
                else " PROPERTIES ("
                + ", ".join(
                    ["name"] + ["v_" + key for key in payload["matrix_keys"]]
                )
                + ")"
            )
            graph_sql = (
                f"CREATE PROPERTY GRAPH {payload['matrix_graph']} "
                f"VERTEX TABLES ({prefix}_tn LABEL \"{payload['matrix_node']}\""
                + vertex_properties
                + f") EDGE TABLES ({edge_sql})"
            )
            cursor.execute(graph_sql)
            for item in payload["queries"]:
                statement, values = (
                    bind_duck_placeholders(item["statement"], item.get("parameters") or {})
                    if for_duck
                    else bind_pg_placeholders(item["statement"], item.get("parameters") or {})
                )
                started = time.monotonic()
                try:
                    if values is None:
                        cursor.execute(statement)
                    else:
                        cursor.execute(statement, values)
                    columns = [
                        (column[0] if isinstance(column, tuple) else column.name)
                        for column in cursor.description
                    ] if cursor.description else []
                    rows = [list(row) for row in cursor.fetchall()] if cursor.description else []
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
                if engine == "pg19":
                    try:
                        cursor.execute(f"DROP PROPERTY GRAPH IF EXISTS {payload['matrix_graph']}")
                    except Exception:
                        pass
                for key in payload["matrix_keys"]:
                    try:
                        cursor.execute(f"DROP TABLE IF EXISTS {prefix}_te_{key} CASCADE")
                    except Exception:
                        pass
                try:
                    cursor.execute(f"DROP TABLE IF EXISTS {prefix}_tn CASCADE")
                except Exception:
                    pass
            finally:
                if engine == "pg19":
                    cursor.close()
                connection.close()
    else:
        raise RuntimeError(f"unknown matrix engine {engine}")
    return results, status


MATRIX_CYPHER = {
    "int": "42",
    "int_max": "9223372036854775807",
    "int_min": "-9223372036854775807 - 1",
    "int_one": "1",
    "float_one_int": "1.0",
    "int_big": "9007199254740993",
    "float_big": "9007199254740992.0",
    "float": "42.5",
    "float_one": "1.0",
    "float_neg_zero": "-0.0",
    "float_nan": "0.0 / 0.0",
    "float_pos_inf": "1.0 / 0.0",
    "float_neg_inf": "-1.0 / 0.0",
    "string": "'x'",
    "bool_true": "true",
    "bool_false": "false",
    "null_value": "null",
    "missing": None,
    "list_int": "[1, 2]",
    "list_mixed": "[1, 'a', true]",
    "list_nested": "[[1], [2]]",
    "map": "{a: 1}",
    "date": "date('2020-01-01')",
    "datetime": "datetime('2020-01-01T00:00:00Z')",
    "duration": "duration('P1D')",
    "point": "point({x: 1.0, y: 2.0})",
}

SQL_PG = {
    "int": "BIGINT",
    "int_max": "BIGINT",
    "int_min": "BIGINT",
    "int_one": "BIGINT",
    "float_one_int": "DOUBLE PRECISION",
    "int_big": "BIGINT",
    "float_big": "DOUBLE PRECISION",
    "float": "DOUBLE PRECISION",
    "float_one": "DOUBLE PRECISION",
    "float_neg_zero": "DOUBLE PRECISION",
    "float_nan": "DOUBLE PRECISION",
    "float_pos_inf": "DOUBLE PRECISION",
    "float_neg_inf": "DOUBLE PRECISION",
    "string": "TEXT",
    "bool_true": "BOOLEAN",
    "bool_false": "BOOLEAN",
    "null_value": "BIGINT",
    "missing": "BIGINT",
    "list_int": "INTEGER[]",
    "list_mixed": "JSONB",
    "list_nested": "JSONB",
    "map": "JSONB",
    "date": "DATE",
    "datetime": "TIMESTAMP",
    "duration": "INTERVAL",
}
SQL_PG_VALUES = {
    "int": "42",
    "int_max": "9223372036854775807",
    "int_min": "-9223372036854775808",
    "int_one": "1",
    "float_one_int": "1.0",
    "int_big": "9007199254740993",
    "float_big": "9007199254740992.0",
    "float": "42.5",
    "float_one": "1.0",
    "float_neg_zero": "'-0.0'::double precision",
    "float_nan": "'NaN'::double precision",
    "float_pos_inf": "'Infinity'::double precision",
    "float_neg_inf": "'-Infinity'::double precision",
    "string": "'x'",
    "bool_true": "true",
    "bool_false": "false",
    "null_value": "NULL",
    "missing": "NULL",
    "list_int": "ARRAY[1,2]",
    "list_mixed": "'[1,\"a\",true]'::jsonb",
    "list_nested": "'[[1],[2]]'::jsonb",
    "map": "'{\"a\":1}'::jsonb",
    "date": "DATE '2020-01-01'",
    "datetime": "TIMESTAMP '2020-01-01 00:00:00'",
    "duration": "INTERVAL '1 day'",
}
SQL_DUCK = dict(SQL_PG)
SQL_DUCK.update(
    {
        "string": "VARCHAR",
        "list_mixed": "JSON",
        "list_nested": "JSON",
        "map": "JSON",
    }
)
SQL_DUCK_VALUES = dict(SQL_PG_VALUES)
SQL_DUCK_VALUES.update(
    {
        "float_neg_zero": "CAST('-0.0' AS DOUBLE)",
        "float_nan": "CAST('NaN' AS DOUBLE)",
        "float_pos_inf": "CAST('Infinity' AS DOUBLE)",
        "float_neg_inf": "CAST('-Infinity' AS DOUBLE)",
        "list_mixed": "CAST('[1,\"a\",true]' AS JSON)",
        "list_nested": "CAST('[[1],[2]]' AS JSON)",
        "map": "CAST('{\"a\":1}' AS JSON)",
    }
)

if payload.get("matrix"):
    if engine == "age":
        payload["setup"] = [
            f"SELECT * FROM ag_catalog.create_graph('{payload['matrix_graph']}')"
        ]
        payload["cleanup"] = [
            f"SELECT * FROM ag_catalog.drop_graph('{payload['matrix_graph']}', true)"
        ]
    results, matrix_status = run_matrix()
    print(json.dumps({"results": results, "matrix_status": matrix_status}))
    raise SystemExit(0)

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
    print(json.dumps({"skip": str(error)}))
    raise SystemExit(0)
print(json.dumps({"results": results}))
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

fn literal_to_json(value: &LiteralValue) -> Value {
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
        LiteralValue::Point2D { x, y, .. } => serde_json::json!({"x": x, "y": y}),
        LiteralValue::Point3D { x, y, z, .. } => serde_json::json!({"x": x, "y": y, "z": z}),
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

#[derive(Clone, Copy, Debug)]
enum RuleToggle {
    Edge,
    Subquery,
}

impl RuleToggle {
    fn variant(self) -> OptimizerRule {
        match self {
            Self::Edge => OptimizerRule::EdgePredicatePushdown,
            Self::Subquery => OptimizerRule::SubqueryPredicatePushdown,
        }
    }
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
    error: Option<String>,
}

type MatrixStatuses = HashMap<String, String>;
type PythonRun = (HashMap<String, QueryResult>, MatrixStatuses);

fn compile_shape<F: FnOnce(&mut QueryBuilder)>(
    build: F,
    dialect: Dialect,
    graph_name: &str,
    rule: RuleToggle,
    rule_enabled: bool,
) -> Result<(String, Value, Vec<String>), String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = if rule_enabled {
        CompileOptions::default()
    } else {
        CompileOptions::default().without_rule(rule.variant())
    }
    .with_optimization_report(true);
    let options = if matches!(
        dialect,
        Dialect::SqlPgq | Dialect::DuckPgq | Dialect::Age { .. }
    ) {
        options.with_graph_name(graph_name)
    } else {
        options
    };
    compile_with_report(builder, dialect, &options)
        .map(|(compiled, report)| {
            (
                compiled.statement,
                parameters_to_json(&compiled.parameters),
                report.changes,
            )
        })
        .map_err(|error| error.to_string())
}

fn run_python(request: &Value) -> Result<PythonRun, String> {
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
    let mut matrix_status = HashMap::new();
    if let Some(status) = value["matrix_status"].as_object() {
        for (key, value) in status {
            if let Some(value) = value.as_str() {
                matrix_status.insert(key.clone(), value.to_string());
            }
        }
    }
    Ok((results, matrix_status))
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
    matrix_graph: &'a str,
    setup: &'a [String],
    cleanup: &'a [String],
    queries: &'a [Query],
    matrix_keys: &'a [String],
}

fn execute_suite(request: SuiteRequest<'_>) -> PythonRun {
    let SuiteRequest {
        name,
        engine,
        port,
        auth,
        graph,
        matrix_graph,
        setup,
        cleanup,
        queries,
        matrix_keys,
    } = request;
    let cleanup_owned: Vec<String> = if matrix_keys.is_empty() {
        cleanup.to_vec()
    } else if matches!(engine, "bolt" | "falkordb") {
        vec![format!("MATCH (n:{MATRIX_NODE}) DETACH DELETE n")]
    } else {
        Vec::new()
    };
    let request = serde_json::json!({
        "engine": engine,
        "host": HOST,
        "port": port,
        "auth": auth.map(|(user, password)| serde_json::json!([user, password])),
        "graph": graph,
        "matrix": !matrix_keys.is_empty(),
        "matrix_node": MATRIX_NODE,
        "matrix_graph": matrix_graph,
        "matrix_keys": matrix_keys,
        "setup": setup,
        "cleanup": cleanup_owned,
        "queries": queries.iter().map(|query| serde_json::json!({
            "name": query.name,
            "statement": query.statement,
            "parameters": query.parameters,
        })).collect::<Vec<_>>(),
    });
    let started = Instant::now();
    let (results, matrix_status) = match run_python(&request) {
        Ok(results) => results,
        Err(error) => {
            if let Some(reason) = error.strip_prefix("SKIP: ") {
                if live_required() {
                    panic!("{name} is required but skipped: {reason}");
                }
                println!("[SKIP] {name}: {reason}");
                return (HashMap::new(), HashMap::new());
            }
            panic!("{name} live run failed: {error}");
        }
    };
    if results.is_empty() && matrix_keys.is_empty() {
        return (results, matrix_status);
    }
    let elapsed = started.elapsed();
    let server_elapsed: f64 = results.values().map(|result| result.elapsed).sum();
    println!(
        "[PASS] {name}: {} queries, {elapsed:?} wall, {server_elapsed:.3}s server",
        results.len()
    );
    assert!(
        !results.is_empty(),
        "{name} executed no queries; the connection silently did nothing"
    );
    assert!(
        server_elapsed > 0.0,
        "{name} reports no server time; the connection silently did nothing"
    );
    (results, matrix_status)
}

fn build_r2_exists_local(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_exists_not(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let not = b.unary_expr(UnaryOp::Not, exists);
    b.where_expr(not);
    b.field("a", "name", Some("name"));
}

fn build_r2_exists_correlated(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        let city = s.prop("b", "city");
        let nyc = s.literal("NYC");
        let left = s.binary_expr(city, BinaryOp::Eq, nyc);
        let b_name = s.prop("b", "name");
        let a_name = s.prop("a", "name");
        let right = s.binary_expr(b_name, BinaryOp::Eq, a_name);
        let pred = s.binary_expr(left, BinaryOp::And, right);
        s.node_var("a")
            .to_types(vec![REL])
            .node(Some("b"), vec![LABEL])
            .where_expr(pred);
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_count_local(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let count = b.count_subquery(body);
    let zero = b.literal(0i64);
    let pred = b.binary_expr(count, BinaryOp::Gt, zero);
    b.where_expr(pred);
    b.field("a", "name", Some("name"));
}

fn build_r2_two_match_body(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]);
        s.r#match().match_node(Some("c"), vec![LABEL]);
        let city = s.prop("b", "city");
        let nyc = s.literal("NYC");
        let pred = s.binary_expr(city, BinaryOp::Eq, nyc);
        s.where_expr(pred);
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_outer_ref(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.node_var("a")
            .to_types(vec![REL])
            .node(Some("b"), vec![LABEL])
            .where_eq("a", "city", LiteralValue::String("NYC".into()));
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_non_eq(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL])
            .where_gt("b", "age", 30i64);
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_param(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]);
        let city = s.prop("b", "city");
        let param = s.param("city");
        let pred = s.binary_expr(city, BinaryOp::Eq, param);
        s.where_expr(pred);
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r2_union_branches(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists).field("a", "name", Some("name"));
    let mut right = QueryBuilder::new();
    right.match_node(Some("a"), vec![LABEL]);
    let body = right.subquery(|s| {
        s.match_node(Some("c"), vec![LABEL]).where_eq(
            "c",
            "city",
            LiteralValue::String("LA".into()),
        );
    });
    let exists = right.exists_subquery(body);
    right.where_expr(exists).field("a", "name", Some("name"));
    b.union(right);
}

fn build_r2_exists_in_return(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.r#return()
        .field("a", "name", Some("an"))
        .select_expr(exists, Some("has"));
}

fn build_r2_exists_in_order_by(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.r#return()
        .field("a", "name", Some("name"))
        .order_by(exists, true)
        .order_by_property("a", "name", true);
}

fn build_r2_nested_exists_in_count(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]);
        let inner_body = s.subquery(|inner| {
            inner
                .match_node(Some("c"), vec![LABEL])
                .where_eq("c", "age", 30i64);
        });
        let inner_exists = s.exists_subquery(inner_body);
        let city = s.prop("b", "city");
        let nyc = s.literal("NYC");
        let city_eq = s.binary_expr(city, BinaryOp::Eq, nyc);
        let pred = s.binary_expr(city_eq, BinaryOp::And, inner_exists);
        s.where_expr(pred);
    });
    let count = b.count_subquery(body);
    let zero = b.literal(0i64);
    let pred = b.binary_expr(count, BinaryOp::Gt, zero);
    b.where_expr(pred).field("a", "name", Some("name"));
}

fn build_r2_return_order_by_alias(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("x"), vec![LABEL]).where_eq(
            "x",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let a = b.ident("a");
    b.r#return()
        .select_expr(a, Some("x"))
        .order_by(exists, true)
        .order_by_property("x", "name", true)
        .limit(1);
}

fn build_r2_with_order_by_alias(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("x"), vec![LABEL]).where_eq(
            "x",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let a = b.ident("a");
    b.r#with()
        .select_expr(a, Some("x"))
        .order_by(exists, true)
        .order_by_property("x", "name", true)
        .limit(1)
        .r#return()
        .field("x", "name", Some("n"));
}

fn build_r2_special_string(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]);
        let city = s.prop("b", "city");
        let nyc = s.literal("NYC");
        let city_eq = s.binary_expr(city, BinaryOp::Eq, nyc);
        let name = s.prop("b", "name");
        let special = s.literal(LiteralValue::String("a'b\"c\\d%_".into()));
        let name_eq = s.binary_expr(name, BinaryOp::Eq, special);
        let pred = s.binary_expr(city_eq, BinaryOp::And, name_eq);
        s.where_expr(pred);
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists).field("a", "name", Some("name"));
}

fn build_r2_duplicate_key(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.node_with_props(
            Some("b"),
            vec![LABEL],
            vec![("city", LiteralValue::String("LA".into()))],
        )
        .where_eq("b", "city", LiteralValue::String("NYC".into()));
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists);
    b.field("a", "name", Some("name"));
}

fn build_r3_edge_eq(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_edge_reversed(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let since = b.prop("r", "since");
    let year = b.literal(2020i64);
    let pred = b.binary_expr(year, BinaryOp::Eq, since);
    b.where_expr(pred);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_edge_optional(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    b.optional_match()
        .node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_edge_mixed(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let since = b.prop("r", "since");
    let year = b.literal(2020i64);
    let left = b.binary_expr(since, BinaryOp::Eq, year);
    let weight = b.prop("r", "weight");
    let five = b.literal(5i64);
    let right = b.binary_expr(weight, BinaryOp::Gt, five);
    let pred = b.binary_expr(left, BinaryOp::And, right);
    b.where_expr(pred);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_edge_prev_match(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .r#match()
        .match_node(Some("c"), vec![LABEL]);
    let since = b.prop("r", "since");
    let year = b.literal(2020i64);
    let pred = b.binary_expr(since, BinaryOp::Eq, year);
    b.where_expr(pred);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"))
        .field("c", "name", Some("cn"));
}

fn build_r3_varlen(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .hops(1, 2)
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_param(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    let since = b.prop("r", "since");
    let param = b.param("since");
    let pred = b.binary_expr(since, BinaryOp::Eq, param);
    b.where_expr(pred);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_null(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", LiteralValue::Null);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_non_eq(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_gt("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r3_union_branches(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
    let mut right = QueryBuilder::new();
    right
        .match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2021i64);
    right
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
    b.union(right);
}

fn build_r3_edge_after_optional_match(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to(vec![REL], Some("r"))
        .node(Some("b"), vec![LABEL]);
    b.optional_match()
        .node(Some("b"), vec![LABEL])
        .to(vec![REL], Some("x"))
        .node(Some("c"), vec![LABEL]);
    b.r#match()
        .match_node(Some("d"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_r3_duplicate_key(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL])
        .to_with_props(vec![REL], Some("r"), vec![("since", 2021i64)])
        .node(Some("b"), vec![LABEL])
        .where_eq("r", "since", 2020i64);
    b.field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_r2_with_distinct_drop_then_local(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let one = b.literal(1i64);
    b.r#with()
        .distinct(true)
        .select_expr(one, Some("z"))
        .where_expr(exists);
    let z = b.ident("z");
    b.r#return().select_expr(z, Some("z"));
}

fn build_r2_with_agg_where_exists(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let name = b.prop("a", "name");
    b.r#with()
        .select_aggregate(name, AggregationFunc::Count, Some("c"))
        .where_expr(exists);
    let c = b.ident("c");
    b.r#return().select_expr(c, Some("c"));
}

fn build_r2_with_distinct_where_and_projected(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let one = b.literal(1i64);
    let z_ident = b.ident("z");
    let one_cmp = b.literal(1i64);
    let z_eq = b.binary_expr(z_ident, BinaryOp::Eq, one_cmp);
    let predicate = b.binary_expr(exists, BinaryOp::And, z_eq);
    b.r#with()
        .distinct(true)
        .select_expr(one, Some("z"))
        .where_expr(predicate);
    let z = b.ident("z");
    b.r#return().select_expr(z, Some("z"));
}

fn build_r2_with_distinct_alias_dropped_target(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let a_name = b.prop("a", "name");
    b.r#with()
        .distinct(true)
        .select_expr(a_name, Some("z"))
        .where_expr(exists);
    let z = b.ident("z");
    b.r#return().select_expr(z, Some("z"));
}

fn build_r2_with_distinct_order_by_dropped(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let a_name = b.prop("a", "name");
    b.r#with()
        .distinct(true)
        .select_expr(a_name, Some("z"))
        .order_by(exists, true);
    let z = b.ident("z");
    b.r#return().select_expr(z, Some("z"));
}

fn build_r2_with_agg_order_by_dropped(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("a"), vec![LABEL]).where_eq(
            "a",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    let name = b.prop("a", "name");
    b.r#with()
        .select_aggregate(name, AggregationFunc::Count, Some("c"))
        .order_by(exists, true);
    let c = b.ident("c");
    b.r#return().select_expr(c, Some("c"));
}

fn build_r2_body_name_shadows_return_alias(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists).field("a", "name", Some("b"));
}

fn build_r2_body_name_shared_with_other_exists(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let first_body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let first_exists = b.exists_subquery(first_body);
    let second_body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL])
            .where_eq("b", "age", 30i64);
    });
    let second_exists = b.exists_subquery(second_body);
    let predicate = b.binary_expr(first_exists, BinaryOp::And, second_exists);
    b.where_expr(predicate).field("a", "name", Some("name"));
}

fn build_r2_body_name_shared_with_union_branch(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![LABEL]);
    let body = b.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("NYC".into()),
        );
    });
    let exists = b.exists_subquery(body);
    b.where_expr(exists).field("a", "name", Some("name"));
    let mut right = QueryBuilder::new();
    right.match_node(Some("a"), vec![LABEL]);
    let body = right.subquery(|s| {
        s.match_node(Some("b"), vec![LABEL]).where_eq(
            "b",
            "city",
            LiteralValue::String("LA".into()),
        );
    });
    let exists = right.exists_subquery(body);
    right.where_expr(exists).field("a", "name", Some("name"));
    b.union(right);
}

struct Shape {
    name: &'static str,
    build: fn(&mut QueryBuilder),
    rule: RuleToggle,
    positive: bool,
}

fn dropped_name_shapes() -> Vec<Shape> {
    vec![
        Shape {
            name: "r2_with_distinct_drop_then_local",
            build: build_r2_with_distinct_drop_then_local,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_agg_where_exists",
            build: build_r2_with_agg_where_exists,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_distinct_where_and_projected",
            build: build_r2_with_distinct_where_and_projected,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_distinct_alias_dropped_target",
            build: build_r2_with_distinct_alias_dropped_target,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_distinct_order_by_dropped",
            build: build_r2_with_distinct_order_by_dropped,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_agg_order_by_dropped",
            build: build_r2_with_agg_order_by_dropped,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_body_name_shadows_return_alias",
            build: build_r2_body_name_shadows_return_alias,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_body_name_shared_with_other_exists",
            build: build_r2_body_name_shared_with_other_exists,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_body_name_shared_with_union_branch",
            build: build_r2_body_name_shared_with_union_branch,
            rule: RuleToggle::Subquery,
            positive: false,
        },
    ]
}

fn shapes() -> Vec<Shape> {
    let mut shapes = vec![
        Shape {
            name: "r2_exists_local",
            build: build_r2_exists_local,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_exists_not",
            build: build_r2_exists_not,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_exists_correlated",
            build: build_r2_exists_correlated,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_union_branches",
            build: build_r2_union_branches,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_exists_in_return",
            build: build_r2_exists_in_return,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_exists_in_order_by",
            build: build_r2_exists_in_order_by,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_nested_exists_in_count",
            build: build_r2_nested_exists_in_count,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_special_string",
            build: build_r2_special_string,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_return_order_by_alias",
            build: build_r2_return_order_by_alias,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_with_order_by_alias",
            build: build_r2_with_order_by_alias,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_count_local",
            build: build_r2_count_local,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_two_match_body",
            build: build_r2_two_match_body,
            rule: RuleToggle::Subquery,
            positive: true,
        },
        Shape {
            name: "r2_outer_ref",
            build: build_r2_outer_ref,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_non_eq",
            build: build_r2_non_eq,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_param",
            build: build_r2_param,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r2_duplicate_key",
            build: build_r2_duplicate_key,
            rule: RuleToggle::Subquery,
            positive: false,
        },
        Shape {
            name: "r3_edge_eq",
            build: build_r3_edge_eq,
            rule: RuleToggle::Edge,
            positive: true,
        },
        Shape {
            name: "r3_edge_reversed",
            build: build_r3_edge_reversed,
            rule: RuleToggle::Edge,
            positive: true,
        },
        Shape {
            name: "r3_edge_optional",
            build: build_r3_edge_optional,
            rule: RuleToggle::Edge,
            positive: true,
        },
        Shape {
            name: "r3_edge_mixed",
            build: build_r3_edge_mixed,
            rule: RuleToggle::Edge,
            positive: true,
        },
        Shape {
            name: "r3_edge_prev_match",
            build: build_r3_edge_prev_match,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_edge_after_optional_match",
            build: build_r3_edge_after_optional_match,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_union_branches",
            build: build_r3_union_branches,
            rule: RuleToggle::Edge,
            positive: true,
        },
        Shape {
            name: "r3_varlen",
            build: build_r3_varlen,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_param",
            build: build_r3_param,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_null",
            build: build_r3_null,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_non_eq",
            build: build_r3_non_eq,
            rule: RuleToggle::Edge,
            positive: false,
        },
        Shape {
            name: "r3_duplicate_key",
            build: build_r3_duplicate_key,
            rule: RuleToggle::Edge,
            positive: false,
        },
    ];
    shapes.extend(dropped_name_shapes());
    shapes
}

struct Engine {
    name: &'static str,
    engine: &'static str,
    port: u16,
    auth: Option<(&'static str, &'static str)>,
    dialect: Dialect,
    graph: &'static str,
    matrix_graph: &'static str,
    setup: Vec<String>,
    cleanup: Vec<String>,
}

fn engines() -> Vec<Engine> {
    vec![
        Engine {
            name: "Neo4j 5.26",
            engine: "bolt",
            port: NEO4J_PORT,
            auth: Some(("neo4j", "voyagerpass123")),
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![BOLT_FIXTURE.to_string()],
            cleanup: vec![BOLT_CLEANUP.to_string()],
        },
        Engine {
            name: "Neo4j 2026.04",
            engine: "bolt",
            port: NEO4J_2026_PORT,
            auth: Some(("neo4j", "voyagerpass123")),
            dialect: Dialect::Cypher25,
            graph: "",
            matrix_graph: "",
            setup: vec![BOLT_FIXTURE.to_string()],
            cleanup: vec![BOLT_CLEANUP.to_string()],
        },
        Engine {
            name: "Memgraph",
            engine: "bolt",
            port: MEMGRAPH_PORT,
            auth: None,
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![BOLT_FIXTURE.to_string()],
            cleanup: vec![BOLT_CLEANUP.to_string()],
        },
        Engine {
            name: "FalkorDB",
            engine: "falkordb",
            port: FALKORDB_PORT,
            auth: None,
            dialect: Dialect::FalkorDb,
            graph: FALKORDB_GRAPH,
            matrix_graph: FALKORDB_MATRIX_GRAPH,
            setup: vec![BOLT_FIXTURE.to_string()],
            cleanup: vec![BOLT_CLEANUP.to_string()],
        },
        Engine {
            name: "Apache AGE",
            engine: "age",
            port: AGE_PORT,
            auth: Some(("postgres", "voyagerpass123")),
            dialect: Dialect::age(AGE_GRAPH),
            graph: AGE_GRAPH,
            matrix_graph: AGE_MATRIX_GRAPH,
            setup: AGE_SETUP.iter().map(|s| s.to_string()).collect(),
            cleanup: vec![AGE_CLEANUP.to_string()],
        },
        Engine {
            name: "PostgreSQL 19",
            engine: "pg19",
            port: PG19_PORT,
            auth: Some(("postgres", "voyagerpass123")),
            dialect: Dialect::SqlPgq,
            graph: PG_GRAPH,
            matrix_graph: PG_MATRIX_GRAPH,
            setup: PG19_SETUP.iter().map(|s| s.to_string()).collect(),
            cleanup: PG19_CLEANUP.iter().map(|s| s.to_string()).collect(),
        },
        Engine {
            name: "DuckPGQ",
            engine: "duckpgq",
            port: 0,
            auth: None,
            dialect: Dialect::DuckPgq,
            graph: PG_GRAPH,
            matrix_graph: PG_MATRIX_GRAPH,
            setup: DUCKPGQ_SETUP.iter().map(|s| s.to_string()).collect(),
            cleanup: Vec::new(),
        },
        Engine {
            name: "Relate",
            engine: "relate",
            port: 0,
            auth: None,
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![BOLT_FIXTURE.to_string()],
            cleanup: Vec::new(),
        },
    ]
}

fn assert_negative_unchanged(engine: &str, shape: &Shape, dialect: &Dialect, graph_name: &str) {
    let on = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, true);
    let off = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, false);
    let prefix = match shape.rule {
        RuleToggle::Edge => "edge_predicate_pushdown:",
        RuleToggle::Subquery => "subquery_predicate_pushdown:",
    };
    match (on, off) {
        (
            Ok((on_statement, on_parameters, on_changes)),
            Ok((off_statement, off_parameters, off_changes)),
        ) => {
            assert_eq!(
                on_statement, off_statement,
                "{engine} {}: negative shape text must be identical",
                shape.name
            );
            assert_eq!(
                on_parameters, off_parameters,
                "{engine} {}: negative shape parameters must be identical",
                shape.name
            );
            assert!(
                !on_changes.iter().any(|change| change.starts_with(prefix))
                    && !off_changes.iter().any(|change| change.starts_with(prefix)),
                "{engine} {}: negative shape must record no rule entry: on={on_changes:?} off={off_changes:?}",
                shape.name
            );
        }
        (Err(on), Err(off)) => {
            assert_eq!(
                on, off,
                "{engine} {}: negative shape compile error must be identical",
                shape.name
            );
        }
        (on, off) => panic!(
            "{engine} {}: negative shape compile outcome changed: {on:?} vs {off:?}",
            shape.name
        ),
    }
}

fn add_positive_shape(
    engine: &str,
    shape: &Shape,
    dialect: &Dialect,
    graph_name: &str,
    queries: &mut Vec<Query>,
    comparisons: &mut Vec<String>,
) {
    let on = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, true);
    let off = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, false);
    let prefix = match shape.rule {
        RuleToggle::Edge => "edge_predicate_pushdown:",
        RuleToggle::Subquery => "subquery_predicate_pushdown:",
    };
    match (on, off) {
        (
            Ok((on_statement, on_parameters, on_changes)),
            Ok((off_statement, off_parameters, off_changes)),
        ) => {
            assert!(
                on_statement != off_statement
                    || on_changes.iter().any(|change| change.starts_with(prefix)),
                "{engine} {}: eligible shape must be rewritten by its rule",
                shape.name
            );
            assert!(
                !off_changes.iter().any(|change| change.starts_with(prefix)),
                "{engine} {}: disabled rule must record no entry: {off_changes:?}",
                shape.name
            );
            queries.push(Query {
                name: format!("{}__on", shape.name),
                statement: on_statement,
                parameters: on_parameters,
            });
            queries.push(Query {
                name: format!("{}__off", shape.name),
                statement: off_statement,
                parameters: off_parameters,
            });
            comparisons.push(shape.name.to_string());
        }
        (Err(on), Err(off)) if on == off => {
            println!(
                "[SKIP] {engine} {}: dialect rejects both texts ({on})",
                shape.name
            );
        }
        (Err(on), Err(off)) => {
            panic!(
                "{engine} {}: both texts fail differently: {on} | {off}",
                shape.name
            );
        }
        (Ok(_), Err(off)) => {
            panic!(
                "{engine} {}: rule-on compiles but rule-off fails: {off}",
                shape.name
            );
        }
        (Err(on), Ok(_)) => {
            panic!(
                "{engine} {}: rule broke a query the disabled run accepted: {on}",
                shape.name
            );
        }
    }
}

fn add_identical_shape(
    engine: &str,
    shape: &Shape,
    dialect: &Dialect,
    graph_name: &str,
    queries: &mut Vec<Query>,
    comparisons: &mut Vec<String>,
) {
    let on = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, true);
    let off = compile_shape(shape.build, dialect.clone(), graph_name, shape.rule, false);
    let prefix = match shape.rule {
        RuleToggle::Edge => "edge_predicate_pushdown:",
        RuleToggle::Subquery => "subquery_predicate_pushdown:",
    };
    match (on, off) {
        (
            Ok((on_statement, on_parameters, on_changes)),
            Ok((off_statement, off_parameters, off_changes)),
        ) => {
            assert_eq!(
                on_statement, off_statement,
                "{engine} {}: negative shape text must be identical",
                shape.name
            );
            assert_eq!(
                on_parameters, off_parameters,
                "{engine} {}: negative shape parameters must be identical",
                shape.name
            );
            assert!(
                !on_changes.iter().any(|change| change.starts_with(prefix))
                    && !off_changes.iter().any(|change| change.starts_with(prefix)),
                "{engine} {}: negative shape must record no rule entry: on={on_changes:?} off={off_changes:?}",
                shape.name
            );
            queries.push(Query {
                name: format!("{}__on", shape.name),
                statement: on_statement,
                parameters: on_parameters,
            });
            queries.push(Query {
                name: format!("{}__off", shape.name),
                statement: off_statement,
                parameters: off_parameters,
            });
            comparisons.push(shape.name.to_string());
        }
        (Err(on), Err(off)) if on == off => {
            println!(
                "[SKIP] {engine} {}: dialect rejects both texts ({on})",
                shape.name
            );
        }
        (Err(on), Err(off)) => panic!(
            "{engine} {}: both texts fail differently: {on} | {off}",
            shape.name
        ),
        (on, off) => panic!(
            "{engine} {}: compile outcome changed: {on:?} vs {off:?}",
            shape.name
        ),
    }
}

fn compare_comparisons(
    engine: &str,
    results: &HashMap<String, QueryResult>,
    comparisons: &[String],
) {
    for name in comparisons {
        let on = results
            .get(&format!("{name}__on"))
            .unwrap_or_else(|| panic!("{engine} {name}: missing on result"));
        let off = results
            .get(&format!("{name}__off"))
            .unwrap_or_else(|| panic!("{engine} {name}: missing off result"));
        if let Some(error) = &on.error {
            panic!("{engine} {name}: rewritten query errored on rule-on side: {error}");
        }
        if let Some(error) = &off.error {
            panic!("{engine} {name}: rewritten query errored on rule-off side: {error}");
        }
        println!(
            "[COUNT] {engine}|{name}: on={} off={}",
            on.rows.len(),
            off.rows.len()
        );
        assert_eq!(
            sorted_rows(&on.rows),
            sorted_rows(&off.rows),
            "{engine} {name}: rule-on rows differ from rule-off rows"
        );
    }
}

fn is_matrix_nonfinite_literal_key(key: &str) -> bool {
    matches!(key, "float_nan" | "float_pos_inf" | "float_neg_inf")
}

fn matrix_probe(key: &str, dialect: &Dialect) -> LiteralValue {
    let sql = matches!(dialect, Dialect::SqlPgq | Dialect::DuckPgq);
    match key {
        "int" => LiteralValue::Int64(42),
        "int_max" => LiteralValue::Int64(i64::MAX),
        "int_min" => LiteralValue::Int64(i64::MIN),
        "int_one" => LiteralValue::Float64(1.0),
        "float_one_int" => LiteralValue::Int64(1),
        "int_big" => LiteralValue::Float64(9007199254740992.0),
        "float_big" => LiteralValue::Int64(9007199254740993),
        "float" => LiteralValue::Float64(42.5),
        "float_nan" => LiteralValue::Float64(f64::NAN),
        "float_pos_inf" => LiteralValue::Float64(f64::INFINITY),
        "float_neg_inf" => LiteralValue::Float64(f64::NEG_INFINITY),
        "float_one" => LiteralValue::Float64(1.0),
        "float_neg_zero" => LiteralValue::Float64(-0.0),
        "string" => LiteralValue::String("x".to_string()),
        "bool_true" => LiteralValue::Bool(true),
        "bool_false" => LiteralValue::Bool(false),
        "null_value" | "missing" => LiteralValue::Int64(42),
        "list_int" => {
            if matches!(dialect, Dialect::DuckPgq) {
                LiteralValue::String("[1,2]".to_string())
            } else if sql {
                LiteralValue::String("{1,2}".to_string())
            } else {
                LiteralValue::Int64(1)
            }
        }
        "list_mixed" => {
            if sql {
                LiteralValue::String("[1,\"a\",true]".to_string())
            } else {
                LiteralValue::Int64(1)
            }
        }
        "list_nested" => {
            if sql {
                LiteralValue::String("[[1],[2]]".to_string())
            } else {
                LiteralValue::Int64(1)
            }
        }
        "map" => {
            if sql {
                LiteralValue::String("{\"a\":1}".to_string())
            } else {
                LiteralValue::Int64(1)
            }
        }
        "date" => LiteralValue::String("2020-01-01".to_string()),
        "datetime" => LiteralValue::String("2020-01-01 00:00:00".to_string()),
        "duration" => LiteralValue::String("1 day".to_string()),
        "point" => LiteralValue::Int64(1),
        other => panic!("unknown matrix key {other}"),
    }
}

fn matrix_keys(dialect: &Dialect) -> Vec<String> {
    let mut keys: Vec<String> = [
        "int",
        "int_max",
        "int_min",
        "int_one",
        "float_one_int",
        "int_big",
        "float_big",
        "float",
        "float_one",
        "float_neg_zero",
        "float_nan",
        "float_pos_inf",
        "float_neg_inf",
        "string",
        "bool_true",
        "bool_false",
        "null_value",
        "missing",
        "list_int",
        "list_mixed",
        "list_nested",
        "map",
        "date",
        "datetime",
        "duration",
        "point",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    if matches!(dialect, Dialect::SqlPgq | Dialect::DuckPgq) {
        keys.retain(|key| key != "point");
    }
    keys
}

fn compile_matrix_query(
    dialect: &Dialect,
    graph_name: &str,
    key: &str,
    probe: &LiteralValue,
    rule: RuleToggle,
    rule_enabled: bool,
) -> Result<(String, Value, Vec<String>), String> {
    let rel_label = format!("zz_feat602_TE_{key}");
    let property_name = format!("v_{key}");
    let probe = probe.clone();
    let build = move |b: &mut QueryBuilder| match rule {
        RuleToggle::Edge => {
            b.match_node(Some("a"), vec![MATRIX_NODE])
                .to(vec![rel_label.clone()], Some("r"))
                .node(Some("b"), vec![MATRIX_NODE]);
            let property = b.prop("r", property_name.clone());
            let value = b.literal(probe.clone());
            let predicate = b.binary_expr(property, BinaryOp::Eq, value);
            b.where_expr(predicate);
            b.field("a", "name", Some("a_name"))
                .field("b", "name", Some("b_name"));
        }
        RuleToggle::Subquery => {
            b.node_with_props(
                Some("a"),
                vec![MATRIX_NODE],
                vec![("name", LiteralValue::String("outer".into()))],
            );
            let body = b.subquery(|s| {
                s.match_node(Some("b"), vec![MATRIX_NODE]);
                let property = s.prop("b", property_name.clone());
                let value = s.literal(probe.clone());
                let predicate = s.binary_expr(property, BinaryOp::Eq, value);
                s.where_expr(predicate);
            });
            let exists = b.exists_subquery(body);
            b.where_expr(exists).field("a", "name", Some("a_name"));
        }
    };
    compile_shape(build, dialect.clone(), graph_name, rule, rule_enabled)
}

#[test]
fn live_rule_on_and_off_return_the_same_rows() {
    for engine in engines() {
        if engine.port != 0 && skip_or_fail(engine.name, engine.port) {
            continue;
        }
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        for shape in shapes() {
            if shape.name == "r2_exists_in_order_by" && engine.name == "Apache AGE" {
                println!(
                    "[SKIP] {} {}: engine rejects EXISTS in ORDER BY at runtime in both rule states",
                    engine.name, shape.name
                );
                continue;
            }
            if shape.positive {
                add_positive_shape(
                    engine.name,
                    &shape,
                    &engine.dialect,
                    engine.graph,
                    &mut queries,
                    &mut comparisons,
                );
            } else {
                assert_negative_unchanged(engine.name, &shape, &engine.dialect, engine.graph);
            }
        }
        let (results, _) = execute_suite(SuiteRequest {
            name: engine.name,
            engine: engine.engine,
            port: engine.port,
            auth: engine.auth,
            graph: engine.graph,
            matrix_graph: engine.matrix_graph,
            setup: &engine.setup,
            cleanup: &engine.cleanup,
            queries: &queries,
            matrix_keys: &[],
        });
        if results.is_empty() {
            continue;
        }
        compare_comparisons(engine.name, &results, &comparisons);
    }
}

#[test]
fn live_dropped_name_shapes_compile_identically_and_match_rows() {
    for engine in engines() {
        if engine.port != 0 && skip_or_fail(engine.name, engine.port) {
            continue;
        }
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        for shape in dropped_name_shapes() {
            add_identical_shape(
                engine.name,
                &shape,
                &engine.dialect,
                engine.graph,
                &mut queries,
                &mut comparisons,
            );
        }
        if queries.is_empty() {
            continue;
        }
        let (results, _) = execute_suite(SuiteRequest {
            name: &format!("{} dropped-name shapes", engine.name),
            engine: engine.engine,
            port: engine.port,
            auth: engine.auth,
            graph: engine.graph,
            matrix_graph: engine.matrix_graph,
            setup: &engine.setup,
            cleanup: &engine.cleanup,
            queries: &queries,
            matrix_keys: &[],
        });
        if results.is_empty() {
            continue;
        }
        for name in &comparisons {
            let on = results
                .get(&format!("{name}__on"))
                .unwrap_or_else(|| panic!("{} {name}: missing on result", engine.name));
            let off = results
                .get(&format!("{name}__off"))
                .unwrap_or_else(|| panic!("{} {name}: missing off result", engine.name));
            match (&on.error, &off.error) {
                (None, None) => {
                    println!(
                        "[COUNT] {}|{name}: on={} off={}",
                        engine.name,
                        on.rows.len(),
                        off.rows.len()
                    );
                    assert_eq!(
                        sorted_rows(&on.rows),
                        sorted_rows(&off.rows),
                        "{} {name}: identical ON/OFF rows differ",
                        engine.name
                    );
                }
                (Some(on_error), Some(off_error)) if on_error == off_error => {
                    println!(
                        "[SKIP] {} {name}: both rule states error identically: {on_error}",
                        engine.name
                    );
                }
                _ => panic!(
                    "{} {name}: ON/OFF outcome changed: on={:?} off={:?}",
                    engine.name, on.error, off.error
                ),
            }
        }
    }
}

#[test]
fn live_type_matrix_matches_unoptimized_rows_for_both_rules() {
    for engine in engines() {
        if engine.port != 0 && skip_or_fail(engine.name, engine.port) {
            continue;
        }
        let keys = matrix_keys(&engine.dialect);
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        for key in &keys {
            let probe = matrix_probe(key, &engine.dialect);
            if is_matrix_nonfinite_literal_key(key) {
                for rule in [RuleToggle::Edge, RuleToggle::Subquery] {
                    let on = compile_matrix_query(
                        &engine.dialect,
                        engine.matrix_graph,
                        key,
                        &probe,
                        rule,
                        true,
                    );
                    let off = compile_matrix_query(
                        &engine.dialect,
                        engine.matrix_graph,
                        key,
                        &probe,
                        rule,
                        false,
                    );
                    let prefix = match rule {
                        RuleToggle::Edge => "edge_predicate_pushdown:",
                        RuleToggle::Subquery => "subquery_predicate_pushdown:",
                    };
                    match (on, off) {
                        (
                            Ok((on_statement, on_parameters, on_changes)),
                            Ok((off_statement, off_parameters, off_changes)),
                        ) => {
                            assert_eq!(
                                on_statement, off_statement,
                                "{} {key} {rule:?}: non-finite literal must not be rewritten",
                                engine.name
                            );
                            assert_eq!(
                                on_parameters, off_parameters,
                                "{} {key} {rule:?}: non-finite literal parameters changed",
                                engine.name
                            );
                            assert!(
                                !on_changes.iter().any(|change| change.starts_with(prefix))
                                    && !off_changes.iter().any(|change| change.starts_with(prefix)),
                                "{} {key} {rule:?}: non-finite literal recorded a rule entry: on={on_changes:?} off={off_changes:?}",
                                engine.name
                            );
                        }
                        (Err(on), Err(off)) => assert_eq!(
                            on, off,
                            "{} {key} {rule:?}: non-finite literal compile error changed",
                            engine.name
                        ),
                        (on, off) => panic!(
                            "{} {key} {rule:?}: non-finite literal outcome changed: {on:?} vs {off:?}",
                            engine.name
                        ),
                    }
                }
                continue;
            }
            for rule in [RuleToggle::Edge, RuleToggle::Subquery] {
                let prefix = match rule {
                    RuleToggle::Edge => "edge_predicate_pushdown:",
                    RuleToggle::Subquery => "subquery_predicate_pushdown:",
                };
                let rule_name = match rule {
                    RuleToggle::Edge => "EdgePredicatePushdown",
                    RuleToggle::Subquery => "SubqueryPredicatePushdown",
                };
                let on = compile_matrix_query(
                    &engine.dialect,
                    engine.matrix_graph,
                    key,
                    &probe,
                    rule,
                    true,
                );
                let off = compile_matrix_query(
                    &engine.dialect,
                    engine.matrix_graph,
                    key,
                    &probe,
                    rule,
                    false,
                );
                match (on, off) {
                    (
                        Ok((on_statement, on_parameters, on_changes)),
                        Ok((off_statement, off_parameters, off_changes)),
                    ) => {
                        assert!(
                            on_statement != off_statement
                                || on_changes.iter().any(|change| change.starts_with(prefix)),
                            "{} {key} {rule_name}: matrix query must be rewritten",
                            engine.name
                        );
                        assert!(
                            !off_changes.iter().any(|change| change.starts_with(prefix)),
                            "{} {key} {rule_name}: disabled rule recorded an entry: {off_changes:?}",
                            engine.name
                        );
                        let base = match rule {
                            RuleToggle::Edge => format!("edge__{key}"),
                            RuleToggle::Subquery => format!("sub__{key}"),
                        };
                        queries.push(Query {
                            name: format!("{base}__on"),
                            statement: on_statement,
                            parameters: on_parameters,
                        });
                        queries.push(Query {
                            name: format!("{base}__off"),
                            statement: off_statement,
                            parameters: off_parameters,
                        });
                        comparisons.push(base);
                    }
                    (Err(on), Err(off)) if on == off => {
                        println!(
                            "[SKIP] {} {key} {rule_name}: dialect rejects both texts ({on})",
                            engine.name
                        );
                        continue;
                    }
                    (Err(on), Err(off)) => panic!(
                        "{} {key} {rule_name}: both texts fail differently: {on} | {off}",
                        engine.name
                    ),
                    (Ok(_), Err(off)) => panic!(
                        "{} {key} {rule_name}: rule-on compiles but rule-off fails: {off}",
                        engine.name
                    ),
                    (Err(on), Ok(_)) => panic!(
                        "{} {key} {rule_name}: rule broke a query the disabled run accepted: {on}",
                        engine.name
                    ),
                }
            }
        }
        let (results, status) = execute_suite(SuiteRequest {
            name: &format!("{} type matrix", engine.name),
            engine: engine.engine,
            port: engine.port,
            auth: engine.auth,
            graph: engine.graph,
            matrix_graph: engine.matrix_graph,
            setup: &engine.setup,
            cleanup: &engine.cleanup,
            queries: &queries,
            matrix_keys: &keys,
        });
        if results.is_empty() {
            continue;
        }
        for key in &keys {
            let status = status
                .get(key)
                .cloned()
                .unwrap_or_else(|| "missing-status".to_string());
            println!("[TYPE] {}|{key}: {status}", engine.name);
        }
        compare_comparisons(engine.name, &results, &comparisons);
    }
}

const F6023_NODE: &str = "zz_feat611_f6023_N";
const F6023_REL: &str = "zz_feat611_f6023_R";
const F6023_FALKOR_GRAPH: &str = "zz_feat611_f6023_falkor";
const F6023_AGE_GRAPH: &str = "zz_feat611_f6023_age";

fn f6023_fixture() -> String {
    format!(
        "CREATE (a:{F6023_NODE} {{name: 'a'}}), (b:{F6023_NODE} {{name: 'b'}}), (c:{F6023_NODE} {{name: 'c'}}), (d:{F6023_NODE} {{name: 'd'}}), (e:{F6023_NODE} {{name: 'e'}}) CREATE (a)-[:{F6023_REL} {{k: 1}}]->(b), (b)-[:{F6023_REL} {{k: 2}}]->(b), (c)-[:{F6023_REL} {{k: 1}}]->(d), (d)-[:{F6023_REL} {{k: 1}}]->(e), (e)-[:{F6023_REL}]->(a)"
    )
}

fn f6023_engines() -> Vec<Engine> {
    let cleanup = format!("MATCH (n:{F6023_NODE}) DETACH DELETE n");
    let fixture = f6023_fixture();
    vec![
        Engine {
            name: "Neo4j 5.26",
            engine: "bolt",
            port: NEO4J_PORT,
            auth: Some(("neo4j", "voyagerpass123")),
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![fixture.clone()],
            cleanup: vec![cleanup.clone()],
        },
        Engine {
            name: "Neo4j 2026.04",
            engine: "bolt",
            port: NEO4J_2026_PORT,
            auth: Some(("neo4j", "voyagerpass123")),
            dialect: Dialect::Cypher25,
            graph: "",
            matrix_graph: "",
            setup: vec![fixture.clone()],
            cleanup: vec![cleanup.clone()],
        },
        Engine {
            name: "Memgraph",
            engine: "bolt",
            port: MEMGRAPH_PORT,
            auth: None,
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![fixture.clone()],
            cleanup: vec![cleanup.clone()],
        },
        Engine {
            name: "FalkorDB",
            engine: "falkordb",
            port: FALKORDB_PORT,
            auth: None,
            dialect: Dialect::FalkorDb,
            graph: F6023_FALKOR_GRAPH,
            matrix_graph: "",
            setup: vec![fixture.clone()],
            cleanup: vec![cleanup],
        },
        Engine {
            name: "Apache AGE",
            engine: "age",
            port: AGE_PORT,
            auth: Some(("postgres", "voyagerpass123")),
            dialect: Dialect::age(F6023_AGE_GRAPH),
            graph: F6023_AGE_GRAPH,
            matrix_graph: "",
            setup: vec![
                format!("SELECT * FROM ag_catalog.create_graph('{F6023_AGE_GRAPH}')"),
                format!(
                    "SELECT * FROM cypher('{F6023_AGE_GRAPH}', $$ {fixture} $$) AS (result agtype)"
                ),
            ],
            cleanup: vec![format!(
                "SELECT * FROM ag_catalog.drop_graph('{F6023_AGE_GRAPH}', true)"
            )],
        },
        Engine {
            name: "Relate",
            engine: "relate",
            port: 0,
            auth: None,
            dialect: Dialect::Cypher,
            graph: "",
            matrix_graph: "",
            setup: vec![f6023_fixture()],
            cleanup: Vec::new(),
        },
    ]
}

fn build_f6023_own_match(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"));
}

fn build_f6023_optional_between(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE]);
    b.optional_match()
        .node(Some("a"), vec![F6023_NODE])
        .to(vec![F6023_REL], Some("x"))
        .node(Some("b"), vec![F6023_NODE]);
    b.r#match()
        .node(Some("d"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_f6023_erroring_optional(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE]);
    let name = b.prop("a", "name");
    let a = b.literal(LiteralValue::String("a".into()));
    let when = b.binary_expr(name, BinaryOp::Eq, a);
    let then = b.literal(LiteralValue::Bool(true));
    let left = b.prop("a", "name");
    let right = b.prop("a", "name");
    let diff = b.binary_expr(left, BinaryOp::Sub, right);
    let one = b.literal(LiteralValue::Int64(1));
    let division = b.binary_expr(one, BinaryOp::Div, diff);
    let zero = b.literal(LiteralValue::Int64(0));
    let otherwise = b.binary_expr(division, BinaryOp::Eq, zero);
    let case = b.case_when(None, vec![(when, then)], Some(otherwise));
    b.optional_match()
        .node(Some("a"), vec![F6023_NODE])
        .to(vec![F6023_REL], Some("x"))
        .node(Some("b"), vec![F6023_NODE])
        .where_expr(case);
    b.r#match()
        .node(Some("d"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_f6023_optional_b_after_optional(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE])
        .to(vec![F6023_REL], Some("r"))
        .node(Some("b"), vec![F6023_NODE]);
    b.optional_match()
        .node(Some("b"), vec![F6023_NODE])
        .to(vec![F6023_REL], Some("x"))
        .node(Some("c"), vec![F6023_NODE]);
    b.r#match()
        .node(Some("d"), vec![F6023_NODE])
        .where_eq("b", "name", LiteralValue::String("b".into()))
        .field("b", "name", Some("bn"))
        .field("d", "name", Some("dn"));
}

fn build_f6023_optional_unconnected(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE]);
    b.optional_match().node(Some("b"), vec![F6023_NODE]);
    b.r#match()
        .node(Some("d"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_f6023_cross_match(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE]);
    b.r#match()
        .node(Some("d"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"))
        .field("d", "name", Some("dn"));
}

fn build_f6023_earlier_bound_reused(b: &mut QueryBuilder) {
    b.match_node(Some("a"), vec![F6023_NODE]);
    b.r#match()
        .node(Some("a"), vec![F6023_NODE])
        .to(vec![F6023_REL], Some("x"))
        .node(Some("b"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("an"))
        .field("b", "name", Some("bn"));
}

fn build_f6023_unknown_clause_before(b: &mut QueryBuilder) {
    b.match_node(Some("seed"), vec![F6023_NODE]);
    let mut inner = QueryBuilder::new();
    let c = inner.match_node(Some("c"), vec![F6023_NODE]).ident("c");
    inner.r#return().select_expr(c, Some("c"));
    b.call_subquery(inner, Vec::new());
    b.r#match()
        .node(Some("a"), vec![F6023_NODE])
        .where_eq("a", "name", LiteralValue::String("a".into()))
        .field("a", "name", Some("name"));
}

fn compile_f6023(
    build: fn(&mut QueryBuilder),
    dialect: Dialect,
    graph_name: &str,
    rule_enabled: bool,
) -> Result<(String, Value, Vec<String>), String> {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let options = if rule_enabled {
        CompileOptions::default()
    } else {
        CompileOptions::default().without_rule(OptimizerRule::PredicatePushdown)
    }
    .with_optimization_report(true);
    let options = if matches!(
        dialect,
        Dialect::SqlPgq | Dialect::DuckPgq | Dialect::Age { .. }
    ) {
        options.with_graph_name(graph_name)
    } else {
        options
    };
    compile_with_report(builder, dialect, &options)
        .map(|(compiled, report)| {
            (
                compiled.statement,
                parameters_to_json(&compiled.parameters),
                report.changes,
            )
        })
        .map_err(|error| error.to_string())
}

type F6023Shape = (&'static str, fn(&mut QueryBuilder), bool);

#[test]
fn live_node_predicate_pushdown_stays_in_owning_match() {
    for engine in f6023_engines() {
        if engine.port != 0 && skip_or_fail(engine.name, engine.port) {
            continue;
        }
        let shapes: Vec<F6023Shape> = vec![
            ("f6023_own_match", build_f6023_own_match, true),
            (
                "f6023_optional_between",
                build_f6023_optional_between,
                false,
            ),
            (
                "f6023_erroring_optional",
                build_f6023_erroring_optional,
                false,
            ),
            (
                "f6023_optional_b_after_optional",
                build_f6023_optional_b_after_optional,
                false,
            ),
            (
                "f6023_optional_unconnected",
                build_f6023_optional_unconnected,
                false,
            ),
            ("f6023_cross_match", build_f6023_cross_match, false),
            (
                "f6023_earlier_bound_reused",
                build_f6023_earlier_bound_reused,
                false,
            ),
            (
                "f6023_unknown_clause_before",
                build_f6023_unknown_clause_before,
                false,
            ),
        ];
        let mut queries = Vec::new();
        let mut comparisons = Vec::new();
        let mut expected_rows = Vec::new();
        for (name, build, positive) in shapes {
            let on = compile_f6023(build, engine.dialect.clone(), engine.graph, true);
            let off = compile_f6023(build, engine.dialect.clone(), engine.graph, false);
            match (on, off) {
                (
                    Ok((on_statement, on_parameters, on_changes)),
                    Ok((off_statement, off_parameters, off_changes)),
                ) => {
                    if positive {
                        assert!(
                            on_statement != off_statement
                                || on_changes
                                    .iter()
                                    .any(|change| change.starts_with("predicate_pushdown:")),
                            "{} {name}: eligible shape must be rewritten",
                            engine.name
                        );
                        assert!(
                            !off_changes
                                .iter()
                                .any(|change| change.starts_with("predicate_pushdown:")),
                            "{} {name}: disabled rule recorded an entry: {off_changes:?}",
                            engine.name
                        );
                    } else {
                        assert_eq!(
                            on_statement, off_statement,
                            "{} {name}: negative shape text must be identical",
                            engine.name
                        );
                        assert_eq!(
                            on_parameters, off_parameters,
                            "{} {name}: negative shape parameters must be identical",
                            engine.name
                        );
                        assert!(
                            !on_changes
                                .iter()
                                .any(|change| change.starts_with("predicate_pushdown:"))
                                && !off_changes
                                    .iter()
                                    .any(|change| change.starts_with("predicate_pushdown:")),
                            "{} {name}: negative shape recorded a rule entry: on={on_changes:?} off={off_changes:?}",
                            engine.name
                        );
                    }
                    queries.push(Query {
                        name: format!("{name}__on"),
                        statement: on_statement,
                        parameters: on_parameters,
                    });
                    queries.push(Query {
                        name: format!("{name}__off"),
                        statement: off_statement,
                        parameters: off_parameters,
                    });
                    comparisons.push(name.to_string());
                    if !positive {
                        expected_rows.push(name.to_string());
                    }
                }
                (Err(on), Err(off)) if on == off => {
                    println!(
                        "[SKIP] {} {name}: dialect rejects both texts ({on})",
                        engine.name
                    );
                }
                (Err(on), Err(off)) => panic!(
                    "{} {name}: both texts fail differently: {on} | {off}",
                    engine.name
                ),
                (Ok(_), Err(off)) => panic!(
                    "{} {name}: rule-on compiles but rule-off fails: {off}",
                    engine.name
                ),
                (Err(on), Ok(_)) => panic!(
                    "{} {name}: rule broke a query the disabled run accepted: {on}",
                    engine.name
                ),
            }
        }
        if queries.is_empty() {
            continue;
        }
        let (results, _) = execute_suite(SuiteRequest {
            name: &format!("{} node pushdown scope", engine.name),
            engine: engine.engine,
            port: engine.port,
            auth: engine.auth,
            graph: engine.graph,
            matrix_graph: engine.matrix_graph,
            setup: &engine.setup,
            cleanup: &engine.cleanup,
            queries: &queries,
            matrix_keys: &[],
        });
        if results.is_empty() {
            continue;
        }
        for name in &comparisons {
            let on = results
                .get(&format!("{name}__on"))
                .unwrap_or_else(|| panic!("{} {name}: missing on result", engine.name));
            let off = results
                .get(&format!("{name}__off"))
                .unwrap_or_else(|| panic!("{} {name}: missing off result", engine.name));
            match (&on.error, &off.error) {
                (None, None) => {
                    println!(
                        "[COUNT] {}|{name}: on={} off={}",
                        engine.name,
                        on.rows.len(),
                        off.rows.len()
                    );
                    assert_eq!(
                        sorted_rows(&on.rows),
                        sorted_rows(&off.rows),
                        "{} {name}: ON/OFF rows differ",
                        engine.name
                    );
                }
                (Some(on_error), Some(off_error)) if on_error == off_error => {
                    println!(
                        "[SKIP] {} {name}: both rule states error identically: {on_error}",
                        engine.name
                    );
                    assert!(
                        expected_rows.contains(name),
                        "{} {name}: positive shape must not error identically",
                        engine.name
                    );
                }
                _ => panic!(
                    "{} {name}: ON/OFF outcome changed: on={:?} off={:?}",
                    engine.name, on.error, off.error
                ),
            }
        }
    }
}
