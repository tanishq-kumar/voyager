//! Integration tests for the `voyager` binary (also run as its `voy` alias).
//!
//! The parity test compiles every `spec/vectors/valid` document with the CLI and
//! compares the statement and parameters with the vector's recorded `expected`
//! output, which is the same source of truth the Python
//! `compile_query_from_spec` harness uses.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("run voyager binary")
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

fn vector(directory: &str, name: &str) -> Value {
    let path = repo_root().join("spec/vectors").join(directory).join(name);
    let text = std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    serde_json::from_str(&text).expect("vector JSON")
}

fn valid_vector(name: &str) -> Value {
    vector("valid", name)
}

#[test]
fn compile_all_valid_vectors_match_recorded_statement_and_parameters() {
    let directory = repo_root().join("spec/vectors/valid");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("read valid vector directory")
        .map(|entry| entry.expect("vector entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "no valid vectors found");

    let dialects = [
        ("cypher", "cypher"),
        ("age", "age"),
        ("iso_gql", "iso_gql"),
        ("sql_pgq", "sql_pgq"),
        ("duck_pgq", "duck_pgq"),
    ];

    for path in entries {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("vector file name");
        let document: Value = serde_json::from_str(
            &std::fs::read_to_string(&path)
                .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display())),
        )
        .expect("vector JSON");

        for (vector_key, dialect) in dialects {
            let expected = &document["expected"][vector_key];
            if expected.get("error").is_some() {
                continue;
            }

            let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
            let output = run_with_stdin(
                &["compile", "-", "--dialect", dialect, "--format", "json"],
                &spec,
            );
            assert!(
                output.status.success(),
                "{name}/{vector_key} failed: {}",
                stderr(&output)
            );
            let compiled: Value =
                serde_json::from_slice(&output.stdout).expect("compile JSON output");
            assert_eq!(
                compiled["statement"], expected["statement"],
                "{name}/{vector_key}: statement"
            );
            assert_eq!(
                compiled["parameters"], expected["parameters"],
                "{name}/{vector_key}: parameters"
            );
            assert!(
                compiled["columns"].is_array(),
                "{name}/{vector_key}: columns missing"
            );
        }
    }
}

#[test]
fn compile_reads_stdin_and_keeps_stdout_to_the_statement() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let statement = document["expected"]["cypher"]["statement"]
        .as_str()
        .expect("statement");

    let output = run_with_stdin(
        &["compile", "-", "--dialect", "cypher", "--format", "text"],
        &spec,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("{statement}\n"));
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
}

#[test]
fn compile_show_params_writes_parameters_to_stderr() {
    let document = valid_vector("literal-nested-json.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let statement = document["expected"]["cypher"]["statement"]
        .as_str()
        .expect("statement");

    let output = run_with_stdin(
        &[
            "compile",
            "-",
            "--dialect",
            "cypher",
            "--format",
            "text",
            "--show-params",
        ],
        &spec,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(stdout(&output), format!("{statement}\n"));
    let errors = stderr(&output);
    assert!(errors.contains("Parameters:"), "{errors}");
    assert!(errors.contains("\"__v0\""), "{errors}");
    assert!(errors.contains("\"Alice\""), "{errors}");
}

#[test]
fn compile_json_includes_warnings_when_the_consumer_returns_them() {
    let document = valid_vector("match-path-mode.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(
        &["compile", "-", "--dialect", "cypher", "--format", "json"],
        &spec,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let compiled: Value = serde_json::from_slice(&output.stdout).expect("compile JSON output");
    assert!(
        compiled["warnings"]
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty()),
        "warnings missing from {}",
        stdout(&output)
    );
    assert!(
        stderr(&output).is_empty(),
        "JSON mode must not print warning text: {}",
        stderr(&output)
    );
}

#[test]
fn validate_accepts_valid_and_reports_each_invalid_path() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(&["validate", "-"], &spec);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "valid prints nothing");

    let document = vector("invalid", "unknown-root-key.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(&["validate", "-"], &spec);
    assert_eq!(output.status.code(), Some(1));
    let errors = stderr(&output);
    assert!(errors.contains("/bogus:"), "{errors}");
    assert!(errors.contains("(INVALID_SPEC)"), "{errors}");
}

#[test]
fn validate_rejects_a_newer_spec_revision() {
    let document = valid_vector("basic-match-return.json");
    let mut spec = document["spec"].clone();
    spec["spec_revision"] = Value::from(2);

    let output = run_with_stdin(&["validate", "-"], spec.to_string().as_bytes());
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let errors = stderr(&output);
    assert!(errors.contains("/spec_revision:"), "{errors}");
    assert!(
        errors.contains("requires Query Spec revision 2"),
        "{errors}"
    );
    assert!(
        errors.contains("this Voyager supports up to revision 1"),
        "{errors}"
    );
}

#[test]
fn validate_reads_stdin_and_rejects_malformed_json() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(&["validate", "-"], &spec);
    assert!(output.status.success(), "{}", stderr(&output));

    let output = run_with_stdin(&["validate", "-"], b"{ not json");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("(INVALID_SPEC)"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn validate_unbound_projection_variable_exits_one() {
    let document = vector("invalid", "projection-unknown-variable.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(&["validate", "-"], &spec);
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    let errors = stderr(&output);
    assert!(errors.contains("/projections/0/1:"), "{errors}");
    assert!(errors.contains("(INVALID_SPEC)"), "{errors}");
    assert!(stdout(&output).is_empty());
}

#[test]
fn missing_input_file_exits_four() {
    let output = run(&[
        "compile",
        "/definitely/not/here.json",
        "--dialect",
        "cypher",
    ]);
    assert_eq!(output.status.code(), Some(4));
    assert!(
        stderr(&output).contains("cannot read"),
        "{}",
        stderr(&output)
    );
}

#[test]
fn usage_errors_exit_two_and_implicit_stdin_parses() {
    // Empty implicit stdin is a usage error rather than an invalid spec.
    let empty_stdin = run(&["compile"]);
    assert_eq!(
        empty_stdin.status.code(),
        Some(2),
        "{}",
        stderr(&empty_stdin)
    );
    assert!(
        stderr(&empty_stdin).contains("empty"),
        "{}",
        stderr(&empty_stdin)
    );

    let valid = repo_root().join("spec/vectors/valid/basic-match-return.json");
    let output = run(&[
        "compile",
        valid.to_str().expect("vector path"),
        "--unknown-cli-flag",
    ]);
    assert_eq!(output.status.code(), Some(2));
}

#[test]
fn compile_unknown_dialect_emits_coded_invalid_input() {
    let valid = repo_root().join("spec/vectors/valid/basic-match-return.json");
    let valid_str = valid.to_str().expect("vector path");

    let text_out = run(&["compile", valid_str, "--dialect", "not_a_dialect"]);
    assert_eq!(text_out.status.code(), Some(2), "{}", stderr(&text_out));
    let err = stderr(&text_out);
    assert!(
        err.contains("Unsupported query dialect: 'not_a_dialect'"),
        "{err}"
    );
    assert!(err.contains("(INVALID_INPUT)"), "{err}");

    let json_out = run(&[
        "compile",
        valid_str,
        "--dialect",
        "not_a_dialect",
        "--format",
        "json",
    ]);
    assert_eq!(json_out.status.code(), Some(2), "{}", stderr(&json_out));
    let payload: Value =
        serde_json::from_slice(&json_out.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "INVALID_INPUT");
    assert_eq!(payload["context"]["dialect"], "not_a_dialect");
    assert_eq!(payload["context"]["reason"], "unknown_dialect");
    assert_eq!(
        payload["message"].as_str(),
        Some(voyager_ogm::unsupported_query_dialect_message("not_a_dialect").as_str())
    );
}

#[test]
fn doctor_without_uri_reports_only_build_facts() {
    let output = run(&["doctor"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.contains("voyager-ogm"), "{text}");
    assert!(text.contains("driver protocol features:"), "{text}");
    assert!(
        text.contains(
            "supported dialects: cypher, cypher_25, falkordb, age, iso_gql, sql_pgq, duck_pgq"
        ),
        "{text}"
    );
    assert!(text.contains("query spec: v1 revision 1"), "{text}");
    assert!(!text.contains("latency:"), "no connection was made: {text}");
}

fn run_in_dir(args: &[&str], dir: &Path) -> Output {
    Command::new(bin())
        .args(args)
        .current_dir(dir)
        .output()
        .expect("run voyager binary in directory")
}

#[test]
fn doctor_json_carries_config_safety_warnings_in_the_payload() {
    let dir = std::env::temp_dir().join(format!(
        "voyager-config-warning-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("voyager.toml"),
        "[profiles.danger]\nallow_destructive = true\n",
    )
    .unwrap();

    let text = run_in_dir(&["doctor", "--profile", "danger"], &dir);
    assert!(text.status.success(), "{}", stderr(&text));
    assert!(
        stderr(&text).contains("Profile 'danger' enables allow_destructive=true"),
        "{}",
        stderr(&text)
    );

    let json = run_in_dir(&["doctor", "--profile", "danger", "--format", "json"], &dir);
    assert!(json.status.success(), "{}", stderr(&json));
    assert!(stderr(&json).is_empty(), "{}", stderr(&json));
    let payload: Value = serde_json::from_str(&stdout(&json)).expect("doctor JSON");
    let warnings = payload["warnings"].as_array().expect("warnings array");
    assert!(
        warnings.iter().any(|warning| warning["message"]
            .as_str()
            .is_some_and(|message| message.contains("Profile 'danger'"))),
        "{payload}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn doctor_connection_failure_exits_three() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = listener.local_addr().expect("local addr").port();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        use std::io::Read;
        use std::time::{Duration, Instant};

        // Must stay well above the client's connect budget so the client's own
        // timeout always fires first; otherwise a slow CI runner could see the
        // fake server time out and report ConnectionFailed instead.
        let timeout =
            voyager_drivers::ConnectionConfig::default().connect_timeout + Duration::from_secs(20);
        listener
            .set_nonblocking(true)
            .expect("set listener nonblocking");
        let deadline = Instant::now() + timeout;
        let (mut stream, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    if Instant::now() >= deadline {
                        panic!("fake bolt server timed out waiting for client connection");
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("accept client connection: {err}"),
            }
        };
        stream
            .set_nonblocking(false)
            .expect("set accepted stream blocking");
        stream
            .set_read_timeout(Some(timeout))
            .expect("set server read timeout");
        stream
            .set_write_timeout(Some(timeout))
            .expect("set server write timeout");
        // Drain the 20-byte Bolt handshake before responding so Windows
        // does not tear down the connection with a TCP RST.
        let mut handshake = [0u8; 20];
        stream
            .read_exact(&mut handshake)
            .expect("fake bolt server timed out or failed reading 20-byte Bolt preamble");
        stream
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .expect("write HTTP 400 response");
        stream.flush().expect("flush HTTP 400 response");
        done_rx
            .recv_timeout(timeout)
            .expect("fake bolt server timed out waiting for client completion");
    });
    let uri = format!("bolt://127.0.0.1:{port}");
    let output = run(&["doctor", "--uri", &uri]);
    let _ = done_tx.send(());
    server.join().expect("fake bolt server failed");
    assert_eq!(output.status.code(), Some(3));
    let err = stderr(&output);
    assert!(err.contains("doctor:"), "{err}");
    assert!(
        err.contains("(PROTOCOL_ERROR)")
            || err.contains("(CONNECTION_FAILED)")
            || err.contains("(TIMEOUT)"),
        "{err}"
    );
}

#[test]
fn doctor_invalid_uri_exits_two() {
    let output = run(&["doctor", "--uri", "not-a-uri"]);
    assert_eq!(output.status.code(), Some(2));
    let err = stderr(&output);
    assert!(err.contains("doctor:"), "{err}");
    assert!(err.contains("(INVALID_URI)"), "{err}");
}

#[test]
fn doctor_duckdb_warns_not_transactional_ddl_and_missing_credentials_carry_codes() {
    let duck = run(&["doctor", "--uri", "duckdb:///tmp/voyager-doctor.db"]);
    assert_eq!(duck.status.code(), Some(0), "{}", stderr(&duck));
    assert!(stdout(&duck).contains("engine: duckdb"));
    assert!(stdout(&duck).contains("status: ok"));
    assert!(stdout(&duck).contains("endpoint: /tmp/voyager-doctor.db"));
    assert!(!stdout(&duck).contains("endpoint: localhost"));
    let duck_err = stderr(&duck);
    assert!(
        duck_err.contains("DUCKPGQ_DDL_NOT_TRANSACTIONAL"),
        "{duck_err}"
    );
    assert!(duck_err.contains("not transactional"), "{duck_err}");

    let duck_json = run(&[
        "doctor",
        "--uri",
        "duckdb:///tmp/voyager-doctor.db",
        "--format",
        "json",
    ]);
    assert_eq!(duck_json.status.code(), Some(0), "{}", stderr(&duck_json));
    assert!(stderr(&duck_json).is_empty(), "{}", stderr(&duck_json));
    let payload: Value = serde_json::from_str(&stdout(&duck_json)).expect("doctor duckdb json");
    assert_eq!(payload["status"], "ok");
    assert_eq!(payload["engine"], "duckdb");
    assert_eq!(payload["endpoint"], "/tmp/voyager-doctor.db");
    assert_eq!(payload["database"], "/tmp/voyager-doctor.db");
    assert!(payload["latency_ms"].is_null());
    assert!(
        payload["protocol_detail"]
            .as_str()
            .unwrap_or_default()
            .contains("database not opened")
    );
    let warnings = payload["warnings"].as_array().expect("warnings array");
    assert!(
        warnings.iter().any(|warning| {
            warning["code"] == "DUCKPGQ_DDL_NOT_TRANSACTIONAL" && warning["severity"] == "warning"
        }),
        "{payload}"
    );

    let memory_json = run(&["doctor", "--uri", "duckdb://", "--format", "json"]);
    assert_eq!(
        memory_json.status.code(),
        Some(0),
        "{}",
        stderr(&memory_json)
    );
    let memory_payload: Value =
        serde_json::from_str(&stdout(&memory_json)).expect("doctor duckdb memory json");
    assert_eq!(memory_payload["endpoint"], ":memory:");
    assert!(memory_payload["database"].is_null());

    let pg = run(&["doctor", "--uri", "postgresql://127.0.0.1:5432/db"]);
    assert_eq!(pg.status.code(), Some(2));
    let pg_err = stderr(&pg);
    assert!(pg_err.contains("(MISSING_CREDENTIALS)"), "{pg_err}");
}

#[test]
fn help_documents_exit_codes_for_the_root_and_subcommands() {
    for args in [
        vec!["--help"],
        vec!["doctor", "--help"],
        vec!["compile", "--help"],
        vec!["validate", "--help"],
        vec!["introspect", "--help"],
        vec!["fmt", "--help"],
        vec!["errors", "--help"],
        vec!["completions", "--help"],
    ] {
        let output = run(&args);
        assert!(output.status.success(), "{}", stderr(&output));
        let text = stdout(&output);
        assert!(text.contains("Exit codes:"), "{args:?}: {text}");
        assert!(
            text.contains("3    Database, timeout or guardrail failure"),
            "{args:?}: {text}"
        );
        assert!(
            text.contains("5    Unsupported dialect, engine or feature"),
            "{args:?}: {text}"
        );
    }
}

#[test]
fn introspect_requires_a_uri() {
    let output = run(&["introspect"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(stderr(&output).contains("--uri"), "{}", stderr(&output));
}

#[test]
fn introspect_unsupported_engine_exits_five() {
    let output = run(&["introspect", "--uri", "duckdb:///tmp/voyager-introspect.db"]);
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(
        message.starts_with(
            "error: introspect: Dialect 'DuckDB' does not support feature: live schema introspection"
        ),
        "{message}"
    );
    assert!(stdout(&output).is_empty());
}

#[test]
fn introspect_connection_failure_exits_three() {
    // Port 1 on localhost refuses connections.
    let output = run(&[
        "introspect",
        "--uri",
        "bolt://127.0.0.1:1",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["severity"], "error");
    assert!(
        matches!(
            payload["code"].as_str(),
            Some("CONNECTION_FAILED" | "TIMEOUT")
        ),
        "{payload}"
    );
    assert_eq!(payload["cause_kind"], "transient");
    assert!(
        payload["message"]
            .as_str()
            .is_some_and(|m| !m.starts_with("introspect: ") && !m.starts_with("error: ")),
        "{payload}"
    );
    assert_eq!(payload["context"]["command"], "introspect");
    assert!(payload["docs_url"].is_null());
    assert!(stdout(&output).is_empty());
}

#[test]
fn compile_json_error_emits_structured_diagnostic() {
    let document = vector("invalid", "unknown-root-key.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(
        &["compile", "-", "--dialect", "cypher", "--format", "json"],
        &spec,
    );
    assert_eq!(output.status.code(), Some(1), "{}", stderr(&output));
    assert!(stdout(&output).is_empty());
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "INVALID_SPEC");
    assert_eq!(payload["severity"], "error");
    assert_eq!(payload["cause_kind"], "user");
    assert_eq!(payload["context"]["path"], "/bogus");
    assert_eq!(payload["context"]["dialect"], "cypher");
    assert!(payload["docs_url"].is_null());
    let msg = payload["message"].as_str().expect("message string");
    assert!(!msg.contains("(INVALID_SPEC)"), "{msg}");
    assert!(!msg.contains("Invalid query spec at '/bogus'"), "{msg}");
}

#[test]
fn compile_json_missing_file_emits_invalid_path_user_cause_and_clean_message() {
    let missing = repo_root().join("definitely_missing_spec_486.json");
    let path_str = missing.to_str().expect("utf8 path");
    let json_out = run(&["compile", path_str, "--format", "json"]);
    assert_eq!(json_out.status.code(), Some(4), "{}", stderr(&json_out));
    let payload: Value =
        serde_json::from_slice(&json_out.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "INVALID_PATH");
    assert_eq!(payload["cause_kind"], "user");
    let msg = payload["message"].as_str().expect("message string");
    assert!(!msg.starts_with("error: "), "{msg}");
    assert!(msg.starts_with("cannot read "), "{msg}");

    let text_out = run(&["compile", path_str]);
    assert_eq!(text_out.status.code(), Some(4));
    assert!(stderr(&text_out).starts_with("error: compile: cannot read "));
}

#[test]
fn compile_duck_pgq_unsupported_feature_reports_duck_pgq_dialect() {
    let document = valid_vector("linear-clauses.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(
        &["compile", "-", "--dialect", "duck_pgq", "--format", "json"],
        &spec,
    );
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "UNSUPPORTED_FEATURE");
    assert_eq!(payload["context"]["dialect"], "duck_pgq");
    let msg = payload["message"].as_str().expect("message string");
    assert!(
        msg.contains("Dialect 'duck_pgq' does not support feature"),
        "{msg}"
    );
    assert!(!msg.contains("(UNSUPPORTED_FEATURE)"), "{msg}");
}

#[test]
fn introspect_postgres_without_a_username_exits_two() {
    let output = run(&[
        "introspect",
        "--uri",
        "postgresql://127.0.0.1:5432/db?graph=g",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    assert!(
        stderr(&output).contains("introspect: PostgreSQL requires a username"),
        "{}",
        stderr(&output)
    );

    let json_output = run(&[
        "introspect",
        "--uri",
        "postgresql://127.0.0.1:5432/db?graph=g",
        "--format",
        "json",
    ]);
    assert_eq!(
        json_output.status.code(),
        Some(2),
        "{}",
        stderr(&json_output)
    );
    let payload: Value =
        serde_json::from_slice(&json_output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "MISSING_CREDENTIALS");
    assert_eq!(payload["severity"], "error");
    assert_eq!(payload["cause_kind"], "user");
    assert_eq!(payload["context"]["command"], "introspect");
    assert!(stdout(&json_output).is_empty());
}

#[test]
fn introspect_bad_uri_scheme_json_emits_invalid_uri_user_cause() {
    let output = run(&[
        "introspect",
        "--uri",
        "mysql://127.0.0.1:3306/db",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "INVALID_URI");
    assert_eq!(payload["severity"], "error");
    assert_eq!(payload["cause_kind"], "user");
    assert_eq!(payload["context"]["command"], "introspect");
    assert!(stdout(&output).is_empty());
}

#[test]
fn introspect_missing_password_env_json_emits_user_cause() {
    let output = run(&[
        "introspect",
        "--uri",
        "bolt://127.0.0.1:7687",
        "--password-env",
        "VOYAGER_TEST_MISSING_PASSWORD_ENV",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "MISSING_CREDENTIALS");
    assert_eq!(payload["severity"], "error");
    assert_eq!(payload["cause_kind"], "user");
    assert_eq!(payload["context"]["command"], "introspect");
    assert!(stdout(&output).is_empty());
}

#[test]
fn introspect_password_without_username_json_emits_user_cause() {
    let output = Command::new(bin())
        .env("VOYAGER_TEST_PRESENT_PASSWORD", "secret")
        .args([
            "introspect",
            "--uri",
            "bolt://127.0.0.1:7687",
            "--password-env",
            "VOYAGER_TEST_PRESENT_PASSWORD",
            "--format",
            "json",
        ])
        .output()
        .expect("run voyager binary");
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let payload: Value =
        serde_json::from_slice(&output.stderr).expect("JSON error payload on stderr");
    assert_eq!(payload["code"], "MISSING_CREDENTIALS");
    assert_eq!(payload["severity"], "error");
    assert_eq!(payload["cause_kind"], "user");
    assert_eq!(payload["context"]["command"], "introspect");
    assert!(stdout(&output).is_empty());
}

/// The release archives install `voy` as a symlink to `voyager`; the program
/// must behave the same when started under that name.
#[cfg(unix)]
#[test]
fn voy_symlink_runs_the_same_program() {
    let dir = std::env::temp_dir().join(format!("voyager-cli-voy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let voy = dir.join("voy");
    let _ = std::fs::remove_file(&voy);
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_voyager"), &voy).expect("create voy symlink");
    let output = Command::new(&voy)
        .arg("--version")
        .output()
        .expect("run voy symlink");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        stdout(&output).trim(),
        format!("voyager {}", env!("CARGO_PKG_VERSION"))
    );
}

#[cfg(feature = "postgres")]
mod pg_stub_tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    fn pg_frame(msg_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(msg_type);
        out.extend_from_slice(&(4 + payload.len() as i32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn pg_param_status(name: &str, value: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(value.as_bytes());
        payload.push(0);
        pg_frame(b'S', &payload)
    }

    fn pg_single_text_row(col: &str, val: &str) -> Vec<u8> {
        let mut out = Vec::new();
        let mut row_desc = Vec::new();
        row_desc.extend_from_slice(&1i16.to_be_bytes());
        row_desc.extend_from_slice(col.as_bytes());
        row_desc.push(0);
        row_desc.extend_from_slice(&0i32.to_be_bytes());
        row_desc.extend_from_slice(&0i16.to_be_bytes());
        row_desc.extend_from_slice(&25i32.to_be_bytes());
        row_desc.extend_from_slice(&(-1i16).to_be_bytes());
        row_desc.extend_from_slice(&(-1i32).to_be_bytes());
        row_desc.extend_from_slice(&0i16.to_be_bytes());
        out.extend_from_slice(&pg_frame(b'T', &row_desc));

        let mut data_row = Vec::new();
        data_row.extend_from_slice(&1i16.to_be_bytes());
        data_row.extend_from_slice(&(val.len() as i32).to_be_bytes());
        data_row.extend_from_slice(val.as_bytes());
        out.extend_from_slice(&pg_frame(b'D', &data_row));
        out.extend_from_slice(&pg_frame(b'C', b"SELECT 1\0"));
        out.extend_from_slice(&pg_frame(b'Z', b"I"));
        out
    }

    fn spawn_pg_with_pgq_flag(
        server_version: &'static str,
        pgq_supported: bool,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("local_addr");
        let handle = std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let mut startup = Vec::new();
            startup.extend_from_slice(&pg_frame(b'R', &0i32.to_be_bytes()));
            startup.extend_from_slice(&pg_param_status("server_version", server_version));
            startup.extend_from_slice(&pg_frame(b'Z', b"I"));
            if stream.write_all(&startup).is_err() {
                return;
            }
            while let Ok(n) = stream.read(&mut buf) {
                if n == 0 || buf[0] == b'X' {
                    break;
                }
                let query = String::from_utf8_lossy(&buf[5..n]);
                let reply = if query.contains("SHOW server_version") {
                    pg_single_text_row("server_version", server_version)
                } else if query.contains("pg_propgraph_element") {
                    let body = if pgq_supported {
                        r#"{"pgq": true, "age": false}"#
                    } else {
                        r#"{"pgq": false, "age": false}"#
                    };
                    pg_single_text_row("json_build_object", body)
                } else {
                    pg_single_text_row("?column?", "1")
                };
                if stream.write_all(&reply).is_err() {
                    break;
                }
            }
        });
        (addr, handle)
    }

    fn spawn_pg_without_pgq(
        server_version: &'static str,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        spawn_pg_with_pgq_flag(server_version, false)
    }

    #[test]
    fn doctor_json_reports_coded_pgq_warning_or_clean_pgq_support() {
        let (addr_no, h_no) = spawn_pg_with_pgq_flag("19.0", false);
        let out_no = run(&[
            "doctor",
            "--uri",
            &format!("postgresql://postgres:zz@{addr_no}/voyager_graph"),
            "--format",
            "json",
        ]);
        let _ = h_no.join();
        assert!(out_no.status.success(), "{}", stderr(&out_no));
        assert!(stderr(&out_no).is_empty(), "stderr: {}", stderr(&out_no));
        let payload_no: Value = serde_json::from_str(&stdout(&out_no)).expect("doctor json");
        assert_eq!(payload_no["status"], "ok");
        assert_eq!(payload_no["server_version"], "19.0");
        assert_eq!(payload_no["pgq_supported"], Value::Bool(false));
        let warnings = payload_no["warnings"].as_array().expect("warnings array");
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0]["code"], "POSTGRES_PGQ_UNSUPPORTED");
        assert_eq!(warnings[0]["severity"], "warning");
        let wmsg = warnings[0]["message"].as_str().expect("warning message");
        assert!(wmsg.contains("DuckPGQ"), "{wmsg}");

        let (addr_yes, h_yes) = spawn_pg_with_pgq_flag("19beta3", true);
        let out_yes = run(&[
            "doctor",
            "--uri",
            &format!("postgresql://postgres:zz@{addr_yes}/voyager_graph"),
            "--format",
            "json",
        ]);
        let _ = h_yes.join();
        assert!(out_yes.status.success(), "{}", stderr(&out_yes));
        let payload_yes: Value = serde_json::from_str(&stdout(&out_yes)).expect("doctor json");
        assert_eq!(payload_yes["status"], "ok");
        assert_eq!(payload_yes["server_version"], "19beta3");
        assert_eq!(payload_yes["pgq_supported"], Value::Bool(true));
        assert_eq!(
            payload_yes["warnings"].as_array().expect("warnings").len(),
            0
        );
    }

    #[test]
    fn doctor_warns_and_introspect_fails_when_postgres_lacks_pgq() {
        let (addr, handle) = spawn_pg_without_pgq("19.0");
        let doctor = run(&[
            "doctor",
            "--uri",
            &format!("postgresql://postgres:zz@{addr}/voyager_graph"),
        ]);
        let _ = handle.join();
        assert_eq!(doctor.status.code(), Some(0), "{}", stderr(&doctor));
        assert!(
            stdout(&doctor).contains("status: ok"),
            "{}",
            stdout(&doctor)
        );
        let err = stderr(&doctor);
        assert!(
            err.contains("warning: PostgreSQL 19.0 has no SQL/PGQ support"),
            "{err}"
        );
        assert!(
            err.contains("generally available SQL/PGQ target Voyager supports today"),
            "{err}"
        );
        assert!(
            err.contains("no released PostgreSQL version has SQL/PGQ"),
            "{err}"
        );
        assert!(err.contains("PostgreSQL 19 Beta 1-3 build"), "{err}");

        let (addr, handle) = spawn_pg_without_pgq("19.0");
        let introspect = run(&[
            "introspect",
            "--uri",
            &format!("postgresql://postgres:zz@{addr}/voyager_graph?graph=g"),
        ]);
        let _ = handle.join();
        assert_eq!(introspect.status.code(), Some(5), "{}", stderr(&introspect));
        let err = stderr(&introspect);
        assert!(
            err.contains("PostgreSQL 19.0 has no SQL/PGQ support"),
            "{err}"
        );
    }
}

#[test]
fn compile_and_validate_accept_all_valid_vector_envelopes() {
    let directory = repo_root().join("spec/vectors/valid");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("read valid vector directory")
        .map(|entry| entry.expect("vector entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "no valid vectors found");

    let dialects = [
        ("cypher", "cypher"),
        ("age", "age"),
        ("iso_gql", "iso_gql"),
        ("sql_pgq", "sql_pgq"),
        ("duck_pgq", "duck_pgq"),
    ];

    for path in entries {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("vector file name");
        let path_str = path.to_str().expect("vector path");
        let raw_bytes = std::fs::read(&path).expect("read vector file");
        let document: Value = serde_json::from_slice(&raw_bytes).expect("vector JSON");

        // `voyager validate` and `voyager validate --check-expected` succeed silently.
        for args in [
            vec!["validate", path_str],
            vec!["validate", "--check-expected", path_str],
        ] {
            let output = run(&args);
            assert!(
                output.status.success(),
                "{name} ({args:?}) failed: {}",
                stderr(&output)
            );
            assert!(stdout(&output).is_empty(), "{name}: stdout not empty");
        }

        // `voyager compile` accepts the envelope from file path and stdin.
        for (vector_key, dialect) in dialects {
            let expected = &document["expected"][vector_key];
            if expected.get("error").is_some() {
                continue;
            }
            let output = run(&[
                "compile",
                path_str,
                "--dialect",
                dialect,
                "--format",
                "json",
            ]);
            assert!(
                output.status.success(),
                "{name}/{vector_key} file failed: {}",
                stderr(&output)
            );
            let compiled: Value =
                serde_json::from_slice(&output.stdout).expect("compile JSON output");
            assert_eq!(
                compiled["statement"], expected["statement"],
                "{name}/{vector_key}"
            );
            assert_eq!(
                compiled["parameters"], expected["parameters"],
                "{name}/{vector_key}"
            );
            assert_eq!(compiled["envelope_unwrapped"], true, "{name}/{vector_key}");

            let stdin_out = run_with_stdin(&["compile", "-", "--dialect", dialect], &raw_bytes);
            assert!(
                stdin_out.status.success(),
                "{name}/{vector_key} stdin failed: {}",
                stderr(&stdin_out)
            );
            let expected_stmt = expected["statement"].as_str().expect("statement");
            assert_eq!(stdout(&stdin_out), format!("{expected_stmt}\n"));
        }
    }
}

#[test]
fn validate_rejects_all_invalid_vector_envelopes_at_expected_pointer() {
    let directory = repo_root().join("spec/vectors/invalid");
    let mut entries: Vec<PathBuf> = std::fs::read_dir(&directory)
        .expect("read invalid vector directory")
        .map(|entry| entry.expect("vector entry").path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    entries.sort();
    assert!(!entries.is_empty(), "no invalid vectors found");

    for path in entries {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .expect("vector file name");
        let path_str = path.to_str().expect("vector path");
        let document: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read invalid vector"))
                .expect("vector JSON");
        let expected_error = document["expected"]["error"]
            .as_str()
            .expect("expected.error");
        let expected_path = document["expected"]["path"]
            .as_str()
            .expect("expected.path");
        let display_pointer = if expected_path.is_empty() {
            "<root>"
        } else {
            expected_path
        };

        let output = run(&["validate", path_str]);
        assert_eq!(output.status.code(), Some(1), "{name}: {}", stderr(&output));
        let err = stderr(&output);
        assert!(
            err.starts_with(&format!("error: validate: {display_pointer}: ")),
            "{name}: expected pointer {display_pointer} in {err:?}"
        );
        assert!(
            err.contains(&format!("({expected_error})")),
            "{name}: expected code {expected_error} in {err:?}"
        );
        assert!(stdout(&output).is_empty(), "{name}: stdout not empty");

        let checked = run(&["validate", "--check-expected", path_str]);
        assert!(
            checked.status.success(),
            "{name}: --check-expected failed: {}",
            stderr(&checked)
        );
    }
}

#[test]
fn compile_bare_spec_and_envelope_outputs_differ_only_in_json() {
    let document = valid_vector("basic-match-return.json");
    let bare = serde_json::to_vec(&document["spec"]).expect("serialize bare spec");
    let envelope = serde_json::to_vec(&document).expect("serialize envelope");
    let statement = document["expected"]["cypher"]["statement"]
        .as_str()
        .expect("statement");

    let bare_text = run_with_stdin(&["compile", "-", "--dialect", "cypher"], &bare);
    let env_text = run_with_stdin(&["compile", "-", "--dialect", "cypher"], &envelope);
    assert!(bare_text.status.success(), "{}", stderr(&bare_text));
    assert!(env_text.status.success(), "{}", stderr(&env_text));
    assert_eq!(stdout(&bare_text), format!("{statement}\n"));
    assert_eq!(stdout(&env_text), format!("{statement}\n"));
    assert!(stderr(&env_text).is_empty(), "{}", stderr(&env_text));

    let bare_json: Value = serde_json::from_slice(
        &run_with_stdin(
            &["compile", "-", "--dialect", "cypher", "--format", "json"],
            &bare,
        )
        .stdout,
    )
    .expect("bare JSON");
    assert!(bare_json.get("envelope_unwrapped").is_none(), "{bare_json}");

    let env_json: Value = serde_json::from_slice(
        &run_with_stdin(
            &["compile", "-", "--dialect", "cypher", "--format", "json"],
            &envelope,
        )
        .stdout,
    )
    .expect("envelope JSON");
    assert_eq!(env_json["envelope_unwrapped"], true, "{env_json}");
}

#[test]
fn missing_spec_version_and_envelope_prints_hint() {
    let payload = br#"{"matches": []}"#;
    for args in [vec!["validate", "-"], vec!["compile", "-"]] {
        let output = run_with_stdin(&args, payload);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{args:?}: {}",
            stderr(&output)
        );
        let err = stderr(&output);
        assert!(err.contains("/spec_version:"), "{args:?}: {err}");
        assert!(err.contains("(INVALID_SPEC)"), "{args:?}: {err}");
        assert!(err.contains("hint:"), "{args:?}: {err}");
        assert!(err.contains("\"spec\""), "{args:?}: {err}");
    }

    // An invalid envelope whose inner `spec` lacks `spec_version` must not print the envelope hint.
    let path = repo_root().join("spec/vectors/invalid/missing-spec-version.json");
    let output = run(&["validate", path.to_str().expect("path")]);
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("/spec_version:"), "{err}");
    assert!(!err.contains("hint:"), "{err}");
}

#[test]
fn validate_check_expected_reports_mismatch() {
    let mut document = valid_vector("basic-match-return.json");
    document["expected"]["cypher"]["statement"] = Value::String("MATCH (x) RETURN x".to_string());
    let output = run_with_stdin(
        &["validate", "--check-expected", "-"],
        document.to_string().as_bytes(),
    );
    assert_eq!(output.status.code(), Some(1));
    let err = stderr(&output);
    assert!(err.contains("does not match expected"), "{err}");
    assert!(!err.contains("(MISMATCH)"), "{err}");
    assert!(err.contains("(INVALID_SPEC)"), "{err}");
}

#[test]
fn short_and_long_help_share_summary_and_hide_internals() {
    let forbidden = [
        "compile_query_from_spec",
        "voyager-drivers",
        "voyager_drivers",
        "voyager_ogm",
        "export_schema",
        "introspect_schema",
    ];
    for subcommand in [
        None,
        Some("doctor"),
        Some("introspect"),
        Some("compile"),
        Some("validate"),
        Some("fmt"),
        Some("errors"),
        Some("completions"),
    ] {
        let short_args: Vec<&str> = subcommand.into_iter().chain(["-h"]).collect();
        let long_args: Vec<&str> = subcommand.into_iter().chain(["--help"]).collect();
        let short = run(&short_args);
        let long = run(&long_args);
        assert!(short.status.success(), "{short_args:?}: {}", stderr(&short));
        assert!(long.status.success(), "{long_args:?}: {}", stderr(&long));
        let short_text = stdout(&short);
        let long_text = stdout(&long);
        let short_first = short_text.lines().next().unwrap_or("");
        let long_first = long_text.lines().next().unwrap_or("");
        assert!(!short_first.is_empty(), "{short_args:?}");
        assert_eq!(
            short_first, long_first,
            "{subcommand:?}: -h and --help must start with the same summary line"
        );
        for text in [&short_text, &long_text] {
            for internal in forbidden {
                assert!(
                    !text.contains(internal),
                    "{subcommand:?}: help text leaks internal identifier {internal:?}:\n{text}"
                );
            }
        }
    }
}

fn contains_spinner_or_ansi(text: &str) -> bool {
    const SPINNER_CHARS: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    text.contains('\x1b') || text.contains('\r') || text.chars().any(|c| SPINNER_CHARS.contains(&c))
}

#[test]
fn piped_output_never_emits_ansi_or_spinner_frames() {
    let spec = r#"{"spec_version":1,"matches":[{"paths":[[["node","p",["Person"]]]]}],"projections":[["field","p","name",null]]}"#;

    let commands: Vec<Output> = vec![
        run(&["doctor"]),
        run(&["doctor", "--format", "json"]),
        run(&["errors"]),
        run(&["errors", "INVALID_SPEC"]),
        run_with_stdin(&["compile", "-d", "cypher"], spec.as_bytes()),
        run_with_stdin(&["validate", "--format", "json"], spec.as_bytes()),
        run_with_stdin(&["fmt"], spec.as_bytes()),
    ];
    for output in commands {
        let out = stdout(&output);
        let err = stderr(&output);
        assert!(
            !contains_spinner_or_ansi(&out),
            "unexpected ANSI/spinner in stdout: {out:?}"
        );
        assert!(
            !contains_spinner_or_ansi(&err),
            "unexpected ANSI/spinner in stderr: {err:?}"
        );
    }
}

#[test]
fn color_flags_and_no_color_env_work_as_documented() {
    let auto_piped = run(&["doctor"]);
    assert!(auto_piped.status.success());
    assert!(!stdout(&auto_piped).contains('\x1b'));

    let forced_color = run(&["--color", "always", "doctor"]);
    assert!(forced_color.status.success());
    assert!(
        stdout(&forced_color).contains("\x1b["),
        "expected ANSI escapes with --color always: {:?}",
        stdout(&forced_color)
    );

    let never_color = run(&["--color", "never", "doctor"]);
    assert!(never_color.status.success());
    assert!(!stdout(&never_color).contains('\x1b'));

    let no_color_env = Command::new(bin())
        .args(["doctor"])
        .env("NO_COLOR", "1")
        .output()
        .expect("run voyager doctor");
    assert!(no_color_env.status.success());
    assert!(!stdout(&no_color_env).contains('\x1b'));

    // Even with --color always, --format json stdout remains valid JSON with zero ANSI.
    let json_with_color = run(&["--color", "always", "doctor", "--format", "json"]);
    assert!(json_with_color.status.success());
    let json_out = stdout(&json_with_color);
    assert!(!json_out.contains('\x1b'), "{json_out}");
    let parsed: Value = serde_json::from_str(&json_out).expect("valid JSON");
    assert_eq!(parsed["status"], "ok");
}

#[test]
fn doctor_and_validate_json_modes_cover_success_and_coded_failures() {
    let doc_ok = run(&["doctor", "--format", "json"]);
    assert!(doc_ok.status.success(), "{}", stderr(&doc_ok));
    let doc_json: Value = serde_json::from_str(&stdout(&doc_ok)).expect("doctor JSON");
    assert_eq!(doc_json["status"], "ok");
    assert!(doc_json["version"].is_string());
    assert!(doc_json["supported_dialects"].is_array());

    // Connection failure in doctor --format json returns coded JSON on stderr.
    let doc_err = run(&["doctor", "--uri", "bolt://127.0.0.1:1", "--format", "json"]);
    assert_eq!(doc_err.status.code(), Some(3));
    let doc_err_json: Value = serde_json::from_str(&stderr(&doc_err)).expect("doctor err JSON");
    assert_eq!(doc_err_json["severity"], "error");
    assert!(doc_err_json["code"].as_str().is_some_and(|s| !s.is_empty()));
    assert!(doc_err_json["cause_kind"].is_string());

    // Usage error in JSON mode also emits coded JSON (INVALID_INPUT) and exits 2.
    let usage_err = run(&["doctor", "--unknown-flag", "--format", "json"]);
    assert_eq!(usage_err.status.code(), Some(2));
    let usage_json: Value = serde_json::from_str(&stderr(&usage_err)).expect("usage err JSON");
    assert_eq!(usage_json["code"], "INVALID_INPUT");
    assert_eq!(usage_json["severity"], "error");

    // Validate JSON success & failure with implicit stdin.
    let valid_spec = r#"{"spec_version":1,"matches":[{"paths":[[["node","p",["Person"]]]]}],"projections":[["field","p","name",null]]}"#;
    let val_ok = run_with_stdin(&["validate", "--format", "json"], valid_spec.as_bytes());
    assert!(val_ok.status.success(), "{}", stderr(&val_ok));
    let val_json: Value = serde_json::from_str(&stdout(&val_ok)).expect("validate JSON");
    assert_eq!(val_json["valid"], Value::Bool(true));

    let invalid_spec = r#"{"spec_version":1,"bogus":true}"#;
    let val_err = run_with_stdin(&["validate", "--format", "json"], invalid_spec.as_bytes());
    assert_eq!(val_err.status.code(), Some(1));
    let val_err_json: Value = serde_json::from_str(&stderr(&val_err)).expect("validate err JSON");
    assert_eq!(val_err_json["code"], "INVALID_SPEC");
    assert_eq!(val_err_json["severity"], "error");
}

#[test]
fn multi_dialect_compile_and_explain_optimizations() {
    // Query with redundant equality WHERE that predicate pushdown optimizes into inline property pattern.
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{
            "paths": [[["node", "p", ["Person"]]]],
            "where": ["bin", "eq", ["prop", "p", "city"], ["lit", "London"]]
        }],
        "projections": [["field", "p", "name", null]]
    });
    let input_bytes = serde_json::to_vec(&spec).unwrap();

    let text_out = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher,sql_pgq,iso_gql,duck_pgq",
            "--explain-optimizations",
        ],
        &input_bytes,
    );
    assert!(text_out.status.success(), "{}", stderr(&text_out));
    let out = stdout(&text_out);
    for section in [
        "-- [cypher]",
        "-- [sql_pgq]",
        "-- [iso_gql]",
        "-- [duck_pgq]",
    ] {
        assert!(out.contains(section), "missing {section} in:\n{out}");
    }
    let err = stderr(&text_out);
    assert!(err.contains("Optimizations [cypher]"), "{err}");

    let json_out = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher,sql_pgq",
            "--format",
            "json",
            "--explain-optimizations",
        ],
        &input_bytes,
    );
    assert!(json_out.status.success(), "{}", stderr(&json_out));
    let payload: Value = serde_json::from_str(&stdout(&json_out)).expect("multi-dialect JSON");
    for dialect in ["cypher", "sql_pgq"] {
        assert!(payload[dialect]["statement"].is_string(), "{payload}");
        let changes = payload[dialect]["optimizations"]["changes"]
            .as_array()
            .expect("optimizations.changes array");
        assert!(
            !changes.is_empty(),
            "expected non-empty optimization report for {dialect}"
        );
    }

    // Invalid dialect inside a comma list reports coded INVALID_INPUT.
    let bad = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher,unknown_engine",
            "--format",
            "json",
        ],
        &input_bytes,
    );
    assert_eq!(bad.status.code(), Some(2));
    let bad_json: Value = serde_json::from_str(&stderr(&bad)).expect("bad dialect JSON");
    assert_eq!(bad_json["code"], "INVALID_INPUT");
    assert_eq!(bad_json["context"]["dialect"], "unknown_engine");
}

#[test]
fn optimization_level_and_optimize_flags_are_validated() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");

    let bogus = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher",
            "--optimization-level",
            "bogus",
            "--format",
            "json",
        ],
        &spec,
    );
    assert_eq!(bogus.status.code(), Some(2), "{}", stderr(&bogus));
    let bogus_json: Value = serde_json::from_str(&stderr(&bogus)).expect("usage error JSON");
    assert_eq!(bogus_json["code"], "INVALID_INPUT");

    let minimal = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher",
            "--optimization-level",
            "minimal",
            "--format",
            "json",
        ],
        &spec,
    );
    assert_eq!(minimal.status.code(), Some(2), "{}", stderr(&minimal));
    let minimal_json: Value = serde_json::from_str(&stderr(&minimal)).expect("usage error JSON");
    assert_eq!(minimal_json["code"], "INVALID_INPUT");

    let conflict = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher",
            "--optimize",
            "--no-optimize",
        ],
        &spec,
    );
    assert_eq!(conflict.status.code(), Some(2), "{}", stderr(&conflict));

    for extra in [
        ["--optimize", "--optimization-level", "standard"],
        ["--no-optimize", "--optimization-level", "aggressive"],
    ] {
        let mut args = vec!["compile", "--dialect", "cypher"];
        args.extend(extra);
        args.extend(["--format", "json"]);
        let conflict = run_with_stdin(&args, &spec);
        assert_eq!(
            conflict.status.code(),
            Some(2),
            "{extra:?}: {}",
            stderr(&conflict)
        );
        let json: Value = serde_json::from_str(&stderr(&conflict)).expect("usage error JSON");
        assert_eq!(json["code"], "INVALID_INPUT", "{extra:?}: {json}");
    }

    let none = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher",
            "--optimization-level",
            "none",
            "--format",
            "json",
        ],
        &spec,
    );
    assert!(none.status.success(), "{}", stderr(&none));
    let no_optimize = run_with_stdin(
        &[
            "compile",
            "--dialect",
            "cypher",
            "--no-optimize",
            "--format",
            "json",
        ],
        &spec,
    );
    assert!(no_optimize.status.success(), "{}", stderr(&no_optimize));
    let none_json: Value = serde_json::from_str(&stdout(&none)).unwrap();
    let no_optimize_json: Value = serde_json::from_str(&stdout(&no_optimize)).unwrap();
    assert_eq!(none_json["statement"], no_optimize_json["statement"]);
    assert_eq!(none_json["parameters"], no_optimize_json["parameters"]);
}

#[test]
fn optimize_flags_win_over_the_configured_level() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let dir = std::env::temp_dir().join(format!(
        "voyager-optimize-config-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("spec.json"), &spec).unwrap();
    std::fs::write(
        dir.join("voyager.toml"),
        "[defaults]\noptimization_level = \"none\"\n",
    )
    .unwrap();

    let level = |from_config: &Output| -> Value {
        assert!(from_config.status.success(), "{}", stderr(from_config));
        let payload: Value = serde_json::from_str(&stdout(from_config)).expect("compile JSON");
        payload["optimizations"]["level"].clone()
    };

    let base = [
        "compile",
        "spec.json",
        "--dialect",
        "cypher",
        "--explain-optimizations",
        "--format",
        "json",
    ];
    let configured = run_in_dir(&base, &dir);
    assert_eq!(level(&configured), json!("none"));

    let mut forced = base.to_vec();
    forced.push("--optimize");
    let forced = run_in_dir(&forced, &dir);
    assert_eq!(
        level(&forced),
        json!("standard"),
        "--optimize must override a configured level"
    );

    std::fs::write(
        dir.join("voyager.toml"),
        "[defaults]\noptimization_level = \"aggressive\"\n",
    )
    .unwrap();
    let mut disabled = base.to_vec();
    disabled.push("--no-optimize");
    let disabled = run_in_dir(&disabled, &dir);
    assert_eq!(
        level(&disabled),
        json!("none"),
        "--no-optimize must override a configured level"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn exec_and_explain_positional_dash_reads_stdin() {
    for command in ["exec", "explain"] {
        let output = run_with_stdin(
            &[command, "-", "--uri", "duckdb://memory", "--format", "json"],
            b"",
        );
        assert_eq!(
            output.status.code(),
            Some(2),
            "{command}: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).expect("stdin error JSON");
        assert_eq!(error["code"], "INVALID_INPUT", "{command}: {error}");
        assert!(
            error["message"]
                .as_str()
                .unwrap_or("")
                .contains("stdin is empty"),
            "{command}: {error}"
        );
    }
}

#[test]
fn completions_generates_scripts_for_all_four_shells() {
    for shell in ["bash", "zsh", "fish", "powershell"] {
        let output = run(&["completions", shell]);
        assert!(
            output.status.success(),
            "completions {shell}: {}",
            stderr(&output)
        );
        let text = stdout(&output);
        assert!(
            text.contains("voyager"),
            "completions {shell} missing binary name"
        );
    }
}

#[test]
fn fmt_roundtrip_check_idempotence_and_preserves_property_order() {
    let dir = std::env::temp_dir().join(format!("voyager-fmt-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("query.spec.json");
    let raw = r#"{"projections":[["field","p","name",null]],"matches":[{"paths":[[["node","p",["Person"],{"z":["lit",1],"a":["lit",2]}]]]}],"spec_version":1}"#;
    std::fs::write(&spec_path, raw).unwrap();
    let path_str = spec_path.to_str().unwrap();

    // `--check` fails on unformatted input with FMT_CHECK_FAILED.
    let check_fail = run(&["fmt", path_str, "--check", "--format", "json"]);
    assert_eq!(check_fail.status.code(), Some(1));
    let err_json: Value = serde_json::from_str(&stderr(&check_fail)).expect("fmt check JSON error");
    assert_eq!(err_json["code"], "FMT_CHECK_FAILED");

    // Formatting updates in-place cleanly.
    let fmt_ok = run(&["fmt", path_str]);
    assert!(fmt_ok.status.success(), "{}", stderr(&fmt_ok));
    let once = std::fs::read_to_string(&spec_path).unwrap();
    assert!(once.ends_with('\n'));
    assert!(once.contains("  \"spec_version\": 1"));
    // Property map key order ("z" before "a") MUST be preserved for $__v0/$__v1 parameter numbering.
    let z_pos = once.find("\"z\"").unwrap();
    let a_pos = once.find("\"a\"").unwrap();
    assert!(z_pos < a_pos, "property map order mutated:\n{once}");

    // Second pass is idempotent and `--check` now succeeds.
    let fmt_twice = run(&["fmt", path_str]);
    assert!(fmt_twice.status.success());
    assert_eq!(std::fs::read_to_string(&spec_path).unwrap(), once);
    let check_pass = run(&["fmt", path_str, "--check"]);
    assert!(check_pass.status.success(), "{}", stderr(&check_pass));

    // Implicit piped stdin formats to stdout without mutating disk.
    let stdin_fmt = run_with_stdin(&["fmt"], raw.as_bytes());
    assert!(stdin_fmt.status.success(), "{}", stderr(&stdin_fmt));
    assert_eq!(stdout(&stdin_fmt), once);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn fmt_stdout_json_includes_formatted_content_without_touching_the_file() {
    let dir = std::env::temp_dir().join(format!(
        "voyager-fmt-stdout-json-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("query.spec.json");
    let raw = r#"{"projections":[["field","p","name",null]],"matches":[{"paths":[[["node","p",["Person"]]]]}],"spec_version":1}"#;
    std::fs::write(&spec_path, raw).unwrap();
    let path_str = spec_path.to_str().unwrap();

    let output = run(&["fmt", path_str, "--stdout", "--format", "json"]);
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("fmt stdout JSON");
    assert_eq!(payload["changed"], Value::Bool(true));
    let content = payload["content"].as_str().expect("formatted content");
    assert!(content.contains("  \"spec_version\": 1"), "{content}");
    assert_eq!(std::fs::read_to_string(&spec_path).unwrap(), raw);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn fmt_resolves_symlinks_and_keeps_the_link() {
    use std::os::unix::fs::symlink;

    let dir = std::env::temp_dir().join(format!("voyager-fmt-symlink-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("target.json");
    let link = dir.join("link.json");
    let raw = r#"{"projections":[["field","p","name",null]],"matches":[{"paths":[[["node","p",["Person"]]]]}],"spec_version":1}"#;
    std::fs::write(&target, raw).unwrap();
    symlink(&target, &link).unwrap();

    let output = run(&["fmt", link.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "fmt replaced the symlink itself"
    );
    let formatted = std::fs::read_to_string(&target).unwrap();
    assert!(formatted.contains("  \"spec_version\": 1"), "{formatted}");
    assert_ne!(formatted, raw);

    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn fmt_refuses_to_replace_a_read_only_file() {
    use std::os::unix::fs::PermissionsExt;

    let dir =
        std::env::temp_dir().join(format!("voyager-fmt-readonly-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("query.spec.json");
    let raw = r#"{"projections":[["field","p","name",null]],"matches":[{"paths":[[["node","p",["Person"]]]]}],"spec_version":1}"#;
    std::fs::write(&spec_path, raw).unwrap();
    std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o444)).unwrap();

    let output = run(&["fmt", spec_path.to_str().unwrap()]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    assert_eq!(std::fs::read_to_string(&spec_path).unwrap(), raw);
    assert!(
        std::fs::read_dir(&dir).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains("voyager-tmp-")
        }),
        "temporary file left behind"
    );

    std::fs::set_permissions(&spec_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn duplicate_dialects_are_deduplicated_with_a_json_warning() {
    let document = valid_vector("basic-match-return.json");
    let spec = serde_json::to_vec(&document["spec"]).expect("serialize spec");
    let output = run_with_stdin(
        &["compile", "--dialect", "cypher,cypher", "--format", "json"],
        &spec,
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("compile JSON");
    assert!(payload["statement"].is_string(), "{payload}");
    let warnings = payload["warnings"].as_array().expect("warnings array");
    assert_eq!(warnings.len(), 1, "{payload}");
    assert_eq!(warnings[0]["severity"], "warning");
    assert!(
        warnings[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("more than once")),
        "{payload}"
    );

    let text = run_with_stdin(&["compile", "--dialect", "cypher,cypher"], &spec);
    assert!(text.status.success(), "{}", stderr(&text));
    assert!(!stdout(&text).contains("-- [cypher]"));
    assert!(stderr(&text).contains("warning:"), "{}", stderr(&text));
}

#[test]
fn json_compile_failure_carries_warnings_into_the_error_payload() {
    let document = valid_vector("projection-exists-subquery.json");
    let mut spec = document["spec"].clone();
    spec["matches"][0]["path_mode"] = Value::String("trail".to_string());
    let output = run_with_stdin(
        &["compile", "--dialect", "falkordb", "--format", "json"],
        spec.to_string().as_bytes(),
    );
    assert_eq!(output.status.code(), Some(5), "{}", stderr(&output));
    assert!(
        !stderr(&output).contains("warning:"),
        "stderr must contain only the JSON error: {}",
        stderr(&output)
    );
    let payload: Value = serde_json::from_str(&stderr(&output)).expect("failure JSON");
    let warnings = payload["warnings"].as_array().expect("failure warnings");
    assert!(!warnings.is_empty(), "{payload}");
    assert_eq!(warnings[0]["severity"], "warning");
    assert!(
        warnings[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("path search modes")),
        "{payload}"
    );
}

#[test]
fn attached_short_format_value_selects_json_for_usage_errors() {
    let output = run(&["compile", "--bogus", "-fjson"]);
    assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stderr(&output)).expect("usage error JSON");
    assert_eq!(payload["severity"], "error");
    assert!(payload["code"].is_string(), "{payload}");
}

#[test]
fn combined_short_flags_select_json_for_usage_errors() {
    for args in [
        vec!["compile", "-qfjson", "--bogus"],
        vec!["compile", "-qf", "json", "--bogus"],
    ] {
        let output = run(&args);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        let payload: Value = serde_json::from_str(&stderr(&output)).expect("usage error JSON");
        assert_eq!(payload["severity"], "error", "{args:?}: {payload}");
        assert!(payload["code"].is_string(), "{args:?}: {payload}");
    }
}

#[test]
fn doctor_json_records_the_uri_only_option_warning() {
    let env_file = std::env::temp_dir().join(format!(
        "voyager-doctor-uri-only-{}.env",
        std::process::id()
    ));
    std::fs::write(&env_file, "").unwrap();
    let env_file = env_file.to_str().unwrap().to_string();

    for args in [
        vec!["doctor", "--username", "bob", "--format", "json"],
        vec![
            "doctor",
            "--username",
            "bob",
            "--format",
            "json",
            "--env-file",
            env_file.as_str(),
        ],
    ] {
        let output = run(&args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        assert!(stderr(&output).is_empty(), "{args:?}: {}", stderr(&output));
        let payload: Value = serde_json::from_str(&stdout(&output)).expect("doctor JSON");
        let warnings = payload["warnings"].as_array().expect("warnings array");
        assert!(
            warnings.iter().any(|warning| warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("only apply to doctor --uri"))),
            "{args:?}: {payload}"
        );
    }

    let _ = std::fs::remove_file(&env_file);
}

#[test]
fn errors_subcommand_lists_all_and_looks_up_every_registered_code() {
    let list_json_out = run(&["errors", "--format", "json"]);
    assert!(list_json_out.status.success(), "{}", stderr(&list_json_out));
    let list_payload: Value = serde_json::from_str(&stdout(&list_json_out)).expect("errors list");
    let entries = list_payload["diagnostics"]
        .as_array()
        .expect("diagnostics array");
    assert!(!entries.is_empty());

    let registry_text = std::fs::read_to_string(repo_root().join("spec/diagnostics/registry.toml"))
        .expect("read registry.toml");
    let registered_codes: Vec<String> = registry_text
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim();
            trimmed
                .strip_prefix("code = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_string)
        })
        .collect();
    assert_eq!(entries.len(), registered_codes.len());

    for code in &registered_codes {
        let out_json = run(&["errors", code, "--format", "json"]);
        assert!(
            out_json.status.success(),
            "voyager errors {code} failed: {}",
            stderr(&out_json)
        );
        let entry: Value = serde_json::from_str(&stdout(&out_json)).expect("error entry JSON");
        assert_eq!(entry["code"].as_str(), Some(code.as_str()));
        assert!(!entry["summary"].as_str().unwrap_or("").is_empty());
        assert!(!entry["why"].as_str().unwrap_or("").is_empty());
        assert!(!entry["fix"].as_str().unwrap_or("").is_empty());
    }

    let missing = run(&["errors", "NO_SUCH_CODE_XYZ", "--format", "json"]);
    assert_eq!(missing.status.code(), Some(2));
    let err_json: Value = serde_json::from_str(&stderr(&missing)).expect("unknown code JSON");
    assert_eq!(err_json["code"], "INVALID_INPUT");
}

#[test]
fn non_interactive_prompt_fails_fast_with_yes_hint() {
    let dir = std::env::temp_dir().join(format!("voyager-prompt-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir_str = dir.to_str().unwrap();

    let first = run(&["init", "--dir", dir_str]);
    assert!(first.status.success(), "{}", stderr(&first));

    let blocked = run(&[
        "--non-interactive",
        "init",
        "--dir",
        dir_str,
        "--format",
        "json",
    ]);
    assert_eq!(blocked.status.code(), Some(2));
    let err_json: Value = serde_json::from_str(&stderr(&blocked)).expect("prompt err JSON");
    assert_eq!(err_json["code"], "NON_INTERACTIVE_PROMPT");
    let msg = err_json["message"].as_str().unwrap_or("");
    assert!(msg.contains("--yes"), "{msg}");

    let confirmed = run(&["--yes", "init", "--dir", dir_str]);
    assert!(confirmed.status.success(), "{}", stderr(&confirmed));

    let _ = std::fs::remove_dir_all(&dir);
}
