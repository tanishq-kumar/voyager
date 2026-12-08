//! Connection-resolution parity across every command that opens a connection.
//!
//! These tests run the compiled CLI offline with an isolated HOME/XDG config and
//! a throwaway project so the same flags must resolve the same target everywhere.

use std::fs;
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "voyager-connection-parity-{name}-{}-{id}",
            std::process::id()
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

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn home_for(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    fs::create_dir_all(&home).expect("create isolated home");
    home
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn run(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut command = Command::new(bin());
    command
        .current_dir(dir)
        .args(args)
        .env("HOME", home_for(dir))
        .env("XDG_CONFIG_HOME", home_for(dir))
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_DIALECT")
        .env_remove("NO_COLOR");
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

fn redis_command(parts: &[&str]) -> std::io::Result<String> {
    let address = (host().as_str(), 6379)
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::other("no Redis address"))?;
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2))?;
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut request = format!("*{}\r\n", parts.len());
    for part in parts {
        request.push_str(&format!("${}\r\n{}\r\n", part.len(), part));
    }
    stream.write_all(request.as_bytes())?;
    let mut buffer = [0_u8; 256];
    let read = stream.read(&mut buffer)?;
    Ok(String::from_utf8_lossy(&buffer[..read]).into_owned())
}

fn redis_exists(key: &str) -> Option<bool> {
    redis_command(&["EXISTS", key])
        .ok()
        .map(|reply| reply.trim() == ":1")
}

fn redis_delete(key: &str) {
    let _ = redis_command(&["DEL", key]);
}

fn json_error_code(output: &Output) -> String {
    let value: Value = serde_json::from_str(&stderr(output)).unwrap_or_else(|_| {
        panic!(
            "expected JSON error on stderr, got: {}\nstdout: {}",
            stderr(output),
            stdout(output)
        )
    });
    value["code"].as_str().unwrap_or_default().to_string()
}

fn config_show(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Value {
    let mut full = vec!["config", "show", "-f", "json"];
    full.extend_from_slice(args);
    let output = run(dir, &full, envs);
    assert!(output.status.success(), "{}", stderr(&output));
    serde_json::from_str(&stdout(&output)).expect("config show JSON")
}

fn write_project(dir: &Path) {
    fs::write(
        dir.join("voyager.toml"),
        r#"[project]
default_profile = "dev"

[defaults]
sample_size = 7

[profiles.dev]
uri = "postgresql://postgres@127.0.0.1:5456/voyager_graph"
database = "profile_db"
graph_name = "profile_graph"
"#,
    )
    .expect("write voyager.toml");
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");
}

#[test]
fn shared_connection_flags_appear_on_every_networked_command() {
    let temp = TempDir::new("help");
    let dir = temp.path();
    write_project(dir);
    let flags = [
        "-p, --profile <PROFILE>",
        "--uri <URI>",
        "--database <NAME>",
        "--graph-name <NAME>",
        "--dialect <DIALECT>",
        "--username <USER>",
        "--password-env <VAR>",
    ];
    for command in [
        vec!["doctor"],
        vec!["introspect"],
        vec!["exec"],
        vec!["explain"],
        vec!["shell"],
        vec!["config", "show"],
        vec!["migrate", "status"],
        vec!["migrate", "plan"],
        vec!["migrate", "apply"],
        vec!["migrate", "downgrade"],
        vec!["migrate", "validate"],
        vec!["migrate", "drift"],
        vec!["migrate", "unlock"],
        vec!["migrate", "progress", "clear"],
    ] {
        let mut args = command.clone();
        args.push("--help");
        let output = run(dir, &args, &[]);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        let help = stdout(&output);
        for flag in flags {
            assert!(help.contains(flag), "{args:?} is missing {flag}:\n{help}");
        }
    }

    // Lint is deliberately offline: profile and dialect only.
    let lint = run(dir, &["migrate", "lint", "--help"], &[]);
    assert!(lint.status.success(), "{}", stderr(&lint));
    let help = stdout(&lint);
    assert!(help.contains("-p, --profile <PROFILE>"), "{help}");
    assert!(help.contains("--dialect <DIALECT>"), "{help}");
    assert!(!help.contains("--uri <URI>"), "{help}");
}

#[test]
fn default_profile_resolves_the_same_target_from_config_show_and_every_command() {
    let temp = TempDir::new("default-profile");
    let dir = temp.path();
    write_project(dir);

    let shown = config_show(dir, &[], &[]);
    assert_eq!(shown["active_profile"], "dev");
    assert_eq!(
        shown["effective"]["uri"],
        "postgresql://postgres@127.0.0.1:5456/voyager_graph"
    );
    assert_eq!(shown["effective"]["database"], "profile_db");
    assert_eq!(shown["effective"]["graph_name"], "profile_graph");
    // A PostgreSQL URI without an explicit dialect is inferred as SQL/PGQ.
    assert_eq!(shown["effective"]["dialect"], "sql_pgq");

    let uri = "postgresql://postgres@127.0.0.1:1/voyager_graph";
    for args in [
        vec!["doctor", "--uri", uri, "-f", "json"],
        vec!["introspect", "--uri", uri, "-f", "json"],
        vec!["exec", "--uri", uri, "RETURN 1", "-f", "json"],
        vec!["explain", "--uri", uri, "RETURN 1", "-f", "json"],
        vec!["migrate", "status", "--uri", uri, "-f", "json"],
    ] {
        let output = run(dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{args:?} must accept the shared flags and fail only at connect: {}",
            stderr(&output)
        );
        let message = stderr(&output);
        assert!(
            message.contains("CONNECTION_FAILED") || message.contains("TIMEOUT"),
            "{args:?}: {message}"
        );
    }
}

#[test]
fn flag_precedence_beats_env_file_and_profile_defaults_everywhere() {
    let temp = TempDir::new("precedence");
    let dir = temp.path();
    write_project(dir);
    fs::write(
        dir.join("profile.env"),
        "VOYAGER_URI=postgresql://env-user@127.0.0.1:5455/env_db\nVOYAGER_DIALECT=age\n",
    )
    .expect("write env file");

    let env = [("--env-file", "profile.env")];
    let shown = config_show(dir, &["--env-file", env[0].1], &[]);
    assert_eq!(shown["active_profile"], "dev");
    assert_eq!(
        shown["effective"]["uri"],
        "postgresql://env-user@127.0.0.1:5455/env_db"
    );
    assert_eq!(shown["effective"]["dialect"], "age");

    let flag_uri = "postgresql://flag-user@127.0.0.1:5456/flag_db";
    let shown = config_show(
        dir,
        &[
            "--env-file",
            env[0].1,
            "--uri",
            flag_uri,
            "--database",
            "flag_db",
            "--graph-name",
            "flag_graph",
            "--dialect",
            "sql_pgq",
        ],
        &[],
    );
    assert_eq!(shown["effective"]["uri"], flag_uri);
    assert_eq!(shown["effective"]["database"], "flag_db");
    assert_eq!(shown["effective"]["graph_name"], "flag_graph");
    assert_eq!(shown["effective"]["dialect"], "sql_pgq");

    // Process environment beats the env file but not an explicit flag.
    let shown = config_show(
        dir,
        &["--env-file", env[0].1],
        &[("VOYAGER_DIALECT", "falkordb")],
    );
    assert_eq!(shown["effective"]["dialect"], "falkordb");
    let shown = config_show(
        dir,
        &["--env-file", env[0].1, "--dialect", "cypher"],
        &[("VOYAGER_DIALECT", "falkordb")],
    );
    assert_eq!(shown["effective"]["dialect"], "cypher");
}

#[test]
fn explicit_cypher_default_keeps_config_show_exec_and_explain_in_agreement() {
    let temp = TempDir::new("explicit-cypher-default");
    let dir = temp.path();
    fs::write(
        dir.join("voyager.toml"),
        "[defaults]\ndialect = \"cypher\"\n",
    )
    .expect("write voyager.toml");
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");

    let uri = "postgresql://postgres@127.0.0.1:1/voyager_graph";
    let shown = config_show(dir, &["--uri", uri], &[]);
    assert_eq!(shown["defaults"]["dialect"], "cypher");
    assert_eq!(shown["effective"]["dialect"], "cypher");

    // This spec compiles on cypher and is rejected by SQL/PGQ. Reaching the
    // connection attempt proves exec and explain used the same cypher dialect
    // that config show reports.
    let spec = repo_root()
        .join("spec/vectors/valid/match-edge-hop-bounds.json")
        .to_string_lossy()
        .into_owned();
    for command in ["exec", "explain"] {
        let output = run(
            dir,
            &[command, "--uri", uri, "--spec", &spec, "-f", "json"],
            &[],
        );
        assert_eq!(
            output.status.code(),
            Some(3),
            "{command} must compile as cypher and fail only at connect: {}",
            stderr(&output)
        );
        let message = stderr(&output);
        assert!(
            message.contains("CONNECTION_FAILED") || message.contains("TIMEOUT"),
            "{command}: {message}"
        );
    }
}

#[test]
fn guardrails_apply_when_a_profile_is_resolved_by_any_command() {
    let temp = TempDir::new("guardrails");
    let dir = temp.path();
    fs::write(
        dir.join("voyager.toml"),
        r#"[profiles.guarded]
uri = "bolt://127.0.0.1:1"
read_only = true
protected = true
"#,
    )
    .expect("write guarded profile");

    for args in [
        vec![
            "exec",
            "-p",
            "guarded",
            "--uri",
            "bolt://127.0.0.1:1",
            "CREATE (n:ZzFix540Written)",
        ],
        vec![
            "explain",
            "-p",
            "guarded",
            "--uri",
            "bolt://127.0.0.1:1",
            "--analyze",
            "CREATE (n:ZzFix540Written)",
        ],
    ] {
        let output = run(dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{args:?}: {}",
            stderr(&output)
        );
        let message = stderr(&output);
        assert!(
            message.contains("READ_ONLY_VIOLATION")
                || message.contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{args:?}: {message}"
        );
        assert!(
            !message.contains("CONNECTION_FAILED"),
            "the guardrail must run before connecting: {args:?}: {message}"
        );
    }
}

#[test]
fn migrate_accepts_migrations_dir_and_the_visible_dir_alias() {
    let temp = TempDir::new("migrations-dir");
    let dir = temp.path();
    write_project(dir);
    for flag in ["--migrations-dir", "--dir"] {
        let output = run(
            dir,
            &["migrate", "lint", flag, "migrations", "-f", "json"],
            &[],
        );
        assert!(
            output.status.code().is_some_and(|code| code != 2),
            "{flag}: {}",
            stderr(&output)
        );
    }
}

#[test]
fn uri_path_database_and_graph_parameter_are_reported_consistently() {
    let temp = TempDir::new("uri-target");
    let dir = temp.path();
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");

    let neo = "bolt://neo4j@127.0.0.1:7687/neo4j";
    let shown = config_show(dir, &["--uri", neo], &[]);
    assert_eq!(shown["effective"]["database"], "neo4j");
    assert_eq!(shown["effective"]["graph_name"], Value::Null);

    let pg = "postgresql://postgres@127.0.0.1:5456/voyager_graph?graph=social";
    let shown = config_show(dir, &["--uri", pg], &[]);
    assert_eq!(shown["effective"]["database"], "voyager_graph");
    assert_eq!(shown["effective"]["graph_name"], "social");
    assert_eq!(shown["effective"]["dialect"], "sql_pgq");

    if is_reachable(7687) {
        let doctor = run(
            dir,
            &[
                "doctor",
                "--uri",
                neo,
                "--password-env",
                "NEO4J_PASSWORD",
                "-f",
                "json",
            ],
            &[("NEO4J_PASSWORD", "voyagerpass123")],
        );
        assert!(doctor.status.success(), "{}", stderr(&doctor));
        let value: Value = serde_json::from_str(&stdout(&doctor)).expect("doctor JSON");
        assert_eq!(value["database"], "neo4j");
        assert_eq!(value["graph_name"], Value::Null);

        let exec = run(
            dir,
            &[
                "exec",
                "--uri",
                neo,
                "--password-env",
                "NEO4J_PASSWORD",
                "RETURN 1 AS x",
                "-f",
                "json",
            ],
            &[("NEO4J_PASSWORD", "voyagerpass123")],
        );
        assert!(exec.status.success(), "{}", stderr(&exec));
    }

    if is_reachable(5456) {
        let doctor = run(
            dir,
            &[
                "doctor",
                "--uri",
                pg,
                "--password-env",
                "PGPASSWORD",
                "-f",
                "json",
            ],
            &[("PGPASSWORD", "voyagerpass123")],
        );
        assert!(doctor.status.success(), "{}", stderr(&doctor));
        let value: Value = serde_json::from_str(&stdout(&doctor)).expect("doctor JSON");
        assert_eq!(value["database"], "voyager_graph");
        assert_eq!(value["graph_name"], "social");
        assert_eq!(value["dialect"], "sql_pgq");

        let exec = run(
            dir,
            &[
                "exec",
                "--uri",
                pg,
                "--password-env",
                "PGPASSWORD",
                "SELECT 1 AS x",
                "-f",
                "json",
            ],
            &[("PGPASSWORD", "voyagerpass123")],
        );
        assert!(exec.status.success(), "{}", stderr(&exec));
    }
}

#[test]
fn redis_database_and_graph_name_select_the_same_graph() {
    if !is_reachable(6379) {
        eprintln!("[SKIP] Live FalkorDB is not reachable on {}:6379", host());
        return;
    }
    let temp = TempDir::new("redis-graph");
    let dir = temp.path();
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");
    let key = format!("zz_fix541b_parity_{}", std::process::id());
    redis_delete(&key);
    let uri = format!("redis://{}:6379", host());

    let by_database = config_show(dir, &["--uri", &uri, "--database", &key], &[]);
    assert_eq!(by_database["effective"]["database"], key);
    assert_eq!(by_database["effective"]["graph_name"], key);
    assert!(
        by_database["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("--graph-name")))),
        "{by_database}"
    );
    let by_graph = config_show(dir, &["--uri", &uri, "--graph-name", &key], &[]);
    assert_eq!(by_graph["effective"]["database"], key);
    assert_eq!(by_graph["effective"]["graph_name"], key);

    let doctor = run(
        dir,
        &["doctor", "--uri", &uri, "--database", &key, "-f", "json"],
        &[],
    );
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    let value: Value = serde_json::from_str(&stdout(&doctor)).expect("doctor JSON");
    assert_eq!(value["database"], key);
    assert_eq!(value["graph_name"], key);
    assert!(
        redis_exists(&key) == Some(false),
        "doctor must not create the graph key"
    );

    let exec = run(
        dir,
        &[
            "exec",
            "--uri",
            &uri,
            "--graph-name",
            &key,
            "RETURN 1 AS x",
            "-f",
            "json",
        ],
        &[],
    );
    assert!(exec.status.success(), "{}", stderr(&exec));
    assert!(
        redis_exists(&key) == Some(true),
        "exec must select the graph named by --graph-name"
    );
    redis_delete(&key);
}

#[test]
fn invalid_uris_and_dialects_fail_the_same_way_everywhere() {
    let temp = TempDir::new("invalid-target");
    let dir = temp.path();
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");

    for uri in ["", "nosuch://host", "bolt://u@127.0.0.1:badport/db"] {
        let mut codes = Vec::new();
        for args in [
            vec!["config", "show", "--uri", uri, "-f", "json"],
            vec!["doctor", "--uri", uri, "-f", "json"],
            vec!["exec", "--uri", uri, "RETURN 1", "-f", "json"],
        ] {
            let output = run(dir, &args, &[]);
            assert_eq!(
                output.status.code(),
                Some(2),
                "{args:?}: {}",
                stderr(&output)
            );
            codes.push(json_error_code(&output));
        }
        assert!(
            codes.iter().all(|code| code == "INVALID_URI"),
            "{uri:?}: {codes:?}"
        );
    }

    let uri = "bolt://127.0.0.1:1";
    for args in [
        vec![
            "config",
            "show",
            "--uri",
            uri,
            "--dialect",
            "bogus",
            "-f",
            "json",
        ],
        vec!["doctor", "--uri", uri, "--dialect", "bogus", "-f", "json"],
        vec![
            "exec",
            "--uri",
            uri,
            "--dialect",
            "bogus",
            "RETURN 1",
            "-f",
            "json",
        ],
    ] {
        let output = run(dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(json_error_code(&output), "INVALID_INPUT", "{args:?}");
    }
}

#[test]
fn whitespace_connection_values_count_as_unset() {
    let temp = TempDir::new("whitespace");
    let dir = temp.path();
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");
    let uri = "postgresql://postgres@127.0.0.1:1/voyager_graph";
    let shown = config_show(
        dir,
        &[
            "--uri",
            uri,
            "--database",
            " ",
            "--graph-name",
            "  ",
            "--dialect",
            "   ",
        ],
        &[],
    );
    assert_eq!(shown["effective"]["database"], "voyager_graph");
    assert_eq!(shown["effective"]["graph_name"], Value::Null);
    assert_eq!(shown["effective"]["dialect"], "sql_pgq");

    for args in [
        vec![
            "doctor",
            "--uri",
            uri,
            "--database",
            " ",
            "--graph-name",
            "  ",
            "--dialect",
            " ",
            "-f",
            "json",
        ],
        vec![
            "exec",
            "--uri",
            uri,
            "--database",
            " ",
            "--graph-name",
            "  ",
            "--dialect",
            " ",
            "RETURN 1",
            "-f",
            "json",
        ],
    ] {
        let output = run(dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{args:?}: {}",
            stderr(&output)
        );
        let code = json_error_code(&output);
        assert!(
            code == "CONNECTION_FAILED" || code == "TIMEOUT",
            "{args:?}: {code} {}",
            stderr(&output)
        );
    }
}

#[test]
fn doctor_build_only_names_its_skip_reason_and_ignored_target_flags() {
    let temp = TempDir::new("build-only");
    let dir = temp.path();
    write_project(dir);
    let output = run(dir, &["doctor", "--build-only"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("connection check: skipped by --build-only"),
        "{}",
        stdout(&output)
    );
    assert!(!stdout(&output).contains("no target configured"));

    let output = run(
        dir,
        &[
            "doctor",
            "--build-only",
            "--uri",
            "bolt://127.0.0.1:1",
            "-p",
            "dev",
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let message = stderr(&output);
    assert!(message.contains("--uri"), "{message}");
    assert!(message.contains("ignored by --build-only"), "{message}");
}

#[test]
fn doctor_degrades_on_a_broken_project_config_without_an_explicit_target() {
    let temp = TempDir::new("broken-config");
    let dir = temp.path();
    fs::write(dir.join("voyager.toml"), "this is = not [valid toml\n")
        .expect("write broken config");
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");

    let output = run(dir, &["doctor"], &[]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stdout(&output).contains("voyager:"), "{}", stdout(&output));
    assert!(
        stdout(&output).contains("skipped because project configuration failed to load"),
        "{}",
        stdout(&output)
    );
    assert!(
        stderr(&output).contains("CONFIG_ERROR"),
        "{}",
        stderr(&output)
    );

    for args in [
        vec!["doctor", "--uri", "bolt://127.0.0.1:1", "-f", "json"],
        vec!["doctor", "-p", "dev", "-f", "json"],
    ] {
        let output = run(dir, &args, &[]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{args:?}: {}",
            stderr(&output)
        );
        assert_eq!(json_error_code(&output), "CONFIG_ERROR", "{args:?}");
    }
}

#[test]
fn whitespace_profile_and_config_values_count_as_unset() {
    let temp = TempDir::new("whitespace-config");
    let dir = temp.path();
    fs::write(
        dir.join("voyager.toml"),
        "[defaults]\ndialect = \"  \"\n\n[profiles.pg]\nuri = \"postgresql://postgres@127.0.0.1:1/voyager_graph\"\ndialect = \" \"\ndatabase = \"  \"\ngraph_name = \" \"\n",
    )
    .expect("write voyager.toml");
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");
    let shown = config_show(dir, &["-p", "pg"], &[("VOYAGER_DIALECT", "   ")]);
    assert_eq!(shown["defaults"]["dialect"], "cypher");
    assert_eq!(shown["effective"]["database"], "voyager_graph");
    assert_eq!(shown["effective"]["graph_name"], Value::Null);
    assert_eq!(shown["effective"]["dialect"], "sql_pgq");
}

#[test]
fn live_redis_read_only_commands_do_not_create_graph_keys() {
    if !is_reachable(6379) {
        eprintln!("[SKIP] Live FalkorDB is not reachable on {}:6379", host());
        return;
    }
    let temp = TempDir::new("redis-read-only");
    let dir = temp.path();
    fs::create_dir_all(dir.join("migrations")).expect("create migrations dir");
    let uri = format!("redis://{}:6379", host());
    let doctor_key = format!("zz_fix541b_ro_doctor_{}", std::process::id());
    let status_key = format!("zz_fix541b_ro_status_{}", std::process::id());
    let introspect_key = format!("zz_fix541b_ro_introspect_{}", std::process::id());
    for key in [&doctor_key, &status_key, &introspect_key] {
        redis_delete(key);
    }

    let doctor = run(
        dir,
        &[
            "doctor",
            "--uri",
            &uri,
            "--graph-name",
            &doctor_key,
            "-f",
            "json",
        ],
        &[],
    );
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    assert_eq!(
        redis_exists(&doctor_key),
        Some(false),
        "doctor created a key"
    );

    let status = run(
        dir,
        &[
            "migrate",
            "status",
            "--uri",
            &uri,
            "--graph-name",
            &status_key,
            "--migrations-dir",
            "migrations",
            "-f",
            "json",
        ],
        &[],
    );
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(
        redis_exists(&status_key),
        Some(false),
        "status created a key"
    );

    let mig_status_database = run(
        dir,
        &[
            "migrate",
            "status",
            "--uri",
            &uri,
            "--database",
            &format!("{status_key}_db"),
            "--migrations-dir",
            "migrations",
            "-f",
            "json",
        ],
        &[],
    );
    assert!(
        mig_status_database.status.success(),
        "{}",
        stderr(&mig_status_database)
    );
    assert_eq!(
        redis_exists(&format!("{status_key}_db")),
        Some(false),
        "status created a --database fallback key"
    );
    redis_delete(&format!("{status_key}_db"));

    let introspect = run(
        dir,
        &[
            "introspect",
            "--uri",
            &uri,
            "--graph-name",
            &introspect_key,
            "-f",
            "json",
        ],
        &[],
    );
    assert!(
        !introspect.status.success(),
        "missing graph should report an error"
    );
    assert_eq!(
        redis_exists(&introspect_key),
        Some(false),
        "introspect created a key"
    );

    let shown = config_show(dir, &["--uri", &uri, "--graph-name", &doctor_key], &[]);
    assert_eq!(shown["effective"]["graph_name"], doctor_key);
    assert_eq!(
        redis_exists(&doctor_key),
        Some(false),
        "config show created a key"
    );

    for key in [&doctor_key, &status_key, &introspect_key] {
        redis_delete(key);
    }
}
