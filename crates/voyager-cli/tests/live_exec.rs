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

use serde_json::Value;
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

fn assert_syntax_fields(output: &Output, statement: &str) {
    assert!(!output.status.success(), "syntax error must fail");
    let payload = json_stderr(output);
    assert_eq!(payload["statement"], statement, "{payload}");
    let position = &payload["position"];
    assert!(position.is_object(), "position missing: {payload}");
    assert!(position["line"].as_u64().is_some(), "{payload}");
    assert!(position["column"].as_u64().is_some(), "{payload}");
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

    // Cleanup before assertions so a failing assertion does not leave state.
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
    assert_syntax_fields(&syntax_output, &syntax);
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
            "UNWIND range(1, 100000000) AS x RETURN x",
        ])
        .stdout(Stdio::null())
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
}
