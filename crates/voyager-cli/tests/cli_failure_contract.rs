//! Cross-command failure contract: exit code, stream placement, and JSON shape.
//!
//! Every case runs the compiled binary with isolated `HOME`/`XDG_*` directories so
//! ambient user configuration cannot change the result.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("voyager-contract-{tag}-{}", std::process::id()));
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

fn run_in(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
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
    for (key, value) in envs {
        command.env(key, value);
    }
    command.output().expect("run voyager")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn assert_json_failure(output: &Output, exit: i32, code: &str) {
    assert_eq!(output.status.code(), Some(exit), "{}", stderr(output));
    assert!(
        stdout(output).is_empty(),
        "failure wrote a payload to stdout: {}",
        stdout(output)
    );
    let payload: Value = serde_json::from_str(stderr(output).trim()).unwrap_or_else(|error| {
        panic!(
            "stderr is not one JSON object ({error}): {}",
            stderr(output)
        )
    });
    assert_eq!(payload["code"], code, "{payload}");
    assert_eq!(payload["severity"], "error", "{payload}");
    assert!(payload["message"].is_string(), "{payload}");
    assert!(payload["context"].is_object(), "{payload}");
    assert!(payload["warnings"].is_array(), "{payload}");
}

#[test]
fn command_by_failure_class_matrix() {
    let dir = TempDir::new("matrix");
    let missing = dir.path().join("missing.json");
    let missing = missing.to_str().expect("missing path");
    let missing_out = dir.path().join("missing-dir/output.json");
    let missing_out = missing_out.to_str().expect("missing output path");

    let cases: Vec<(Vec<&str>, i32, &str)> = vec![
        (vec!["compile", "-d", "nosuch"], 2, "INVALID_INPUT"),
        (
            vec!["config", "show", "--profile", "nope"],
            2,
            "CONFIG_ERROR",
        ),
        (vec!["exec", "RETURN 1"], 2, "INVALID_INPUT"),
        (vec!["migrate", "status"], 2, "INVALID_INPUT"),
        (
            vec!["doctor", "--uri", "bolt://127.0.0.1:1"],
            3,
            "CONNECTION_FAILED",
        ),
        (vec!["compile", missing], 4, "INVALID_PATH"),
        (
            vec![
                "exec",
                "--uri",
                "bolt://127.0.0.1:1",
                "-o",
                missing_out,
                "RETURN 1",
            ],
            4,
            "INVALID_PATH",
        ),
        (
            vec![
                "explain",
                "--uri",
                "bolt://127.0.0.1:1",
                "-o",
                missing_out,
                "RETURN 1",
            ],
            4,
            "INVALID_PATH",
        ),
    ];

    for (args, exit, code) in cases {
        let mut json_args = args.clone();
        json_args.push("-f");
        json_args.push("json");
        let output = run_in(dir.path(), &json_args, &[]);
        assert_json_failure(&output, exit, code);
        let payload: Value = serde_json::from_str(stderr(&output).trim()).expect("json");
        assert!(
            payload["context"]["command"].as_str().is_some(),
            "missing context.command: {payload}"
        );
    }
}

#[test]
fn migrate_check_failures_use_one_stream_and_attach_the_report() {
    let dir = TempDir::new("migrate-check");
    let migrations = dir.path().join("migrations");
    fs::create_dir_all(&migrations).expect("create migrations dir");
    let migrations = migrations.to_str().expect("migrations path");

    let validate = run_in(
        dir.path(),
        &["migrate", "validate", "--dir", migrations, "-f", "json"],
        &[],
    );
    assert_json_failure(&validate, 1, "MIGRATION_ERROR");
    let payload: Value = serde_json::from_str(stderr(&validate).trim()).expect("json");
    assert_eq!(payload["context"]["report"]["valid"], Value::Bool(false));
    assert!(
        payload["context"]["report"]["errors"].is_array(),
        "{payload}"
    );

    let lint = run_in(
        dir.path(),
        &[
            "migrate", "lint", "--dir", migrations, "--strict", "-f", "json",
        ],
        &[],
    );
    assert_json_failure(&lint, 1, "MIGRATION_ERROR");
    let payload: Value = serde_json::from_str(stderr(&lint).trim()).expect("json");
    assert_eq!(payload["context"]["report"]["valid"], Value::Bool(false));
    assert_eq!(payload["context"]["report"]["strict"], Value::Bool(true));

    let text = run_in(
        dir.path(),
        &["migrate", "validate", "--dir", migrations],
        &[],
    );
    assert_eq!(text.status.code(), Some(1), "{}", stderr(&text));
    assert!(
        stdout(&text).is_empty(),
        "text failure wrote a payload: {}",
        stdout(&text)
    );
    assert!(
        stderr(&text).starts_with("error: migrate validate: "),
        "{}",
        stderr(&text)
    );
}

#[test]
fn migrations_dir_pointing_at_a_file_is_an_invalid_path() {
    let dir = TempDir::new("migrations-file");
    let path = dir.path().join("not-a-dir");
    fs::write(&path, "not a directory").expect("write file");
    let path = path.to_str().expect("path");

    for subcommand in ["validate", "lint"] {
        let output = run_in(
            dir.path(),
            &["migrate", subcommand, "--dir", path, "-f", "json"],
            &[],
        );
        assert_json_failure(&output, 4, "INVALID_PATH");
        let payload: Value = serde_json::from_str(stderr(&output).trim()).expect("json");
        assert_eq!(payload["context"]["path"], path, "{payload}");
        assert!(
            payload["message"]
                .as_str()
                .is_some_and(|message| message.contains("not a directory")),
            "{payload}"
        );
    }
}

#[test]
fn shell_json_startup_failure_is_json() {
    let dir = TempDir::new("shell-json");
    let output = run_in(dir.path(), &["shell", "-f", "json"], &[]);
    assert_json_failure(&output, 2, "INVALID_INPUT");
    let payload: Value = serde_json::from_str(stderr(&output).trim()).expect("json");
    assert_eq!(payload["context"]["command"], "shell", "{payload}");
}

#[test]
fn exec_help_documents_the_aborted_stream_contract() {
    let dir = TempDir::new("exec-help");
    let output = run_in(dir.path(), &["exec", "--help"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    let help = stdout(&output);
    assert!(
        help.contains("`truncated: true`") && help.contains("`aborted: true`"),
        "exec --help lacks the aborted stream contract:\n{help}"
    );
    assert!(
        !help.contains("coded error object"),
        "exec --help still documents the old embedded error:\n{help}"
    );
    assert!(
        help.contains("written to stderr"),
        "exec --help does not say the error goes to stderr:\n{help}"
    );
}

#[test]
fn config_show_does_not_guess_engine_and_reports_protocol() {
    let dir = TempDir::new("config-labels");
    for (uri, protocol) in [
        ("bolt://127.0.0.1:1", "bolt"),
        ("bolt://127.0.0.1:7688", "bolt"),
        ("postgresql://postgres@127.0.0.1:1/db", "postgres"),
        ("age://postgres@127.0.0.1:1/db", "postgres"),
        ("redis://127.0.0.1:1", "redis"),
        ("duckdb://memory", "duckdb"),
    ] {
        let output = run_in(
            dir.path(),
            &["config", "show", "--uri", uri, "-f", "json"],
            &[],
        );
        assert!(output.status.success(), "{uri}: {}", stderr(&output));
        let payload: Value = serde_json::from_str(&stdout(&output)).expect("config json");
        assert_eq!(
            payload["engine"],
            Value::Null,
            "offline config show must not guess a product for {uri}: {payload}"
        );
        assert_eq!(payload["protocol"], protocol, "{uri}: {payload}");
    }
}

#[cfg(unix)]
#[test]
fn ctrl_c_during_connect_cancels_promptly_with_json_cancelled() {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let dir = TempDir::new("cancel");
    let migrations = dir.path().join("migrations");
    fs::create_dir_all(&migrations).expect("create migrations dir");

    let cases: Vec<Vec<&str>> = vec![
        vec!["doctor"],
        vec!["introspect"],
        vec!["exec", "RETURN 1"],
        vec!["migrate", "status", "--dir"],
    ];

    for template in cases {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
        let port = listener.local_addr().expect("addr").port();
        let (accepted_tx, accepted_rx) = mpsc::channel();
        std::thread::spawn(move || {
            if let Ok(stream) = listener.accept() {
                let _ = accepted_tx.send(());
                std::thread::sleep(Duration::from_secs(10));
                drop(stream);
            }
        });
        let uri = format!("bolt://127.0.0.1:{port}");
        let migrations = migrations.to_str().expect("migrations path");
        let mut full = template.clone();
        if full.last() == Some(&"--dir") {
            full.push(migrations);
        }
        full.extend(["-f", "json", "--uri", uri.as_str()]);
        let child = Command::new(bin())
            .args(&full)
            .current_dir(dir.path())
            .env("HOME", dir.path().join("home"))
            .env("XDG_CONFIG_HOME", dir.path().join("home/.config"))
            .env_remove("VOYAGER_URI")
            .env_remove("VOYAGER_PROFILE")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("spawn voyager");
        accepted_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("client reached the stalled listener");
        let started = Instant::now();
        let status = Command::new("kill")
            .args(["-INT", &child.id().to_string()])
            .status()
            .expect("send SIGINT");
        assert!(status.success(), "kill -INT failed");
        let output = child.wait_with_output().expect("wait for voyager");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{full:?} did not cancel promptly: {:?}",
            started.elapsed()
        );
        assert_eq!(
            output.status.code(),
            Some(130),
            "{full:?}: {}",
            stderr(&output)
        );
        assert!(
            stdout(&output).is_empty(),
            "{full:?} wrote stdout: {}",
            stdout(&output)
        );
        let payload: Value = serde_json::from_str(stderr(&output).trim()).unwrap_or_else(|error| {
            panic!("{full:?} stderr is not JSON ({error}): {}", stderr(&output))
        });
        assert_eq!(payload["code"], "CANCELLED", "{full:?}: {payload}");
        assert_eq!(payload["cause_kind"], "user", "{full:?}: {payload}");
    }
}

#[cfg(unix)]
#[test]
fn repeated_ctrl_c_keeps_one_json_cancelled() {
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    let dir = TempDir::new("cancel-repeat");
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind listener");
    let port = listener.local_addr().expect("addr").port();
    let (accepted_tx, accepted_rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Ok(stream) = listener.accept() {
            let _ = accepted_tx.send(());
            std::thread::sleep(Duration::from_secs(10));
            drop(stream);
        }
    });
    let uri = format!("bolt://127.0.0.1:{port}");
    let child = Command::new(bin())
        .args(["doctor", "-f", "json", "--uri", &uri])
        .current_dir(dir.path())
        .env("HOME", dir.path().join("home"))
        .env("XDG_CONFIG_HOME", dir.path().join("home/.config"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn voyager");
    accepted_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("client reached the stalled listener");
    let started = Instant::now();
    let pid = child.id().to_string();
    for _ in 0..3 {
        let _ = Command::new("kill").args(["-INT", &pid]).status();
        std::thread::sleep(Duration::from_millis(20));
    }
    let output = child.wait_with_output().expect("wait for voyager");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "repeated Ctrl-C did not cancel promptly: {:?}",
        started.elapsed()
    );
    assert_eq!(output.status.code(), Some(130), "{}", stderr(&output));
    assert!(stdout(&output).is_empty(), "{}", stdout(&output));
    let text = stderr(&output);
    assert_eq!(
        text.matches("\"code\":\"CANCELLED\"").count(),
        1,
        "expected exactly one CANCELLED object: {text}"
    );
    let payload: Value = serde_json::from_str(text.trim())
        .unwrap_or_else(|error| panic!("stderr is not one JSON object ({error}): {text}"));
    assert_eq!(payload["code"], "CANCELLED", "{payload}");
    assert_eq!(payload["context"]["command"], "doctor", "{payload}");
}

#[cfg(unix)]
#[test]
fn query_failure_is_one_json_error_on_stderr() {
    use std::net::{TcpStream, ToSocketAddrs as _};

    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let reachable = (host.as_str(), 7687u16)
        .to_socket_addrs()
        .map(|addresses| {
            addresses.into_iter().any(|address| {
                TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500)).is_ok()
            })
        })
        .unwrap_or(false);
    if !reachable {
        eprintln!("[SKIP] Neo4j is not reachable on {host}:7687");
        return;
    }

    let dir = TempDir::new("query");
    let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
    let output = run_in(
        dir.path(),
        &["exec", "--uri", &uri, "-f", "json", "RETURN"],
        &[],
    );
    assert_json_failure(&output, 1, "INVALID_CLAUSE");
    let payload: Value = serde_json::from_str(stderr(&output).trim()).expect("json");
    assert_eq!(payload["context"]["command"], "exec", "{payload}");
    assert!(payload["statement"].is_string(), "{payload}");
}

#[cfg(unix)]
#[test]
fn live_wrong_password_is_authentication_failed() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let dir = TempDir::new("auth-failure");
    let cases = [
        (7687, format!("bolt://neo4j:zz_f542b_wrong@{host}:7687")),
        (
            5456,
            format!("postgresql://postgres:zz_f542b_wrong@{host}:5456/voyager_graph"),
        ),
    ];
    for (port, uri) in cases {
        if !port_open(&host, port) {
            eprintln!("[SKIP] {host}:{port} is not reachable");
            continue;
        }
        let output = run_in(dir.path(), &["doctor", "--uri", &uri, "-f", "json"], &[]);
        assert_json_failure(&output, 3, "AUTHENTICATION_FAILED");
    }
}

#[cfg(unix)]
#[test]
fn offline_migrate_labels_keep_the_capability_target() {
    let dir = TempDir::new("offline-migrate-labels");
    let migrations = dir.path().join("migrations");
    fs::create_dir_all(&migrations).expect("create migrations dir");
    let migrations = migrations.to_str().expect("migrations path");

    let output = run_in(
        dir.path(),
        &[
            "migrate",
            "plan",
            "--dialect",
            "falkordb",
            "--dir",
            migrations,
            "-f",
            "json",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        !text.contains("falkor_db"),
        "non-canonical spelling: {text}"
    );
    let payload: Value = serde_json::from_str(&text).expect("plan json");
    assert_eq!(payload["engine"], Value::Null, "{payload}");
    assert_eq!(payload["protocol"], "redis", "{payload}");
    assert_eq!(payload["engine_target"], "falkordb", "{payload}");
}

#[cfg(unix)]
fn port_open(host: &str, port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs as _};
    (host, port)
        .to_socket_addrs()
        .map(|addresses| {
            addresses.into_iter().any(|address| {
                TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500)).is_ok()
            })
        })
        .unwrap_or(false)
}

#[cfg(unix)]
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

#[cfg(unix)]
fn unique_prefix(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("{tag}{}x{nanos}", std::process::id())
}

#[cfg(unix)]
fn falkordb_bolt_session_available(host: &str) -> Result<(), String> {
    use voyager_drivers::{AsyncConnection, BoltConnection, ConnectionConfig};
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let mut config = ConnectionConfig::try_from_uri(format!("bolt://{host}:7689"))
        .map_err(|error| error.to_string())?;
    config.connect_timeout = std::time::Duration::from_secs(2);
    runtime.block_on(async move {
        let mut connection = BoltConnection::connect(&config)
            .await
            .map_err(|error| error.to_string())?;
        let _ = connection.close().await;
        Ok(())
    })
}

#[cfg(unix)]
fn require_falkordb_bolt_session(host: &str) -> bool {
    if !port_open(host, 7689) {
        let message = format!("FalkorDB Bolt is not reachable on {host}:7689");
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return false;
    }
    if let Err(error) = falkordb_bolt_session_available(host) {
        let message =
            format!("FalkorDB Bolt on {host}:7689 accepts TCP but not a Bolt session: {error}");
        assert!(
            !live_required(),
            "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
        );
        eprintln!("[SKIP] {message}");
        return false;
    }
    true
}

#[cfg(unix)]
#[test]
fn live_doctor_reports_server_products() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let dir = TempDir::new("doctor-labels");
    let cases = [
        (
            7687,
            format!("bolt://neo4j:voyagerpass123@{host}:7687"),
            "neo4j",
            "bolt",
        ),
        (7688, format!("bolt://{host}:7688"), "memgraph", "bolt"),
        (7689, format!("bolt://{host}:7689"), "falkordb", "bolt"),
        (
            7691,
            format!("bolt://neo4j:voyagerpass123@{host}:7691"),
            "neo4j",
            "bolt",
        ),
        (6379, format!("redis://{host}:6379"), "falkordb", "redis"),
        (
            5455,
            format!("age://postgres:voyagerpass123@{host}:5455/voyager_graph"),
            "age",
            "postgres",
        ),
        (
            5456,
            format!("postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph"),
            "postgresql",
            "postgres",
        ),
    ];
    for (port, uri, engine, protocol) in cases {
        if port == 7689 && !require_falkordb_bolt_session(&host) {
            continue;
        }
        if !port_open(&host, port) {
            let message = format!("{host}:{port} is not reachable");
            assert!(
                !live_required() || !matches!(port, 7689 | 7691),
                "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
            );
            eprintln!("[SKIP] {message}");
            continue;
        }
        let output = run_in(dir.path(), &["doctor", "--uri", &uri, "-f", "json"], &[]);
        assert!(output.status.success(), "{uri}: {}", stderr(&output));
        let payload: Value = serde_json::from_str(&stdout(&output)).expect("doctor json");
        assert_eq!(payload["engine"], engine, "{uri}: {payload}");
        assert_eq!(payload["protocol"], protocol, "{uri}: {payload}");
        if port == 7689 {
            assert_eq!(
                payload["server_version"], "Neo4j/5.13.0",
                "{uri}: {payload}"
            );
        }
    }
}

#[cfg(unix)]
async fn send_vendor_goodbye(host: &str) -> Result<(), String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn push_string(out: &mut Vec<u8>, value: &str) {
        out.push(0x80 | value.len() as u8);
        out.extend_from_slice(value.as_bytes());
    }

    fn push_message(out: &mut Vec<u8>, payload: &[u8]) {
        let len = payload.len() as u16;
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out.extend_from_slice(&0u16.to_be_bytes());
    }

    async fn read_frame(stream: &mut tokio::net::TcpStream) -> Result<(), String> {
        let mut frame = Vec::new();
        loop {
            let mut len = [0u8; 2];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|error| error.to_string())?;
            let len = u16::from_be_bytes(len) as usize;
            if len == 0 {
                break;
            }
            let mut chunk = vec![0u8; len];
            stream
                .read_exact(&mut chunk)
                .await
                .map_err(|error| error.to_string())?;
            frame.extend_from_slice(&chunk);
        }
        if frame.is_empty() {
            return Err("empty Bolt frame".to_string());
        }
        Ok(())
    }

    let mut stream = tokio::net::TcpStream::connect((host, 7689))
        .await
        .map_err(|error| error.to_string())?;
    // Propose Bolt 5.4..5.0 and 4.4..4.2, like the vendor driver.
    let handshake = [
        0x60, 0x60, 0xB0, 0x17, // magic preamble
        0x00, 0x04, 0x04, 0x05, // v5.4 down to v5.0
        0x00, 0x02, 0x04, 0x04, // v4.4 down to v4.2
        0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    stream
        .write_all(&handshake)
        .await
        .map_err(|error| error.to_string())?;
    let mut negotiated = [0u8; 4];
    stream
        .read_exact(&mut negotiated)
        .await
        .map_err(|error| error.to_string())?;
    if negotiated != [0x00, 0x00, 0x04, 0x05] {
        return Err(format!(
            "unexpected Bolt version response: {negotiated:02x?}"
        ));
    }

    // Bolt 5.3+ HELLO: struct(1, tag=0x01) {user_agent, bolt_agent}.
    let mut hello = vec![0xB1, 0x01, 0xA2];
    push_string(&mut hello, "user_agent");
    push_string(&mut hello, "neo4j-python/6.1.0");
    push_string(&mut hello, "bolt_agent");
    hello.push(0xA3);
    push_string(&mut hello, "product");
    push_string(&mut hello, "neo4j-python/6.1.0");
    push_string(&mut hello, "platform");
    push_string(&mut hello, "Linux");
    push_string(&mut hello, "language");
    push_string(&mut hello, "Python");
    let mut wire = Vec::new();
    push_message(&mut wire, &hello);
    stream
        .write_all(&wire)
        .await
        .map_err(|error| error.to_string())?;
    read_frame(&mut stream).await?;

    // LOGON: struct(1, tag=0x6A) {scheme: none}.
    let mut logon = vec![0xB1, 0x6A, 0xA1];
    push_string(&mut logon, "scheme");
    push_string(&mut logon, "none");
    let mut wire = Vec::new();
    push_message(&mut wire, &logon);
    stream
        .write_all(&wire)
        .await
        .map_err(|error| error.to_string())?;
    read_frame(&mut stream).await?;

    // GOODBYE: struct(0, tag=0x02).
    let mut goodbye = Vec::new();
    push_message(&mut goodbye, &[0xB0, 0x02]);
    stream
        .write_all(&goodbye)
        .await
        .map_err(|error| error.to_string())?;
    let _ = stream.shutdown().await;
    Ok(())
}

#[cfg(unix)]
#[test]
fn live_exec_reports_falkordb_over_bolt_engine_after_vendor_goodbye() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    if !require_falkordb_bolt_session(&host) {
        return;
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime
        .block_on(send_vendor_goodbye(&host))
        .expect("vendor GOODBYE handshake");
    drop(runtime);
    let dir = TempDir::new("exec-bolt-falkordb-after-goodbye");
    let uri = format!("bolt://{host}:7689");
    let label = unique_prefix("FkBoltBye_");
    let mut builder = voyager_ogm::builder::QueryBuilder::new();
    builder.match_node(Some("n"), vec![label]);
    builder.return_wildcard();
    let compiled = builder
        .compile(
            voyager_ogm::compile::Dialect::FalkorDb,
            &voyager_ogm::compile::CompileOptions::default(),
        )
        .expect("compile");
    let started = std::time::Instant::now();
    let output = run_in(
        dir.path(),
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &compiled.statement,
        ],
        &[],
    );
    let elapsed = started.elapsed();
    assert!(output.status.success(), "{uri}: {}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("exec json");
    assert_eq!(payload["engine"], "falkordb", "{uri}: {payload}");
    assert_eq!(payload["protocol"], "bolt", "{uri}: {payload}");
    assert!(
        elapsed < std::time::Duration::from_secs(30),
        "unexpectedly slow exec after vendor GOODBYE: {elapsed:?}"
    );
}

#[cfg(unix)]
#[test]
fn live_exec_reports_falkordb_over_bolt_engine() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    if !require_falkordb_bolt_session(&host) {
        return;
    }
    let dir = TempDir::new("exec-bolt-falkordb-label");
    let uri = format!("bolt://{host}:7689");
    let label = unique_prefix("FkBolt_");
    let mut builder = voyager_ogm::builder::QueryBuilder::new();
    builder.match_node(Some("n"), vec![label]);
    builder.return_wildcard();
    let compiled = builder
        .compile(
            voyager_ogm::compile::Dialect::FalkorDb,
            &voyager_ogm::compile::CompileOptions::default(),
        )
        .expect("compile");
    let output = run_in(
        dir.path(),
        &[
            "exec",
            "--uri",
            &uri,
            "--dialect",
            "falkordb",
            "-f",
            "json",
            &compiled.statement,
        ],
        &[],
    );
    assert!(output.status.success(), "{uri}: {}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("exec json");
    assert_eq!(payload["engine"], "falkordb", "{uri}: {payload}");
    assert_eq!(payload["protocol"], "bolt", "{uri}: {payload}");
    assert_eq!(payload["row_count"], 0, "{uri}: {payload}");
}

#[cfg(unix)]
#[test]
fn live_falkordb_migrate_reports_canonical_labels() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    if !port_open(&host, 6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {host}:6379");
        return;
    }
    let dir = TempDir::new("falkordb-migrate-labels");
    let migrations = dir.path().join("migrations");
    fs::create_dir_all(&migrations).expect("create migrations dir");
    let migrations = migrations.to_str().expect("migrations path");
    let uri = format!("redis://{host}:6379");
    for args in [
        vec![
            "migrate",
            "status",
            "--uri",
            uri.as_str(),
            "--dir",
            migrations,
            "-f",
            "json",
        ],
        vec![
            "migrate",
            "plan",
            "--uri",
            uri.as_str(),
            "--dir",
            migrations,
            "-f",
            "json",
        ],
    ] {
        let output = run_in(dir.path(), &args, &[]);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        let text = stdout(&output);
        assert!(!text.contains("falkor_db"), "{args:?}: {text}");
        let payload: Value = serde_json::from_str(&text).expect("migrate json");
        assert_eq!(payload["engine"], "falkordb", "{args:?}: {payload}");
        assert_eq!(payload["protocol"], "redis", "{args:?}: {payload}");
        assert_eq!(payload["engine_target"], "falkordb", "{args:?}: {payload}");
    }
}

#[cfg(unix)]
#[test]
fn live_json_surfaces_share_engine_and_protocol_labels() {
    let host = std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    if !port_open(&host, 7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {host}:7687");
        return;
    }
    let dir = TempDir::new("live-labels");
    let migrations = dir.path().join("migrations");
    fs::create_dir_all(&migrations).expect("create migrations dir");
    let migrations = migrations.to_str().expect("migrations path");
    let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");

    let doctor = run_in(dir.path(), &["doctor", "--uri", &uri, "-f", "json"], &[]);
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    let payload: Value = serde_json::from_str(&stdout(&doctor)).expect("doctor json");
    assert_eq!(payload["engine"], "neo4j", "{payload}");
    assert_eq!(payload["protocol"], "bolt", "{payload}");

    let introspect = run_in(
        dir.path(),
        &["introspect", "--uri", &uri, "-f", "json"],
        &[],
    );
    assert!(introspect.status.success(), "{}", stderr(&introspect));
    let payload: Value = serde_json::from_str(&stdout(&introspect)).expect("introspect json");
    assert_eq!(payload["source"]["engine"], "neo4j", "{payload}");
    assert_eq!(payload["source"]["protocol"], "bolt", "{payload}");

    let exec = run_in(
        dir.path(),
        &["exec", "--uri", &uri, "-f", "json", "RETURN 1 AS x"],
        &[],
    );
    assert!(exec.status.success(), "{}", stderr(&exec));
    let payload: Value = serde_json::from_str(&stdout(&exec)).expect("exec json");
    assert_eq!(payload["engine"], "neo4j", "{payload}");
    assert_eq!(payload["protocol"], "bolt", "{payload}");

    let explain = run_in(
        dir.path(),
        &["explain", "--uri", &uri, "-f", "json", "RETURN 1 AS x"],
        &[],
    );
    assert!(explain.status.success(), "{}", stderr(&explain));
    let payload: Value = serde_json::from_str(&stdout(&explain)).expect("explain json");
    assert_eq!(payload["engine"], "neo4j", "{payload}");
    assert_eq!(payload["protocol"], "bolt", "{payload}");

    let status = run_in(
        dir.path(),
        &[
            "migrate", "status", "--uri", &uri, "--dir", migrations, "-f", "json",
        ],
        &[],
    );
    assert!(status.status.success(), "{}", stderr(&status));
    let payload: Value = serde_json::from_str(&stdout(&status)).expect("status json");
    assert_eq!(payload["engine"], "neo4j", "{payload}");
    assert_eq!(payload["protocol"], "bolt", "{payload}");
    assert_eq!(payload["engine_target"], "neo4j_community", "{payload}");

    let schema = dir.path().join("empty-schema.json");
    fs::write(
        &schema,
        r#"{"schema_version":1,"source":{"kind":"declared"},"confidence":"catalog","nodes":[],"relationships":[],"constraints":[],"indexes":[]}"#,
    )
    .expect("write schema");
    let drift = run_in(
        dir.path(),
        &[
            "migrate",
            "status",
            "--uri",
            &uri,
            "--dir",
            migrations,
            "--schema",
            schema.to_str().expect("schema path"),
            "-f",
            "json",
        ],
        &[],
    );
    assert!(drift.status.success(), "{}", stderr(&drift));
    let payload: Value = serde_json::from_str(&stdout(&drift)).expect("drift json");
    assert_eq!(payload["engine"], "neo4j", "{payload}");
    assert_eq!(
        payload["drift"]["engine_target"], "neo4j_community",
        "{payload}"
    );
    assert_eq!(
        payload["drift"]["diff"]["engine_target"], "neo4j_community",
        "{payload}"
    );
    assert!(payload["drift"].get("engine").is_none(), "{payload}");
    assert!(
        payload["drift"]["diff"].get("engine").is_none(),
        "{payload}"
    );

    let config = run_in(
        dir.path(),
        &["config", "show", "--uri", &uri, "-f", "json"],
        &[],
    );
    assert!(config.status.success(), "{}", stderr(&config));
    let payload: Value = serde_json::from_str(&stdout(&config)).expect("config json");
    assert_eq!(
        payload["engine"],
        Value::Null,
        "config show must not guess a product offline: {payload}"
    );
    assert_eq!(payload["protocol"], "bolt", "{payload}");
}
