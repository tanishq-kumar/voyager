//! CLI coverage for the `cypher_25` dialect spelling.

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

fn label_spec() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "spec_version": 1,
        "matches": [{
            "paths": [[["node", "i", ["Node"]]]],
            "where": ["label", "i", ["A", "B"]]
        }],
        "projections": [["field", "i", "name", null]]
    }))
    .expect("serialize label spec")
}

fn collect_list_spec() -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", ["fn", "collect_list", [["prop", "p", "name"]]], "names"]]
    }))
    .expect("serialize collect_list spec")
}

#[test]
fn compile_accepts_cypher_25_and_single_and_multi_dialect_lists() {
    let spec = label_spec();
    let single = run_with_stdin(
        &["compile", "-", "--dialect", "cypher_25", "--format", "text"],
        &spec,
    );
    assert!(
        single.status.success(),
        "{}",
        String::from_utf8_lossy(&single.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&single.stdout),
        "MATCH (i:Node) WHERE i IS LABELED A&B RETURN i.name\n"
    );

    let multi = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "cypher,cypher_25",
            "--format",
            "json",
        ],
        &spec,
    );
    assert!(
        multi.status.success(),
        "{}",
        String::from_utf8_lossy(&multi.stderr)
    );
    let payload: Value = serde_json::from_slice(&multi.stdout).expect("compile JSON");
    assert_eq!(
        payload["cypher"]["statement"],
        "MATCH (i:Node) WHERE i:A:B RETURN i.name"
    );
    assert_eq!(
        payload["cypher_25"]["statement"],
        "MATCH (i:Node) WHERE i IS LABELED A&B RETURN i.name"
    );
}

#[test]
fn compile_collect_list_runs_on_cypher_25_and_is_coded_on_cypher() {
    let spec = collect_list_spec();
    let cypher_25 = run_with_stdin(
        &["compile", "-", "--dialect", "cypher_25", "--format", "text"],
        &spec,
    );
    assert!(
        cypher_25.status.success(),
        "{}",
        String::from_utf8_lossy(&cypher_25.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&cypher_25.stdout),
        "MATCH (p:Person) RETURN collect_list(p.name) AS names\n"
    );

    let cypher = run_with_stdin(
        &["compile", "-", "--dialect", "cypher", "--format", "json"],
        &spec,
    );
    assert_eq!(cypher.status.code(), Some(1));
    let payload: Value = serde_json::from_slice(&cypher.stderr).expect("error JSON");
    assert_eq!(payload["code"], "UNSUPPORTED_FEATURE");
    assert_eq!(payload["context"]["dialect"], "cypher");
    let message = payload["message"].as_str().expect("message");
    assert!(message.contains("collect_list"), "{message}");
    assert!(message.contains("cypher_25"), "{message}");
}

#[test]
fn compile_rejects_cypher_25_aliases() {
    let spec = label_spec();
    let output = run_with_stdin(
        &["compile", "-", "--dialect", "cypher25", "--format", "json"],
        &spec,
    );
    assert_eq!(output.status.code(), Some(2));
    let payload: Value = serde_json::from_slice(&output.stderr).expect("error JSON");
    assert_eq!(payload["code"], "UNSUPPORTED_DIALECT");
}
