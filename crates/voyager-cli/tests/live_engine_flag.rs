//! Live CLI checks for `--engine` and Memgraph auto-detection on `exec`/`explain`.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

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

fn require_engine(port: u16, label: &str) -> bool {
    if is_reachable(port) {
        return true;
    }
    if live_required() {
        panic!(
            "VOYAGER_LIVE_REQUIRED is set: {label} is not reachable on {}:{port}",
            host()
        );
    }
    eprintln!("[SKIP] {label} is not reachable on {}:{port}", host());
    false
}

fn run_with_stdin(args: &[&str], input: &[u8], envs: &[(&str, &str)]) -> Output {
    let mut child = Command::new(bin())
        .args(args)
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .envs(envs.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn voyager binary");
    child
        .stdin
        .as_mut()
        .expect("stdin pipe")
        .write_all(input)
        .expect("write stdin");
    child.wait_with_output().expect("wait for voyager binary")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn spec_with(expression: Value) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "spec_version": 1,
        "projections": [["expr", expression, "v"]],
    }))
    .expect("serialize spec")
}

#[test]
fn live_exec_and_explain_auto_detect_memgraph_and_refuse_temporal_literals() {
    if !require_engine(7688, "Memgraph") {
        return;
    }
    let started = Instant::now();
    let spec = spec_with(serde_json::json!(["lit_time", "12:30:00Z"]));
    for command in ["exec", "explain"] {
        let output = run_with_stdin(
            &[
                command,
                "--uri",
                &format!("bolt://{}:7688", host()),
                "--spec",
                "-",
                "--format",
                "json",
            ],
            &spec,
            &[],
        );
        assert_eq!(
            output.status.code(),
            Some(5),
            "{command}: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
        assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{command}: {error}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(message.contains("zoned time"), "{message}");
        assert!(message.contains("memgraph"), "{message}");
    }
    for (expression, kind) in [
        (
            serde_json::json!(["lit_duration", "P1Y"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_duration", "P1Y2M"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_duration", "P1.5DT2H"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_localtime", "12:30:00.1"]),
            "time literal",
        ),
    ] {
        let spec = spec_with(expression);
        let output = run_with_stdin(
            &[
                "exec",
                "--uri",
                &format!("bolt://{}:7688", host()),
                "--spec",
                "-",
                "--format",
                "json",
            ],
            &spec,
            &[],
        );
        assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
        let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|message| message.contains(kind)),
            "{error}"
        );
    }
    eprintln!(
        "live Memgraph auto-detect guard checked in {:.3}s",
        started.elapsed().as_secs_f64()
    );
}

#[test]
fn live_neo4j_exec_spec_control_runs_both_literal_kinds() {
    if !require_engine(7687, "Neo4j 5.26") {
        return;
    }
    let started = Instant::now();
    for expression in [
        serde_json::json!(["lit_time", "12:30:00Z"]),
        serde_json::json!(["lit_duration", "P1Y2M"]),
    ] {
        let spec = spec_with(expression);
        let output = run_with_stdin(
            &[
                "exec",
                "--uri",
                &format!("bolt://{}:7687", host()),
                "--username",
                "neo4j",
                "--password-env",
                "VOYAGER_LIVE_PW",
                "--spec",
                "-",
                "--format",
                "json",
            ],
            &spec,
            &[("VOYAGER_LIVE_PW", "voyagerpass123")],
        );
        assert!(output.status.success(), "{}", stderr(&output));
    }
    eprintln!(
        "live Neo4j exec --spec control checked in {:.3}s",
        started.elapsed().as_secs_f64()
    );
}
