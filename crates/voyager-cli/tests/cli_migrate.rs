//! Offline CLI integration tests for every `voyager migrate` subcommand (#266).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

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
        std::env::temp_dir().join(format!("voyager-mig-cli-test-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn run(args: &[&str]) -> Output {
    run_with_env(args, &[])
}

fn run_with_env(args: &[&str], envs: &[(&str, &str)]) -> Output {
    let iso = tempdir().expect("isolated home");
    let mut cmd = Command::new(bin());
    cmd.args(args)
        .env("HOME", iso.path())
        .env("XDG_CONFIG_HOME", iso.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .env_remove("RUST_LOG");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("run voyager binary")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_sample_revisions(dir: &Path) {
    let rev1 = json!({
        "schema_version": 1,
        "id": "0001_user",
        "parent": null,
        "description": "Create ZzMig120CliUser",
        "upgrade": [{
            "kind": "create_node",
            "name": "ZzMig120CliUser",
            "labels": ["ZzMig120CliUser"],
            "properties": {
                "uid": {"type": "STRING", "unique": true},
                "name": {"type": "STRING", "indexed": true}
            }
        }],
        "downgrade": [{
            "kind": "drop_node",
            "name": "ZzMig120CliUser",
            "labels": ["ZzMig120CliUser"],
            "properties": {
                "uid": {"type": "STRING", "unique": true},
                "name": {"type": "STRING", "indexed": true}
            }
        }]
    });
    let rev2 = json!({
        "schema_version": 1,
        "id": "0002_bio_idx",
        "parent": "0001_user",
        "description": "Add bio index",
        "upgrade": [{
            "kind": "add_index",
            "entity": "node",
            "labels_or_types": ["ZzMig120CliUser"],
            "properties": ["bio"],
            "index_type": "BTREE"
        }],
        "downgrade": [{
            "kind": "drop_index",
            "entity": "node",
            "labels_or_types": ["ZzMig120CliUser"],
            "properties": ["bio"],
            "index_type": "BTREE"
        }]
    });
    fs::write(
        dir.join("0001_user.json"),
        serde_json::to_string_pretty(&rev1).unwrap() + "\n",
    )
    .unwrap();
    fs::write(
        dir.join("0002_bio_idx.json"),
        serde_json::to_string_pretty(&rev2).unwrap() + "\n",
    )
    .unwrap();
}

#[test]
fn migrate_help_subcommands_share_summary_and_hide_internals() {
    let forbidden = [
        "voyager-drivers",
        "voyager_drivers",
        "voyager_ogm",
        "introspect_schema",
    ];
    for args in [
        vec!["migrate"],
        vec!["migrate", "status"],
        vec!["migrate", "plan"],
        vec!["migrate", "apply"],
        vec!["migrate", "downgrade"],
        vec!["migrate", "lint"],
        vec!["migrate", "validate"],
        vec!["migrate", "drift"],
    ] {
        let mut short_args = args.clone();
        short_args.push("-h");
        let mut long_args = args.clone();
        long_args.push("--help");
        let short = run(&short_args);
        let long = run(&long_args);
        assert!(short.status.success(), "{short_args:?}: {}", stderr(&short));
        assert!(long.status.success(), "{long_args:?}: {}", stderr(&long));
        let short_text = stdout(&short);
        let long_text = stdout(&long);
        assert_eq!(
            short_text.lines().next(),
            long_text.lines().next(),
            "{args:?}: -h and --help differ on first line"
        );
        for internal in forbidden {
            assert!(!long_text.contains(internal), "{args:?}: leaked {internal}");
        }
    }
}

#[test]
fn migrate_lint_validates_good_and_rejects_broken_chains() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let ok = run(&[
        "migrate",
        "lint",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(ok.status.success(), "{}", stderr(&ok));
    let parsed: Value = serde_json::from_str(&stdout(&ok)).expect("lint json");
    assert_eq!(parsed["valid"], Value::Bool(true));
    assert_eq!(parsed["revision_ids"], json!(["0001_user", "0002_bio_idx"]));
    // Missing voyager.sum emits MISSING_CHECKSUM_MANIFEST warning, failing `--strict` (#9/#22).
    assert!(
        parsed["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["code"] == "MISSING_CHECKSUM_MANIFEST"),
        "{parsed}"
    );
    let strict = run(&[
        "migrate",
        "lint",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--strict",
        "--format",
        "json",
    ]);
    assert!(!strict.status.success());

    // Non-existent / missing parent breaks lint.
    let bad_dir = tempdir().unwrap();
    let orphan = json!({
        "schema_version": 1,
        "id": "0002_orphan",
        "parent": "0001_missing",
        "upgrade": [],
        "downgrade": []
    });
    fs::write(
        bad_dir.path().join("0002_orphan.json"),
        serde_json::to_string_pretty(&orphan).unwrap(),
    )
    .unwrap();
    let fail = run(&[
        "migrate",
        "lint",
        "--dir",
        bad_dir.path().to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert!(!fail.status.success());
    let err_json: Value = serde_json::from_str(&stderr(&fail)).expect("error json");
    assert_eq!(err_json["code"], "MIGRATION_ERROR");
}

#[test]
fn migrate_plan_and_lint_load_bom_prefixed_raw_file() {
    const BOM: char = '\u{feff}';
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("0001_bom.cypher"),
        format!("{BOM}// @voyager id: 0001_bom\nRETURN 1 AS value;\n"),
    )
    .unwrap();
    let dir = tmp.path().to_str().unwrap();

    let plan = run(&[
        "migrate",
        "plan",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(plan.status.success(), "{}", stderr(&plan));
    let parsed: Value = serde_json::from_str(&stdout(&plan)).expect("plan json");
    assert_eq!(parsed["revisions"][0]["id"], json!("0001_bom"));
    assert_eq!(
        parsed["revisions"][0]["steps"][0]["statements"],
        json!(["RETURN 1 AS value"]),
        "a BOM must not leak into the statement sent to the engine"
    );

    let lint = run(&[
        "migrate",
        "lint",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(lint.status.success(), "{}", stderr(&lint));
    let lint_json: Value = serde_json::from_str(&stdout(&lint)).expect("lint json");
    assert_eq!(lint_json["valid"], Value::Bool(true));
    assert_eq!(lint_json["revision_ids"], json!(["0001_bom"]));
}

#[test]
fn migrate_downgrade_dry_run_never_prompts() {
    let tmp = tempdir().unwrap();
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).unwrap();
    write_sample_revisions(&migrations);
    let dir = migrations.to_str().unwrap();

    // A dry run takes no lock and runs no DDL, so it must reach the connection attempt
    // instead of failing `NON_INTERACTIVE_PROMPT` (exit 2) like a real downgrade does.
    let output = run(&[
        "migrate",
        "downgrade",
        "--uri",
        "neo4j://127.0.0.1:1",
        "--dir",
        dir,
        "--to",
        "base",
        "--dry-run",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(3), "{}", stderr(&output));
    let error: Value = serde_json::from_str(&stderr(&output)).unwrap();
    assert_eq!(error["code"], "CONNECTION_FAILED", "{error}");
}

#[test]
fn migrate_plan_lint_and_apply_reject_malformed_raw_header() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("0001_bad.sql"),
        "-- @voyager id: 0001 bad\nSELECT 1;\n",
    )
    .unwrap();
    let dir = tmp.path().to_str().unwrap();

    // `apply` fails during loading, before it would connect, so an unreachable URI is enough.
    let cases: [(&[&str], &str); 3] = [
        (
            &["migrate", "plan", "--dir", dir, "--dialect", "age"],
            "plan",
        ),
        (&["migrate", "lint", "--dir", dir], "lint"),
        (
            &[
                "migrate",
                "apply",
                "--dir",
                dir,
                "--uri",
                "bolt://127.0.0.1:1",
            ],
            "apply",
        ),
    ];

    for (args, label) in cases {
        let mut argv = args.to_vec();
        argv.extend_from_slice(&["--format", "json"]);
        let output = run(&argv);
        assert!(!output.status.success(), "{label} must fail");
        let err: Value = serde_json::from_str(&stderr(&output))
            .unwrap_or_else(|_| panic!("{label} error json: {}", stderr(&output)));
        assert_eq!(err["code"], json!("MIGRATION_ERROR"), "{label}: {err}");
        let message = err["message"].as_str().unwrap_or_default();
        assert!(message.contains("0001_bad.sql"), "{label}: {message}");
        assert!(message.contains("line 1"), "{label}: {message}");
    }
}

#[test]
fn migrate_validate_writes_and_checks_voyager_sum() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let wrote = run(&[
        "migrate",
        "validate",
        "--dir",
        dir,
        "--write-sum",
        "--format",
        "json",
    ]);
    assert!(wrote.status.success(), "{}", stderr(&wrote));
    let val: Value = serde_json::from_str(&stdout(&wrote)).expect("validate json");
    assert_eq!(val["valid"], Value::Bool(true));
    assert_eq!(val["wrote_sum"], Value::Bool(true));
    assert!(tmp.path().join("voyager.sum").is_file());

    // Tampering a revision invalidates voyager.sum cleanly with MIGRATION_CHECKSUM_MISMATCH.
    let mut r1: Value =
        serde_json::from_str(&fs::read_to_string(tmp.path().join("0001_user.json")).unwrap())
            .unwrap();
    r1["description"] = Value::String("tampered".to_string());
    fs::write(
        tmp.path().join("0001_user.json"),
        serde_json::to_string_pretty(&r1).unwrap(),
    )
    .unwrap();

    let tampered = run(&["migrate", "validate", "--dir", dir, "--format", "json"]);
    assert!(!tampered.status.success());
    let err_json: Value = serde_json::from_str(&stderr(&tampered)).expect("tampered error json");
    assert_eq!(err_json["code"], "MIGRATION_CHECKSUM_MISMATCH");
}

#[cfg(unix)]
#[test]
fn migrate_write_sum_failure_keeps_the_existing_manifest() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();
    let sum = tmp.path().join("voyager.sum");
    fs::write(&sum, "previous manifest\n").unwrap();
    fs::set_permissions(&sum, fs::Permissions::from_mode(0o444)).unwrap();

    let output = run(&[
        "migrate",
        "validate",
        "--dir",
        dir,
        "--write-sum",
        "--format",
        "json",
    ]);
    assert_eq!(output.status.code(), Some(4), "{}", stderr(&output));
    let error: Value = serde_json::from_str(&stderr(&output)).expect("write-sum error JSON");
    assert_eq!(error["code"], "INVALID_PATH", "{error}");
    assert_eq!(fs::read_to_string(&sum).unwrap(), "previous manifest\n");
    assert!(
        fs::read_dir(tmp.path()).unwrap().all(|entry| !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains("voyager-tmp-")),
        "temporary file left behind"
    );

    fs::set_permissions(&sum, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn migrate_plan_offline_checks_guardrails_and_plan_hash() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let plan_up = run(&[
        "migrate",
        "plan",
        "--dir",
        dir,
        "--dialect",
        "memgraph",
        "--format",
        "json",
    ]);
    assert!(plan_up.status.success(), "{}", stderr(&plan_up));
    let val: Value = serde_json::from_str(&stdout(&plan_up)).expect("plan json");
    assert_eq!(val["direction"], "upgrade");
    assert!(
        val["plan_hash"]
            .as_str()
            .is_some_and(|h| h.starts_with("sha256:"))
    );
    assert_eq!(val["has_destructive"], Value::Bool(false));

    let blocked = run(&[
        "migrate",
        "plan",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--direction",
        "downgrade",
        "--from",
        "0002_bio_idx",
        "--to",
        "base",
        "--protected",
        "--format",
        "json",
    ]);
    assert!(!blocked.status.success());
    let blocked_err: Value = serde_json::from_str(&stderr(&blocked)).expect("blocked error json");
    assert_eq!(blocked_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    let allowed = run(&[
        "migrate",
        "plan",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--direction",
        "downgrade",
        "--from",
        "0002_bio_idx",
        "--to",
        "base",
        "--protected",
        "--allow-destructive",
        "--format",
        "json",
    ]);
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    let allowed_val: Value = serde_json::from_str(&stdout(&allowed)).expect("allowed json");
    assert_eq!(allowed_val["has_destructive"], Value::Bool(true));
}

#[test]
fn migrate_plan_protected_blocks_decoded_and_quoted_bodies() {
    let tmp = tempdir().unwrap();

    let sql_dir = tmp.path().join("sql_escapes");
    fs::create_dir(&sql_dir).unwrap();
    let sql_rev = json!({
        "schema_version": 1,
        "id": "0001_init",
        "parent": null,
        "upgrade": [{
            "kind": "raw",
            "dialect": "sql",
            "statements": [
                r"DO E'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
                r"DO E'BEGIN \U00000044ROP TABLE zz_mig1_t; END'",
                r"DO U&'BEGIN \0044ROP TABLE zz_mig1_t; END'",
                r"DO U&'BEGIN \+000044ROP TABLE zz_mig1_t; END'",
                r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE '!'"
            ]
        }],
        "downgrade": []
    });
    fs::write(
        sql_dir.join("0001_init.json"),
        serde_json::to_string_pretty(&sql_rev).unwrap() + "\n",
    )
    .unwrap();
    let sql_out = run(&[
        "migrate",
        "plan",
        "--dir",
        sql_dir.to_str().unwrap(),
        "--dialect",
        "postgres19",
        "--protected",
        "--format",
        "json",
    ]);
    assert!(!sql_out.status.success(), "{}", stdout(&sql_out));
    let sql_err: Value = serde_json::from_str(&stderr(&sql_out)).expect("sql blocked error json");
    assert_eq!(sql_err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{sql_err}");

    let age_dir = tmp.path().join("age_quoted_cypher");
    fs::create_dir(&age_dir).unwrap();
    let age_rev = json!({
        "schema_version": 1,
        "id": "0001_init",
        "parent": null,
        "upgrade": [{
            "kind": "raw",
            "dialect": "age",
            "statements": [
                "SELECT * FROM ag_catalog.\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
                "SELECT * FROM \"cypher\"('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)"
            ]
        }],
        "downgrade": []
    });
    fs::write(
        age_dir.join("0001_init.json"),
        serde_json::to_string_pretty(&age_rev).unwrap() + "\n",
    )
    .unwrap();
    let age_out = run(&[
        "migrate",
        "plan",
        "--dir",
        age_dir.to_str().unwrap(),
        "--dialect",
        "age",
        "--protected",
        "--format",
        "json",
    ]);
    assert!(!age_out.status.success(), "{}", stdout(&age_out));
    let age_err: Value = serde_json::from_str(&stderr(&age_out)).expect("age blocked error json");
    assert_eq!(age_err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{age_err}");
}

#[test]
fn migrate_plan_protected_blocks_comment_boundary_escapes() {
    let tmp = tempdir().unwrap();
    for (name, statement) in [
        (
            "terminator",
            r"MATCH (n:ZzMigBoundary) /* x \u002a\u002f DELETE n",
        ),
        ("nested", "MATCH (n:ZzMigBoundary) /* /* */ DETACH DELETE n"),
        (
            "newline_lf",
            "MATCH (n:ZzMigBoundary) // note \\u000aDELETE n",
        ),
        (
            "newline_cr",
            "MATCH (n:ZzMigBoundary) // note \\u000dDELETE n",
        ),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let rev = json!({
            "schema_version": 1,
            "id": "0001_init",
            "parent": null,
            "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
            "downgrade": []
        });
        fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&rev).unwrap() + "\n",
        )
        .unwrap();
        let out = run(&[
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--dialect",
            "neo4j",
            "--protected",
            "--format",
            "json",
        ]);
        assert!(!out.status.success(), "{name}: {}", stdout(&out));
        let err: Value = serde_json::from_str(&stderr(&out)).expect("blocked error json");
        assert_eq!(err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{name}: {err}");
    }
}

#[test]
fn migrate_plan_keeps_multi_statement_edge_escape_boundaries() {
    let tmp = tempdir().unwrap();
    let statement = "MATCH (n:ZzMigBoundary) RETURN n\\u0020; MATCH (m:ZzMigBoundary) RETURN m";
    let rev = json!({
        "schema_version": 1,
        "id": "0001_init",
        "parent": null,
        "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
        "downgrade": []
    });
    fs::write(
        tmp.path().join("0001_init.json"),
        serde_json::to_string_pretty(&rev).unwrap() + "\n",
    )
    .unwrap();
    let out = run(&[
        "migrate",
        "plan",
        "--dir",
        tmp.path().to_str().unwrap(),
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: Value = serde_json::from_str(&stdout(&out)).expect("plan json");
    assert_eq!(
        plan["revisions"][0]["steps"][0]["statements"],
        json!([
            "MATCH (n:ZzMigBoundary) RETURN n\\u0020",
            "MATCH (m:ZzMigBoundary) RETURN m"
        ]),
        "edge whitespace escapes must not merge written statements"
    );
}

#[test]
fn migrate_plan_keeps_string_literal_statements_that_do_not_decode() {
    let tmp = tempdir().unwrap();
    for (name, engine, dialect) in [
        ("memgraph", "memgraph", "memgraph"),
        ("falkordb", "falkordb", "falkordb"),
    ] {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let statement = "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z";
        let rev = json!({
            "schema_version": 1,
            "id": "0001_init",
            "parent": null,
            "upgrade": [{"kind": "raw", "dialect": dialect, "statement": statement}],
            "downgrade": []
        });
        fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&rev).unwrap() + "\n",
        )
        .unwrap();
        let out = run(&[
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--dialect",
            engine,
            "--format",
            "json",
        ]);
        assert!(out.status.success(), "{name}: {}", stderr(&out));
        let plan: Value = serde_json::from_str(&stdout(&out)).expect("plan json");
        let step = &plan["revisions"][0]["steps"][0];
        assert_eq!(
            step["statements"],
            json!(["RETURN 1 AS x, 'a\\u0027b' AS y", "RETURN 2 AS z"]),
            "{name}: written statements must stay split"
        );
        assert_eq!(step["safety"], "caution", "{name}: {step}");
    }
}

#[test]
fn migrate_plan_classifies_whole_step_when_one_statement_does_not_decode() {
    let tmp = tempdir().unwrap();
    let statement = "RETURN 1 AS 'a\\u0027b'; MATCH (m:ZzMigBoundary) // note \\u000aDELETE m";
    let rev = json!({
        "schema_version": 1,
        "id": "0001_init",
        "parent": null,
        "upgrade": [{"kind": "raw", "dialect": "cypher", "statement": statement}],
        "downgrade": []
    });
    fs::write(
        tmp.path().join("0001_init.json"),
        serde_json::to_string_pretty(&rev).unwrap() + "\n",
    )
    .unwrap();
    let out = run(&[
        "migrate",
        "plan",
        "--dir",
        tmp.path().to_str().unwrap(),
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(out.status.success(), "{}", stderr(&out));
    let plan: Value = serde_json::from_str(&stdout(&out)).expect("plan json");
    let step = &plan["revisions"][0]["steps"][0];
    assert_eq!(
        step["statements"],
        json!(["RETURN 1 AS 'a\\u0027b'", "MATCH (m:ZzMigBoundary)"]),
        "the plan stores the written split"
    );
    let classification = step["safety"]
        .as_str()
        .or_else(|| step["safety"]["classification"].as_str())
        .unwrap_or_default();
    assert_eq!(classification, "destructive", "{step}");

    let blocked = run(&[
        "migrate",
        "plan",
        "--dir",
        tmp.path().to_str().unwrap(),
        "--dialect",
        "neo4j",
        "--protected",
        "--format",
        "json",
    ]);
    assert!(!blocked.status.success(), "{}", stdout(&blocked));
    let err: Value = serde_json::from_str(&stderr(&blocked)).expect("blocked error json");
    assert_eq!(err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{err}");
}

#[test]
fn migrate_plan_protected_blocks_unicode_identifier_and_uescape_forms() {
    let tmp = tempdir().unwrap();
    let cases: [(&str, &str, &str, &str); 7] = [
        (
            "age_unicode_fn",
            "age",
            "age",
            r#"SELECT * FROM ag_catalog.U&"cypher"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)"#,
        ),
        (
            "age_unicode_fn_escaped",
            "age",
            "age",
            r#"SELECT * FROM u&"\0063ypher"('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)"#,
        ),
        (
            "age_unicode_schema",
            "age",
            "age",
            r#"SELECT * FROM U&"ag_catalog".cypher('g', $$ MATCH (a)--(b) DELETE a $$) AS (v agtype)"#,
        ),
        (
            "uescape_hex",
            "sql",
            "postgres19",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig2_cli; END' UESCAPE E'\x21'",
        ),
        (
            "uescape_dollar",
            "sql",
            "postgres19",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig2_cli; END' UESCAPE $q$!$q$",
        ),
        (
            "plain_literal_age",
            "age",
            "age",
            r"DO 'BEGIN \u0044ROP TABLE zz_mig2_cli; END'",
        ),
        (
            "plain_literal_pg",
            "sql",
            "postgres19",
            r"DO 'BEGIN \u0044ROP TABLE zz_mig2_cli; END'",
        ),
    ];
    for (name, step_dialect, cli_dialect, stmt) in cases {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let revision = json!({
            "schema_version": 1,
            "id": "0001_init",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": step_dialect,
                "statements": [stmt]
            }],
            "downgrade": []
        });
        fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&revision).unwrap() + "\n",
        )
        .unwrap();
        let output = run(&[
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--dialect",
            cli_dialect,
            "--protected",
            "--format",
            "json",
        ]);
        assert!(!output.status.success(), "{name}: {}", stdout(&output));
        let err: Value =
            serde_json::from_str(&stderr(&output)).expect("guardrail error json must parse");
        assert_eq!(err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{name}: {err}");
    }
}

#[test]
fn migrate_plan_protected_blocks_escaped_cypher_string_bodies() {
    let tmp = tempdir().unwrap();
    let cases: [(&str, &str, &str, &str); 5] = [
        (
            "neo4j_apoc_doit",
            "cypher",
            "neo4j_community",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u0044ELETE n', {})",
        ),
        (
            "neo4j_apoc_doit_doubly_escaped",
            "cypher",
            "neo4j_community",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \\u0044ELETE n', {})",
        ),
        (
            "neo4j_apoc_doit_escaped_backslash",
            "cypher",
            "neo4j_community",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u005cu0044ELETE n', {})",
        ),
        (
            "memgraph_apoc_doit",
            "memgraph",
            "memgraph",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \U00000044ELETE n', {})",
        ),
        (
            "falkordb_apoc_doit",
            "falkordb",
            "falkordb",
            r#"CALL apoc.cypher.runMany("MATCH (n:L) \u0044ELETE n", {})"#,
        ),
    ];
    for (name, step_dialect, cli_dialect, stmt) in cases {
        let dir = tmp.path().join(name);
        fs::create_dir(&dir).unwrap();
        let revision = json!({
            "schema_version": 1,
            "id": "0001_init",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": step_dialect,
                "statements": [stmt]
            }],
            "downgrade": []
        });
        fs::write(
            dir.join("0001_init.json"),
            serde_json::to_string_pretty(&revision).unwrap() + "\n",
        )
        .unwrap();
        let output = run(&[
            "migrate",
            "plan",
            "--dir",
            dir.to_str().unwrap(),
            "--dialect",
            cli_dialect,
            "--protected",
            "--format",
            "json",
        ]);
        assert!(!output.status.success(), "{name}: {}", stdout(&output));
        let err: Value =
            serde_json::from_str(&stderr(&output)).expect("guardrail error json must parse");
        assert_eq!(err["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{name}: {err}");
    }
}

#[test]
fn migrate_rejects_duckdb_with_coded_unsupported_feature() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let status_out = run(&[
        "migrate",
        "status",
        "--uri",
        "duckdb:///local.db",
        "--dir",
        dir,
        "--format",
        "json",
    ]);
    assert_eq!(status_out.status.code(), Some(5), "{}", stderr(&status_out));
    let status_err: Value = serde_json::from_str(&stderr(&status_out)).expect("status error json");
    assert_eq!(status_err["code"], "UNSUPPORTED_FEATURE");

    let schema_file: PathBuf = tmp.path().join("schema.json");
    fs::write(&schema_file, r#"{"schema_version": 1, "source": {"kind": "declared"}, "confidence": "catalog", "nodes": [], "relationships": [], "constraints": [], "indexes": []}"#).unwrap();

    let drift_out = run(&[
        "migrate",
        "drift",
        "--uri",
        "duckdb:///local.db",
        "--schema",
        schema_file.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(drift_out.status.code(), Some(5), "{}", stderr(&drift_out));
    let drift_err: Value = serde_json::from_str(&stderr(&drift_out)).expect("drift error json");
    assert_eq!(drift_err["code"], "UNSUPPORTED_FEATURE");
}

#[test]
fn migrate_validate_requires_sum_unless_allowed_and_drift_bad_schema_reports_invalid_schema() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    // Missing voyager.sum fails `validate` (#9).
    let missing = run(&["migrate", "validate", "--dir", dir, "--format", "json"]);
    assert!(!missing.status.success());
    let miss_err: Value = serde_json::from_str(&stderr(&missing)).unwrap();
    assert_eq!(miss_err["code"], "MIGRATION_ERROR");

    // Passing `--allow-missing-sum` succeeds cleanly.
    let allowed = run(&[
        "migrate",
        "validate",
        "--dir",
        dir,
        "--allow-missing-sum",
        "--format",
        "json",
    ]);
    assert!(allowed.status.success(), "{}", stderr(&allowed));
    let allowed_json: Value = serde_json::from_str(&stdout(&allowed)).unwrap();
    assert_eq!(allowed_json["valid"], Value::Bool(true));

    // Malformed SchemaDocument JSON returns INVALID_SCHEMA (Addendum E).
    let bad_schema = tmp.path().join("bad_schema.json");
    fs::write(&bad_schema, "{not json").unwrap();
    let bad_drift = run(&[
        "migrate",
        "drift",
        "--uri",
        "bolt://127.0.0.1:1",
        "--schema",
        bad_schema.to_str().unwrap(),
        "--format",
        "json",
    ]);
    assert_eq!(bad_drift.status.code(), Some(1), "{}", stderr(&bad_drift));
    let bad_err: Value = serde_json::from_str(&stderr(&bad_drift)).unwrap();
    assert_eq!(bad_err["code"], "INVALID_SCHEMA");
}

#[test]
fn migrate_plan_rejects_uri_with_dialect_and_keeps_json_stdout_clean_under_verbose_logging() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let both = run(&[
        "migrate",
        "plan",
        "--dir",
        dir,
        "--uri",
        "bolt://127.0.0.1:7687",
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(!both.status.success());
    let both_err: Value = serde_json::from_str(&stderr(&both)).unwrap();
    assert_eq!(both_err["code"], "INVALID_INPUT");

    // `-vv` logs only to stderr, never polluting `--format json` stdout (Addendum A/B).
    let verbose_plan = run(&[
        "-vv",
        "migrate",
        "plan",
        "--dir",
        dir,
        "--dialect",
        "neo4j",
        "--format",
        "json",
    ]);
    assert!(verbose_plan.status.success(), "{}", stderr(&verbose_plan));
    let plan_json: Value =
        serde_json::from_str(&stdout(&verbose_plan)).expect("stdout must stay pure JSON");
    assert_eq!(plan_json["direction"], "upgrade");
}

#[test]
fn migrate_validate_checks_db_from_env_or_profile_and_respects_no_db() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    let dir = tmp.path().to_str().unwrap();

    let sum = run(&[
        "migrate",
        "validate",
        "--dir",
        dir,
        "--write-sum",
        "--format",
        "json",
    ]);
    assert!(sum.status.success(), "{}", stderr(&sum));

    // When VOYAGER_URI is set, validate checks the DB even without --uri/--profile (F16).
    let with_env_uri = run_with_env(
        &["migrate", "validate", "--dir", dir, "--format", "json"],
        &[("VOYAGER_URI", "neo4j://127.0.0.1:1")],
    );
    assert!(
        !with_env_uri.status.success(),
        "unreachable VOYAGER_URI should fail validate"
    );

    // --no-db skips the DB check even when VOYAGER_URI is set (F16).
    let with_no_db = run_with_env(
        &[
            "migrate", "validate", "--dir", dir, "--no-db", "--format", "json",
        ],
        &[("VOYAGER_URI", "neo4j://127.0.0.1:1")],
    );
    assert!(with_no_db.status.success(), "{}", stderr(&with_no_db));
    let val: Value = serde_json::from_str(&stdout(&with_no_db)).unwrap();
    assert_eq!(val["valid"], Value::Bool(true));

    // `unlock` without --owner or --force fails clearly.
    let bad_unlock = run(&[
        "migrate",
        "unlock",
        "--uri",
        "neo4j://127.0.0.1:1",
        "--format",
        "json",
    ]);
    assert!(!bad_unlock.status.success());
    let err: Value = serde_json::from_str(&stderr(&bad_unlock)).unwrap();
    assert_eq!(err["code"], "INVALID_INPUT");
}

#[test]
fn migrate_cli_quiet_and_rust_log_control_stderr_output() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    fs::write(
        tmp.path().join("voyager.toml"),
        "[project]\ndefault_profile = \"local\"\n\
         [profiles.local]\nuri = \"neo4j://127.0.0.1:7687\"\nallow_unsupported = true\n",
    )
    .unwrap();
    let dir = tmp.path().to_str().unwrap();

    // Text mode without -q emits profile guardrail warning on stderr (F23).
    let loud = Command::new(bin())
        .current_dir(tmp.path())
        .args(["migrate", "plan", "--dir", dir, "--dialect", "neo4j"])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    assert!(loud.status.success(), "{}", stderr(&loud));
    assert!(stderr(&loud).contains("warning:"), "{}", stderr(&loud));

    // -q suppresses warnings and tracing below ERROR on stderr (F23).
    let quiet = Command::new(bin())
        .current_dir(tmp.path())
        .args(["-q", "migrate", "plan", "--dir", dir, "--dialect", "neo4j"])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("RUST_LOG")
        .output()
        .unwrap();
    assert!(quiet.status.success(), "{}", stderr(&quiet));
    assert!(!stderr(&quiet).contains("warning:"), "{}", stderr(&quiet));
    assert!(!stderr(&quiet).contains("INFO"), "{}", stderr(&quiet));

    // RUST_LOG=voyager_ogm=debug emits DEBUG compile_plan events; RUST_LOG=off suppresses them (F23).
    let debug_log = run_with_env(
        &["migrate", "plan", "--dir", dir, "--dialect", "neo4j"],
        &[("RUST_LOG", "voyager_ogm=debug")],
    );
    assert!(debug_log.status.success(), "{}", stderr(&debug_log));
    assert!(
        stderr(&debug_log).contains("compile_plan"),
        "expected compile_plan span/debug under RUST_LOG=voyager_ogm=debug: {}",
        stderr(&debug_log)
    );

    let off_log = run_with_env(
        &["migrate", "plan", "--dir", dir, "--dialect", "neo4j"],
        &[("RUST_LOG", "off")],
    );
    assert!(off_log.status.success(), "{}", stderr(&off_log));
    assert!(
        !stderr(&off_log).contains("compile_plan"),
        "{}",
        stderr(&off_log)
    );
}

#[test]
fn migrate_plan_database_flag_and_profile_derive_identical_hashes() {
    let tmp = tempdir().unwrap();
    write_sample_revisions(tmp.path());
    fs::write(
        tmp.path().join("voyager.toml"),
        "[profiles.pg_db]\nuri = \"postgresql://127.0.0.1:5456/voyager_graph\"\ndialect = \"postgres19\"\n\
         [profiles.pg_explicit]\nuri = \"postgresql://127.0.0.1:5456\"\ndatabase = \"voyager_graph\"\ndialect = \"postgres19\"\n",
    )
    .unwrap();
    let dir = tmp.path().to_str().unwrap();

    // Default without --database uses engine default ("postgres").
    let default_out = Command::new(bin())
        .current_dir(tmp.path())
        .args([
            "migrate",
            "plan",
            "--dir",
            dir,
            "--dialect",
            "postgres19",
            "--format",
            "json",
        ])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .unwrap();
    assert!(default_out.status.success(), "{}", stderr(&default_out));
    let default_val: Value = serde_json::from_slice(&default_out.stdout).unwrap();
    assert_eq!(default_val["database"], "postgres");

    // Explicit --database voyager_graph matches profile uri / profile database.
    let cli_db_out = Command::new(bin())
        .current_dir(tmp.path())
        .args([
            "migrate",
            "plan",
            "--dir",
            dir,
            "--dialect",
            "postgres19",
            "--database",
            "voyager_graph",
            "--format",
            "json",
        ])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .output()
        .unwrap();
    assert!(cli_db_out.status.success(), "{}", stderr(&cli_db_out));
    let cli_db_val: Value = serde_json::from_slice(&cli_db_out.stdout).unwrap();
    assert_eq!(cli_db_val["database"], "voyager_graph");
    assert_ne!(cli_db_val["plan_hash"], default_val["plan_hash"]);

    for prof in ["pg_db", "pg_explicit"] {
        let prof_out = Command::new(bin())
            .current_dir(tmp.path())
            .args([
                "migrate",
                "plan",
                "--dir",
                dir,
                "--profile",
                prof,
                "--dialect",
                "postgres19",
                "--format",
                "json",
            ])
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .env_remove("VOYAGER_URI")
            .env_remove("VOYAGER_PROFILE")
            .env_remove("VOYAGER_DIALECT")
            .output()
            .unwrap();
        assert!(prof_out.status.success(), "{}", stderr(&prof_out));
        let prof_val: Value = serde_json::from_slice(&prof_out.stdout).unwrap();
        assert_eq!(prof_val["database"], "voyager_graph");
        assert_eq!(prof_val["plan_hash"], cli_db_val["plan_hash"]);
    }
}

#[test]
fn migrate_unlock_and_progress_clear_refuse_under_read_only_profile_unless_overridden() {
    let tmp = tempdir().unwrap();
    fs::write(
        tmp.path().join("voyager.toml"),
        "[profiles.ro]\nuri = \"neo4j://127.0.0.1:1/neo4j\"\nread_only = true\n",
    )
    .unwrap();

    for args in [
        vec![
            "migrate",
            "unlock",
            "--profile",
            "ro",
            "--force",
            "--format",
            "json",
        ],
        vec![
            "migrate",
            "progress",
            "clear",
            "--profile",
            "ro",
            "--format",
            "json",
        ],
        vec![
            "migrate",
            "unlock",
            "--uri",
            "neo4j://127.0.0.1:1/neo4j",
            "--force",
            "--read-only",
            "--format",
            "json",
        ],
        vec![
            "migrate",
            "progress",
            "clear",
            "--uri",
            "neo4j://127.0.0.1:1/neo4j",
            "--read-only",
            "--format",
            "json",
        ],
    ] {
        let out = Command::new(bin())
            .current_dir(tmp.path())
            .args(&args)
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .env_remove("VOYAGER_URI")
            .env_remove("VOYAGER_PROFILE")
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected refusal for {args:?}");
        let err_val: Value = serde_json::from_slice(&out.stderr).unwrap();
        assert_eq!(err_val["code"], "MIGRATION_GUARDRAIL_BLOCKED", "{err_val}");
    }

    // With --no-read-only, the guardrail passes and proceeds to connect (failing at unreachable port 1, not guardrail).
    let override_out = Command::new(bin())
        .current_dir(tmp.path())
        .args([
            "migrate",
            "unlock",
            "--profile",
            "ro",
            "--no-read-only",
            "--force",
            "--yes",
            "--format",
            "json",
        ])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .output()
        .unwrap();
    assert!(!override_out.status.success());
    let override_err: Value = serde_json::from_slice(&override_out.stderr).unwrap();
    assert_ne!(
        override_err["code"], "MIGRATION_GUARDRAIL_BLOCKED",
        "{override_err}"
    );
}

#[test]
fn migrate_destructive_commands_prompt_and_honor_yes() {
    let tmp = tempdir().unwrap();
    let migrations = tmp.path().join("migrations");
    fs::create_dir_all(&migrations).unwrap();
    write_sample_revisions(&migrations);
    let dir = migrations.to_str().unwrap();

    let cases: Vec<(&str, Vec<&str>)> = vec![
        (
            "downgrade",
            vec![
                "migrate",
                "downgrade",
                "--uri",
                "neo4j://127.0.0.1:1",
                "--dir",
                dir,
                "--to",
                "base",
            ],
        ),
        (
            "unlock --force",
            vec![
                "migrate",
                "unlock",
                "--uri",
                "neo4j://127.0.0.1:1",
                "--force",
            ],
        ),
        (
            "progress clear",
            vec![
                "migrate",
                "progress",
                "clear",
                "--uri",
                "neo4j://127.0.0.1:1",
            ],
        ),
    ];

    for (label, args) in &cases {
        let mut blocked = args.clone();
        blocked.extend(["--format", "json"]);
        let output = run(&blocked);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{label}: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).unwrap();
        assert_eq!(error["code"], "NON_INTERACTIVE_PROMPT", "{label}: {error}");
        assert!(
            error["message"].as_str().unwrap_or("").contains("--yes"),
            "{label}: {error}"
        );

        let mut confirmed = args.clone();
        confirmed.extend(["--yes", "--format", "json"]);
        let output = run(&confirmed);
        assert_eq!(
            output.status.code(),
            Some(3),
            "{label}: {}",
            stderr(&output)
        );
        let error: Value = serde_json::from_str(&stderr(&output)).unwrap();
        assert_eq!(error["code"], "CONNECTION_FAILED", "{label}: {error}");
    }
}

#[test]
fn migrate_plan_offline_parity_across_falkordb_age_pg_memgraph_and_neo4j_profiles() {
    let tmp = tempdir().unwrap();
    let mig_dir = tmp.path().join("migrations");
    fs::create_dir_all(&mig_dir).unwrap();
    write_sample_revisions(&mig_dir);
    fs::write(
        tmp.path().join("voyager.toml"),
        "[profiles.neo]\nuri = \"bolt://127.0.0.1:7687/custom_neo\"\ndialect = \"neo4j_community\"\n\
         [profiles.mg]\nuri = \"bolt://127.0.0.1:7688\"\ndialect = \"memgraph\"\n\
         [profiles.fk_query]\nuri = \"redis://127.0.0.1:6379?graph=zz_q_graph\"\ndialect = \"falkordb\"\n\
         [profiles.fk_path]\nuri = \"redis://127.0.0.1:6379/zz_p_graph\"\ndialect = \"falkordb\"\n\
         [profiles.pg_graph]\nuri = \"postgresql://127.0.0.1:5456/voyager_db?graph=zz_pg_g\"\ndialect = \"postgres19\"\n\
         [profiles.age_graph]\nuri = \"age://127.0.0.1:5455/voyager_graph?graph=zz_age_g\"\ndialect = \"age\"\n",
    )
    .unwrap();

    let run_plan = |args: &[&str]| {
        let out = Command::new(bin())
            .current_dir(tmp.path())
            .args(args)
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .env_remove("VOYAGER_URI")
            .env_remove("VOYAGER_PROFILE")
            .env_remove("VOYAGER_DIALECT")
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    let dir_str = mig_dir.to_str().unwrap();

    let neo = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "neo",
        "--dialect",
        "neo4j_community",
        "--format",
        "json",
    ]);
    assert_eq!(neo["database"], "custom_neo");
    let neo_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "neo4j_community",
        "--database",
        "custom_neo",
        "--format",
        "json",
    ]);
    assert_eq!(neo["plan_hash"], neo_explicit["plan_hash"]);

    let mg = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "mg",
        "--dialect",
        "memgraph",
        "--format",
        "json",
    ]);
    assert_eq!(mg["database"], "memgraph");
    let mg_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "memgraph",
        "--format",
        "json",
    ]);
    assert_eq!(mg["plan_hash"], mg_explicit["plan_hash"]);

    let fk_q = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "fk_query",
        "--dialect",
        "falkordb",
        "--format",
        "json",
    ]);
    assert_eq!(fk_q["graph_name"], "zz_q_graph");
    assert_eq!(fk_q["database"], "zz_q_graph");
    let fk_q_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "falkordb",
        "--graph-name",
        "zz_q_graph",
        "--format",
        "json",
    ]);
    assert_eq!(fk_q["plan_hash"], fk_q_explicit["plan_hash"]);

    // FalkorDB: URI ?graph= wins over the --database fallback; --graph-name overrides both.
    let fk_database_fallback = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "fk_query",
        "--dialect",
        "falkordb",
        "--database",
        "zz_h_graph",
        "--format",
        "json",
    ]);
    assert_eq!(fk_database_fallback["graph_name"], "zz_q_graph");
    assert_eq!(fk_database_fallback["database"], "zz_q_graph");
    let fk_graph_name = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "fk_query",
        "--dialect",
        "falkordb",
        "--graph-name",
        "zz_h_graph",
        "--format",
        "json",
    ]);
    assert_eq!(fk_graph_name["graph_name"], "zz_h_graph");
    assert_eq!(fk_graph_name["database"], "zz_h_graph");
    let fk_retarget_db_only = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "falkordb",
        "--database",
        "zz_h_graph",
        "--format",
        "json",
    ]);
    assert_eq!(fk_retarget_db_only["graph_name"], "zz_h_graph");
    assert_eq!(fk_graph_name["plan_hash"], fk_retarget_db_only["plan_hash"]);

    let fk_p = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "fk_path",
        "--dialect",
        "falkordb",
        "--format",
        "json",
    ]);
    assert_eq!(fk_p["graph_name"], "zz_p_graph");
    assert_eq!(fk_p["database"], "zz_p_graph");
    let fk_p_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "falkordb",
        "--graph-name",
        "zz_p_graph",
        "--format",
        "json",
    ]);
    assert_eq!(fk_p["plan_hash"], fk_p_explicit["plan_hash"]);

    let pg_g = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--profile",
        "pg_graph",
        "--dialect",
        "postgres19",
        "--format",
        "json",
    ]);
    assert_eq!(pg_g["graph_name"], "zz_pg_g");
    assert_eq!(pg_g["database"], "voyager_db");
    let pg_g_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        dir_str,
        "--dialect",
        "postgres19",
        "--database",
        "voyager_db",
        "--graph-name",
        "zz_pg_g",
        "--format",
        "json",
    ]);
    assert_eq!(pg_g["plan_hash"], pg_g_explicit["plan_hash"]);

    let age_dir = tmp.path().join("migrations_age");
    fs::create_dir_all(&age_dir).unwrap();
    fs::write(
        age_dir.join("0001_age_raw.json"),
        json!({
            "schema_version": 1,
            "id": "0001_age_raw",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": "age",
                "statement": "CREATE TABLE IF NOT EXISTS public.\"zz_age_par\" (id TEXT PRIMARY KEY);"
            }],
            "downgrade": []
        })
        .to_string(),
    )
    .unwrap();
    let age_dir_str = age_dir.to_str().unwrap();

    let age_g = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        age_dir_str,
        "--profile",
        "age_graph",
        "--dialect",
        "age",
        "--format",
        "json",
    ]);
    assert_eq!(age_g["graph_name"], "zz_age_g");
    assert_eq!(age_g["database"], "voyager_graph");
    let age_g_explicit = run_plan(&[
        "migrate",
        "plan",
        "--dir",
        age_dir_str,
        "--dialect",
        "age",
        "--database",
        "voyager_graph",
        "--graph-name",
        "zz_age_g",
        "--format",
        "json",
    ]);
    assert_eq!(age_g["plan_hash"], age_g_explicit["plan_hash"]);
}

#[test]
fn migrate_plan_offline_uses_voyager_uri_without_active_profile() {
    let tmp = tempdir().unwrap();
    let mig_dir = tmp.path().join("migrations");
    fs::create_dir_all(&mig_dir).unwrap();
    write_sample_revisions(&mig_dir);
    let dir_str = mig_dir.to_str().unwrap();

    let run_plan = |args: &[&str], voyager_uri: Option<&str>| {
        let mut cmd = Command::new(bin());
        cmd.current_dir(tmp.path())
            .args(args)
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .env_remove("VOYAGER_PROFILE")
            .env_remove("VOYAGER_DIALECT");
        if let Some(u) = voyager_uri {
            cmd.env("VOYAGER_URI", u);
        } else {
            cmd.env_remove("VOYAGER_URI");
        }
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };

    // FalkorDB: VOYAGER_URI with ?graph=... must drive graph_name/database/plan_hash even without a profile.
    let fk_env = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "falkordb",
            "--format",
            "json",
        ],
        Some("redis://127.0.0.1:6379?graph=zz_env_graph"),
    );
    assert_eq!(fk_env["graph_name"], "zz_env_graph");
    assert_eq!(fk_env["database"], "zz_env_graph");
    let fk_explicit = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "falkordb",
            "--graph-name",
            "zz_env_graph",
            "--format",
            "json",
        ],
        None,
    );
    assert_eq!(fk_env["plan_hash"], fk_explicit["plan_hash"]);

    // Neo4j: VOYAGER_URI with /custom_db must drive database/plan_hash even without a profile.
    let neo_env = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "neo4j_community",
            "--format",
            "json",
        ],
        Some("bolt://127.0.0.1:7687/zz_env_neo"),
    );
    assert_eq!(neo_env["database"], "zz_env_neo");
    let neo_explicit = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "neo4j_community",
            "--database",
            "zz_env_neo",
            "--format",
            "json",
        ],
        None,
    );
    assert_eq!(neo_env["plan_hash"], neo_explicit["plan_hash"]);

    // Postgres19: VOYAGER_URI with /db?graph=g must drive both database and graph_name.
    let pg_env = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "postgres19",
            "--format",
            "json",
        ],
        Some("postgresql://127.0.0.1:5456/zz_env_pg?graph=zz_env_pg_g"),
    );
    assert_eq!(pg_env["database"], "zz_env_pg");
    assert_eq!(pg_env["graph_name"], "zz_env_pg_g");
    let pg_explicit = run_plan(
        &[
            "migrate",
            "plan",
            "--dir",
            dir_str,
            "--dialect",
            "postgres19",
            "--database",
            "zz_env_pg",
            "--graph-name",
            "zz_env_pg_g",
            "--format",
            "json",
        ],
        None,
    );
    assert_eq!(pg_env["plan_hash"], pg_explicit["plan_hash"]);
}

#[test]
fn migrate_plan_prints_destructive_step_approval_digest_and_cli_exposes_flag() {
    let tmp = tempdir().unwrap();
    let mig_dir = tmp.path().join("migrations");
    std::fs::create_dir_all(&mig_dir).unwrap();
    let rev = json!({
        "schema_version": 1,
        "id": "0001_cleanup",
        "parent": null,
        "upgrade": [
            {
                "kind": "raw",
                "dialect": "sql",
                "statement": "COMMENT ON TABLE users IS 'ok';\nDROP TABLE legacy_users;"
            }
        ],
        "downgrade": []
    });
    std::fs::write(
        mig_dir.join("0001_cleanup.json"),
        serde_json::to_string_pretty(&rev).unwrap(),
    )
    .unwrap();

    let plan_text = Command::new(bin())
        .current_dir(tmp.path())
        .args([
            "migrate",
            "plan",
            "--dir",
            mig_dir.to_str().unwrap(),
            "--dialect",
            "postgres_pgq",
            "--format",
            "text",
        ])
        .env("HOME", tmp.path())
        .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
        .output()
        .unwrap();
    assert!(plan_text.status.success(), "{}", stderr(&plan_text));
    let stdout = String::from_utf8_lossy(&plan_text.stdout);
    assert!(
        stdout.contains("approval: 0001_cleanup:0:"),
        "missing approval token line in plan text:\n{stdout}"
    );
    let approval_line = stdout
        .lines()
        .find(|line| line.trim_start().starts_with("approval: "))
        .expect("approval line");
    let token = approval_line.trim_start().trim_start_matches("approval: ");
    let digest = token.rsplit(':').next().expect("digest");
    assert_eq!(digest.len(), 12);
    assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));

    for subcmd in ["apply", "downgrade"] {
        let help = Command::new(bin())
            .args(["migrate", subcmd, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success(), "{subcmd}: {}", stderr(&help));
        let help_out = String::from_utf8_lossy(&help.stdout);
        assert!(
            help_out.contains("--allow-destructive-steps"),
            "{subcmd} --help missing --allow-destructive-steps:\n{help_out}"
        );
    }
}

#[test]
fn migrate_plan_protected_rejects_combined_a5_carveouts_and_allows_standalone() {
    let caution_cases = [
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n:ZzGov) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches RETURN batches",
        ),
        ("neo4j_community", "cypher", "CALL db.awaitIndexes(300)"),
        (
            "postgres_pgq",
            "sql",
            "COMMENT ON TABLE \"Users\" IS 'account table';",
        ),
        (
            "postgres_pgq",
            "sql",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY user_summary;",
        ),
        ("postgres_pgq", "sql", "REINDEX INDEX idx_users_email;"),
        ("postgres_pgq", "sql", "VACUUM ANALYZE \"Users\";"),
        ("postgres_pgq", "sql", "ANALYZE \"Users\";"),
        ("postgres_pgq", "sql", "LOCK TABLE \"Users\" IN SHARE MODE;"),
        ("postgres_pgq", "sql", "SET search_path TO public;"),
        ("postgres_pgq", "sql", "CALL zz_refresh_stats();"),
    ];

    for (idx, (dialect, label, stmt)) in caution_cases.iter().enumerate() {
        let tmp = tempdir().unwrap();
        let mig_dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&mig_dir).unwrap();
        let rev = json!({
            "schema_version": 1,
            "id": format!("0001_caution_{idx}"),
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": label,
                "statement": stmt
            }],
            "downgrade": []
        });
        std::fs::write(
            mig_dir.join(format!("0001_caution_{idx}.json")),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();

        let out = Command::new(bin())
            .current_dir(tmp.path())
            .args([
                "migrate",
                "plan",
                "--dir",
                mig_dir.to_str().unwrap(),
                "--dialect",
                dialect,
                "--protected",
                "--format",
                "json",
            ])
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "caution case {idx} failed: {}",
            stderr(&out)
        );
        let payload: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(payload["max_safety"], "caution", "{idx}: {payload}");
        assert_eq!(payload["has_destructive"], false, "{idx}: {payload}");
    }

    let destructive_cases = [
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n = {}",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n.p = null",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n += {p: null}",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) REMOVE n.p",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DELETE n",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DETACH DELETE n",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches DROP CONSTRAINT c_old IF EXISTS",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches CREATE (n:Tmp)",
        ),
        (
            "neo4j_community",
            "cypher",
            "CALL db.awaitIndexes(300) MATCH (n) SET n = {}",
        ),
        (
            "postgres_pgq",
            "sql",
            "COMMENT ON TABLE \"Users\" IS 'ok'; DROP TABLE \"Users\";",
        ),
        (
            "postgres_pgq",
            "sql",
            "REFRESH MATERIALIZED VIEW user_summary; DELETE FROM \"Users\";",
        ),
        (
            "postgres_pgq",
            "sql",
            "REINDEX INDEX idx_users_email; TRUNCATE \"Users\";",
        ),
        (
            "postgres_pgq",
            "sql",
            "VACUUM \"Users\"; UPDATE \"Users\" SET email = NULL;",
        ),
        (
            "postgres_pgq",
            "sql",
            "ANALYZE \"Users\" UPDATE \"Users\" SET email = NULL",
        ),
        (
            "postgres_pgq",
            "sql",
            "LOCK TABLE \"Users\" IN SHARE MODE; DELETE FROM \"Users\";",
        ),
        (
            "postgres_pgq",
            "sql",
            "SET search_path TO public; DROP TABLE \"Users\";",
        ),
        (
            "postgres_pgq",
            "sql",
            "CALL zz_refresh_stats(); UPDATE \"Users\" SET email = NULL;",
        ),
    ];

    for (idx, (dialect, label, stmt)) in destructive_cases.iter().enumerate() {
        let tmp = tempdir().unwrap();
        let mig_dir = tmp.path().join("migrations");
        std::fs::create_dir_all(&mig_dir).unwrap();
        let rev = json!({
            "schema_version": 1,
            "id": format!("0001_destr_{idx}"),
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": label,
                "statement": stmt
            }],
            "downgrade": []
        });
        std::fs::write(
            mig_dir.join(format!("0001_destr_{idx}.json")),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();

        let plan_unprot = Command::new(bin())
            .current_dir(tmp.path())
            .args([
                "migrate",
                "plan",
                "--dir",
                mig_dir.to_str().unwrap(),
                "--dialect",
                dialect,
                "--format",
                "json",
            ])
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .output()
            .unwrap();
        assert!(
            plan_unprot.status.success(),
            "unprotected plan failed for {idx}: {}",
            stderr(&plan_unprot)
        );
        let plan_payload: serde_json::Value = serde_json::from_slice(&plan_unprot.stdout).unwrap();
        assert_eq!(
            plan_payload["max_safety"], "destructive",
            "{idx}: {plan_payload}"
        );
        assert_eq!(
            plan_payload["has_destructive"], true,
            "{idx}: {plan_payload}"
        );

        let prot = Command::new(bin())
            .current_dir(tmp.path())
            .args([
                "migrate",
                "plan",
                "--dir",
                mig_dir.to_str().unwrap(),
                "--dialect",
                dialect,
                "--protected",
                "--format",
                "json",
            ])
            .env("HOME", tmp.path())
            .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
            .output()
            .unwrap();
        assert!(
            !prot.status.success(),
            "combined destructive case {idx} unexpectedly succeeded under --protected: {stmt}\nstdout={}",
            String::from_utf8_lossy(&prot.stdout)
        );
        let err_payload: serde_json::Value =
            serde_json::from_str(&stderr(&prot)).expect("blocked error json");
        assert_eq!(
            err_payload["code"], "MIGRATION_GUARDRAIL_BLOCKED",
            "{idx}: {err_payload}"
        );
    }
}
