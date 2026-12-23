#![cfg(feature = "migrations")]

//! Live database checks for migration and governance lexical fixes.
//!
//! Applies real `.cypher` and `.sql` migration files loaded via `load_migrations_dir`
//! and `compile_plan` on Neo4j 5.26 (`:7687`), Memgraph (`:7688`), PostgreSQL 19 (`:5456`),
//! and Apache AGE (`:5455`) using the raw vendor client lane (`neo4j` / `psycopg` in the
//! workspace Python virtualenv), asserting real timings and cleaning up all `zz_lex3_` objects.
//! Scope note: this test exercises only raw vendor drivers rather than Voyager `Session`,
//! native Rust drivers, or `voyager exec`.

use std::fs;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use voyager_ogm::governance::legacy::{GovernanceSyntax, classify_statement_governance_for_syntax};
use voyager_ogm::migrations::{
    CompileMigrationOptions, MigrationDirection, compile_plan, load_migrations_dir,
};
use voyager_ogm::schema_diff::EngineTarget;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const MEMGRAPH_PORT: u16 = 7688;
const AGE_PORT: u16 = 5455;
const PG19_PORT: u16 = 5456;

const PYTHON: &str = r#"
import json
import sys
import time

payload = json.load(sys.stdin)
engine = payload["engine"]
host = payload["host"]
port = payload["port"]
setup = payload.get("setup", [])
statements = payload.get("statements", [])
verify = payload.get("verify", [])
cleanup = payload.get("cleanup", [])

started = time.monotonic()

if engine in ("neo4j", "memgraph"):
    from neo4j import GraphDatabase
    auth = tuple(payload["auth"]) if payload.get("auth") else None
    driver = GraphDatabase.driver(f"bolt://{host}:{port}", auth=auth)
    try:
        with driver.session() as session:
            for stmt in setup:
                session.run(stmt).consume()
            t0 = time.monotonic()
            for stmt in statements:
                session.run(stmt).consume()
            apply_ms = (time.monotonic() - t0) * 1000.0
            rows = []
            for stmt in verify:
                res = session.run(stmt)
                rows.append([list(r.values()) for r in res])
    finally:
        try:
            with driver.session() as session:
                for stmt in cleanup:
                    session.run(stmt).consume()
        finally:
            driver.close()
    print(json.dumps({
        "apply_ms": apply_ms,
        "total_ms": (time.monotonic() - started) * 1000.0,
        "rows": rows,
    }))
elif engine in ("pg19", "age"):
    import psycopg
    dsn = payload["dsn"]
    with psycopg.connect(dsn, autocommit=True) as conn:
        try:
            with conn.cursor() as cur:
                for stmt in setup:
                    cur.execute(stmt)
                t0 = time.monotonic()
                for stmt in statements:
                    cur.execute(stmt)
                apply_ms = (time.monotonic() - t0) * 1000.0
                rows = []
                for stmt in verify:
                    cur.execute(stmt)
                    rows.append([list(r) for r in cur.fetchall()])
        finally:
            with conn.cursor() as cur:
                for stmt in cleanup:
                    cur.execute(stmt)
    print(json.dumps({
        "apply_ms": apply_ms,
        "total_ms": (time.monotonic() - started) * 1000.0,
        "rows": rows,
    }))
else:
    raise ValueError(f"unsupported engine {engine}")
"#;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tempdir(tag: &str) -> TempDir {
    let base = option_env!("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/tmp/live_lexer_migrations")
        });
    let dir = base.join(format!("voyager-lex3-live-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create tempdir");
    TempDir(dir)
}

fn port_reachable(port: u16) -> bool {
    let addr: SocketAddr = format!("{HOST}:{port}").parse().unwrap();
    TcpStream::connect_timeout(&addr, Duration::from_secs(2)).is_ok()
}

fn live_required() -> bool {
    std::env::var("VOYAGER_LIVE_REQUIRED").ok().as_deref() == Some("1")
}

fn venv_python() -> Option<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
    let candidate = root.join(".venv/bin/python");
    candidate.exists().then_some(candidate)
}

fn run_python_payload(payload: Value) -> Value {
    let py = venv_python().expect(".venv/bin/python must exist");
    let mut child = Command::new(py)
        .arg("-c")
        .arg(PYTHON)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait python");
    assert!(
        out.status.success(),
        "python live runner failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("parse python JSON output")
}

fn load_and_compile_raw_cypher(
    tag: &str,
    label: &str,
    rel: &str,
    target: EngineTarget,
) -> Vec<String> {
    let dir = tempdir(tag);
    let cypher_body = format!(
        "// @voyager id: 0001_{tag}\n\
         // @voyager dialect: cypher\n\
         /* outer /* inner */ CREATE (a:{label} {{name: 'alice'}})-[:{rel}]->(b:{label} {{name: 'bob'}});\n\
         MATCH (a:{label})--(b:{label}) SET a.paired = true;\n"
    );
    assert!(
        !cypher_body.contains('\r'),
        "Cypher migration fixture must never contain bare CR"
    );
    fs::write(dir.0.join(format!("0001_{tag}.cypher")), cypher_body).unwrap();
    let chain = load_migrations_dir(&dir.0).expect("load cypher migration");
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        target,
        &CompileMigrationOptions::default(),
    )
    .expect("compile cypher migration");
    let stmts = plan.revisions[0].steps[0].statements.clone();
    assert_eq!(stmts.len(), 2, "{stmts:#?}");
    assert!(
        stmts[1].contains("--"),
        "undirected `--` must survive: {stmts:?}"
    );
    stmts
}

#[test]
fn live_cypher_migrations_apply_undirected_and_non_nested_comments_on_neo4j_and_memgraph() {
    if venv_python().is_none() {
        if live_required() {
            panic!(".venv/bin/python missing");
        }
        eprintln!("[SKIP] .venv/bin/python missing");
        return;
    }

    // Neo4j 5.26 (7687)
    if port_reachable(NEO4J_PORT) {
        let label = "ZzLex3Neo4jNode";
        let rel = "ZZ_LEX3_NEO4J_REL";
        let stmts = load_and_compile_raw_cypher("neo4j", label, rel, EngineTarget::Neo4jCommunity);
        let started = Instant::now();
        let res = run_python_payload(json!({
            "engine": "neo4j",
            "host": HOST,
            "port": NEO4J_PORT,
            "auth": ["neo4j", "voyagerpass123"],
            "setup": [format!("MATCH (n:{label}) DETACH DELETE n")],
            "statements": stmts,
            "verify": [format!("MATCH (a:{label})--(b:{label}) WHERE a.paired = true RETURN count(*) AS c")],
            "cleanup": [format!("MATCH (n:{label}) DETACH DELETE n")],
        }));
        let count = res["rows"][0][0][0].as_i64().unwrap();
        assert_eq!(count, 2, "Neo4j undirected `(a)--(b)` match count: {res}");
        eprintln!(
            "[live] Neo4j 5.26 (:7687) cypher migration apply_ms={:.2} total_ms={:.2} wall_ms={:.2}",
            res["apply_ms"].as_f64().unwrap(),
            res["total_ms"].as_f64().unwrap(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    } else if live_required() {
        panic!("Neo4j port {NEO4J_PORT} unreachable");
    } else {
        eprintln!("[SKIP] Neo4j port {NEO4J_PORT} unreachable");
    }

    // Memgraph (7688) - never send bare `\r`.
    if port_reachable(MEMGRAPH_PORT) {
        let label = "ZzLex3MemgraphNode";
        let rel = "ZZ_LEX3_MG_REL";
        let stmts = load_and_compile_raw_cypher("memgraph", label, rel, EngineTarget::Memgraph);
        for s in &stmts {
            assert!(!s.contains('\r'), "never send bare CR to Memgraph: {s:?}");
        }
        let started = Instant::now();
        let res = run_python_payload(json!({
            "engine": "memgraph",
            "host": HOST,
            "port": MEMGRAPH_PORT,
            "setup": [format!("MATCH (n:{label}) DETACH DELETE n")],
            "statements": stmts,
            "verify": [format!("MATCH (a:{label})--(b:{label}) WHERE a.paired = true RETURN count(*) AS c")],
            "cleanup": [format!("MATCH (n:{label}) DETACH DELETE n")],
        }));
        let count = res["rows"][0][0][0].as_i64().unwrap();
        assert_eq!(
            count, 2,
            "Memgraph undirected `(a)--(b)` match count: {res}"
        );
        eprintln!(
            "[live] Memgraph (:7688) cypher migration apply_ms={:.2} total_ms={:.2} wall_ms={:.2}",
            res["apply_ms"].as_f64().unwrap(),
            res["total_ms"].as_f64().unwrap(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    } else if live_required() {
        panic!("Memgraph port {MEMGRAPH_PORT} unreachable");
    } else {
        eprintln!("[SKIP] Memgraph port {MEMGRAPH_PORT} unreachable");
    }
}

#[test]
fn live_sql_and_age_migrations_apply_on_pg19_and_age() {
    if venv_python().is_none() {
        if live_required() {
            panic!(".venv/bin/python missing");
        }
        eprintln!("[SKIP] .venv/bin/python missing");
        return;
    }

    // PostgreSQL 19 (5456)
    if port_reachable(PG19_PORT) {
        let dir = tempdir("pg19");
        let table = "public.zz_lex3_pg_items";
        let sql_body = format!(
            "-- @voyager id: 0001_zz_lex3_pg\n\
             -- @voyager dialect: postgresql\n\
             /* outer /* inner; */ still comment */\n\
             CREATE TABLE IF NOT EXISTS {table} (id INT PRIMARY KEY, note TEXT);\n\
             INSERT INTO {table} (id, note) VALUES \
             (1, $tag$semi;colon$tag$), \
             (2, E'a\\';b'), \
             (3, U&'a''b;c'), \
             (4, $é$utf8;tag$é$);\n"
        );
        fs::write(dir.0.join("0001_zz_lex3_pg.sql"), sql_body).unwrap();
        let chain = load_migrations_dir(&dir.0).expect("load pg19 sql migration");
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Postgres19,
            &CompileMigrationOptions::default(),
        )
        .expect("compile pg19 sql migration");
        let stmts = plan.revisions[0].steps[0].statements.clone();
        assert_eq!(stmts.len(), 2, "{stmts:#?}");

        let started = Instant::now();
        let res = run_python_payload(json!({
            "engine": "pg19",
            "host": HOST,
            "port": PG19_PORT,
            "dsn": format!("postgresql://postgres:voyagerpass123@{HOST}:{PG19_PORT}/voyager_graph"),
            "setup": [format!("DROP TABLE IF EXISTS {table}")],
            "statements": stmts,
            "verify": [
                format!("SELECT count(*), min(note), max(note) FROM {table}"),
                "SELECT x$$ FROM (SELECT 42 AS x$$) t",
            ],
            "cleanup": [format!("DROP TABLE IF EXISTS {table}")],
        }));
        assert_eq!(res["rows"][0][0][0].as_i64().unwrap(), 4, "{res}");
        assert_eq!(res["rows"][1][0][0].as_i64().unwrap(), 42, "{res}");
        eprintln!(
            "[live] PostgreSQL 19 (:5456) SQL migration apply_ms={:.2} total_ms={:.2} wall_ms={:.2}",
            res["apply_ms"].as_f64().unwrap(),
            res["total_ms"].as_f64().unwrap(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    } else if live_required() {
        panic!("PG19 port {PG19_PORT} unreachable");
    } else {
        eprintln!("[SKIP] PG19 port {PG19_PORT} unreachable");
    }

    // Apache AGE (5455)
    if port_reachable(AGE_PORT) {
        let dir = tempdir("age");
        let graph = "zz_lex3_age_graph";
        let age_create_q = format!(
            "SELECT * FROM ag_catalog.cypher('{graph}', $$ CREATE (a:ZzLex3Age {{s1: 'a''b', s2: 'a\\'b'}})-[:ZZ_LEX3_REL]->(b:ZzLex3Age {{s: 'ok'}}) $$) AS (v agtype)"
        );
        let age_match_q = format!(
            "SELECT * FROM ag_catalog.cypher('{graph}', $$ MATCH (a:ZzLex3Age)--(b:ZzLex3Age) RETURN count(*) $$) AS (c agtype)"
        );
        assert!(
            classify_statement_governance_for_syntax(&age_match_q, GovernanceSyntax::Sql)
                .recognized
        );

        let sql_body = format!(
            "-- @voyager id: 0001_zz_lex3_age\n\
             -- @voyager dialect: age\n\
             {age_create_q};\n\
             {age_match_q};\n"
        );
        fs::write(dir.0.join("0001_zz_lex3_age.sql"), sql_body).unwrap();
        let chain = load_migrations_dir(&dir.0).expect("load age sql migration");
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Age,
            &CompileMigrationOptions {
                graph_name: Some(graph.to_string()),
                ..CompileMigrationOptions::default()
            },
        )
        .expect("compile age sql migration");
        let stmts = plan.revisions[0].steps[0].statements.clone();
        assert_eq!(stmts.len(), 2, "{stmts:#?}");

        let started = Instant::now();
        let res = run_python_payload(json!({
            "engine": "age",
            "host": HOST,
            "port": AGE_PORT,
            "dsn": format!("postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"),
            "setup": [
                "LOAD 'age'",
                "SET search_path = ag_catalog, \"$user\", public",
                format!("SELECT * FROM ag_catalog.drop_graph('{graph}', true) WHERE EXISTS (SELECT 1 FROM ag_catalog.ag_graph WHERE name = '{graph}')"),
                format!("SELECT * FROM ag_catalog.create_graph('{graph}')"),
            ],
            "statements": stmts,
            "verify": [age_match_q],
            "cleanup": [
                format!("SELECT * FROM ag_catalog.drop_graph('{graph}', true) WHERE EXISTS (SELECT 1 FROM ag_catalog.ag_graph WHERE name = '{graph}')"),
            ],
        }));
        assert_eq!(res["rows"][0][0][0].as_str().unwrap(), "2", "{res}");
        eprintln!(
            "[live] Apache AGE (:5455) SQL+cypher() migration apply_ms={:.2} total_ms={:.2} wall_ms={:.2}",
            res["apply_ms"].as_f64().unwrap(),
            res["total_ms"].as_f64().unwrap(),
            started.elapsed().as_secs_f64() * 1000.0
        );
    } else if live_required() {
        panic!("AGE port {AGE_PORT} unreachable");
    } else {
        eprintln!("[SKIP] AGE port {AGE_PORT} unreachable");
    }
}
