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
    assert_syntax_fields(
        &syntax_output,
        &syntax,
        if engine.dialect == "falkordb" {
            "INVALID_SPEC"
        } else {
            "INVALID_CLAUSE"
        },
    );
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
        assert_eq!(
            payload["statement"],
            format!("PROFILE {statement}"),
            "{payload}"
        );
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
        assert_eq!(
            payload["statement"],
            format!("EXPLAIN (ANALYZE, FORMAT JSON) {statement}"),
            "{payload}"
        );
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
        payload["error"]["code"], "CANCELLED",
        "cancelled output must carry the coded error: {payload}"
    );
}
