//! CLI `--engine` flag and Memgraph temporal compile guards.

use std::io::Write;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn run_with_stdin(args: &[&str], input: &[u8]) -> Output {
    let mut child = Command::new(bin())
        .args(args)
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

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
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
fn compile_engine_memgraph_refuses_zoned_time_and_year_month_duration() {
    for (expression, kind) in [
        (serde_json::json!(["lit_time", "12:30:00Z"]), "zoned time"),
        (
            serde_json::json!(["lit_duration", "P1Y2M"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_duration", "P0Y2D"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_duration", "P0Y0M1D"]),
            "duration literal",
        ),
        (
            serde_json::json!(["lit_duration", "P1W"]),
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
        let baseline = run_with_stdin(
            &["compile", "-", "--dialect", "cypher", "--format", "json"],
            &spec,
        );
        assert!(baseline.status.success(), "{}", stderr(&baseline));
        let neo4j = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "cypher",
                "--engine",
                "neo4j_community",
                "--format",
                "json",
            ],
            &spec,
        );
        assert!(neo4j.status.success(), "{}", stderr(&neo4j));
        assert_eq!(stdout(&baseline), stdout(&neo4j));

        let memgraph = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "cypher",
                "--engine",
                "memgraph",
                "--format",
                "json",
            ],
            &spec,
        );
        assert_eq!(memgraph.status.code(), Some(5), "{}", stderr(&memgraph));
        let error: Value = serde_json::from_str(&stderr(&memgraph)).expect("JSON error");
        assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{error}");
        let message = error["message"].as_str().unwrap_or_default();
        assert!(message.contains(kind), "{message}");
        assert!(message.contains("memgraph"), "{message}");
    }

    for allowed in ["P0Y", "P0M", "P0W", "P0D", "PT0S"] {
        let spec = spec_with(serde_json::json!(["lit_duration", allowed]));
        let output = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "cypher",
                "--engine",
                "memgraph",
                "--format",
                "json",
            ],
            &spec,
        );
        assert!(output.status.success(), "{allowed}: {}", stderr(&output));
        let compiled: Value = serde_json::from_str(&stdout(&output)).expect("JSON output");
        assert_eq!(compiled["parameters"]["__v0"], "PT0S", "{allowed}");
    }
}

#[test]
fn compile_engine_unknown_name_is_invalid_input() {
    let spec = spec_with(serde_json::json!(["lit", 1]));
    let output = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "cypher",
            "--engine",
            "bogus",
            "--format",
            "json",
        ],
        &spec,
    );
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
    assert_eq!(error["code"], "INVALID_INPUT", "{error}");
}

#[test]
fn exec_and_explain_engine_memgraph_refuse_spec_before_connecting() {
    let spec = spec_with(serde_json::json!(["lit_time", "12:30:00Z"]));
    for command in ["exec", "explain"] {
        let output = run_with_stdin(
            &[
                command,
                "--uri",
                "bolt://127.0.0.1:1",
                "--spec",
                "-",
                "--engine",
                "memgraph",
                "--format",
                "json",
            ],
            &spec,
        );
        assert_eq!(
            output.status.code(),
            Some(5),
            "{command}: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
        assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{command}: {error}");
        assert!(
            !stderr(&output).contains("CONNECTION_FAILED"),
            "{command}: the guard must run before connecting: {}",
            stderr(&output)
        );
    }
}

#[test]
fn help_documents_the_engine_flag_on_compile_exec_and_explain() {
    for command in ["compile", "exec", "explain"] {
        let output = Command::new(bin())
            .args([command, "--help"])
            .output()
            .expect("run voyager --help");
        assert!(output.status.success(), "{}", stderr(&output));
        let help = stdout(&output);
        assert!(
            help.contains("--engine <ENGINE>"),
            "{command} help is missing --engine:\n{help}"
        );
    }
}
