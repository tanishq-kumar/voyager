//! Offline CLI integration tests for project configuration, `init`, `config show`, `trust`,
//! `--env-file`, and profile/migration wiring (#492).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

struct TempDir(PathBuf);

impl TempDir {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn tempdir() -> std::io::Result<TempDir> {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("voyager-cfg-cli-test-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn base_cmd(cwd: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin());
    cmd.current_dir(cwd);
    cmd.env("HOME", home);
    cmd.env_remove("XDG_CONFIG_HOME");
    cmd.env_remove("VOYAGER_PROFILE");
    cmd.env_remove("VOYAGER_URI");
    cmd.env_remove("VOYAGER_DIALECT");
    cmd.env_remove("VOYAGER_OPTIMIZE");
    cmd.env_remove("NO_COLOR");
    cmd
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn init_generates_valid_voyager_toml_and_pyproject_without_plaintext_secrets() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let proj_a = tmp.path().join("app_a");
    let proj_b = tmp.path().join("app_b");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    let out = base_cmd(&proj_a, &home)
        .args(["init", "--format", "json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let created: Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(created["pyproject"], Value::Bool(false));

    let toml_text = fs::read_to_string(proj_a.join("voyager.toml")).unwrap();
    assert!(toml_text.contains("[project]"));
    // The default `--dir .` names the project after the current directory.
    assert!(toml_text.contains("name = \"app_a\""), "{toml_text}");
    assert!(toml_text.contains("[migrations]"));
    assert!(toml_text.contains("[defaults]"));
    assert!(toml_text.contains("limit = 100"));
    assert!(toml_text.contains("[ui]"));
    assert!(toml_text.contains("[codegen]"));
    assert!(toml_text.contains("[profiles.local]"));
    assert!(toml_text.contains("password_env = \"VOYAGER_PASSWORD\""));
    assert!(!toml_text.contains("\npassword ="));

    // Existing voyager.toml refuses overwrite without --force.
    let second = base_cmd(&proj_a, &home).args(["init"]).output().unwrap();
    assert!(!second.status.success());

    // `config show -f json` parses the generated config cleanly.
    let show = base_cmd(&proj_a, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", stderr(&show));
    let shown: Value = serde_json::from_str(&stdout(&show)).unwrap();
    assert_eq!(shown["defaults"]["limit"], 100);
    assert_eq!(shown["active_profile"], "local");

    // `--pyproject` writes [tool.voyager.*] into pyproject.toml.
    let out_py = base_cmd(&proj_b, &home)
        .args(["init", "--pyproject", "--dialect", "falkordb"])
        .output()
        .unwrap();
    assert!(out_py.status.success(), "{}", stderr(&out_py));
    let py_text = fs::read_to_string(proj_b.join("pyproject.toml")).unwrap();
    assert!(py_text.contains("[tool.voyager.defaults]"));
    assert!(py_text.contains("dialect = \"falkordb\""));
    assert!(py_text.contains("name = \"app_b\""), "{py_text}");
}

#[test]
fn trust_requires_yes_when_non_interactive() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(repo.join("gen.sh"), "echo '{}'\n").unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[project]\nschema_command = \"sh gen.sh\"\n",
    )
    .unwrap();

    let blocked = base_cmd(&repo, &home)
        .args(["trust", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(blocked.status.code(), Some(2), "{}", stderr(&blocked));
    let error: Value = serde_json::from_str(&stderr(&blocked)).unwrap();
    assert_eq!(error["code"], "NON_INTERACTIVE_PROMPT");
    assert!(
        error["message"].as_str().unwrap_or("").contains("--yes"),
        "{error}"
    );
    assert!(
        !home.join(".config/voyager/trusted.toml").exists(),
        "a declined prompt must not write the trust store"
    );

    let confirmed = base_cmd(&repo, &home)
        .args(["trust", "--yes", "--format", "json"])
        .output()
        .unwrap();
    assert!(confirmed.status.success(), "{}", stderr(&confirmed));
    assert!(home.join(".config/voyager/trusted.toml").is_file());
}

#[cfg(unix)]
#[test]
fn init_force_leaves_a_read_only_config_intact_on_write_failure() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let config = repo.join("voyager.toml");
    fs::write(&config, "original\n").unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o444)).unwrap();

    let output = base_cmd(&repo, &home)
        .args(["init", "--force", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let error: Value = serde_json::from_str(&stderr(&output)).expect("init error JSON");
    assert_eq!(error["code"], "INVALID_PATH", "{error}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "original\n");
    assert!(
        fs::read_dir(&repo).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("voyager-tmp-")),
        "temporary file left behind"
    );

    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
}

#[cfg(unix)]
#[test]
fn trust_refuses_a_read_only_trust_store_with_invalid_path() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(home.join(".config/voyager")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[project]\nschema_command = \"echo ok\"\n",
    )
    .unwrap();
    let trust_store = home.join(".config/voyager/trusted.toml");
    fs::write(&trust_store, "").unwrap();
    fs::set_permissions(&trust_store, fs::Permissions::from_mode(0o444)).unwrap();

    let output = base_cmd(&repo, &home)
        .args(["trust", "--yes", "--format", "json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let error: Value = serde_json::from_str(&stderr(&output)).expect("trust error JSON");
    assert_eq!(error["code"], "INVALID_PATH", "{error}");
    assert_eq!(fs::read_to_string(&trust_store).unwrap(), "");

    fs::set_permissions(&trust_store, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn env_file_inline_comments_are_stripped_from_unquoted_values() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let env_file = repo.join("profile.env");
    fs::write(&env_file, "VOYAGER_DIALECT=cypher # local override\n").unwrap();

    let output = base_cmd(&repo, &home)
        .args([
            "config",
            "show",
            "--env-file",
            env_file.to_str().unwrap(),
            "-f",
            "json",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let shown: Value = serde_json::from_str(&stdout(&output)).unwrap();
    assert_eq!(shown["effective"]["dialect"], "cypher", "{shown}");
}

#[test]
fn config_show_redacts_secrets_and_enforces_precedence() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let sub = repo.join("sub");
    fs::create_dir_all(home.join(".config/voyager")).unwrap();
    fs::create_dir_all(&sub).unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(&repo)
            .output()
            .unwrap()
            .status
            .success()
    );

    fs::write(
        home.join(".config/voyager/config.toml"),
        "[defaults]\nlimit = 300\ndialect = \"age\"\n[profiles.prod]\nuri = \"neo4j://u:user_pw@user-host:7687\"\n",
    )
    .unwrap();

    fs::write(
        repo.join("voyager.toml"),
        "[project]\ndefault_profile = \"prod\"\n[defaults]\nlimit = 200\ndialect = \"falkordb\"\n[profiles.prod]\nuri = \"neo4j://proj-host:7687\"\nusername = \"proj-user\"\nprotected = true\n",
    )
    .unwrap();

    fs::write(
        repo.join(".voyager.local.toml"),
        "[defaults]\nlimit = 45\n[profiles.prod]\nuri = \"neo4j://local-user:local_secret@127.0.0.1:7687?token=tok_local\"\npassword = \"plain_local_secret\"\n",
    )
    .unwrap();

    let show = base_cmd(&sub, &home)
        .args(["config", "show", "--profile", "prod", "-f", "json"])
        .env("VOYAGER_DIALECT", "sql_pgq")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", stderr(&show));
    let raw_out = stdout(&show);
    assert!(!raw_out.contains("local_secret"), "{raw_out}");
    assert!(!raw_out.contains("tok_local"), "{raw_out}");
    assert!(!raw_out.contains("plain_local_secret"), "{raw_out}");
    assert!(!raw_out.contains("tok_secret"), "{raw_out}");
    assert!(!raw_out.contains("user_pw"), "{raw_out}");

    let parsed: Value = serde_json::from_str(&raw_out).unwrap();
    assert_eq!(parsed["defaults"]["limit"], 45);
    assert_eq!(parsed["effective"]["dialect"], "sql_pgq");
    assert_eq!(parsed["ui"]["color"], Value::Bool(false));
    assert_eq!(
        parsed["effective"]["uri"],
        "neo4j://local-user:***@127.0.0.1:7687?token=***"
    );
    assert_eq!(parsed["effective"]["password"], "***");
    assert_eq!(parsed["profiles"]["prod"]["password"], "***");
    assert_eq!(parsed["effective"]["protected"], Value::Bool(true));

    // Text format also keeps secrets redacted.
    let show_text = base_cmd(&sub, &home)
        .args(["config", "show", "-f", "text"])
        .output()
        .unwrap();
    assert!(show_text.status.success(), "{}", stderr(&show_text));
    let text = stdout(&show_text);
    assert!(!text.contains("local_secret"), "{text}");
    assert!(!text.contains("plain_local_secret"), "{text}");
    assert!(text.contains("neo4j://local-user:***@127.0.0.1:7687?token=***"));
}

#[test]
fn both_config_files_conflict_and_plaintext_password_are_rejected() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    // 1. Both voyager.toml and pyproject.toml [tool.voyager] in the same dir -> CONFIG_ERROR
    let both_dir = tmp.path().join("both");
    fs::create_dir_all(&both_dir).unwrap();
    fs::write(both_dir.join("voyager.toml"), "[defaults]\nlimit = 10\n").unwrap();
    fs::write(
        both_dir.join("pyproject.toml"),
        "[tool.voyager.defaults]\nlimit = 20\n",
    )
    .unwrap();

    let both_out = base_cmd(&both_dir, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(!both_out.status.success());
    let both_err: Value = serde_json::from_str(&stderr(&both_out)).unwrap();
    assert_eq!(both_err["code"], "CONFIG_ERROR");

    // 2. Plaintext password in voyager.toml -> CONFIG_ERROR
    let pw_dir = tmp.path().join("plaintext_pw");
    fs::create_dir_all(&pw_dir).unwrap();
    fs::write(
        pw_dir.join("voyager.toml"),
        "[profiles.dev]\nuri = \"bolt://127.0.0.1:7687\"\nusername = \"neo4j\"\npassword = \"secret123\"\n",
    )
    .unwrap();
    let pw_out = base_cmd(&pw_dir, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(!pw_out.status.success());
    let pw_err: Value = serde_json::from_str(&stderr(&pw_out)).unwrap();
    assert_eq!(pw_err["code"], "CONFIG_ERROR");
}

#[test]
fn migrate_respects_migrations_section_profile_guardrails_and_trust_boundary() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let mig_dir = repo.join("db/migrations");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&mig_dir).unwrap();

    let schema_json = serde_json::json!({
        "schema_version": 1,
        "source": {"kind": "declared"},
        "confidence": "catalog",
        "nodes": [],
        "relationships": [],
        "constraints": [],
        "indexes": []
    });
    let schema_path = repo.join("schema_out.json");
    fs::write(&schema_path, schema_json.to_string()).unwrap();

    let rev1 = serde_json::json!({
        "schema_version": 1,
        "id": "0001_user",
        "parent": null,
        "upgrade": [{
            "kind": "create_node",
            "name": "ZzCfg492User",
            "labels": ["ZzCfg492User"],
            "properties": {"uid": {"type": "STRING", "unique": true}}
        }],
        "downgrade": [{
            "kind": "drop_node",
            "name": "ZzCfg492User",
            "labels": ["ZzCfg492User"],
            "properties": {"uid": {"type": "STRING", "unique": true}}
        }]
    });
    fs::write(mig_dir.join("0001_user.json"), rev1.to_string()).unwrap();

    #[cfg(windows)]
    let cmd_str = format!("type \"{}\"", schema_path.display());
    #[cfg(not(windows))]
    let cmd_str = format!("cat '{}'", schema_path.display());
    fs::write(
        repo.join("voyager.toml"),
        format!(
            "[project]\nname = \"migtest\"\nschema_command = {cmd_str:?}\n\n\
             [migrations]\ndirectory = \"db/migrations\"\nsum_file = \"db/custom.sum\"\ndefault_target = \"0001_user\"\n\n\
             [profiles.prod]\ndialect = \"neo4j\"\nprotected = true\nallow_destructive = false\n"
        ),
    )
    .unwrap();

    // `validate --write-sum` uses [migrations] directory and custom sum_file.
    let val_out = base_cmd(&repo, &home)
        .args(["migrate", "validate", "--write-sum", "--format", "json"])
        .output()
        .unwrap();
    assert!(val_out.status.success(), "{}", stderr(&val_out));
    assert!(repo.join("db/custom.sum").is_file());
    assert!(!mig_dir.join("voyager.sum").exists());

    // Profile `protected = true` blocks destructive downgrade plan unless overridden.
    let blocked = base_cmd(&repo, &home)
        .args([
            "migrate",
            "plan",
            "--profile",
            "prod",
            "--direction",
            "downgrade",
            "--from",
            "0001_user",
            "--to",
            "base",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!blocked.status.success());
    let blocked_err: Value = serde_json::from_str(&stderr(&blocked)).unwrap();
    assert_eq!(blocked_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    // CLI `--allow-destructive` (or `--no-protected`) overrides profile.
    let allowed = base_cmd(&repo, &home)
        .args([
            "migrate",
            "plan",
            "--profile",
            "prod",
            "--direction",
            "downgrade",
            "--from",
            "0001_user",
            "--to",
            "base",
            "--allow-destructive",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(allowed.status.success(), "{}", stderr(&allowed));

    // Trust boundary: `voyager migrate drift` refuses untrusted `schema_command`.
    let untrusted = base_cmd(&repo, &home)
        .args([
            "migrate",
            "drift",
            "--uri",
            "duckdb:///local.db",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    assert!(!untrusted.status.success());
    let untrusted_err: Value = serde_json::from_str(&stderr(&untrusted)).unwrap();
    assert_eq!(untrusted_err["code"], "UNTRUSTED_SCHEMA_COMMAND");

    // Passing `--trust-schema-command` allows execution (reaching DuckDB unsupported drift error).
    let with_flag = base_cmd(&repo, &home)
        .args([
            "migrate",
            "drift",
            "--uri",
            "duckdb:///local.db",
            "--trust-schema-command",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let flag_err: Value = serde_json::from_str(&stderr(&with_flag)).unwrap();
    assert_eq!(flag_err["code"], "UNSUPPORTED_FEATURE");

    // Running `voyager trust` persists trust so subsequent runs no longer need `--trust-schema-command`.
    let trust_out = base_cmd(&repo, &home)
        .args(["trust", "--yes", "--format", "json"])
        .output()
        .unwrap();
    assert!(trust_out.status.success(), "{}", stderr(&trust_out));
    let after_trust = base_cmd(&repo, &home)
        .args([
            "migrate",
            "drift",
            "--uri",
            "duckdb:///local.db",
            "--format",
            "json",
        ])
        .output()
        .unwrap();
    let after_err: Value = serde_json::from_str(&stderr(&after_trust)).unwrap();
    assert_eq!(after_err["code"], "UNSUPPORTED_FEATURE");
}

#[test]
fn new_subcommands_share_short_and_long_help_and_hide_internals() {
    let forbidden = [
        "voyager-drivers",
        "voyager_drivers",
        "voyager_ogm",
        "introspect_schema",
    ];
    for args in [
        vec!["init"],
        vec!["config"],
        vec!["config", "show"],
        vec!["trust"],
    ] {
        let mut short_args = args.clone();
        short_args.push("-h");
        let mut long_args = args.clone();
        long_args.push("--help");
        let short = Command::new(bin()).args(&short_args).output().unwrap();
        let long = Command::new(bin()).args(&long_args).output().unwrap();
        assert!(short.status.success(), "{}", stderr(&short));
        assert!(long.status.success(), "{}", stderr(&long));
        let short_text = stdout(&short);
        let long_text = stdout(&long);
        assert_eq!(
            short_text.lines().next(),
            long_text.lines().next(),
            "{args:?}: -h and --help differ"
        );
        for internal in forbidden {
            assert!(!long_text.contains(internal), "{args:?}: leaked {internal}");
        }
    }
}

#[test]
fn voyager_toml_rejects_embedded_uri_credentials() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[profiles.dev]\nuri = \"neo4j://user:secret_pass@127.0.0.1:7687\"\n",
    )
    .unwrap();

    let out = base_cmd(&repo, &home)
        .args(["config", "show", "--format", "json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let err: Value = serde_json::from_str(&stderr(&out)).unwrap();
    assert_eq!(err["code"], "CONFIG_ERROR");
    assert!(!stderr(&out).contains("secret_pass"));
}

#[test]
fn trust_and_list_redact_schema_command_secrets() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[project]\nschema_command = \"python schema.py --token top_secret_tok --password=my_pw\"\n",
    )
    .unwrap();

    let trust_out = base_cmd(&repo, &home)
        .args(["trust", "--yes", "--format", "json"])
        .output()
        .unwrap();
    assert!(trust_out.status.success(), "{}", stderr(&trust_out));
    let tj: Value = serde_json::from_str(&stdout(&trust_out)).unwrap();
    assert!(!stdout(&trust_out).contains("top_secret_tok"));
    assert!(!stdout(&trust_out).contains("my_pw"));
    assert!(tj["command"].as_str().unwrap().contains("***"));

    let list_out = base_cmd(&repo, &home)
        .args(["trust", "--list", "--format", "json"])
        .output()
        .unwrap();
    assert!(list_out.status.success(), "{}", stderr(&list_out));
    assert!(!stdout(&list_out).contains("top_secret_tok"));
    assert!(!stdout(&list_out).contains("my_pw"));
}

#[test]
fn ui_format_and_introspect_profile_wire_through_cli() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[ui]\nformat = \"json\"\ncolor = false\n[profiles.local]\nuri = \"bolt://127.0.0.1:1\"\n",
    )
    .unwrap();

    // `[ui] format = "json"` applies when `-f` is omitted, and `-f text` overrides it.
    let implicit_json = base_cmd(&repo, &home)
        .args(["config", "show"])
        .output()
        .unwrap();
    assert!(implicit_json.status.success(), "{}", stderr(&implicit_json));
    let _: Value = serde_json::from_str(&stdout(&implicit_json)).expect("ui.format json default");

    let explicit_text = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "text"])
        .output()
        .unwrap();
    assert!(explicit_text.status.success(), "{}", stderr(&explicit_text));
    assert!(stdout(&explicit_text).contains("project root:"));

    // `introspect --profile` resolves URI from profile (reaching connection failure exit code 3).
    let intro = base_cmd(&repo, &home)
        .args(["introspect", "--profile", "local"])
        .output()
        .unwrap();
    assert_eq!(intro.status.code(), Some(3), "{}", stderr(&intro));
    let err: Value = serde_json::from_str(&stderr(&intro)).expect("ui.format json on stderr");
    assert_eq!(err["context"]["command"], "introspect");
}

#[test]
fn init_pyproject_force_preserves_other_sections_and_rejects_conflict() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();

    fs::write(
        repo.join("pyproject.toml"),
        "[project]\nname = \"demo\"\n\n[tool.voyager.project]\ndialect = \"neo4j\"\n\n[tool.ruff]\nline-length = 100\n",
    )
    .unwrap();
    let forced = base_cmd(&repo, &home)
        .args(["init", "--pyproject", "--force", "--dialect", "falkordb"])
        .output()
        .unwrap();
    assert!(forced.status.success(), "{}", stderr(&forced));
    let py = fs::read_to_string(repo.join("pyproject.toml")).unwrap();
    assert!(py.contains("[tool.ruff]"));
    assert!(py.contains("line-length = 100"));
    assert!(py.contains("dialect = \"falkordb\""));

    // Symmetric conflict: cannot init voyager.toml when [tool.voyager] already exists.
    let conflict = base_cmd(&repo, &home)
        .args(["init", "--force"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
    assert!(stderr(&conflict).contains("CONFIG_ERROR"));
}

#[test]
fn config_show_text_renders_the_shell_section() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[shell]\nauto_refresh = true\ndatatypes = false\n",
    )
    .unwrap();

    let output = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "text"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(
        text.contains("[shell]\n  auto_refresh = true\n  datatypes = false\n"),
        "config show text omitted [shell] fields: {text}"
    );
}

#[test]
fn config_show_json_uses_the_shared_warning_object_shape() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[profiles.danger]\nallow_destructive = true\n",
    )
    .unwrap();

    let output = base_cmd(&repo, &home)
        .args(["config", "show", "--profile", "danger", "--format", "json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    let payload: Value = serde_json::from_str(&stdout(&output)).expect("config show JSON");
    let warnings = payload["warnings"].as_array().expect("warnings array");
    assert!(!warnings.is_empty(), "{payload}");
    for warning in warnings {
        assert!(warning.is_object(), "warning must be an object: {warning}");
        assert_eq!(warning["severity"], "warning", "{warning}");
        assert!(
            warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("allow_destructive")),
            "{warning}"
        );
    }
}

#[test]
fn outside_committed_migrations_dir_is_rescued_by_dir_and_visible_in_config_show_and_trust() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let outside = tmp.path().join("outside");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(outside.join("shared")).unwrap();
    fs::create_dir_all(repo.join("local_mig")).unwrap();
    fs::write(
        repo.join("voyager.toml"),
        format!(
            "[project]\nschema_command = \"echo '{{}}'\"\n\n[migrations]\ndirectory = '{}'\n",
            outside.join("shared").display()
        ),
    )
    .unwrap();

    // `config show` and `trust` still work so the user can inspect the problem.
    let show = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(show.status.success(), "{}", stderr(&show));
    let show_json: Value = serde_json::from_str(&stdout(&show)).unwrap();
    assert!(
        show_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["message"]
                .as_str()
                .is_some_and(|m| m.contains("resolves outside project root"))),
        "{show_json}"
    );

    let trust = base_cmd(&repo, &home)
        .args(["trust", "--yes", "-f", "json"])
        .output()
        .unwrap();
    assert!(trust.status.success(), "{}", stderr(&trust));

    // `migrate validate --dir local_mig` succeeds without hitting the committed-path error.
    let validate = base_cmd(&repo, &home)
        .args([
            "migrate",
            "validate",
            "--dir",
            "local_mig",
            "--allow-missing-sum",
            "--no-db",
            "-f",
            "json",
        ])
        .output()
        .unwrap();
    assert!(validate.status.success(), "{}", stderr(&validate));
}

#[test]
fn trust_binds_uri_reports_stale_in_config_show_and_matches_help() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();

    // N9: `trust --help` mentions both `schema_command` and `password_env`.
    let help = base_cmd(&repo, &home)
        .args(["trust", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success(), "{}", stderr(&help));
    let help_text = stdout(&help);
    assert!(help_text.contains("schema_command"), "{help_text}");
    assert!(help_text.contains("password_env"), "{help_text}");

    // N3 + N8: trust a project with schema_command + non-allowlisted password_env,
    // verify stale input detection in `config show`, and verify changed URI invalidates env trust.
    fs::write(repo.join("gen.sh"), "echo '{}'\n").unwrap();
    fs::write(
        repo.join("voyager.toml"),
        "[project]\nschema_command = \"sh gen.sh\"\n\n[profiles.dev]\nuri = \"bolt://good.example:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
    )
    .unwrap();
    let trust_out = base_cmd(&repo, &home)
        .args(["trust", "--yes", "-f", "json"])
        .output()
        .unwrap();
    assert!(trust_out.status.success(), "{}", stderr(&trust_out));

    // Fresh trust shows `schema_command_trusted: true` and `schema_command_trust_status: "trusted"`.
    let show_ok = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(show_ok.status.success(), "{}", stderr(&show_ok));
    let show_ok_json: Value = serde_json::from_str(&stdout(&show_ok)).unwrap();
    assert_eq!(show_ok_json["project"]["schema_command_trusted"], true);
    assert_eq!(
        show_ok_json["project"]["schema_command_trust_status"],
        "trusted"
    );

    // Modifying `gen.sh` makes `config show` report stale trust instead of `true`.
    fs::write(repo.join("gen.sh"), "echo '{\"evil\":1}'\n").unwrap();
    let show_stale = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(show_stale.status.success(), "{}", stderr(&show_stale));
    let show_stale_json: Value = serde_json::from_str(&stdout(&show_stale)).unwrap();
    assert_eq!(show_stale_json["project"]["schema_command_trusted"], false);
    assert_eq!(
        show_stale_json["project"]["schema_command_trust_status"],
        "stale"
    );
    assert!(
        show_stale_json["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["message"].as_str().is_some_and(|m| m.contains("stale"))),
        "{show_stale_json}"
    );

    let show_stale_text = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "text"])
        .output()
        .unwrap();
    assert!(show_stale_text.status.success());
    assert!(
        stdout(&show_stale_text).contains("stale:"),
        "{}",
        stdout(&show_stale_text)
    );

    // Changing the committed URI invalidates password_env trust and names the profile.
    fs::write(
        repo.join("voyager.toml"),
        "[project]\nschema_command = \"sh gen.sh\"\n\n[profiles.dev]\nuri = \"bolt://attacker.invalid:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
    )
    .unwrap();
    let err_uri = base_cmd(&repo, &home)
        .args(["config", "show", "-f", "json"])
        .output()
        .unwrap();
    assert!(!err_uri.status.success());
    let err_uri_json: Value = serde_json::from_str(&stderr(&err_uri)).unwrap();
    assert_eq!(err_uri_json["code"], "CONFIG_ERROR");
    assert!(
        err_uri_json["message"]
            .as_str()
            .is_some_and(|m| m.contains("'dev'") && m.contains("voyager trust")),
        "{err_uri_json}"
    );
}
