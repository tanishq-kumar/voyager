//! Live `exec` and `explain` tests.
//!
//! Every test skips when its database port is not reachable. Objects use the
//! `zz_exec494_` / `ZzExec494` prefixes and are removed before assertions run.
//! Point the tests at another host with `VOYAGER_TEST_HOST` (default `127.0.0.1`).

use std::fs;
use std::io::Write as _;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use voyager_drivers::AsyncConnection as _;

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

fn unique_prefix(tag: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("{tag}{}x{nanos}", std::process::id())
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "voyager-exec494-{}-{}",
            std::process::id(),
            unique_prefix("d")
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn run_cli(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command
        .current_dir(dir)
        .args(args)
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .env("VOYAGER_EXEC494_PASSWORD", "voyagerpass123");
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run voyager")
}

fn run_with_stdin(dir: &Path, args: &[&str], input: &[u8], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command
        .current_dir(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .env("VOYAGER_EXEC494_PASSWORD", "voyagerpass123");
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command.spawn().expect("spawn voyager");
    child
        .stdin
        .as_mut()
        .expect("stdin")
        .write_all(input)
        .expect("write stdin");
    child.wait_with_output().expect("wait for voyager")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}): {}\nstderr: {}",
            stdout(output),
            stderr(output)
        )
    })
}

fn json_stderr(output: &Output) -> Value {
    serde_json::from_str(stderr(output).trim()).unwrap_or_else(|error| {
        panic!(
            "stderr is not JSON ({error}): {}\nstdout: {}",
            stderr(output),
            stdout(output)
        )
    })
}

fn assert_row_name(what: &str, output: &Output, expected: &str) {
    assert!(
        output.status.success(),
        "{what} failed: {}\n{}",
        stdout(output),
        stderr(output)
    );
    let payload = json_stdout(output);
    assert_eq!(payload["rows"][0]["name"], expected, "{what}: {payload}");
}

fn assert_syntax_fields(output: &Output, statement: &str, code: &str) {
    assert!(!output.status.success(), "syntax error must fail");
    let payload = json_stderr(output);
    assert_eq!(payload["code"], code, "{payload}");
    assert_eq!(payload["statement"], statement, "{payload}");
    let position = &payload["position"];
    assert!(position.is_object(), "position missing: {payload}");
    assert!(position["line"].as_u64().is_some(), "{payload}");
    assert!(position["column"].as_u64().is_some(), "{payload}");
}

fn assert_engine_error(
    what: &str,
    output: &Output,
    statement: &str,
    code: &str,
    require_position: bool,
) {
    assert!(
        !output.status.success(),
        "{what} must fail: {}",
        stdout(output)
    );
    let payload = json_stderr(output);
    assert_eq!(payload["code"], code, "{what}: {payload}");
    assert_eq!(payload["statement"], statement, "{what}: {payload}");
    if require_position {
        let position = &payload["position"];
        assert!(position.is_object(), "{what} position missing: {payload}");
        assert!(position["line"].as_u64().is_some(), "{what}: {payload}");
        assert!(position["column"].as_u64().is_some(), "{what}: {payload}");
    }
}

const SPEC: &str = r#"{
  "spec_version": 1,
  "matches": [{"paths": [[["node", "p", ["ZzExec494Spec"]]]]}],
  "projections": [["field", "p", "name", "name"]]
}"#;

fn write_project(
    dir: &Path,
    profile: &str,
    uri: &str,
    username: Option<&str>,
    dialect: &str,
    graph_name: Option<&str>,
    read_only: bool,
) {
    let path = dir.join("voyager.toml");
    let mut config = fs::read_to_string(&path).unwrap_or_default();
    config.push_str(&format!(
        "[profiles.{profile}]\nuri = \"{uri}\"\ndialect = \"{dialect}\"\n"
    ));
    if let Some(username) = username {
        config.push_str(&format!(
            "username = \"{username}\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\n"
        ));
    }
    if let Some(graph_name) = graph_name {
        config.push_str(&format!("graph_name = \"{graph_name}\"\n"));
    }
    if read_only {
        config.push_str("read_only = true\n");
    }
    config.push('\n');
    fs::write(path, config).expect("write voyager.toml");
    fs::write(dir.join("spec.json"), SPEC).expect("write spec");
}

struct Engine {
    name: &'static str,
    port: u16,
    host: String,
    raw_uri: String,
    profile_uri: String,
    username: Option<&'static str>,
    dialect: &'static str,
}

impl Engine {
    fn new(
        name: &'static str,
        port: u16,
        scheme: &str,
        username: Option<&'static str>,
        dialect: &'static str,
    ) -> Self {
        let host = host();
        let credentials = match username {
            Some(username) => format!("{username}:voyagerpass123@"),
            None => String::new(),
        };
        let path = if matches!(scheme, "age" | "postgresql") {
            "/voyager_graph"
        } else {
            ""
        };
        Self {
            name,
            port,
            raw_uri: format!("{scheme}://{credentials}{host}:{port}{path}"),
            profile_uri: format!("{scheme}://{host}:{port}{path}"),
            host,
            username,
            dialect,
        }
    }

    fn skip(&self) -> bool {
        if is_reachable(self.port) {
            false
        } else {
            eprintln!(
                "[SKIP] {} is not reachable on {}:{}",
                self.name, self.host, self.port
            );
            true
        }
    }
}

struct EngineCleanup {
    dir: PathBuf,
    raw_uri: String,
    dialect: &'static str,
    graph: String,
    label: String,
    table: String,
    unique_table: String,
    armed: bool,
}

impl Drop for EngineCleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let dir = self.dir.as_path();
        match self.dialect {
            "age" => {
                let _ = run_cli(
                    dir,
                    &[
                        "exec",
                        "--uri",
                        &self.raw_uri,
                        &format!("SELECT drop_graph('{}', true)", self.graph),
                    ],
                    &[],
                );
                let _ = run_cli(
                    dir,
                    &[
                        "exec",
                        "--uri",
                        &self.raw_uri,
                        &format!("DROP TABLE IF EXISTS {}", self.unique_table),
                    ],
                    &[],
                );
            }
            "sql_pgq" => {
                for statement in [
                    format!("DROP PROPERTY GRAPH IF EXISTS {}", self.graph),
                    format!("DROP TABLE IF EXISTS {}", self.table),
                    format!("DROP TABLE IF EXISTS {}", self.unique_table),
                    format!("DROP TABLE IF EXISTS {}_ro", self.table),
                ] {
                    let _ = run_cli(dir, &["exec", "--uri", &self.raw_uri, &statement], &[]);
                }
            }
            "falkordb" => {
                if let Ok(parsed) = voyager_drivers::ParsedUri::parse(&self.raw_uri) {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .expect("runtime");
                    let graph = self.graph.clone();
                    runtime.block_on(async move {
                        if let Ok(mut conn) =
                            voyager_drivers::RedisConnection::connect(&parsed).await
                        {
                            let _ = conn.execute_raw(&["GRAPH.DELETE", &graph]).await;
                            let _ = conn.close().await;
                        }
                    });
                }
            }
            _ => {
                let _ = run_cli(
                    dir,
                    &[
                        "exec",
                        "--uri",
                        &self.raw_uri,
                        &format!("MATCH (n:{}) DETACH DELETE n", self.label),
                    ],
                    &[],
                );
            }
        }
    }
}

fn cypher_label_query(label: &str) -> String {
    format!("MATCH (p:{label}) RETURN p.name AS name")
}

fn engine_test(engine: Engine, tag: &str, graph_suffix: &str) {
    if engine.skip() {
        return;
    }
    let prefix = unique_prefix(tag);
    let label = "ZzExec494Spec";
    let graph = format!("zz_exec494_{graph_suffix}_g_{prefix}");
    let table = format!("zz_exec494_{graph_suffix}_t_{prefix}");
    let temp = TempDir::new();
    let dir = temp.path();
    let raw_uri = if engine.dialect == "falkordb" {
        format!("{}?graph={graph}", engine.raw_uri)
    } else {
        engine.raw_uri.clone()
    };
    write_project(
        dir,
        "exec_mode",
        &engine.profile_uri,
        engine.username,
        engine.dialect,
        if matches!(engine.dialect, "age" | "sql_pgq" | "falkordb") {
            Some(&graph)
        } else {
            None
        },
        false,
    );
    write_project(
        dir,
        "exec_ro",
        &engine.profile_uri,
        engine.username,
        engine.dialect,
        if matches!(engine.dialect, "age" | "sql_pgq" | "falkordb") {
            Some(&graph)
        } else {
            None
        },
        true,
    );

    // Fixture.
    match engine.dialect {
        "age" => {
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("SELECT create_graph('{graph}')"),
                ],
                &[],
            );
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!(
                        "SELECT * FROM cypher('{graph}', $$ CREATE (n:{label} {{name: 'a'}}) RETURN n $$) AS (n agtype)"
                    ),
                ],
                &[],
            );
        }
        "sql_pgq" => {
            let statements = [
                format!("DROP PROPERTY GRAPH IF EXISTS {graph}"),
                format!("DROP TABLE IF EXISTS {table}"),
                format!("CREATE TABLE {table} (id int primary key, name text)"),
                format!("INSERT INTO {table} VALUES (1, 'a')"),
                format!(
                    "CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL \"{label}\" PROPERTIES (id, name))"
                ),
            ];
            for statement in statements {
                let output = run_cli(dir, &["exec", "--uri", &raw_uri, &statement], &[]);
                assert!(output.status.success(), "{statement}: {}", stderr(&output));
            }
        }
        _ => {
            let create = format!("CREATE (n:{label} {{name: 'a'}}) RETURN n");
            let output = run_cli(dir, &["exec", "--uri", &raw_uri, &create], &[]);
            assert!(output.status.success(), "create: {}", stderr(&output));
        }
    }

    // Raw mode.
    let raw_query = match engine.dialect {
        "age" => format!(
            "SELECT * FROM cypher('{graph}', $$ MATCH (p:{label}) RETURN p.name $$) AS (name agtype)"
        ),
        "sql_pgq" => {
            format!("SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name))")
        }
        _ => cypher_label_query(label),
    };
    let raw = run_cli(
        dir,
        &["exec", "--uri", &raw_uri, &raw_query, "-f", "json"],
        &[],
    );

    // Spec mode.
    let spec = run_cli(
        dir,
        &[
            "exec",
            "-p",
            "exec_mode",
            "--spec",
            "spec.json",
            "-f",
            "json",
        ],
        &[],
    );

    // Compiled pipe mode.
    let mut compile_args = vec![
        "compile",
        "spec.json",
        "--dialect",
        engine.dialect,
        "-f",
        "json",
    ];
    if matches!(engine.dialect, "age" | "sql_pgq") {
        compile_args.extend(["--graph-name", graph.as_str()]);
    }
    let compile = run_cli(dir, &compile_args, &[]);
    assert!(compile.status.success(), "compile: {}", stderr(&compile));
    let compiled = run_with_stdin(
        dir,
        &["exec", "-p", "exec_mode", "--compiled", "-", "-f", "json"],
        &compile.stdout,
        &[],
    );

    // Explain and analyze.
    let explain_query = match engine.dialect {
        "age" | "sql_pgq" => "SELECT 1 AS x".to_string(),
        _ => cypher_label_query(label),
    };
    let explain = run_cli(
        dir,
        &["explain", "--uri", &raw_uri, &explain_query, "-f", "json"],
        &[],
    );
    let analyze = run_cli(
        dir,
        &[
            "explain",
            "--uri",
            &raw_uri,
            &explain_query,
            "--analyze",
            "-f",
            "json",
        ],
        &[],
    );

    // Read-only rejection.
    let write_query = match engine.dialect {
        "age" => format!(
            "SELECT * FROM cypher('{graph}', $$ CREATE (n:{label} {{name: 'no'}}) $$) AS (v agtype)"
        ),
        "sql_pgq" => format!("CREATE TABLE {table}_ro (id int)"),
        _ => format!("CREATE (n:{label} {{name: 'no'}})"),
    };
    let read_only = run_cli(
        dir,
        &["exec", "-p", "exec_ro", &write_query, "-f", "json"],
        &[],
    );

    // Syntax error fields.
    let syntax = match engine.dialect {
        "age" => "SELECT 1 +".to_string(),
        "sql_pgq" => "SELECT 1 +".to_string(),
        _ => "MATCH (n) RETRUN n".to_string(),
    };
    let syntax_output = run_cli(
        dir,
        &["exec", "--uri", &raw_uri, &syntax, "-f", "json"],
        &[],
    );

    // SQL constraint and catalog errors must carry the statement and the SQLSTATE code.
    let unique_table = format!("{table}_uq");
    let mut sql_errors: Vec<(&str, String, Output, bool)> = Vec::new();
    if matches!(engine.dialect, "age" | "sql_pgq") {
        let statements = [
            format!("DROP TABLE IF EXISTS {unique_table}"),
            format!("CREATE TABLE {unique_table} (id int primary key, email text unique not null)"),
            format!("INSERT INTO {unique_table} VALUES (1, 'zz_exec494@example.com')"),
        ];
        for statement in statements {
            let output = run_cli(dir, &["exec", "--uri", &raw_uri, &statement], &[]);
            assert!(output.status.success(), "{statement}: {}", stderr(&output));
        }
        let unique = format!("INSERT INTO {unique_table} VALUES (2, 'zz_exec494@example.com')");
        sql_errors.push((
            "unique",
            unique.clone(),
            run_cli(
                dir,
                &["exec", "--uri", &raw_uri, &unique, "-f", "json"],
                &[],
            ),
            false,
        ));
        let not_null = format!("INSERT INTO {unique_table} (id, email) VALUES (3, NULL)");
        sql_errors.push((
            "not-null",
            not_null.clone(),
            run_cli(
                dir,
                &["exec", "--uri", &raw_uri, &not_null, "-f", "json"],
                &[],
            ),
            false,
        ));
        let missing_column = format!("SELECT zz_exec494_missing_column FROM {unique_table}");
        sql_errors.push((
            "undefined column",
            missing_column.clone(),
            run_cli(
                dir,
                &["exec", "--uri", &raw_uri, &missing_column, "-f", "json"],
                &[],
            ),
            true,
        ));
    }
    let missing_graph = if engine.dialect == "age" {
        let missing = format!("zz_exec494_missing_graph_{graph_suffix}");
        let statement = format!("SELECT * FROM cypher('{missing}', $$ RETURN 1 $$) AS (v agtype)");
        Some((
            statement.clone(),
            run_cli(
                dir,
                &["exec", "--uri", &raw_uri, &statement, "-f", "json"],
                &[],
            ),
        ))
    } else {
        None
    };
    let unknown_function = if matches!(engine.dialect, "age" | "sql_pgq") {
        "SELECT zz_exec494_missing_function(1)".to_string()
    } else {
        "RETURN zz_exec494_missing_function()".to_string()
    };
    let unknown_function_output = run_cli(
        dir,
        &["exec", "--uri", &raw_uri, &unknown_function, "-f", "json"],
        &[],
    );
    let read_only_analyze = if engine.dialect == "falkordb" {
        Some(run_cli(
            dir,
            &[
                "explain",
                "-p",
                "exec_ro",
                &explain_query,
                "--analyze",
                "-f",
                "json",
            ],
            &[],
        ))
    } else {
        None
    };

    // Cleanup before assertions so a failing assertion does not leave state.
    // The guard repeats the same idempotent cleanup if a panic happens earlier.
    let mut cleanup = EngineCleanup {
        dir: dir.to_path_buf(),
        raw_uri: raw_uri.clone(),
        dialect: engine.dialect,
        graph: graph.clone(),
        label: label.to_string(),
        table: table.clone(),
        unique_table: unique_table.clone(),
        armed: true,
    };
    match engine.dialect {
        "age" => {
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("SELECT drop_graph('{graph}', true)"),
                ],
                &[],
            );
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("DROP TABLE IF EXISTS {unique_table}"),
                ],
                &[],
            );
        }
        "sql_pgq" => {
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("DROP PROPERTY GRAPH IF EXISTS {graph}"),
                ],
                &[],
            );
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("DROP TABLE IF EXISTS {table}"),
                ],
                &[],
            );
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("DROP TABLE IF EXISTS {unique_table}"),
                ],
                &[],
            );
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("DROP TABLE IF EXISTS {table}_ro"),
                ],
                &[],
            );
        }
        "falkordb" => {
            let parsed = voyager_drivers::ParsedUri::parse(&raw_uri).expect("parse FalkorDB URI");
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async {
                if let Ok(mut conn) = voyager_drivers::RedisConnection::connect(&parsed).await {
                    let _ = conn.execute_raw(&["GRAPH.DELETE", &graph]).await;
                    let _ = conn.close().await;
                }
            });
        }
        _ => {
            run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("MATCH (n:{label}) DETACH DELETE n"),
                ],
                &[],
            );
        }
    }
    cleanup.armed = false;

    assert_row_name("raw", &raw, "a");
    assert_row_name("spec", &spec, "a");
    assert_row_name("compiled", &compiled, "a");
    assert!(
        explain.status.success(),
        "explain: {}\n{}",
        stdout(&explain),
        stderr(&explain)
    );
    let explain_payload = json_stdout(&explain);
    assert!(
        !explain_payload["plan"].is_null(),
        "explain plan missing: {explain_payload}"
    );
    assert!(
        analyze.status.success(),
        "analyze: {}\n{}",
        stdout(&analyze),
        stderr(&analyze)
    );
    assert!(
        !read_only.status.success(),
        "read-only profile accepted a write: {}\n{}",
        stdout(&read_only),
        stderr(&read_only)
    );
    let read_only_payload = json_stderr(&read_only);
    assert_eq!(
        read_only_payload["code"], "READ_ONLY_VIOLATION",
        "{read_only_payload}"
    );
    assert_syntax_fields(&syntax_output, &syntax, "INVALID_CLAUSE");
    for (what, statement, output, require_position) in &sql_errors {
        let code = match *what {
            "unique" => "UNIQUE_VIOLATION",
            "not-null" => "NOT_NULL_VIOLATION",
            _ => "UNKNOWN_PROPERTY",
        };
        assert_engine_error(what, output, statement, code, *require_position);
    }
    if let Some((statement, output)) = &missing_graph {
        assert_engine_error("missing graph", output, statement, "UNKNOWN_GRAPH", true);
    }
    let function_code = match engine.dialect {
        "age" | "sql_pgq" | "falkordb" => "UNKNOWN_FUNCTION",
        "cypher" if engine.name == "Memgraph" => "UNKNOWN_FUNCTION",
        _ => "INVALID_CLAUSE",
    };
    assert_engine_error(
        "unknown function",
        &unknown_function_output,
        &unknown_function,
        function_code,
        false,
    );
    if let Some(output) = &read_only_analyze {
        assert!(
            !output.status.success(),
            "read-only FalkorDB analyze succeeded"
        );
        let payload = json_stderr(output);
        assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
    }
}

#[test]
fn live_exec_all_modes_neo4j() {
    engine_test(
        Engine::new("Neo4j", 7687, "bolt", Some("neo4j"), "cypher"),
        "neo",
        "neo",
    );
}

#[test]
fn live_exec_all_modes_memgraph() {
    engine_test(
        Engine::new("Memgraph", 7688, "bolt", None, "cypher"),
        "mem",
        "mem",
    );
}

#[test]
fn live_exec_all_modes_falkordb() {
    engine_test(
        Engine::new("FalkorDB", 6379, "falkordb", None, "falkordb"),
        "falk",
        "falk",
    );
}

#[test]
fn live_exec_all_modes_age() {
    engine_test(
        Engine::new("Apache AGE", 5455, "age", Some("postgres"), "age"),
        "age",
        "age",
    );
}

#[test]
fn live_exec_all_modes_pg19() {
    engine_test(
        Engine::new(
            "PostgreSQL 19",
            5456,
            "postgresql",
            Some("postgres"),
            "sql_pgq",
        ),
        "pg19",
        "pg19",
    );
}

/// `--spec`/`--compiled` parameters, non-finite output, and a huge `--limit`
/// are exercised against one live engine.
const PARAM_SPEC: &str = r#"{
  "spec_version": 1,
  "matches": [],
  "projections": [["expr", ["param", "p"], "v"]]
}"#;

const NON_FINITE_SPEC: &str = r#"{
  "spec_version": 1,
  "matches": [],
  "projections": [
    ["expr", ["lit", {"$voyager_float": "NaN"}], "nan"],
    ["expr", ["list", [["lit", {"$voyager_float": "Infinity"}], ["lit", {"$voyager_float": "-Infinity"}]]], "xs"],
    ["expr", ["map", [["nan", ["lit", {"$voyager_float": "NaN"}]]]], "m"]
  ]
}"#;

fn live_params_and_values(engine: Engine, tag: &str, graph_suffix: &str) {
    if engine.skip() {
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, but {} is not reachable on {}:{}",
            engine.name,
            engine.host,
            engine.port
        );
        return;
    }
    let prefix = unique_prefix(tag);
    let graph = format!("zz_b545_{graph_suffix}_g_{prefix}");
    let table = format!("zz_b545_{graph_suffix}_t_{prefix}");
    let temp = TempDir::new();
    let dir = temp.path();
    let raw_uri = engine.raw_uri.clone();
    let uri = if engine.dialect == "falkordb" {
        format!("{}?graph={graph}", engine.raw_uri)
    } else {
        engine.raw_uri.clone()
    };
    let cleanup = EngineCleanup {
        dir: dir.to_path_buf(),
        raw_uri: raw_uri.clone(),
        dialect: engine.dialect,
        graph: graph.clone(),
        label: "ZzB545Temp".to_string(),
        table: table.clone(),
        unique_table: format!("{table}_uq"),
        armed: true,
    };
    if engine.dialect == "age" {
        let output = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &raw_uri,
                &format!("SELECT create_graph('{graph}')"),
            ],
            &[],
        );
        assert!(output.status.success(), "create graph: {}", stderr(&output));
    }
    if engine.dialect == "falkordb" {
        let output = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                "CREATE (n:ZzB545Temp {id: 1}) RETURN n",
            ],
            &[],
        );
        assert!(output.status.success(), "create graph: {}", stderr(&output));
    }
    fs::write(dir.join("params.spec.json"), PARAM_SPEC).expect("write param spec");
    fs::write(dir.join("nonfinite.spec.json"), NON_FINITE_SPEC).expect("write non-finite spec");

    let graph_args = if matches!(engine.dialect, "age" | "sql_pgq" | "falkordb") {
        vec!["--graph-name", graph.as_str()]
    } else {
        Vec::new()
    };

    // `--spec` with `--params` and a `--limit` far above the wire fetch size.
    let mut args = vec!["exec", "--uri", uri.as_str(), "--dialect", engine.dialect];
    args.extend(graph_args.iter().copied());
    args.extend([
        "--spec",
        "params.spec.json",
        "--params",
        "{\"p\": 7}",
        "--limit",
        "3000000000",
        "-f",
        "json",
    ]);
    let spec_with_params = run_cli(dir, &args, &[]);
    assert!(
        spec_with_params.status.success(),
        "spec+params: {}",
        stderr(&spec_with_params)
    );
    let payload = json_stdout(&spec_with_params);
    assert_eq!(payload["rows"][0]["v"], 7, "{payload}");
    assert_eq!(payload["truncated"], false, "{payload}");

    // Non-finite values from a compiled spec keep their identity in JSON.
    let mut args = vec!["exec", "--uri", uri.as_str(), "--dialect", engine.dialect];
    args.extend(graph_args.iter().copied());
    args.extend(["--spec", "nonfinite.spec.json", "-f", "json"]);
    let nonfinite = run_cli(dir, &args, &[]);
    assert!(
        nonfinite.status.success(),
        "non-finite: {}",
        stderr(&nonfinite)
    );
    let payload = json_stdout(&nonfinite);
    assert_eq!(
        payload["rows"][0]["nan"],
        json!({"$voyager_float": "NaN"}),
        "{payload}"
    );
    assert_eq!(
        payload["rows"][0]["xs"],
        json!([
            {"$voyager_float": "Infinity"},
            {"$voyager_float": "-Infinity"}
        ]),
        "{payload}"
    );
    let map_nan = &payload["rows"][0]["m"]["nan"];
    // PostgreSQL SQL/PGQ's jsonb_build_object normalises a non-finite float to
    // the JSON string "NaN"; the Cypher family and Apache AGE keep the tag.
    if engine.dialect == "sql_pgq" {
        assert_eq!(map_nan, "NaN", "{payload}");
    } else {
        assert_eq!(map_nan, &json!({"$voyager_float": "NaN"}), "{payload}");
    }

    // `compile -f json` -> `exec --compiled`, with caller parameters merged.
    let mut compile_args = vec![
        "compile",
        "params.spec.json",
        "--dialect",
        engine.dialect,
        "-f",
        "json",
    ];
    compile_args.extend(graph_args.iter().copied());
    let compile = run_cli(dir, &compile_args, &[]);
    assert!(compile.status.success(), "compile: {}", stderr(&compile));
    let mut exec_args = vec![
        "exec",
        "--uri",
        uri.as_str(),
        "--compiled",
        "-",
        "--params",
        "{\"p\": 9}",
        "-f",
        "json",
    ];
    if matches!(engine.dialect, "age" | "sql_pgq") {
        exec_args.extend(["--graph-name", graph.as_str()]);
    }
    let compiled = run_with_stdin(dir, &exec_args, &compile.stdout, &[]);
    assert!(compiled.status.success(), "compiled: {}", stderr(&compiled));
    let payload = json_stdout(&compiled);
    assert_eq!(payload["rows"][0]["v"], 9, "{payload}");

    // The compiled non-finite statement keeps its value through `--compiled`.
    let mut compile_args = vec![
        "compile",
        "nonfinite.spec.json",
        "--dialect",
        engine.dialect,
        "-f",
        "json",
    ];
    compile_args.extend(graph_args.iter().copied());
    let compile = run_cli(dir, &compile_args, &[]);
    assert!(
        compile.status.success(),
        "compile non-finite: {}",
        stderr(&compile)
    );
    let mut exec_args = vec![
        "exec",
        "--uri",
        uri.as_str(),
        "--compiled",
        "-",
        "-f",
        "json",
    ];
    if matches!(engine.dialect, "age" | "sql_pgq") {
        exec_args.extend(["--graph-name", graph.as_str()]);
    }
    let compiled = run_with_stdin(dir, &exec_args, &compile.stdout, &[]);
    assert!(
        compiled.status.success(),
        "compiled non-finite: {}",
        stderr(&compiled)
    );
    let payload = json_stdout(&compiled);
    assert_eq!(
        payload["rows"][0]["nan"],
        json!({"$voyager_float": "NaN"}),
        "{payload}"
    );
    drop(cleanup);
}

#[test]
fn live_params_and_values_neo4j() {
    live_params_and_values(
        Engine::new("Neo4j", 7687, "bolt", Some("neo4j"), "cypher"),
        "neo",
        "neo",
    );
}

#[test]
fn live_params_and_values_memgraph() {
    live_params_and_values(
        Engine::new("Memgraph", 7688, "bolt", None, "cypher"),
        "mem",
        "mem",
    );
}

#[test]
fn live_params_and_values_falkordb() {
    live_params_and_values(
        Engine::new("FalkorDB", 6379, "falkordb", None, "falkordb"),
        "falk",
        "falk",
    );
}

#[test]
fn live_params_and_values_age() {
    live_params_and_values(
        Engine::new("Apache AGE", 5455, "age", Some("postgres"), "age"),
        "age",
        "age",
    );
}

#[test]
fn live_params_and_values_pg19() {
    live_params_and_values(
        Engine::new(
            "PostgreSQL 19",
            5456,
            "postgresql",
            Some("postgres"),
            "sql_pgq",
        ),
        "pg19",
        "pg19",
    );
}

/// PostgreSQL and Apache AGE accept non-ASCII `$name` placeholders, and an
/// unbound placeholder is refused client-side before the server sees it.
#[test]
fn live_postgres_unicode_parameter_names_and_unbound_placeholder() {
    let engines = [
        Engine::new("Apache AGE", 5455, "age", Some("postgres"), "age"),
        Engine::new(
            "PostgreSQL 19",
            5456,
            "postgresql",
            Some("postgres"),
            "sql_pgq",
        ),
    ];
    let temp = TempDir::new();
    let dir = temp.path();
    let mut checked = 0;
    for engine in engines {
        if engine.skip() {
            continue;
        }
        checked += 1;
        let unicode = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &engine.raw_uri,
                "--params",
                "{\"hé\": \"ok\"}",
                "-f",
                "json",
                "SELECT $hé::text AS v",
            ],
            &[],
        );
        assert!(
            unicode.status.success(),
            "{} unicode parameter: {}",
            engine.name,
            stderr(&unicode)
        );
        let payload = json_stdout(&unicode);
        assert_eq!(payload["rows"][0]["v"], "ok", "{payload}");

        let missing = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &engine.raw_uri,
                "--params",
                "{}",
                "-f",
                "json",
                "SELECT $missing::text AS v",
            ],
            &[],
        );
        assert!(!missing.status.success(), "unbound placeholder ran");
        assert_eq!(missing.status.code(), Some(2), "{}", stderr(&missing));
        let payload = json_stderr(&missing);
        assert_eq!(payload["code"], "INVALID_INPUT", "{payload}");
    }
    assert!(
        checked > 0 || !live_required(),
        "VOYAGER_LIVE_REQUIRED is set but no PostgreSQL engine was reachable"
    );
    if checked == 0 {
        eprintln!("[SKIP] no PostgreSQL/AGE engine was reachable");
    }
}

/// A positional `-` must read the statement from stdin and really run it.
///
/// Every reachable engine is exercised with a statement that needs no fixture, and each
/// run must return the piped row (a silently skipped live test would report no row).
#[test]
fn live_exec_positional_dash_runs_the_piped_statement() {
    let engines = [
        Engine::new("Neo4j", 7687, "bolt", Some("neo4j"), "cypher"),
        Engine::new("Memgraph", 7688, "bolt", None, "cypher"),
        Engine::new("FalkorDB", 6379, "falkordb", None, "falkordb"),
        Engine::new("Apache AGE", 5455, "age", Some("postgres"), "age"),
        Engine::new(
            "PostgreSQL 19",
            5456,
            "postgresql",
            Some("postgres"),
            "sql_pgq",
        ),
    ];

    let mut checked = 0usize;
    for engine in engines {
        if engine.skip() {
            continue;
        }
        let temp = TempDir::new();
        let graph = unique_prefix("zz_f543b_exec_stdin_");
        let (uri, statement) = match engine.dialect {
            "age" | "sql_pgq" => (engine.raw_uri.clone(), "SELECT 1 AS name"),
            "falkordb" => (
                format!("{}?graph={graph}", engine.raw_uri),
                "RETURN 1 AS name",
            ),
            _ => (engine.raw_uri.clone(), "RETURN 1 AS name"),
        };

        let started = std::time::Instant::now();
        let output = run_with_stdin(
            temp.path(),
            &["exec", "-", "--uri", &uri, "--format", "json"],
            statement.as_bytes(),
            &[],
        );
        let elapsed = started.elapsed();
        assert!(
            output.status.success(),
            "{}: exec - failed: {}",
            engine.name,
            stderr(&output)
        );
        let payload = json_stdout(&output);
        assert_eq!(
            payload["rows"][0]["name"],
            json!(1),
            "{}: piped statement did not run: {payload}",
            engine.name
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(2),
            "{}: exec - returned in {elapsed:?}, too fast to have reached a database",
            engine.name
        );
        eprintln!("[live] {} exec - took {elapsed:?}", engine.name);

        if engine.dialect == "falkordb"
            && let Ok(parsed) = voyager_drivers::ParsedUri::parse(&engine.raw_uri)
        {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                if let Ok(mut conn) = voyager_drivers::RedisConnection::connect(&parsed).await {
                    let _ = conn.execute_raw(&["GRAPH.DELETE", &graph]).await;
                    let _ = conn.close().await;
                }
            });
        }
        checked += 1;
    }

    if checked == 0 {
        eprintln!("[SKIP] no engine was reachable; the piped-statement test verified nothing");
    }
}

#[test]
fn live_analyze_write_is_rejected_by_the_server_read_only_mode() {
    let host = host();
    let temp = TempDir::new();
    let dir = temp.path();

    if is_reachable(7687) {
        let label = unique_prefix("ZzExec494Analyze");
        let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
        write_project(
            dir,
            "ro",
            &format!("bolt://{host}:7687"),
            Some("neo4j"),
            "cypher",
            None,
            true,
        );
        let statement = format!("CREATE (n:{label})");
        let compiled = json!({
            "statement": statement,
            "parameters": {},
            "contains_mutation": false,
            "contains_destructive_mutation": false,
        });
        fs::write(dir.join("compiled.json"), compiled.to_string()).expect("write compiled");
        let output = run_cli(
            dir,
            &[
                "explain",
                "-p",
                "ro",
                "--compiled",
                "compiled.json",
                "--analyze",
                "-f",
                "json",
            ],
            &[],
        );
        assert!(!output.status.success(), "Neo4j accepted a PROFILE write");
        let payload = json_stderr(&output);
        assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
        assert_eq!(payload["context"]["clause"], "CREATE", "{payload}");
        assert!(payload["statement"].is_null(), "{payload}");
        let verify = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                "--format",
                "json",
                &format!("MATCH (n:{label}) RETURN count(n) AS count"),
            ],
            &[],
        );
        assert!(verify.status.success(), "verify: {}", stderr(&verify));
        assert_eq!(json_stdout(&verify)["rows"][0]["count"], json!(0));
        run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                &format!("MATCH (n:{label}) DETACH DELETE n"),
            ],
            &[],
        );
    }

    if is_reachable(5456) {
        let table = unique_prefix("zz_exec494_analyze");
        let uri = format!("postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph");
        let create = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                &format!("CREATE TABLE {table} (id int primary key)"),
            ],
            &[],
        );
        assert!(create.status.success(), "create: {}", stderr(&create));
        write_project(
            dir,
            "ro_pg",
            &format!("postgresql://{host}:5456/voyager_graph"),
            Some("postgres"),
            "sql_pgq",
            None,
            true,
        );
        let statement = format!("INSERT INTO {table} VALUES (1)");
        let compiled = json!({
            "statement": statement,
            "parameters": {},
            "contains_mutation": false,
            "contains_destructive_mutation": false,
        });
        fs::write(dir.join("compiled.json"), compiled.to_string()).expect("write compiled");
        let output = run_cli(
            dir,
            &[
                "explain",
                "-p",
                "ro_pg",
                "--compiled",
                "compiled.json",
                "--analyze",
                "-f",
                "json",
            ],
            &[],
        );
        assert!(
            !output.status.success(),
            "PostgreSQL accepted an ANALYZE write"
        );
        let payload = json_stderr(&output);
        assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
        assert_eq!(payload["context"]["clause"], "INSERT", "{payload}");
        assert!(payload["statement"].is_null(), "{payload}");
        let verify = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                "--format",
                "json",
                &format!("SELECT count(*) AS count FROM {table}"),
            ],
            &[],
        );
        assert!(verify.status.success(), "verify: {}", stderr(&verify));
        assert_eq!(json_stdout(&verify)["rows"][0]["count"], json!(0));
        run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &uri,
                &format!("DROP TABLE IF EXISTS {table}"),
            ],
            &[],
        );
    }
}

#[test]
fn live_falkordb_explain_honours_timeout() {
    if !is_reachable(6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {}:6379", host());
        return;
    }
    let temp = TempDir::new();
    let dir = temp.path();
    let graph = unique_prefix("zz_exec494_timeout");
    let uri = format!("falkordb://{}:6379?graph={graph}", host());
    let output = run_cli(
        dir,
        &[
            "explain",
            "--uri",
            &uri,
            "--analyze",
            "--timeout",
            "50ms",
            "UNWIND range(1, 1000000000) AS x RETURN x",
            "-f",
            "json",
        ],
        &[],
    );
    let parsed = voyager_drivers::ParsedUri::parse(&uri).expect("parse FalkorDB URI");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        if let Ok(mut conn) = voyager_drivers::RedisConnection::connect(&parsed).await {
            let _ = conn.execute_raw(&["GRAPH.DELETE", &graph]).await;
            let _ = conn.close().await;
        }
    });
    assert!(
        !output.status.success(),
        "FalkorDB explain ignored --timeout: {}\n{}",
        stdout(&output),
        stderr(&output)
    );
    let message = stderr(&output).to_ascii_lowercase();
    assert!(
        message.contains("timed out") || message.contains("timeout"),
        "unexpected timeout error: {}",
        stderr(&output)
    );
}

#[cfg(unix)]
#[test]
fn live_falkordb_explain_ctrl_c_cancels() {
    use std::os::unix::process::ExitStatusExt as _;

    if !is_reachable(6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {}:6379", host());
        return;
    }
    let host = host();
    let graph = unique_prefix("zz_exec494_explain_cancel");
    let uri = format!("falkordb://{host}:6379?graph={graph}");
    let child = Command::new(bin())
        .args([
            "explain",
            "--uri",
            &uri,
            "--analyze",
            "-f",
            "json",
            "UNWIND range(1, 1000000000) AS x RETURN x",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slow explain");
    std::thread::sleep(Duration::from_millis(500));
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT");
    assert!(status.success(), "kill -INT failed");
    let output = child.wait_with_output().expect("wait for slow explain");
    let code = output
        .status
        .code()
        .or_else(|| output.status.signal().map(|signal| 128 + signal));
    assert_eq!(code, Some(130), "stderr: {}", stderr(&output));
    assert!(
        stderr(&output).to_ascii_uppercase().contains("CANCELLED"),
        "cancelled explain must carry the coded error: {}",
        stderr(&output)
    );
    if let Ok(parsed) = voyager_drivers::ParsedUri::parse(&uri) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            if let Ok(mut conn) = voyager_drivers::RedisConnection::connect(&parsed).await {
                let _ = conn.execute_raw(&["GRAPH.DELETE", &graph]).await;
                let _ = conn.close().await;
            }
        });
    }
}

#[cfg(unix)]
#[test]
fn live_exec_ctrl_c_cancels_and_exits_130() {
    use std::os::unix::process::ExitStatusExt as _;

    if !is_reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", host());
        return;
    }
    let host = host();
    let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
    let child = Command::new(bin())
        .args([
            "exec",
            "--uri",
            &uri,
            "--all",
            "-f",
            "json",
            "UNWIND range(1, 100000000) AS x WITH x WHERE x % 10000 = 0 RETURN x",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn slow query");
    std::thread::sleep(Duration::from_millis(800));
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()
        .expect("send SIGINT");
    assert!(status.success(), "kill -INT failed");
    let output = child.wait_with_output().expect("wait for slow query");
    let code = output
        .status
        .code()
        .or_else(|| output.status.signal().map(|signal| 128 + signal));
    assert_eq!(code, Some(130), "stderr: {}", stderr(&output));
    let payload: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "cancelled JSON is invalid ({error}): {} stderr: {}",
            stdout(&output),
            stderr(&output)
        )
    });
    assert!(
        payload["row_count"].as_u64().is_some(),
        "missing row_count: {payload}"
    );
    assert_eq!(
        payload["aborted"],
        Value::Bool(true),
        "cancelled document must be marked aborted: {payload}"
    );
    assert_eq!(
        payload["truncated"],
        Value::Bool(true),
        "cancelled document must be marked truncated: {payload}"
    );
    assert!(
        payload.get("error").is_none(),
        "cancelled document must not duplicate the error: {payload}"
    );
    let error_payload: Value = serde_json::from_str(stderr(&output).trim())
        .unwrap_or_else(|error| panic!("stderr is not JSON ({error}): {}", stderr(&output)));
    assert_eq!(
        error_payload["code"], "CANCELLED",
        "cancelled stderr must carry the coded error: {error_payload}"
    );
}

#[test]
fn live_explain_refuses_a_second_statement_on_postgres_and_age() {
    for (port, dialect) in [(5455u16, "age"), (5456u16, "sql_pgq")] {
        if !is_reachable(port) {
            eprintln!(
                "[SKIP] PostgreSQL/AGE is not reachable on {}:{port}",
                host()
            );
            continue;
        }
        let temp = TempDir::new();
        let dir = temp.path();
        let host = host();
        let raw_uri = format!("postgresql://postgres:voyagerpass123@{host}:{port}/voyager_graph");
        let profile_uri = format!("postgresql://{host}:{port}/voyager_graph");
        fs::write(
            dir.join("voyager.toml"),
            format!(
                "[profiles.fixsec_protected]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\nprotected = true\ndialect = \"{dialect}\"\n\n"
            ),
        )
        .expect("write voyager.toml");
        let table = unique_prefix("zz_fixsec_explain");
        let statement = format!("SELECT 1; CREATE TABLE {table}(a int)");

        for args in [
            vec![
                "explain",
                "--uri",
                raw_uri.as_str(),
                statement.as_str(),
                "-f",
                "json",
            ],
            vec![
                "explain",
                "-p",
                "fixsec_protected",
                statement.as_str(),
                "-f",
                "json",
            ],
        ] {
            let output = run_cli(dir, &args, &[]);
            assert!(
                !output.status.success(),
                "explain accepted a second statement on port {port}: {}\n{}",
                stdout(&output),
                stderr(&output)
            );
            let payload = json_stderr(&output);
            assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
        }

        let check = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &raw_uri,
                &format!("SELECT to_regclass('{table}') AS created"),
                "-f",
                "json",
            ],
            &[],
        );
        assert!(check.status.success(), "check: {}", stderr(&check));
        let payload = json_stdout(&check);
        assert!(
            payload["rows"][0]["created"].is_null(),
            "explain created {table}: {payload}"
        );

        // R2: `$` in identifier (`x$$`), `E'\''` escape string, and transaction-control statements
        // must all be refused and never create tables (with or without --analyze).
        let table2 = unique_prefix("zz_fixsec2_c1");
        let dollar_payload =
            format!("SELECT 1 AS x$$ ; COMMIT; CREATE TABLE {table2}(a int); SELECT $$p$$");
        let esc_payload = format!("SELECT E'\\''; COMMIT; CREATE TABLE {table2}(a int)");
        for payload_stmt in [dollar_payload.as_str(), esc_payload.as_str()] {
            for args in [
                vec![
                    "explain",
                    "--uri",
                    raw_uri.as_str(),
                    payload_stmt,
                    "-f",
                    "json",
                ],
                vec![
                    "explain",
                    "--uri",
                    raw_uri.as_str(),
                    "--analyze",
                    payload_stmt,
                    "-f",
                    "json",
                ],
                vec![
                    "explain",
                    "-p",
                    "fixsec_protected",
                    payload_stmt,
                    "-f",
                    "json",
                ],
            ] {
                let output = run_cli(dir, &args, &[]);
                assert!(
                    !output.status.success(),
                    "explain accepted bypass payload on port {port} ({args:?}): {}\n{}",
                    stdout(&output),
                    stderr(&output)
                );
                let err_payload = json_stderr(&output);
                assert_eq!(err_payload["code"], "READ_ONLY_VIOLATION", "{err_payload}");
            }
        }

        // Transaction-control statements in explain input are also refused.
        for tx_stmt in [
            "COMMIT",
            "BEGIN",
            "START TRANSACTION",
            "END",
            "ABORT",
            "ROLLBACK",
            "SAVEPOINT s1",
            "RELEASE SAVEPOINT s1",
            "SET TRANSACTION READ ONLY",
            "PREPARE TRANSACTION 'zz_fixsec2_tx'",
        ] {
            let output = run_cli(
                dir,
                &["explain", "--uri", &raw_uri, tx_stmt, "-f", "json"],
                &[],
            );
            assert!(
                !output.status.success(),
                "explain accepted tx control '{tx_stmt}' on port {port}"
            );
            let err_payload = json_stderr(&output);
            assert_eq!(err_payload["code"], "READ_ONLY_VIOLATION", "{err_payload}");
        }

        let check2 = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &raw_uri,
                &format!("SELECT to_regclass('{table2}') AS created"),
                "-f",
                "json",
            ],
            &[],
        );
        assert!(check2.status.success(), "check2: {}", stderr(&check2));
        let payload2 = json_stdout(&check2);
        assert!(
            payload2["rows"][0]["created"].is_null(),
            "explain created {table2}: {payload2}"
        );

        // R2 server-side proof: even if the client splitter were bypassed, PostgreSQL's extended
        // query protocol (`Parse`/`Bind`/`Execute`) itself rejects multiple commands in one statement.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let table3 = unique_prefix("zz_fixsec2_ext");
        rt.block_on(async {
            let mut conn = voyager_drivers::connect_any(&raw_uri)
                .await
                .expect("connect");
            let ext_stmt = format!(
                "EXPLAIN (FORMAT JSON) SELECT 1 AS x$$ ; COMMIT; CREATE TABLE {table3}(a int); SELECT $$p$$"
            );
            let err = conn
                .execute_single_statement_with_options(
                    &ext_stmt,
                    &std::collections::HashMap::new(),
                    voyager_drivers::ResultMode::Rows,
                    &voyager_drivers::ExecuteOptions::default(),
                )
                .await
                .expect_err("extended protocol Parse must reject multi-command statement");
            assert!(
                !err.to_string().is_empty(),
                "expected server rejection for multi-command Parse"
            );
            let verify = conn
                .execute_with_mode(
                    &format!("SELECT to_regclass('{table3}') AS created"),
                    &std::collections::HashMap::new(),
                    voyager_drivers::ResultMode::Rows,
                )
                .await
                .expect("verify table absent");
            assert!(
                verify.result_rows.as_ref().is_some_and(|r| r[0][0] == voyager_drivers::ResultValue::Null),
                "extended protocol created {table3}: {verify:?}"
            );
            let _ = conn.close().await;
        });

        let _ = run_cli(
            dir,
            &[
                "exec",
                "--uri",
                &raw_uri,
                &format!("DROP TABLE IF EXISTS {table}, {table2}, {table3}"),
            ],
            &[],
        );
    }
}

#[test]
fn live_postgres_read_only_refuses_copy_and_do_client_side() {
    for (port, dialect) in [(5455u16, "age"), (5456u16, "sql_pgq")] {
        if !is_reachable(port) {
            eprintln!(
                "[SKIP] PostgreSQL/AGE is not reachable on {}:{port}",
                host()
            );
            continue;
        }
        let temp = TempDir::new();
        let dir = temp.path();
        let host = host();
        let profile_uri = format!("postgresql://{host}:{port}/voyager_graph");
        fs::write(
            dir.join("voyager.toml"),
            format!(
                "[profiles.fixsec_read_only]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\nread_only = true\ndialect = \"{dialect}\"\n\n[profiles.fixsec_rw]\nuri = \"{profile_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\ndialect = \"{dialect}\"\n\n"
            ),
        )
        .expect("write voyager.toml");

        for statement in [
            "COPY (SELECT 1) TO PROGRAM 'exit 7'",
            "SELECT 1 AS x$$ ; COPY (SELECT 1) TO PROGRAM 'exit 7'; SELECT $$p$$",
            "SELECT E'\\''; COPY (SELECT 1) TO PROGRAM 'exit 8'",
            "SELECT 1 -- x\r; COPY (SELECT 1) TO PROGRAM 'exit 20'",
            "COPY pg_class TO 'zz_fixsec2_nope.csv'",
            "COPY pg_class FROM 'zz_fixsec2_nope.csv'",
            "DO $$ BEGIN PERFORM 1; END $$",
            "EXPLAIN (ANALYZE) COPY (SELECT 1) TO PROGRAM 'exit 7'",
        ] {
            let output = run_cli(
                dir,
                &["exec", "-p", "fixsec_read_only", statement, "-f", "json"],
                &[],
            );
            assert!(
                !output.status.success(),
                "read-only profile accepted {statement} on port {port}: {}\n{}",
                stdout(&output),
                stderr(&output)
            );
            let payload = json_stderr(&output);
            assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
            assert!(
                payload["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("read-only")),
                "{payload}"
            );
        }

        // `explain` on a read-only profile must also refuse the same COPY/DO payloads.
        for statement in [
            "COPY (SELECT 1) TO PROGRAM 'exit 7'",
            "DO $$ BEGIN PERFORM 1; END $$",
        ] {
            let output = run_cli(
                dir,
                &["explain", "-p", "fixsec_read_only", statement, "-f", "json"],
                &[],
            );
            assert!(
                !output.status.success(),
                "read-only explain accepted {statement} on port {port}"
            );
            let payload = json_stderr(&output);
            assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
        }

        // N2: `COPY ... TO STDOUT` and `COPY ... FROM STDIN` are refused client-side on EVERY
        // connection (read-only or writable) with `UNSUPPORTED_FEATURE` and a hint to use `SELECT`.
        for profile in ["fixsec_read_only", "fixsec_rw"] {
            for copy_stmt in ["COPY (SELECT 1) TO STDOUT", "COPY pg_class FROM STDIN"] {
                let output = run_cli(dir, &["exec", "-p", profile, copy_stmt, "-f", "json"], &[]);
                assert!(
                    !output.status.success(),
                    "profile {profile} accepted unsupported {copy_stmt} on port {port}"
                );
                let combined = format!("{}\n{}", stdout(&output), stderr(&output));
                assert!(
                    combined.contains("UNSUPPORTED_FEATURE"),
                    "expected UNSUPPORTED_FEATURE for {copy_stmt} ({profile}): {combined}"
                );
                assert!(
                    combined.contains("SELECT"),
                    "expected SELECT hint for {copy_stmt} ({profile}): {combined}"
                );
            }
        }

        // N1 + N2 live driver checks inside explicit transactions and on reusable connections.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let uri = format!("postgresql://postgres:voyagerpass123@{host}:{port}/voyager_graph");
        rt.block_on(async {
            for read_only in [true, false] {
                let mut conn = voyager_drivers::connect_any_with_options(
                    &uri,
                    voyager_drivers::ConnectOptions::new().with_read_only(read_only),
                )
                .await
                .expect("connect");

                for copy_stmt in ["COPY (SELECT 1) TO STDOUT", "COPY pg_class FROM STDIN"] {
                    let err = conn
                        .execute(copy_stmt, &std::collections::HashMap::new())
                        .await
                        .expect_err("COPY streaming must be refused");
                    assert_eq!(
                        err.code(),
                        voyager_ogm::ErrorCode::UnsupportedFeature,
                        "read_only={read_only} {copy_stmt}: {err:?}"
                    );
                    assert!(err.to_string().contains("SELECT"), "{err}");
                }

                // Connection stays usable after client-side COPY refusal.
                let ok = conn
                    .execute("SELECT 1 AS ok", &std::collections::HashMap::new())
                    .await
                    .expect("connection must stay usable after COPY refusal");
                assert_eq!(ok.batches.first().map(|b| b.num_rows()), Some(1));
                let _ = conn.close().await;
            }

            // N1: CR payloads inside an explicit read-only transaction must be refused and leave no table.
            let mut ro_conn = voyager_drivers::connect_any_with_options(
                &uri,
                voyager_drivers::ConnectOptions::new().with_read_only(true),
            )
            .await
            .expect("connect read-only");
            ro_conn.begin_transaction().await.expect("begin ro tx");
            let err_cr_copy = ro_conn
                .execute(
                    "SELECT 1 -- x\r; COPY (SELECT 1) TO PROGRAM 'exit 20'",
                    &std::collections::HashMap::new(),
                )
                .await
                .expect_err("CR + COPY TO PROGRAM inside tx must fail");
            // Refused either by the single-statement guard (SQLSTATE 42601) or the read-only check.
            assert!(
                matches!(err_cr_copy, voyager_drivers::NetError::ReadOnlyViolation(_))
                    || format!("{err_cr_copy:?}").contains("42601"),
                "expected a refusal, got: {err_cr_copy:?}"
            );

            let err_cr_write = ro_conn
                .execute(
                    "SELECT 1 -- x\r; SET default_transaction_read_only = off; COMMIT; CREATE TABLE zz_fixsec_cr4(a int); INSERT INTO zz_fixsec_cr4 VALUES (42)",
                    &std::collections::HashMap::new(),
                )
                .await
                .expect_err("CR write bypass inside tx must be rejected by extended protocol");
            assert!(
                !matches!(err_cr_write, voyager_drivers::NetError::IoError(_)),
                "{err_cr_write:?}"
            );
            let _ = ro_conn.rollback_transaction().await;
            let _ = ro_conn.close().await;

            // Verify zz_fixsec_cr4 was NOT created.
            let mut verify_conn = voyager_drivers::connect_any_with_options(
                &uri,
                voyager_drivers::ConnectOptions::new().with_read_only(true),
            )
            .await
            .expect("connect verify");
            let check = verify_conn
                .execute_with_mode(
                    "SELECT to_regclass('zz_fixsec_cr4')::text AS c",
                    &std::collections::HashMap::new(),
                    voyager_drivers::ResultMode::Rows,
                )
                .await
                .expect("check zz_fixsec_cr4");
            let rows = check.result_rows.expect("rows");
            assert_eq!(
                rows[0][0],
                voyager_drivers::ResultValue::Null,
                "zz_fixsec_cr4 must not exist!"
            );
            let _ = verify_conn.close().await;
        });
    }
}

/// Protected `exec` must refuse comment-boundary escapes that the engine decodes
/// and executes, and must leave the fixture unchanged.
#[test]
fn live_exec_protected_refuses_comment_boundary_escapes() {
    let host = host();
    for port in [7687u16, 7691u16] {
        if !is_reachable(port) {
            let msg = format!("Neo4j is not reachable on {host}:{port}");
            assert!(
                !live_required(),
                "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {msg}"
            );
            eprintln!("[SKIP] {msg}");
            continue;
        }
        let temp = TempDir::new();
        let dir = temp.path();
        let label = unique_prefix("zz_uesc4_live_");
        let raw_uri = format!("bolt://neo4j:voyagerpass123@{host}:{port}");
        let profile_uri = format!("bolt://{host}:{port}");
        fs::write(
            dir.join("voyager.toml"),
            format!(
                "[profiles.zz_uesc4_protected]\nuri = \"{profile_uri}\"\nusername = \"neo4j\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\nprotected = true\n"
            ),
        )
        .expect("write voyager.toml");
        let cleanup = format!("MATCH (n:{label}) DETACH DELETE n");
        let setup = format!("CREATE (:{label})");
        run_cli(dir, &["exec", "--uri", &raw_uri, &cleanup], &[]);
        for _ in 0..2 {
            let out = run_cli(dir, &["exec", "--uri", &raw_uri, &setup], &[]);
            assert!(out.status.success(), "setup: {}", stderr(&out));
        }

        let statements = [
            format!("MATCH (n:{label}) /* note \\u002a\\u002f DELETE n"),
            format!("MATCH (n:{label}) /* note \\u002a\\u002f \\u0044ELETE n"),
            format!("MATCH (n:{label}) /* /* */ DETACH DELETE n"),
            format!("MATCH (n:{label}) // note \\u000aDELETE n"),
            format!("MATCH (n:{label}) // note \\u000dDELETE n"),
        ];
        for statement in statements {
            let out = run_cli(
                dir,
                &["exec", "-p", "zz_uesc4_protected", &statement, "-f", "json"],
                &[],
            );
            assert!(
                !out.status.success(),
                "protected exec allowed {statement:?}: {}",
                stdout(&out)
            );
            let payload = json_stderr(&out);
            assert_eq!(
                payload["code"], "DESTRUCTIVE_OPERATION_BLOCKED",
                "{statement:?}: {payload}"
            );
            let count_out = run_cli(
                dir,
                &[
                    "exec",
                    "--uri",
                    &raw_uri,
                    &format!("MATCH (n:{label}) RETURN count(n) AS c"),
                    "-f",
                    "json",
                ],
                &[],
            );
            assert!(count_out.status.success(), "count: {}", stderr(&count_out));
            let count = json_stdout(&count_out);
            assert_eq!(
                count["rows"][0]["c"], 2,
                "fixture changed after {statement:?}: {count}"
            );
        }
        let out = run_cli(dir, &["exec", "--uri", &raw_uri, &cleanup], &[]);
        assert!(out.status.success(), "cleanup: {}", stderr(&out));
    }
}

#[test]
fn live_exec_protected_refuses_split_breaking_escaped_deletes() {
    // Both inverse arrangements store a statement that deletes when it reaches the
    // engine: an escape supplies the `//` newline in one and the `*/` terminator
    // in the other. Neither written text tokenizes once the escapes are decoded
    // (the trailing quote opens a string, and the clause falls inside a decoded
    // `//` comment), so only the stored statement that `migrate plan` prints
    // deletes. The test runs that plan text on a protected profile and requires
    // an unchanged fixture.
    let host = host();
    for port in [7687u16, 7691u16] {
        if !is_reachable(port) {
            let msg = format!("Neo4j is not reachable on {host}:{port}");
            assert!(
                !live_required(),
                "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {msg}"
            );
            eprintln!("[SKIP] {msg}");
            continue;
        }
        let temp = TempDir::new();
        let dir = temp.path();
        let label = unique_prefix("zz_uesc8_live_");
        let raw_uri = format!("bolt://neo4j:voyagerpass123@{host}:{port}");
        let profile_uri = format!("bolt://{host}:{port}");
        fs::write(
            dir.join("voyager.toml"),
            format!(
                "[profiles.zz_uesc8_protected]\nuri = \"{profile_uri}\"\nusername = \"neo4j\"\npassword_env = \"VOYAGER_EXEC494_PASSWORD\"\nprotected = true\n"
            ),
        )
        .expect("write voyager.toml");
        let cleanup = format!("MATCH (n:{label}) DETACH DELETE n");
        let setup = format!("CREATE (:{label})");
        let count_statement = format!("MATCH (n:{label}) RETURN count(n) AS c");
        let count_rows = |dir: &Path| -> i64 {
            let out = run_cli(
                dir,
                &["exec", "--uri", &raw_uri, &count_statement, "-f", "json"],
                &[],
            );
            assert!(out.status.success(), "count: {}", stderr(&out));
            json_stdout(&out)["rows"][0]["c"]
                .as_i64()
                .unwrap_or_else(|| panic!("count is not an integer: {}", stdout(&out)))
        };
        run_cli(dir, &["exec", "--uri", &raw_uri, &cleanup], &[]);
        for _ in 0..2 {
            let out = run_cli(dir, &["exec", "--uri", &raw_uri, &setup], &[]);
            assert!(out.status.success(), "setup: {}", stderr(&out));
        }

        let mut last_stored: Vec<String> = Vec::new();
        let arrangements = [
            format!("MATCH (n:{label}) \\u0044ELETE n // note \\u000a'"),
            format!("MATCH (n:{label}) /* \\u002a\\u002f\\u002f\\u002f */ \\u0044ELETE n"),
        ];
        for (index, statement) in arrangements.iter().enumerate() {
            let migrations_path = dir.join(format!("mig_{index}"));
            fs::create_dir_all(&migrations_path).expect("create migrations dir");
            fs::write(
                migrations_path.join("0001_init.json"),
                json!({
                    "schema_version": 1,
                    "id": "0001_init",
                    "parent": null,
                    "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
                    "downgrade": [],
                })
                .to_string(),
            )
            .expect("write revision");
            let migrations_dir = migrations_path.to_str().expect("utf-8 migrations dir");

            let open = run_cli(
                dir,
                &[
                    "migrate",
                    "plan",
                    "--migrations-dir",
                    migrations_dir,
                    "--dialect",
                    "cypher",
                    "--format",
                    "json",
                ],
                &[],
            );
            assert!(open.status.success(), "open plan: {}", stderr(&open));
            let plan = json_stdout(&open);
            let step = &plan["revisions"][0]["steps"][0];
            assert_eq!(step["safety"], "destructive", "{statement:?}: {plan}");
            let stored: Vec<String> = step["statements"]
                .as_array()
                .unwrap_or_else(|| panic!("statements missing: {plan}"))
                .iter()
                .map(|value| value.as_str().expect("statement text").to_string())
                .collect();
            assert!(!stored.is_empty(), "{statement:?}: {plan}");

            let protected_plan = run_cli(
                dir,
                &[
                    "migrate",
                    "plan",
                    "--migrations-dir",
                    migrations_dir,
                    "--dialect",
                    "cypher",
                    "--protected",
                    "--format",
                    "json",
                ],
                &[],
            );
            assert!(!protected_plan.status.success(), "{statement:?}");
            assert_eq!(
                json_stderr(&protected_plan)["code"],
                "MIGRATION_GUARDRAIL_BLOCKED",
                "{statement:?}"
            );

            let out = run_cli(
                dir,
                &["exec", "-p", "zz_uesc8_protected", statement, "-f", "json"],
                &[],
            );
            assert_eq!(
                count_rows(dir),
                2,
                "fixture changed after the written text {statement:?}: {}\n{}",
                stderr(&out),
                stdout(&out)
            );
            for attempt in &stored {
                let out = run_cli(
                    dir,
                    &["exec", "-p", "zz_uesc8_protected", attempt, "-f", "json"],
                    &[],
                );
                assert!(
                    !out.status.success(),
                    "protected exec allowed {attempt:?}: {}",
                    stdout(&out)
                );
                assert_eq!(
                    json_stderr(&out)["code"],
                    "DESTRUCTIVE_OPERATION_BLOCKED",
                    "{attempt:?}"
                );
                assert_eq!(
                    count_rows(dir),
                    2,
                    "fixture changed after {attempt:?}: {}",
                    stderr(&out)
                );
            }
            last_stored = stored;
        }
        // The protected refusal is load-bearing: the stored text of the last
        // arrangement deletes the fixture when it runs without the guardrail.
        let out = run_cli(dir, &["exec", "--uri", &raw_uri, &last_stored[0]], &[]);
        assert!(
            out.status.success(),
            "open exec of the stored text: {}",
            stderr(&out)
        );
        assert_eq!(
            count_rows(dir),
            0,
            "the stored text must delete the fixture"
        );
        let out = run_cli(dir, &["exec", "--uri", &raw_uri, &cleanup], &[]);
        assert!(out.status.success(), "cleanup: {}", stderr(&out));
        assert_eq!(count_rows(dir), 0, "fixture not cleaned up");
    }
}
