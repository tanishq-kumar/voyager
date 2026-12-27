//! Live tests for FalkorDB over its opt-in 4.x Bolt listener.
//!
//! Fixture statements are built with [`QueryBuilder`] and compiled by Voyager;
//! each test uses a unique label and removes it before asserting. The tests
//! return without failing when port 7689 is unreachable or accepts TCP without
//! a usable Bolt session, unless `VOYAGER_LIVE_REQUIRED=1` is set.

use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;
use voyager_drivers::{AsyncConnection, BoltConnection, ConnectionConfig};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn port_open(host: &str, port: u16) -> bool {
    let Ok(addresses) = (host, port).to_socket_addrs() else {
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

fn falkordb_bolt_session_available(host: &str) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let mut config = ConnectionConfig::try_from_uri(format!("bolt://{host}:7689"))
        .map_err(|error| error.to_string())?;
    config.connect_timeout = Duration::from_secs(2);
    runtime.block_on(async move {
        let mut connection = BoltConnection::connect(&config)
            .await
            .map_err(|error| error.to_string())?;
        let _ = connection.close().await;
        Ok(())
    })
}

fn require_falkordb_bolt() -> Option<String> {
    let host = host();
    if !port_open(&host, 7689) {
        let message = format!("FalkorDB Bolt is not reachable on {host}:7689");
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return None;
    }
    if let Err(error) = falkordb_bolt_session_available(&host) {
        let message =
            format!("FalkorDB Bolt on {host}:7689 accepts TCP but not a Bolt session: {error}");
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return None;
    }
    Some(host)
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "voyager-falkordb-bolt-{}-{}",
            std::process::id(),
            unique_prefix(tag)
        ));
        let _ = fs::remove_dir_all(&path);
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

fn run_in(dir: &Path, args: &[&str]) -> Output {
    let mut command = Command::new(bin());
    command
        .args(args)
        .current_dir(dir)
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .env("XDG_DATA_HOME", dir.join("home/.local/share"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT");
    command.output().expect("run voyager")
}

fn json_stdout(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "stdout is not JSON ({error}): {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn json_stderr(output: &Output) -> Value {
    serde_json::from_slice(&output.stderr).unwrap_or_else(|error| {
        panic!(
            "stderr is not JSON ({error}): {}\nstdout: {}",
            String::from_utf8_lossy(&output.stderr),
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

fn compile(build: impl FnOnce(&mut QueryBuilder)) -> String {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    builder
        .compile(Dialect::FalkorDb, &CompileOptions::default())
        .expect("compile")
        .statement
}

fn create_statement(label: &str) -> String {
    compile(|builder| {
        builder.create().node(Some("n"), vec![label]);
        builder.return_wildcard();
    })
}

fn merge_statement(label: &str) -> String {
    compile(|builder| {
        builder.merge().node(Some("n"), vec![label]);
        builder.return_wildcard();
    })
}

fn set_statement(label: &str) -> String {
    compile(|builder| {
        builder.match_node(Some("n"), vec![label]);
        let value = builder.prop("n", "y");
        builder.set_property_expr("n", "x", value);
    })
}

fn delete_statement(label: &str) -> String {
    compile(|builder| {
        builder.match_node(Some("n"), vec![label]);
        builder.delete(vec!["n"]);
    })
}

fn match_statement(label: &str) -> String {
    compile(|builder| {
        builder.match_node(Some("n"), vec![label]);
        builder.return_wildcard();
    })
}

#[test]
fn live_falkordb_bolt_explain_refuses_plan_only_and_writes_nothing() {
    let Some(host) = require_falkordb_bolt() else {
        return;
    };
    let uri = format!("bolt://{host}:7689");
    let temp = TempDir::new("explain");
    let dir = temp.path();
    let label = unique_prefix("FkBoltExplain");
    let create = create_statement(&label);
    let matching = match_statement(&label);
    let delete = delete_statement(&label);

    let explicit = run_in(
        dir,
        &[
            "explain",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &create,
        ],
    );
    let detected = run_in(dir, &["explain", "--uri", &uri, "-f", "json", &create]);
    let count = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &matching,
        ],
    );
    let cleanup = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &delete,
        ],
    );
    assert!(
        cleanup.status.success(),
        "cleanup: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );
    assert!(
        count.status.success(),
        "match: {}",
        String::from_utf8_lossy(&count.stderr)
    );
    let count_payload = json_stdout(&count);

    for (what, output) in [("explicit", explicit), ("detected", detected)] {
        assert_eq!(
            output.status.code(),
            Some(5),
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload = json_stderr(&output);
        assert_eq!(payload["code"], "UNSUPPORTED_FEATURE", "{what}: {payload}");
        assert_eq!(
            payload["message"],
            "FalkorDB over Bolt has no plan-only EXPLAIN; use the redis:// URI for GRAPH.EXPLAIN",
            "{what}: {payload}"
        );
    }
    assert_eq!(
        count_payload["row_count"], 0,
        "plan-only explain must not create the node: {count_payload}"
    );
}

#[test]
fn live_falkordb_bolt_analyze_still_runs_read_only_governance() {
    let Some(host) = require_falkordb_bolt() else {
        return;
    };
    let temp = TempDir::new("analyze");
    let dir = temp.path();
    let label = unique_prefix("FkBoltAnalyze");
    let create = create_statement(&label);
    let matching = match_statement(&label);
    let delete = delete_statement(&label);
    fs::write(
        dir.join("voyager.toml"),
        format!(
            "[profiles.ro]\nuri = \"bolt://{host}:7689\"\ndialect = \"falkordb\"\nread_only = true\n"
        ),
    )
    .expect("write voyager.toml");

    let analyze = run_in(
        dir,
        &["explain", "-p", "ro", "--analyze", "-f", "json", &create],
    );
    let count = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &format!("bolt://{host}:7689"),
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &matching,
        ],
    );
    let cleanup = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &format!("bolt://{host}:7689"),
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &delete,
        ],
    );
    assert!(
        cleanup.status.success(),
        "cleanup: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );
    assert!(
        count.status.success(),
        "match: {}",
        String::from_utf8_lossy(&count.stderr)
    );
    let count_payload = json_stdout(&count);
    assert_eq!(
        analyze.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&analyze.stderr)
    );
    let payload = json_stderr(&analyze);
    assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{payload}");
    assert_eq!(
        count_payload["row_count"], 0,
        "read-only analyze must not create the node: {count_payload}"
    );
}

#[test]
fn live_falkordb_bolt_read_only_profile_rejects_writes_and_allows_reads() {
    let Some(host) = require_falkordb_bolt() else {
        return;
    };
    let uri = format!("bolt://{host}:7689");
    let temp = TempDir::new("read-only");
    let dir = temp.path();
    let label = unique_prefix("FkBoltRo");
    let create = create_statement(&label);
    let merge = merge_statement(&label);
    let set = set_statement(&label);
    let delete = delete_statement(&label);
    let matching = match_statement(&label);
    fs::write(
        dir.join("voyager.toml"),
        format!("[profiles.ro]\nuri = \"{uri}\"\ndialect = \"falkordb\"\nread_only = true\n"),
    )
    .expect("write voyager.toml");

    let setup = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &create,
        ],
    );
    assert!(
        setup.status.success(),
        "setup: {}",
        String::from_utf8_lossy(&setup.stderr)
    );

    let mut rejections = Vec::new();
    for (what, statement) in [
        ("CREATE", create.as_str()),
        ("MERGE", merge.as_str()),
        ("SET", set.as_str()),
        ("DELETE", delete.as_str()),
    ] {
        rejections.push((
            what,
            run_in(dir, &["exec", "-p", "ro", "-f", "json", statement]),
        ));
    }
    let read = run_in(dir, &["exec", "-p", "ro", "-f", "json", &matching]);
    let cleanup = run_in(
        dir,
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &delete,
        ],
    );
    assert!(
        cleanup.status.success(),
        "cleanup: {}",
        String::from_utf8_lossy(&cleanup.stderr)
    );

    for (what, output) in &rejections {
        assert_eq!(
            output.status.code(),
            Some(3),
            "{what}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload = json_stderr(output);
        assert_eq!(payload["code"], "READ_ONLY_VIOLATION", "{what}: {payload}");
    }
    assert!(
        read.status.success(),
        "read: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    let read_payload = json_stdout(&read);
    assert_eq!(read_payload["row_count"], 1, "{read_payload}");
}
