//! CLI coverage for the FalkorDB UNION-inside-CALL compile guard.

use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use voyager_drivers::{AsyncConnection, BoltStubServer};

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

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn call_union_spec() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "spec_version": 1,
        "spec_revision": 1,
        "pipeline": [
            {
                "call_subquery": {
                    "query": {
                        "spec_version": 1,
                        "spec_revision": 1,
                        "union_all": [
                            {
                                "spec_version": 1,
                                "spec_revision": 1,
                                "projections": [["expr", ["lit", 1], "v"]]
                            },
                            {
                                "spec_version": 1,
                                "spec_revision": 1,
                                "projections": [["expr", ["lit", 2], "v"]]
                            }
                        ]
                    },
                    "import": [],
                    "in_transactions": false,
                    "batch_size": null
                }
            },
            {
                "return": {
                    "projections": [["expr", ["ident", "v"], null]]
                }
            }
        ]
    }))
    .expect("serialize spec")
}

#[test]
fn compile_engine_falkordb_refuses_union_in_call_without_a_version() {
    let spec = call_union_spec();
    let baseline = run_with_stdin(
        &["compile", "-", "--dialect", "falkordb", "--format", "json"],
        &spec,
    );
    assert!(baseline.status.success(), "{}", stderr(&baseline));

    let refused = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "falkordb",
            "--engine",
            "falkordb",
            "--format",
            "json",
        ],
        &spec,
    );
    assert_eq!(refused.status.code(), Some(5), "{}", stderr(&refused));
    let error: Value = serde_json::from_str(&stderr(&refused)).expect("JSON error");
    assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{error}");
    let message = error["message"].as_str().unwrap_or_default();
    assert!(message.contains("falkordb"), "{message}");
    assert!(message.contains("4.22.6"), "{message}");
    assert!(message.contains("UNION"), "{message}");
    assert!(message.contains("CALL"), "{message}");
}

#[test]
fn compile_engine_falkordb_engine_version_allows_fixed_and_refuses_affected() {
    let spec = call_union_spec();
    let fixed = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "falkordb",
            "--engine",
            "falkordb",
            "--engine-version",
            "6.0.4",
            "--format",
            "json",
        ],
        &spec,
    );
    assert!(fixed.status.success(), "{}", stderr(&fixed));
    let compiled: Value = serde_json::from_slice(&fixed.stdout).expect("compiled JSON");
    assert!(
        compiled["statement"]
            .as_str()
            .is_some_and(|text| text.contains("UNION")),
        "{compiled}"
    );

    for version in ["4.14.0", "4.22.5", "5.0.0", "7.0.0", "8.10.2"] {
        let refused = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "falkordb",
                "--engine",
                "falkordb",
                "--engine-version",
                version,
                "--format",
                "json",
            ],
            &spec,
        );
        assert_eq!(
            refused.status.code(),
            Some(5),
            "{version}: {}",
            stderr(&refused)
        );
        let error: Value = serde_json::from_str(&stderr(&refused)).expect("JSON error");
        assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{version}: {error}");
    }
    for version in ["6.0.0", "v6.0.4", "4.22.6"] {
        let fixed = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "falkordb",
                "--engine",
                "falkordb",
                "--engine-version",
                version,
                "--format",
                "json",
            ],
            &spec,
        );
        assert!(fixed.status.success(), "{version}: {}", stderr(&fixed));
    }

    let missing_engine = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "falkordb",
            "--engine-version",
            "6.0.4",
        ],
        &spec,
    );
    assert_eq!(missing_engine.status.code(), Some(2));
}

#[test]
fn engine_version_format_is_validated_with_a_clear_usage_error() {
    let spec = call_union_spec();
    for invalid in [
        "garbage",
        "4.14",
        "4.14.0.1",
        "v",
        "4.x.0",
        "4.14.0-rc1",
        "42206",
    ] {
        for command in ["compile", "exec", "explain"] {
            let args: Vec<&str> = if command == "compile" {
                vec![
                    "compile",
                    "-",
                    "--dialect",
                    "falkordb",
                    "--engine",
                    "falkordb",
                    "--engine-version",
                    invalid,
                    "--format",
                    "json",
                ]
            } else {
                vec![
                    command,
                    "--uri",
                    "bolt://127.0.0.1:1",
                    "--spec",
                    "-",
                    "--dialect",
                    "falkordb",
                    "--engine",
                    "falkordb",
                    "--engine-version",
                    invalid,
                    "--format",
                    "json",
                ]
            };
            let output = run_with_stdin(&args, &spec);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{command} {invalid}: {}",
                stderr(&output)
            );
            let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
            assert_eq!(
                error["code"], "INVALID_INPUT",
                "{command} {invalid}: {error}"
            );
            let message = error["message"].as_str().unwrap_or_default();
            assert!(message.contains("--engine-version"), "{message}");
            assert!(message.contains("MAJOR.MINOR.PATCH"), "{message}");
            assert!(!stderr(&output).contains("CONNECTION_FAILED"), "{message}");
        }
    }
}

#[test]
fn engine_version_is_accepted_with_any_engine_and_ignored_by_non_falkordb_guards() {
    let spec = call_union_spec();
    let baseline = run_with_stdin(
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
    assert!(baseline.status.success(), "{}", stderr(&baseline));
    let baseline: Value = serde_json::from_slice(&baseline.stdout).expect("compiled JSON");
    for version in ["4.24.0", "v4.24.1", "garbage"] {
        let output = run_with_stdin(
            &[
                "compile",
                "-",
                "--dialect",
                "cypher",
                "--engine",
                "memgraph",
                "--engine-version",
                version,
                "--format",
                "json",
            ],
            &spec,
        );
        if version == "garbage" {
            assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
            let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
            assert_eq!(error["code"], "INVALID_INPUT", "{error}");
            continue;
        }
        assert!(output.status.success(), "{version}: {}", stderr(&output));
        let compiled: Value = serde_json::from_slice(&output.stdout).expect("compiled JSON");
        assert_eq!(compiled["statement"], baseline["statement"], "{version}");
    }
}

#[test]
fn exec_and_explain_falkordb_guard_refuses_before_connecting() {
    let spec = call_union_spec();
    for command in ["exec", "explain"] {
        let output = run_with_stdin(
            &[
                command,
                "--uri",
                "bolt://127.0.0.1:1",
                "--dialect",
                "cypher",
                "--spec",
                "-",
                "--engine",
                "falkordb",
                "--engine-version",
                "4.14.0",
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
            "{command}: guard must run before connecting: {}",
            stderr(&output)
        );
    }
}

#[test]
fn exec_and_explain_explicit_falkordb_without_version_connect_before_guard() {
    let spec = call_union_spec();
    for command in ["exec", "explain"] {
        let output = run_with_stdin(
            &[
                command,
                "--uri",
                "bolt://127.0.0.1:1",
                "--dialect",
                "cypher",
                "--spec",
                "-",
                "--engine",
                "falkordb",
                "--format",
                "json",
            ],
            &spec,
        );
        assert_ne!(
            output.status.code(),
            Some(5),
            "{command}: must connect to detect the version before guarding: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
        assert_eq!(error["code"], "CONNECTION_FAILED", "{command}: {error}");
    }
}

fn port_open(port: u16) -> bool {
    let Ok(addresses) = ("127.0.0.1", port).to_socket_addrs() else {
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

fn delete_graph(uri: &str) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    runtime.block_on(async {
        let parsed = voyager_drivers::uri::ParsedUri::parse(uri).expect("parse redis uri");
        if let Ok(mut conn) = voyager_drivers::redis::RedisConnection::connect(&parsed).await {
            let graph = conn.default_graph().to_string();
            let _ = conn.graph_delete(&graph).await;
            let _ = conn.close().await;
        }
    });
}

#[test]
fn live_exec_explicit_falkordb_engine_detects_module_version() {
    if !port_open(6379) {
        let message = "FalkorDB is not reachable on 127.0.0.1:6379";
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return;
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    let graph = format!("zz_feat611_fix682_cli_{}x{nanos}", std::process::id());
    let uri = format!("redis://127.0.0.1:6379/{graph}");
    let spec = call_union_spec();
    delete_graph(&uri);
    let output = run_with_stdin(
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "--spec",
            "-",
            "--engine",
            "falkordb",
            "--format",
            "json",
        ],
        &spec,
    );
    delete_graph(&uri);
    assert!(output.status.success(), "{}", stderr(&output));
    let result: Value = serde_json::from_slice(&output.stdout).expect("exec JSON");
    assert_eq!(result["engine"], "falkordb", "{result}");
    let rows = result["rows"].as_array().expect("rows");
    assert_eq!(rows.len(), 2, "{result}");
}

#[test]
fn live_doctor_reports_module_version_for_prefixed_falkordb_uri() {
    if !port_open(6379) {
        let message = "FalkorDB is not reachable on 127.0.0.1:6379";
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return;
    }
    for prefix in ["voyager:falkordb://", "voyager+native:falkordb://"] {
        let uri = format!("{prefix}127.0.0.1:6379/zz_feat611_doctor_uri");
        let json = Command::new(bin())
            .args(["doctor", "--uri", &uri, "--format", "json"])
            .output()
            .expect("run doctor JSON");
        assert!(json.status.success(), "{uri}: {}", stderr(&json));
        let payload: Value = serde_json::from_slice(&json.stdout).expect("doctor JSON");
        assert_eq!(payload["engine"], "falkordb", "{uri}: {payload}");
        assert_eq!(payload["module_version"], "6.0.4", "{uri}: {payload}");
        assert_ne!(payload["server_version"], "6.0.4", "{uri}: {payload}");
        assert!(payload["server_version"].is_string(), "{uri}: {payload}");

        let text = Command::new(bin())
            .args(["doctor", "--uri", &uri])
            .output()
            .expect("run doctor text");
        assert!(text.status.success(), "{uri}: {}", stderr(&text));
        let text = String::from_utf8_lossy(&text.stdout);
        assert!(text.contains("module version: 6.0.4"), "{uri}: {text}");
        assert!(text.contains("server version:"), "{uri}: {text}");
        assert!(!text.contains("server version: 6.0.4"), "{uri}: {text}");
    }
}

fn plain_match_spec() -> Vec<u8> {
    serde_json::to_vec(&json!({
        "spec_version": 1,
        "spec_revision": 1,
        "matches": [{"paths": [[["node", "n", ["Person"]]]]}],
        "projections": [["field", "n", "name", null]]
    }))
    .expect("serialize plain spec")
}

async fn run_cli_async(args: Vec<String>, input: Vec<u8>) -> Output {
    tokio::task::spawn_blocking(move || {
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        run_with_stdin(&arg_refs, &input)
    })
    .await
    .expect("CLI blocking task")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_and_explain_over_bolt_unknown_product_fail_closed_for_guarded_spec() {
    for server_agent in ["", "SomeDB/1.0"] {
        let stub = BoltStubServer::start_with_server(server_agent, "bolt-1")
            .await
            .expect("start unknown-product Bolt stub");
        let uri = stub.uri();
        let guarded = call_union_spec();

        for (command, dialect) in [
            ("exec", "cypher"),
            ("exec", "cypher_25"),
            ("explain", "cypher"),
            ("explain", "cypher_25"),
        ] {
            let output = run_cli_async(
                vec![
                    command.to_string(),
                    "--uri".to_string(),
                    uri.clone(),
                    "--dialect".to_string(),
                    dialect.to_string(),
                    "--spec".to_string(),
                    "-".to_string(),
                    "--format".to_string(),
                    "json".to_string(),
                ],
                guarded.clone(),
            )
            .await;
            assert_eq!(
                output.status.code(),
                Some(5),
                "{server_agent} {command} {dialect}: {}",
                stderr(&output)
            );
            let error: Value = serde_json::from_str(&stderr(&output)).expect("JSON error");
            assert_eq!(error["code"], "UNSUPPORTED_FEATURE", "{error}");
            assert_eq!(error["context"]["reason"], "product_unknown", "{error}");
            assert_eq!(error["context"]["layer"], "compile", "{error}");
            let hint = error["hint"].as_str().unwrap_or_default();
            assert!(hint.contains("--engine"), "{error}");
            assert_eq!(
                stub.run_count(),
                0,
                "unknown Bolt product must fail closed before sending RUN"
            );
        }

        // Explicit falkordb dialect on an unknown-product Bolt server fails closed via FalkorDB guard.
        let fk_output = run_cli_async(
            vec![
                "exec".to_string(),
                "--uri".to_string(),
                uri.clone(),
                "--dialect".to_string(),
                "falkordb".to_string(),
                "--spec".to_string(),
                "-".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ],
            guarded.clone(),
        )
        .await;
        assert_eq!(fk_output.status.code(), Some(5), "{}", stderr(&fk_output));
        let fk_error: Value = serde_json::from_str(&stderr(&fk_output)).expect("JSON error");
        assert_eq!(fk_error["code"], "UNSUPPORTED_FEATURE", "{fk_error}");
        assert!(
            fk_error["message"]
                .as_str()
                .unwrap_or_default()
                .contains("4.22.6"),
            "{fk_error}"
        );
        assert_eq!(stub.run_count(), 0);

        // Explicit --engine neo4j_community allows exec and explain on the same Bolt server.
        for command in ["exec", "explain"] {
            let before = stub.run_count();
            let output = run_cli_async(
                vec![
                    command.to_string(),
                    "--uri".to_string(),
                    uri.clone(),
                    "--dialect".to_string(),
                    "cypher".to_string(),
                    "--engine".to_string(),
                    "neo4j_community".to_string(),
                    "--spec".to_string(),
                    "-".to_string(),
                    "--format".to_string(),
                    "json".to_string(),
                ],
                guarded.clone(),
            )
            .await;
            assert!(
                output.status.success(),
                "{server_agent} {command} explicit engine: {}",
                stderr(&output)
            );
            assert!(stub.run_count() > before);
        }

        // Unguarded spec shapes still run without --engine.
        let plain = plain_match_spec();
        for command in ["exec", "explain"] {
            let before = stub.run_count();
            let output = run_cli_async(
                vec![
                    command.to_string(),
                    "--uri".to_string(),
                    uri.clone(),
                    "--dialect".to_string(),
                    "cypher".to_string(),
                    "--spec".to_string(),
                    "-".to_string(),
                    "--format".to_string(),
                    "json".to_string(),
                ],
                plain.clone(),
            )
            .await;
            assert!(
                output.status.success(),
                "{server_agent} {command} unguarded spec: {}",
                stderr(&output)
            );
            assert!(stub.run_count() > before);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_and_explain_over_bolt_known_neo4j_product_keeps_unchanged_output() {
    let stub = BoltStubServer::start()
        .await
        .expect("start Neo4j Bolt stub");
    let uri = stub.uri();
    let guarded = call_union_spec();

    let exec_out = run_cli_async(
        vec![
            "exec".to_string(),
            "--uri".to_string(),
            uri.clone(),
            "--dialect".to_string(),
            "cypher".to_string(),
            "--spec".to_string(),
            "-".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        guarded.clone(),
    )
    .await;
    assert!(exec_out.status.success(), "{}", stderr(&exec_out));
    let exec_json: Value = serde_json::from_slice(&exec_out.stdout).expect("exec JSON");
    assert_eq!(exec_json["engine"], "neo4j", "{exec_json}");
    assert_eq!(exec_json["protocol"], "bolt", "{exec_json}");
    assert!(stub.run_count() > 0);

    let before_explain = stub.run_count();
    let explain_out = run_cli_async(
        vec![
            "explain".to_string(),
            "--uri".to_string(),
            uri,
            "--dialect".to_string(),
            "cypher".to_string(),
            "--spec".to_string(),
            "-".to_string(),
            "--format".to_string(),
            "json".to_string(),
        ],
        guarded,
    )
    .await;
    assert!(explain_out.status.success(), "{}", stderr(&explain_out));
    let explain_json: Value = serde_json::from_slice(&explain_out.stdout).expect("explain JSON");
    assert_eq!(explain_json["engine"], "neo4j", "{explain_json}");
    assert!(
        explain_json["statement"]
            .as_str()
            .is_some_and(|text| text.contains("UNION")),
        "{explain_json}"
    );
    assert!(stub.run_count() > before_explain);
}
