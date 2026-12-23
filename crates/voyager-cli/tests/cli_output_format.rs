//! Offline integration tests for CLI output format selection, graph-name
//! trimming and the configured default row limit.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;
use voyager_drivers::BoltStubServer;

struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "voyager-cli-output-{name}-{}-{id}",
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

fn home(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    fs::create_dir_all(&home).expect("create home");
    home
}

fn cmd(cwd: &Path, tmp: &Path, args: &[&str]) -> Command {
    let home = home(tmp);
    let mut command = Command::new(bin());
    command
        .current_dir(cwd)
        .args(args)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", &home)
        .env("XDG_DATA_HOME", &home)
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .env_remove("VOYAGER_OPTIMIZE")
        .env_remove("NO_COLOR");
    command
}

fn run(cwd: &Path, tmp: &Path, args: &[&str]) -> Output {
    cmd(cwd, tmp, args).output().expect("run voyager")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

struct StubRuntime {
    stub: BoltStubServer,
    _runtime: tokio::runtime::Runtime,
}

impl StubRuntime {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build stub runtime");
        let stub = runtime
            .block_on(BoltStubServer::start())
            .expect("start Bolt stub server");
        Self {
            stub,
            _runtime: runtime,
        }
    }

    fn uri(&self) -> String {
        format!("bolt://neo4j:test@{}", self.stub.addr())
    }
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn write_current_text(config_dir: &Path) {
    fs::write(
        config_dir.join("voyager.toml"),
        "[ui]\nformat = \"text\"\ncolor = false\n",
    )
    .unwrap();
}

#[test]
fn config_show_dir_uses_the_target_project_output_format() {
    let tmp = TempDir::new("config-dir-format");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    fs::write(
        current.join("voyager.toml"),
        "[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();
    write_current_text(&target);

    // Current directory says JSON, target says text: target wins.
    let to_text = run(
        &current,
        tmp.path(),
        &["config", "show", "--dir", target.to_str().unwrap()],
    );
    assert!(to_text.status.success(), "{}", stderr(&to_text));
    let text = stdout(&to_text);
    assert!(
        text.contains("project root:"),
        "config show --dir used the current directory format instead of the target's text format: {text}"
    );
    assert!(
        serde_json::from_str::<Value>(&text).is_err(),
        "text output looked like JSON: {text}"
    );

    // Now the target says JSON while the current directory says text.
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();
    let to_json = run(
        &current,
        tmp.path(),
        &["config", "show", "--dir", target.to_str().unwrap()],
    );
    assert!(to_json.status.success(), "{}", stderr(&to_json));
    let payload: Value = serde_json::from_str(&stdout(&to_json)).unwrap_or_else(|error| {
        panic!(
            "config show --dir ignored the target project's JSON format: {error}\nstdout: {}",
            stdout(&to_json)
        )
    });
    assert!(payload.get("project").is_some(), "{payload}");
}

#[test]
fn config_show_dir_target_with_outside_migrations_path_uses_target_format() {
    let tmp = TempDir::new("config-outside-migrations");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[migrations]\ndirectory = \"../outside\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let output = run(
        &current,
        tmp.path(),
        &["config", "show", "--dir", target.to_str().unwrap()],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "config show --dir ignored an out-of-root target's JSON format: {error}\nstdout: {}",
            stdout(&output)
        )
    });
    assert!(payload.get("migrations").is_some(), "{payload}");
}

#[test]
fn config_show_dir_target_with_confirmed_password_env_uses_target_format() {
    let tmp = TempDir::new("config-password-env");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[profiles.custom]\nuri = \"bolt://127.0.0.1:7687\"\npassword_env = \"ZZ_CUSTOM_PASSWORD\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let output = run(
        &current,
        tmp.path(),
        &[
            "config",
            "show",
            "--dir",
            target.to_str().unwrap(),
            "--password-env",
            "ZZ_CUSTOM_PASSWORD",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "config show --dir ignored a custom password_env target's JSON format: {error}\nstdout: {}",
            stdout(&output)
        )
    });
    assert!(payload.get("project").is_some(), "{payload}");
}

#[test]
fn trust_dir_uses_the_target_project_output_format() {
    let tmp = TempDir::new("trust-dir-format");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[project]\nschema_command = \"true\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let output = run(
        &current,
        tmp.path(),
        &[
            "trust",
            "--dir",
            target.to_str().unwrap(),
            "--yes",
            "--format",
            "json",
        ],
    );
    // The explicit --format above only proves the flag path; run without it for the
    // target-project default path.
    assert!(output.status.success(), "{}", stderr(&output));
    let _: Value = serde_json::from_str(&stdout(&output)).expect("explicit JSON trust output");

    let target_two = tmp.path().join("target-two");
    fs::create_dir_all(&target_two).unwrap();
    fs::write(
        target_two.join("voyager.toml"),
        "[project]\nschema_command = \"true\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();
    let implicit = run(
        &current,
        tmp.path(),
        &["trust", "--dir", target_two.to_str().unwrap(), "--yes"],
    );
    assert!(implicit.status.success(), "{}", stderr(&implicit));
    let payload: Value = serde_json::from_str(&stdout(&implicit)).unwrap_or_else(|error| {
        panic!(
            "trust --dir ignored the target project's JSON format: {error}\nstdout: {}",
            stdout(&implicit)
        )
    });
    assert_eq!(payload["trusted"], true, "{payload}");
}

#[test]
fn trust_dir_target_with_untrusted_committed_password_env_uses_target_format() {
    let tmp = TempDir::new("trust-password-env");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[project]\nschema_command = \"true\"\n\n[profiles.custom]\nuri = \"bolt://127.0.0.1:7687\"\npassword_env = \"ZZ_CUSTOM_PASSWORD\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let output = run(
        &current,
        tmp.path(),
        &["trust", "--dir", target.to_str().unwrap(), "--yes"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "trust --dir ignored a custom password_env target's JSON format: {error}\nstdout: {}",
            stdout(&output)
        )
    });
    assert_eq!(payload["trusted"], true, "{payload}");
    assert_eq!(
        payload["password_env"],
        serde_json::json!(["ZZ_CUSTOM_PASSWORD"]),
        "{payload}"
    );
}

#[test]
fn trust_dir_target_with_outside_migrations_path_uses_target_format() {
    let tmp = TempDir::new("trust-outside-migrations");
    let current = tmp.path().join("current");
    let target = tmp.path().join("target");
    fs::create_dir_all(&current).unwrap();
    fs::create_dir_all(&target).unwrap();
    write_current_text(&current);
    fs::write(
        target.join("voyager.toml"),
        "[project]\nschema_command = \"true\"\n\n[migrations]\ndirectory = \"../outside\"\n\n[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let output = run(
        &current,
        tmp.path(),
        &["trust", "--dir", target.to_str().unwrap(), "--yes"],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).unwrap_or_else(|error| {
        panic!(
            "trust --dir ignored an out-of-root target's JSON format: {error}\nstdout: {}",
            stdout(&output)
        )
    });
    assert_eq!(payload["trusted"], true, "{payload}");
}

#[test]
fn shell_startup_failure_follows_project_format_unless_format_flag_is_given() {
    let tmp = TempDir::new("shell-startup-format");
    let project = tmp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(
        project.join("voyager.toml"),
        "[ui]\nformat = \"json\"\ncolor = false\n",
    )
    .unwrap();

    let implicit = run(
        &project,
        tmp.path(),
        &["shell", "--uri", "bolt://127.0.0.1:1"],
    );
    assert_eq!(implicit.status.code(), Some(2), "{}", stderr(&implicit));
    let payload: Value = serde_json::from_str(stderr(&implicit).trim()).unwrap_or_else(|error| {
        panic!(
            "shell startup failure did not follow the project's JSON format: {error}\nstderr: {}",
            stderr(&implicit)
        )
    });
    assert_eq!(payload["code"], "INVALID_INPUT", "{payload}");
    assert_eq!(payload["context"]["command"], "shell", "{payload}");

    let explicit_text = run(
        &project,
        tmp.path(),
        &["shell", "--uri", "bolt://127.0.0.1:1", "-f", "table"],
    );
    assert_eq!(
        explicit_text.status.code(),
        Some(2),
        "{}",
        stderr(&explicit_text)
    );
    let text = stderr(&explicit_text);
    assert!(
        !text.trim_start().starts_with('{'),
        "-f table did not override the project's JSON startup failure format: {text}"
    );
    assert!(text.contains("INVALID_INPUT"), "{text}");
}

#[test]
fn compile_graph_name_is_trimmed_and_empty_counts_as_unset() {
    let tmp = TempDir::new("compile-graph-name");
    let spec = repo_root().join("spec/vectors/valid/basic-match-return.json");

    let trimmed = run(
        tmp.path(),
        tmp.path(),
        &[
            "compile",
            spec.to_str().unwrap(),
            "--dialect",
            "age",
            "--graph-name",
            "  zz_output_trimmed_graph  ",
        ],
    );
    assert!(trimmed.status.success(), "{}", stderr(&trimmed));
    assert!(
        stdout(&trimmed).contains("cypher('zz_output_trimmed_graph',"),
        "graph name was not trimmed: {}",
        stdout(&trimmed)
    );

    for blank in ["", "   "] {
        let unset = run(
            tmp.path(),
            tmp.path(),
            &[
                "compile",
                spec.to_str().unwrap(),
                "--dialect",
                "age",
                "--graph-name",
                blank,
            ],
        );
        assert!(
            unset.status.success(),
            "blank --graph-name {blank:?} was not treated as unset: {}",
            stderr(&unset)
        );
        assert!(
            stdout(&unset).contains("cypher('age_graph',"),
            "blank --graph-name {blank:?} did not use the default graph: {}",
            stdout(&unset)
        );
    }

    let configured = tmp.path().join("configured");
    fs::create_dir_all(&configured).unwrap();
    fs::write(
        configured.join("voyager.toml"),
        "[project]\ndefault_profile = \"dev\"\n\n[profiles.dev]\ngraph_name = \"zz_configured_output_graph\"\n",
    )
    .unwrap();
    for dialect in ["age", "sql_pgq"] {
        for blank in ["", "  "] {
            let output = run(
                &configured,
                tmp.path(),
                &[
                    "compile",
                    spec.to_str().unwrap(),
                    "--dialect",
                    dialect,
                    "--graph-name",
                    blank,
                ],
            );
            assert!(
                output.status.success(),
                "{dialect} blank --graph-name {blank:?} failed: {}",
                stderr(&output)
            );
            assert!(
                stdout(&output).contains("zz_configured_output_graph"),
                "{dialect} blank --graph-name {blank:?} did not fall back to the configured graph: {}",
                stdout(&output)
            );
        }
    }
}

#[test]
fn exec_default_limit_zero_means_no_cap() {
    let runtime = StubRuntime::start();
    let tmp = TempDir::new("limit-zero");
    let project = tmp.path().join("project");
    fs::create_dir_all(&project).unwrap();
    fs::write(project.join("voyager.toml"), "[defaults]\nlimit = 0\n").unwrap();

    let output = run(
        &project,
        tmp.path(),
        &[
            "exec",
            "--uri",
            &runtime.uri(),
            "--format",
            "json",
            "RETURN 1 AS n",
        ],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("exec JSON");
    assert_eq!(payload["row_count"], 2, "{payload}");
    assert_eq!(payload["truncated"], false, "{payload}");
    assert_eq!(
        payload["rows"].as_array().map(Vec::len),
        Some(2),
        "{payload}"
    );
}
