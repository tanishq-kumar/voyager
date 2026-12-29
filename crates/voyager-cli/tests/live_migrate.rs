//! Live `voyager migrate` CLI and driver runner integration tests across supported engines (#120, #266).
//!
//! Every test skips cleanly if its remote database port is unreachable, prefixes all labels/graphs/tables
//! with `ZzMig120` / `zz_mig120_` (or a test-specific prefix such as `zz_migbom_`), and cleans up all test
//! entities and migration bookkeeping rows. Because these tests share one database and one migration lock
//! per engine, `.config/nextest.toml` puts this whole test binary in a `max-threads = 1` test group.

use std::collections::HashMap;
use std::fs;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use voyager_drivers::engine::ResultMode;
use voyager_drivers::migrations::{
    __test_finalize_revision_bookkeeping, acquire_migration_lock, release_migration_lock,
};
use voyager_drivers::value::ResultValue;
use voyager_drivers::{AsyncConnection, ParsedUri, connect_any};
use voyager_ogm::migrations::MigrationDirection;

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
        std::env::temp_dir().join(format!("voyager-live-mig-test-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn is_reachable(port: u16) -> bool {
    let Ok(addrs) = (host().as_str(), port).to_socket_addrs() else {
        return false;
    };
    addrs
        .into_iter()
        .any(|addr| TcpStream::connect_timeout(&addr, Duration::from_millis(2000)).is_ok())
}

fn parse_live_required(val: Option<&str>) -> bool {
    matches!(
        val.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn live_required() -> bool {
    parse_live_required(std::env::var("VOYAGER_LIVE_REQUIRED").ok().as_deref())
}

fn require_or_skip_with(engine: &str, port: u16, required: bool) -> bool {
    if is_reachable(port) {
        return true;
    }
    let msg = format!("{engine} is not reachable on {}:{port}", host());
    if required {
        panic!("VOYAGER_LIVE_REQUIRED is set, refusing to skip: {msg}");
    }
    eprintln!("[SKIP] {msg}");
    false
}

fn require_or_skip(engine: &str, port: u16) -> bool {
    require_or_skip_with(engine, port, live_required())
}

fn run_cli(args: &[&str]) -> Output {
    let iso = tempdir().expect("isolated home");
    Command::new(bin())
        .args(args)
        .env("HOME", iso.path())
        .env("XDG_CONFIG_HOME", iso.path().join("xdg"))
        .env_remove("VOYAGER_URI")
        .env_remove("VOYAGER_PROFILE")
        .env_remove("VOYAGER_DIALECT")
        .env_remove("RUST_LOG")
        .output()
        .expect("run voyager binary")
}

fn cli_ok_json(args: &[&str]) -> Value {
    let mut full = args.to_vec();
    full.extend(["--format", "json", "--yes"]);
    let out = run_cli(&full);
    assert!(
        out.status.success(),
        "expected success for {:?}\nstdout: {}\nstderr: {}",
        full,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "invalid JSON stdout for {:?}: {e}\n{}",
            full,
            String::from_utf8_lossy(&out.stdout)
        )
    })
}

fn cli_err_json(args: &[&str]) -> (Option<i32>, Value) {
    let mut full = args.to_vec();
    full.extend(["--format", "json"]);
    let out = run_cli(&full);
    assert!(
        !out.status.success(),
        "expected failure for {:?}\nstdout: {}",
        full,
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(
        out.stdout.is_empty(),
        "failure wrote a payload to stdout for {:?}: {}",
        full,
        String::from_utf8_lossy(&out.stdout),
    );
    let val: Value = serde_json::from_slice(&out.stderr).unwrap_or_else(|e| {
        panic!(
            "invalid JSON stderr for {:?}: {e}\n{}",
            full,
            String::from_utf8_lossy(&out.stderr)
        )
    });
    (out.status.code(), val)
}

fn write_rev(dir: &Path, payload: &Value) {
    let id = payload["id"].as_str().expect("id");
    fs::write(
        dir.join(format!("{id}.json")),
        serde_json::to_string_pretty(payload).unwrap() + "\n",
    )
    .expect("write revision json");
}

async fn exec_ignore(conn: &mut Box<dyn AsyncConnection>, stmt: &str) {
    let _ = conn.execute(stmt, &HashMap::new()).await;
}

async fn cleanup_neo4j(uri: &str, labels: &[&str]) {
    if let Ok(mut conn) = connect_any(uri).await {
        for lbl in labels {
            exec_ignore(&mut conn, &format!("MATCH (n:{lbl}) DETACH DELETE n")).await;
        }
        exec_ignore(&mut conn, "MATCH (m:__VoyagerMigration) DELETE m").await;
        exec_ignore(&mut conn, "MATCH (p:__VoyagerMigrationProgress) DELETE p").await;
        exec_ignore(&mut conn, "MATCH (l:__VoyagerMigrationLock) DELETE l").await;
        if let Ok(res) = conn
            .execute_with_mode(
                "SHOW CONSTRAINTS YIELD name, labelsOrTypes RETURN name, labelsOrTypes",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            && let Some(rows) = res.result_rows
        {
            for row in rows.iter() {
                let name = match row.first() {
                    Some(ResultValue::Str(s)) => s.to_string(),
                    _ => continue,
                };
                let matches = format!("{row:?}");
                if labels.iter().any(|l| matches.contains(l))
                    || matches.contains("__VoyagerMigrationLock")
                {
                    exec_ignore(&mut conn, &format!("DROP CONSTRAINT {name} IF EXISTS")).await;
                }
            }
        }
        if let Ok(res) = conn
            .execute_with_mode(
                "SHOW INDEXES YIELD name, labelsOrTypes RETURN name, labelsOrTypes",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            && let Some(rows) = res.result_rows
        {
            for row in rows.iter() {
                let name = match row.first() {
                    Some(ResultValue::Str(s)) => s.to_string(),
                    _ => continue,
                };
                let matches = format!("{row:?}");
                if labels.iter().any(|l| matches.contains(l)) {
                    exec_ignore(&mut conn, &format!("DROP INDEX {name} IF EXISTS")).await;
                }
            }
        }
        let _ = conn.close().await;
    }
}

async fn cleanup_memgraph(uri: &str, labels: &[&str]) {
    if let Ok(mut conn) = connect_any(uri).await {
        for lbl in labels {
            exec_ignore(&mut conn, &format!("MATCH (n:{lbl}) DETACH DELETE n")).await;
        }
        exec_ignore(&mut conn, "MATCH (m:__VoyagerMigration) DELETE m").await;
        exec_ignore(&mut conn, "MATCH (p:__VoyagerMigrationProgress) DELETE p").await;
        exec_ignore(&mut conn, "MATCH (l:__VoyagerMigrationLock) DELETE l").await;
        exec_ignore(
            &mut conn,
            "DROP CONSTRAINT ON (l:__VoyagerMigrationLock) ASSERT l.lock_id IS UNIQUE;",
        )
        .await;
        for lbl in labels {
            exec_ignore(
                &mut conn,
                &format!("DROP CONSTRAINT ON (n:{lbl}) ASSERT n.uid IS UNIQUE;"),
            )
            .await;
            exec_ignore(&mut conn, &format!("DROP INDEX ON :{lbl}(uid);")).await;
            exec_ignore(&mut conn, &format!("DROP INDEX ON :{lbl}(title);")).await;
            exec_ignore(&mut conn, &format!("DROP INDEX ON :{lbl}(bio);")).await;
        }
        let _ = conn.close().await;
    }
}

async fn cleanup_pg(uri: &str, graph: Option<&str>, tables: &[&str], schema_prefix: &str) {
    if let Ok(mut conn) = connect_any(uri).await {
        if let Some(g) = graph {
            exec_ignore(
                &mut conn,
                &format!("DROP PROPERTY GRAPH IF EXISTS {g} CASCADE;"),
            )
            .await;
        }
        for t in tables {
            exec_ignore(
                &mut conn,
                &format!("DROP TABLE IF EXISTS {schema_prefix}\"{t}\" CASCADE;"),
            )
            .await;
        }
        for bk in [
            "__voyager_migrations",
            "__voyager_migration_lock",
            "__voyager_migration_progress",
        ] {
            exec_ignore(
                &mut conn,
                &format!("DROP TABLE IF EXISTS {schema_prefix}\"{bk}\" CASCADE;"),
            )
            .await;
        }
        let _ = conn.close().await;
    }
}

static NEO4J_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MEMGRAPH_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static PG19_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static AGE_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct CrossProcessLockGuard(PathBuf);

impl Drop for CrossProcessLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

async fn acquire_engine_test_guard(
    mutex: &'static tokio::sync::Mutex<()>,
    lock_file_name: &str,
) -> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard) {
    let mem_guard = mutex.lock().await;
    let lock_path = std::env::temp_dir().join(lock_file_name);
    for _ in 0..240 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
        {
            Ok(_) => return (mem_guard, CrossProcessLockGuard(lock_path)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Ok(meta) = fs::metadata(&lock_path)
                    && let Ok(modified) = meta.modified()
                    && modified
                        .elapsed()
                        .is_ok_and(|d| d > Duration::from_secs(120))
                {
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
            Err(_) => return (mem_guard, CrossProcessLockGuard(lock_path)),
        }
    }
    let _ = fs::remove_file(&lock_path);
    let _ = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path);
    (mem_guard, CrossProcessLockGuard(lock_path))
}

async fn acquire_neo4j_test_guard() -> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard)
{
    acquire_engine_test_guard(&NEO4J_TEST_LOCK, "voyager-live-neo4j-migrate.lock").await
}

async fn acquire_memgraph_test_guard()
-> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard) {
    acquire_engine_test_guard(&MEMGRAPH_TEST_LOCK, "voyager-live-memgraph-migrate.lock").await
}

async fn acquire_pg19_test_guard() -> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard)
{
    acquire_engine_test_guard(&PG19_TEST_LOCK, "voyager-live-pg19-migrate.lock").await
}

async fn acquire_age_test_guard() -> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard) {
    acquire_engine_test_guard(&AGE_TEST_LOCK, "voyager-live-age-migrate.lock").await
}

#[tokio::test]
async fn live_neo4j_cli_migrations_lock_resume_and_drift() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    let _guard = acquire_neo4j_test_guard().await;
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let tag = format!("ZzMig120CliN4j{}", std::process::id());
    let u_lbl = format!("{tag}User");
    let p_lbl = format!("{tag}Post");
    cleanup_neo4j(&uri, &[&u_lbl, &p_lbl]).await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();

    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_user",
            "parent": null,
            "description": "Create user node",
            "upgrade": [{
                "kind": "create_node",
                "name": u_lbl,
                "labels": [u_lbl],
                "properties": {
                    "uid": {"type": "STRING", "unique": true},
                    "email": {"type": "STRING", "unique": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": u_lbl,
                "labels": [u_lbl],
                "properties": {
                    "uid": {"type": "STRING", "unique": true},
                    "email": {"type": "STRING", "unique": true}
                }
            }]
        }),
    );
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0002_post",
            "parent": "0001_user",
            "description": "Create post index",
            "upgrade": [{
                "kind": "add_index",
                "entity": "node",
                "labels_or_types": [p_lbl],
                "properties": ["title"],
                "index_type": "BTREE"
            }],
            "downgrade": [{
                "kind": "drop_index",
                "entity": "node",
                "labels_or_types": [p_lbl],
                "properties": ["title"],
                "index_type": "BTREE"
            }]
        }),
    );

    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);

    // 1. status --check fails while pending.
    let (status_code, status_err) =
        cli_err_json(&["migrate", "status", "--uri", &uri, "--dir", dir, "--check"]);
    assert_eq!(status_code, Some(1));
    assert_eq!(status_err["code"], "MIGRATION_CHECK_FAILED");
    assert!(status_err["context"]["report"].is_object(), "{status_err}");

    // 2. Dry run leaves DB clean.
    let dry = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir, "--dry-run"]);
    assert_eq!(dry["dry_run"], Value::Bool(true));
    let plan_hash = dry["plan"]["plan_hash"].as_str().unwrap().to_string();
    let st_after_dry = cli_ok_json(&["migrate", "status", "--uri", &uri, "--dir", dir]);
    assert_eq!(st_after_dry["current_revision"], Value::Null);

    // 3. Plan hash mismatch blocked, exact match applied.
    let (_, bad_hash_err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--plan-hash",
        "sha256:0000",
    ]);
    assert_eq!(bad_hash_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    let applied = cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--plan-hash",
        &plan_hash,
    ]);
    assert_eq!(
        applied["applied_revisions"],
        json!(["0001_user", "0002_post"])
    );

    // 4. Re-running upgrade is an idempotent no-op, and status --check exits 0.
    let noop = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(noop["applied_revisions"], json!([]));
    assert_eq!(noop["executed_statements"], 0);
    cli_ok_json(&["migrate", "status", "--uri", &uri, "--dir", dir, "--check"]);

    // 5. Concurrent lock contention blocks a non-empty apply/downgrade, and expired lease recovers.
    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, None, "cli-lock-holder", 60)
        .await
        .expect("acquire lock");
    let (_, locked_err) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
    ]);
    assert_eq!(locked_err["code"], "MIGRATION_LOCKED");
    release_migration_lock(&parsed_uri, None, "cli-lock-holder")
        .await
        .expect("release lock");

    // Reject invalid lock_ttl_seconds < 2 (#3); expired lease (ttl = 2 -> expires after 2s) can be reclaimed.
    let ttl0_err = acquire_migration_lock(&parsed_uri, None, "ttl-zero", 0)
        .await
        .expect_err("ttl=0 rejected");
    assert_eq!(ttl0_err.code(), voyager_ogm::ErrorCode::MigrationError);

    acquire_migration_lock(&parsed_uri, None, "stale-holder", 2)
        .await
        .expect("acquire short lease");
    tokio::time::sleep(Duration::from_millis(4500)).await;
    acquire_migration_lock(&parsed_uri, None, "fresh-holder", 30)
        .await
        .expect("reclaim expired lease");
    release_migration_lock(&parsed_uri, None, "fresh-holder")
        .await
        .expect("release fresh holder");

    // 6. Interrupted multi-step revision + checksum-pinned resume refusal + valid --resume recovery (#2).
    let gate_lbl = format!("ZzFix120Gate{}", std::process::id());
    let rev3_original = json!({
        "schema_version": 1,
        "id": "0003_resume_test",
        "parent": "0002_post",
        "description": "Two steps where step 1 fails while gate node is absent",
        "upgrade": [
            {
                "kind": "add_index",
                "entity": "node",
                "labels_or_types": [u_lbl],
                "properties": ["bio"],
                "index_type": "BTREE"
            },
            {
                "kind": "raw",
                "dialect": "cypher",
                "statement": format!("MATCH (g:{gate_lbl} {{id: 'ready'}}) WITH count(g) AS c RETURN 1 / c AS ok")
            }
        ],
        "downgrade": [
            {
                "kind": "drop_index",
                "entity": "node",
                "labels_or_types": [u_lbl],
                "properties": ["bio"],
                "index_type": "BTREE"
            }
        ]
    });
    write_rev(tmp.path(), &rev3_original);
    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
    let (_, fail_step) = cli_err_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_ne!(fail_step["code"], Value::Null);

    // Without --resume, apply refuses because revision 0003 is in progress / failed at step 1/2.
    let (_, in_prog_err) = cli_err_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(in_prog_err["code"], "MIGRATION_IN_PROGRESS");

    // Modifying 0003 on disk + updating voyager.sum must still REFUSE --resume because checksum changed (#2).
    let mut rev3_modified = rev3_original.clone();
    rev3_modified["upgrade"][1]["statement"] = json!("RETURN 1 AS ok");
    write_rev(tmp.path(), &rev3_modified);
    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
    let (_, mismatch_err) =
        cli_err_json(&["migrate", "apply", "--uri", &uri, "--dir", dir, "--resume"]);
    assert_eq!(mismatch_err["code"], "MIGRATION_CHECKSUM_MISMATCH");

    // Restore original 0003 checksum and satisfy gate node in Neo4j -> valid --resume succeeds!
    write_rev(tmp.path(), &rev3_original);
    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
    let mut gate_conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut gate_conn,
        &format!("CREATE (:{gate_lbl} {{id: 'ready'}})"),
    )
    .await;
    let _ = gate_conn.close().await;

    let resumed = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir, "--resume"]);
    assert_eq!(resumed["resumed_from_step"], 1);
    assert_eq!(resumed["executed_statements"], 1);
    assert_eq!(resumed["current_revision"], "0003_resume_test");
    assert_eq!(resumed["revision_durations"].as_array().unwrap().len(), 1);
    let mut cleanup_gate = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut cleanup_gate,
        &format!("MATCH (n:{gate_lbl}) DETACH DELETE n"),
    )
    .await;
    let _ = cleanup_gate.close().await;

    // 7. Drift check: matches clean schema, detects missing & extra index when diverged.
    let mut conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut conn,
        &format!(
            "CREATE (:{u_lbl} {{uid: '1', email: 'a@b.c', bio: 'hi'}}), (:{p_lbl} {{title: 't'}})"
        ),
    )
    .await;
    let _ = conn.close().await;

    let schema_tmp = tempdir().unwrap();
    let clean_schema = schema_tmp.path().join("clean_schema.json");
    fs::write(
        &clean_schema,
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "source": {"kind": "declared"},
            "confidence": "catalog",
            "nodes": [
                {
                    "name": u_lbl,
                    "model": null,
                    "labels": [u_lbl],
                    "description": null,
                    "primary_key": null,
                    "properties": {
                        "uid": {"name": "uid", "type": "STRING", "unique": true, "nullable": true, "primary_key": null, "indexed": false, "index_type": null, "attribute": null, "description": null, "has_default": null, "constraints": null},
                        "email": {"name": "email", "type": "STRING", "unique": true, "nullable": true, "primary_key": null, "indexed": false, "index_type": null, "attribute": null, "description": null, "has_default": null, "constraints": null},
                        "bio": {"name": "bio", "type": "STRING", "unique": false, "nullable": true, "primary_key": null, "indexed": true, "index_type": "BTREE", "attribute": null, "description": null, "has_default": null, "constraints": null}
                    },
                    "relationship_attributes": null
                },
                {
                    "name": p_lbl,
                    "model": null,
                    "labels": [p_lbl],
                    "description": null,
                    "primary_key": null,
                    "properties": {
                        "title": {"name": "title", "type": "STRING", "unique": false, "nullable": true, "primary_key": null, "indexed": true, "index_type": "BTREE", "attribute": null, "description": null, "has_default": null, "constraints": null}
                    },
                    "relationship_attributes": null
                }
            ],
            "relationships": [],
            "constraints": [
                {"entity": "node", "label_or_type": u_lbl, "properties": ["uid"], "kind": "unique", "property_type": null, "name": null, "engine_type": "UNIQUENESS"},
                {"entity": "node", "label_or_type": u_lbl, "properties": ["email"], "kind": "unique", "property_type": null, "name": null, "engine_type": "UNIQUENESS"}
            ],
            "indexes": [
                {"entity": "node", "labels_or_types": [u_lbl], "properties": ["bio"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"},
                {"entity": "node", "labels_or_types": [p_lbl], "properties": ["title"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let clean_drift = cli_ok_json(&[
        "migrate",
        "drift",
        "--uri",
        &uri,
        "--schema",
        clean_schema.to_str().unwrap(),
        "--label-prefix",
        &tag,
        "--check",
    ]);
    assert_eq!(clean_drift["has_drift"], Value::Bool(false));

    let drifted_schema = schema_tmp.path().join("drifted_schema.json");
    fs::write(
        &drifted_schema,
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "source": {"kind": "declared"},
            "confidence": "catalog",
            "nodes": [
                {
                    "name": u_lbl,
                    "model": null,
                    "labels": [u_lbl],
                    "description": null,
                    "primary_key": null,
                    "properties": {
                        "uid": {"name": "uid", "type": "STRING", "unique": true, "nullable": true, "primary_key": null, "indexed": false, "index_type": null, "attribute": null, "description": null, "has_default": null, "constraints": null}
                    },
                    "relationship_attributes": null
                }
            ],
            "relationships": [],
            "constraints": [
                {"entity": "node", "label_or_type": u_lbl, "properties": ["uid"], "kind": "unique", "property_type": null, "name": null, "engine_type": "UNIQUENESS"}
            ],
            "indexes": [
                {"entity": "node", "labels_or_types": [u_lbl], "properties": ["missing_idx"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let (drift_code, drift_err) = cli_err_json(&[
        "migrate",
        "drift",
        "--uri",
        &uri,
        "--schema",
        drifted_schema.to_str().unwrap(),
        "--label-prefix",
        &tag,
        "--check",
    ]);
    assert_eq!(drift_code, Some(1));
    assert_eq!(drift_err["code"], "MIGRATION_CHECK_FAILED");
    assert!(drift_err["context"]["report"].is_object(), "{drift_err}");
    assert_eq!(
        drift_err["context"]["report"]["has_drift"],
        Value::Bool(true),
        "{drift_err}"
    );

    // 8. Downgrade back to base.
    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--protected",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_neo4j(&uri, &[&u_lbl, &p_lbl]).await;
}

#[tokio::test]
async fn live_memgraph_cli_migrations_round_trip() {
    if !require_or_skip("Memgraph", 7688) {
        return;
    }
    let _guard = acquire_memgraph_test_guard().await;
    let uri = format!("bolt://{}:7688", host());
    let tag = format!("ZzMig120CliMg{}", std::process::id());
    cleanup_memgraph(&uri, &[&tag]).await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_init",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": tag,
                "labels": [tag],
                "properties": {
                    "uid": {"type": "STRING", "unique": true},
                    "title": {"type": "STRING", "indexed": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": tag,
                "labels": [tag],
                "properties": {
                    "uid": {"type": "STRING", "unique": true},
                    "title": {"type": "STRING", "indexed": true}
                }
            }]
        }),
    );

    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(applied["applied_revisions"], json!(["0001_init"]));
    let noop = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(noop["executed_statements"], 0);

    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, None, "mg-holder", 30)
        .await
        .expect("mg acquire lock");
    let (_, locked_err) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
    ]);
    assert_eq!(locked_err["code"], "MIGRATION_LOCKED");
    release_migration_lock(&parsed_uri, None, "mg-holder")
        .await
        .expect("mg release lock");

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_memgraph(&uri, &[&tag]).await;
}

#[tokio::test]
async fn live_falkordb_cli_migrations_round_trip() {
    if !require_or_skip("FalkorDB", 6379) {
        return;
    }
    let graph = format!("zz_mig120_cli_fk_{}", std::process::id());
    let uri = format!("redis://{}:6379?graph={graph}", host());
    if let Ok(mut conn) = connect_any(&uri).await {
        exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
        let _ = conn.close().await;
    }

    let tag = format!("ZzMig120CliFk{}", std::process::id());
    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_fk",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": tag,
                "labels": [tag],
                "properties": {
                    "sku": {"type": "STRING", "unique": true},
                    "title": {"type": "STRING", "indexed": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": tag,
                "labels": [tag],
                "properties": {
                    "sku": {"type": "STRING", "unique": true},
                    "title": {"type": "STRING", "indexed": true}
                }
            }]
        }),
    );

    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(applied["applied_revisions"], json!(["0001_fk"]));
    assert_eq!(applied["engine"], "falkordb");
    assert_eq!(applied["protocol"], "redis");
    assert_eq!(applied["engine_target"], "falkordb");
    assert_eq!(applied["plan"]["engine_target"], "falkordb");
    assert!(applied["plan"].get("engine").is_none(), "{applied}");
    let noop = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(noop["executed_statements"], 0);

    let status = cli_ok_json(&["migrate", "status", "--uri", &uri, "--dir", dir]);
    assert_eq!(status["engine"], "falkordb");
    assert_eq!(status["protocol"], "redis");
    assert_eq!(status["engine_target"], "falkordb");
    let plan = cli_ok_json(&["migrate", "plan", "--uri", &uri, "--dir", dir]);
    assert_eq!(plan["engine"], "falkordb");
    assert_eq!(plan["protocol"], "redis");
    assert_eq!(plan["engine_target"], "falkordb");

    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, Some(&graph), "fk-holder", 30)
        .await
        .expect("fk acquire lock");
    let (_, locked_err) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
    ]);
    assert_eq!(locked_err["code"], "MIGRATION_LOCKED");
    release_migration_lock(&parsed_uri, Some(&graph), "fk-holder")
        .await
        .expect("fk release lock");

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);

    if let Ok(mut conn) = connect_any(&uri).await {
        exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
        let _ = conn.close().await;
    }
}

#[tokio::test]
async fn live_postgres19_sql_pgq_cli_migrations_round_trip() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let graph = format!("zz_mig120_cli_pgq_{}", std::process::id());
    let table = format!("zz_mig120_cli_pg_user_{}", std::process::id());
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph?graph={graph}",
        host()
    );
    cleanup_pg(&uri, Some(&graph), &[&table], "").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_pg",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": table,
                "labels": [table],
                "primary_key": "id",
                "properties": {
                    "id": {"type": "STRING", "primary_key": true},
                    "email": {"type": "STRING", "indexed": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": table,
                "labels": [table],
                "primary_key": "id",
                "properties": {
                    "id": {"type": "STRING", "primary_key": true},
                    "email": {"type": "STRING", "indexed": true}
                }
            }]
        }),
    );

    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(applied["applied_revisions"], json!(["0001_pg"]));
    let noop = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(noop["executed_statements"], 0);

    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, Some(&graph), "pg-holder", 30)
        .await
        .expect("pg acquire lock");
    let (_, locked_err) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
    ]);
    assert_eq!(locked_err["code"], "MIGRATION_LOCKED");
    release_migration_lock(&parsed_uri, Some(&graph), "pg-holder")
        .await
        .expect("pg release lock");

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_pg(&uri, Some(&graph), &[&table], "").await;
}

#[tokio::test]
async fn live_age_cli_migrations_raw_sql_and_unsupported_drift() {
    if !require_or_skip("Apache AGE", 5455) {
        return;
    }
    let _guard = acquire_age_test_guard().await;
    let table = format!("zz_mig120_cli_age_{}", std::process::id());
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    let cleanup_uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    cleanup_pg(&cleanup_uri, None, &[&table], "public.").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_age",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": "age",
                "statement": format!("CREATE TABLE IF NOT EXISTS public.\"{table}\" (id TEXT PRIMARY KEY);")
            }],
            "downgrade": [{
                "kind": "raw",
                "dialect": "age",
                "statement": format!("DROP TABLE IF EXISTS public.\"{table}\";")
            }]
        }),
    );

    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(applied["applied_revisions"], json!(["0001_age"]));

    let schema_tmp = tempdir().unwrap();
    let schema_file = schema_tmp.path().join("schema.json");
    fs::write(&schema_file, r#"{"schema_version": 1, "source": {"kind": "declared"}, "confidence": "catalog", "nodes": [], "relationships": [], "constraints": [], "indexes": []}"#).unwrap();
    let (drift_code, drift_err) = cli_err_json(&[
        "migrate",
        "drift",
        "--uri",
        &uri,
        "--schema",
        schema_file.to_str().unwrap(),
    ]);
    assert_eq!(drift_code, Some(5));
    assert_eq!(drift_err["code"], "UNSUPPORTED_FEATURE");

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_pg(&cleanup_uri, None, &[&table], "public.").await;
}

#[tokio::test]
async fn live_age_declarative_create_node_skips_constraints_with_allow_unsupported() {
    if !require_or_skip("Apache AGE", 5455) {
        return;
    }
    let _guard = acquire_age_test_guard().await;
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    let label = format!("ZzFix576Age{}", std::process::id());
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_age_node",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": label,
                "labels": [label],
                "properties": {
                    "id": {"type": "STRING", "primary_key": true, "nullable": false},
                    "email": {"type": "STRING", "unique": true}
                }
            }],
            "downgrade": []
        }),
    );

    let plan = cli_ok_json(&[
        "migrate",
        "plan",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--allow-unsupported",
    ]);
    let unsupported = plan["revisions"][0]["steps"][0]["unsupported"]
        .as_array()
        .unwrap_or_else(|| panic!("AGE create_node must report unsupported DDL: {plan}"));
    assert!(!unsupported.is_empty(), "{plan}");
    assert!(
        plan["revisions"][0]["steps"][0]["statements"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "{plan}"
    );
}

#[tokio::test]
async fn live_neo4j_profile_guardrails_block_read_only_and_protected() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    let _guard = acquire_neo4j_test_guard().await;

    let uri = format!("bolt://{}:7687", host());
    let cleanup_uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let lbl = format!("ZzCfg492CliUser{}", std::process::id());
    cleanup_neo4j(&cleanup_uri, &[&lbl]).await;

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let mig_dir = repo.join("db_migrations");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&mig_dir).unwrap();

    write_rev(
        &mig_dir,
        &json!({
            "schema_version": 1,
            "id": "zz_cfg492_0001_user",
            "parent": null,
            "description": "Create ZzCfg492 user node",
            "upgrade": [{
                "kind": "create_node",
                "name": lbl,
                "labels": [lbl],
                "properties": {"uid": {"type": "STRING", "unique": true}}
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": lbl,
                "labels": [lbl],
                "properties": {"uid": {"type": "STRING", "unique": true}}
            }]
        }),
    );

    fs::write(
        repo.join("voyager.toml"),
        format!(
            "[migrations]\ndirectory = \"db_migrations\"\nsum_file = \"db_migrations/custom.sum\"\n\n\
             [profiles.ro]\nuri = {uri:?}\nusername = \"neo4j\"\npassword_env = \"VOYAGER_ZZ_CFG492_PASSWORD\"\nread_only = true\n\n\
             [profiles.prod]\nuri = {uri:?}\nusername = \"neo4j\"\npassword_env = \"VOYAGER_ZZ_CFG492_PASSWORD\"\nprotected = true\nallow_destructive = false\n"
        ),
    )
    .unwrap();

    let run_in_repo = |args: &[&str]| -> Output {
        Command::new(bin())
            .current_dir(&repo)
            .env("HOME", &home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("VOYAGER_PROFILE")
            .env_remove("VOYAGER_URI")
            .env("VOYAGER_ZZ_CFG492_PASSWORD", "voyagerpass123")
            .args(args)
            .output()
            .expect("run voyager binary")
    };

    // 1. read_only profile blocks any migration apply.
    let ro_out = run_in_repo(&["migrate", "apply", "--profile", "ro", "--format", "json"]);
    assert!(!ro_out.status.success());
    let ro_err: Value = serde_json::from_slice(&ro_out.stderr).unwrap();
    assert_eq!(ro_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    // 2. protected profile allows additive upgrade, then blocks destructive downgrade.
    let up_out = run_in_repo(&["migrate", "apply", "--profile", "prod", "--format", "json"]);
    assert!(
        up_out.status.success(),
        "{}",
        String::from_utf8_lossy(&up_out.stderr)
    );
    let up_val: Value = serde_json::from_slice(&up_out.stdout).unwrap();
    assert_eq!(up_val["applied_revisions"], json!(["zz_cfg492_0001_user"]));

    let down_blocked = run_in_repo(&[
        "migrate",
        "downgrade",
        "--profile",
        "prod",
        "--to",
        "base",
        "--yes",
        "--format",
        "json",
    ]);
    assert!(!down_blocked.status.success());
    let down_err: Value = serde_json::from_slice(&down_blocked.stderr).unwrap();
    assert_eq!(down_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    // 3. Explicit CLI override --allow-destructive rolls back cleanly.
    let down_ok = run_in_repo(&[
        "migrate",
        "downgrade",
        "--profile",
        "prod",
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
        "--format",
        "json",
    ]);
    assert!(
        down_ok.status.success(),
        "{}",
        String::from_utf8_lossy(&down_ok.stderr)
    );
    cleanup_neo4j(&cleanup_uri, &[&lbl]).await;
}

#[tokio::test]
async fn live_neo4j_cli_stale_progress_recovery_and_lease_renewal() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    let _guard = acquire_neo4j_test_guard().await;

    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let lbl = format!("ZzFix120StaleLease{}", std::process::id());
    cleanup_neo4j(&uri, &[&lbl]).await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_init",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": lbl,
                "labels": [lbl],
                "properties": {"uid": {"type": "STRING", "unique": true}}
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": lbl,
                "labels": [lbl],
                "properties": {"uid": {"type": "STRING", "unique": true}}
            }]
        }),
    );

    let up1 = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(up1["applied_revisions"], json!(["0001_zz_init"]));

    // Inject stale progress node for already-applied 0001_zz_init (#4).
    let mut conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut conn,
        "MERGE (p:__VoyagerMigrationProgress {revision_id: '0001_zz_init'}) \
         SET p.direction = 'upgrade', p.plan_hash = 'stale', p.completed_steps = 1, \
             p.total_steps = 1, p.status = 'in_progress', p.updated_at_ms = 1000",
    )
    .await;
    let _ = conn.close().await;

    // Use a deterministic write-lock gate node so the slow step is held across multiple lease renewals (F21).
    let gate_lbl = format!("ZzFix1202Gate{}", std::process::id());
    let mut gate_conn = connect_any(&uri).await.unwrap();
    exec_ignore(&mut gate_conn, &format!("CREATE (:{gate_lbl} {{id: 1}})")).await;
    gate_conn.begin_transaction().await.unwrap();
    gate_conn
        .execute_with_mode(
            &format!("MATCH (g:{gate_lbl} {{id: 1}}) SET g.hold = 1"),
            &HashMap::new(),
            ResultMode::Rows,
        )
        .await
        .unwrap();

    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0002_zz_slow",
            "parent": "0001_zz_init",
            "upgrade": [{
                "kind": "raw",
                "dialect": "cypher",
                "statement": format!("MATCH (g:{gate_lbl} {{id: 1}}) SET g.step = 2 RETURN g.step")
            }],
            "downgrade": [{
                "kind": "raw",
                "dialect": "cypher",
                "statement": "RETURN 1 AS down_ok"
            }]
        }),
    );
    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);

    let dir_owned = dir.to_string();
    let uri_apply = uri.clone();
    let apply_handle = tokio::task::spawn_blocking(move || {
        cli_ok_json(&[
            "migrate",
            "apply",
            "--uri",
            &uri_apply,
            "--dir",
            &dir_owned,
            "--lock-ttl",
            "2",
        ])
    });

    // Wait until the lock row exists and its initial expires_at_ms is observable, then wait past >=2x 2s TTL.
    let mut obs_conn = connect_any(&uri).await.unwrap();
    let mut initial_expires: Option<i64> = None;
    let appear_deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < appear_deadline {
        let res = obs_conn
            .execute_with_mode(
                "MATCH (l:__VoyagerMigrationLock {lock_id: 'default'}) RETURN l.expires_at_ms AS exp",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        if let Some(val) = res
            .result_rows
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|r| r.first())
            .and_then(|v| match v {
                ResultValue::Int(i) => Some(*i),
                _ => None,
            })
        {
            initial_expires = Some(val);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let initial_exp = initial_expires.expect("lock row must appear while step is gated");

    // Wait at least 2x the 2s TTL (4.5s) and verify heartbeat renewed expires_at_ms within a generous deadline.
    tokio::time::sleep(Duration::from_millis(4500)).await;
    assert!(
        !apply_handle.is_finished(),
        "gated step must remain blocked until gate tx commits"
    );
    let renew_deadline = Instant::now() + Duration::from_secs(15);
    let mut renewed_exp = initial_exp;
    while Instant::now() < renew_deadline {
        let renewed_res = obs_conn
            .execute_with_mode(
                "MATCH (l:__VoyagerMigrationLock {lock_id: 'default'}) RETURN l.expires_at_ms AS exp",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        if let Some(ResultValue::Int(i)) = renewed_res
            .result_rows
            .as_ref()
            .and_then(|r| r.first())
            .and_then(|r| r.first())
        {
            renewed_exp = *i;
            if renewed_exp > initial_exp {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let _ = obs_conn.close().await;
    assert!(
        renewed_exp > initial_exp,
        "heartbeat must advance lease expiry: initial={initial_exp}, renewed={renewed_exp}"
    );

    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    let contend_err = acquire_migration_lock(&parsed_uri, None, "late-intruder", 10)
        .await
        .expect_err("second runner MUST be refused while gated step holds renewed lease");
    assert_eq!(contend_err.code(), voyager_ogm::ErrorCode::MigrationLocked);

    gate_conn.commit_transaction().await.unwrap();
    let _ = gate_conn.close().await;

    let up2 = apply_handle.await.expect("slow step apply join");
    assert_eq!(up2["applied_revisions"], json!(["0002_zz_slow"]));

    // Stale progress must be gone cleanly after apply.
    let st = cli_ok_json(&["migrate", "status", "--uri", &uri, "--dir", dir]);
    assert!(st["in_progress"].is_null());

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_neo4j(&uri, &[&lbl, &gate_lbl]).await;
}

#[tokio::test]
async fn live_postgres19_cli_raw_sql_dollar_quoted_function() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let fn_name = format!("zz_fix120_add_{}", std::process::id());
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    let mut conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut conn,
        &format!("DROP FUNCTION IF EXISTS {fn_name}(integer)"),
    )
    .await;
    let _ = conn.close().await;
    cleanup_pg(&uri, None, &[], "").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    fs::write(
        tmp.path().join("0001_zz_fn.up.sql"),
        format!(
            "-- @voyager id: 0001_zz_fn\n\
             -- @voyager direction: upgrade\n\
             -- @voyager dialect: sql\n\
             CREATE OR REPLACE FUNCTION {fn_name}(x integer) RETURNS integer LANGUAGE plpgsql AS $$\n\
             BEGIN\n\
               RETURN x + 100;\n\
             END;\n\
             $$;\n\
             SELECT 1 AS ready;\n"
        ),
    )
    .unwrap();
    fs::write(
        tmp.path().join("0001_zz_fn.down.sql"),
        format!(
            "-- @voyager id: 0001_zz_fn\n\
             -- @voyager direction: downgrade\n\
             -- @voyager dialect: sql\n\
             -- @voyager safety: destructive\n\
             DROP FUNCTION IF EXISTS {fn_name}(integer);\n"
        ),
    )
    .unwrap();

    cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
    assert_eq!(applied["applied_revisions"], json!(["0001_zz_fn"]));
    assert_eq!(applied["executed_statements"], 2);

    let mut verify_conn = connect_any(&uri).await.unwrap();
    let res = verify_conn
        .execute_with_mode(
            &format!("SELECT {fn_name}(20) AS val"),
            &HashMap::new(),
            ResultMode::Rows,
        )
        .await
        .expect("call created dollar-quoted function");
    assert_eq!(
        res.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(120)
    );
    let _ = verify_conn.close().await;

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);

    let mut cleanup_conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut cleanup_conn,
        &format!("DROP FUNCTION IF EXISTS {fn_name}(integer)"),
    )
    .await;
    let _ = cleanup_conn.close().await;
    cleanup_pg(&uri, None, &[], "").await;
}

#[tokio::test]
async fn live_neo4j_and_pg19_bom_prefixed_raw_migration_applies() {
    const BOM: char = '\u{feff}';

    // Neo4j: raw Cypher files that start with a UTF-8 BOM still load, apply, and roll back.
    if require_or_skip("Neo4j", 7687) {
        let _guard = acquire_neo4j_test_guard().await;
        let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
        let label = "ZzMigbomUser";
        cleanup_neo4j(&uri, &[label]).await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        fs::write(
            tmp.path().join("0001_zz_bom.up.cypher"),
            format!(
                "{BOM}// @voyager id: 0001_zz_bom\n\
                 // @voyager direction: upgrade\n\
                 // @voyager dialect: cypher\n\
                 MERGE (n:{label} {{uid: 'bom'}});\n"
            ),
        )
        .unwrap();
        fs::write(
            tmp.path().join("0001_zz_bom.down.cypher"),
            format!(
                "// @voyager id: 0001_zz_bom\n\
                 // @voyager direction: downgrade\n\
                 // @voyager dialect: cypher\n\
                 // @voyager safety: destructive\n\
                 MATCH (n:{label} {{uid: 'bom'}}) DELETE n;\n"
            ),
        )
        .unwrap();

        cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
        let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
        assert_eq!(applied["applied_revisions"], json!(["0001_zz_bom"]));

        let mut conn = connect_any(&uri).await.unwrap();
        let res = conn
            .execute_with_mode(
                &format!("MATCH (n:{label}) RETURN count(n) AS c"),
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .expect("count BOM-created node");
        assert_eq!(
            res.result_rows.as_ref().unwrap()[0][0],
            ResultValue::Int(1),
            "the BOM-prefixed upgrade must create exactly one node"
        );
        let _ = conn.close().await;

        let down = cli_ok_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--allow-destructive",
        ]);
        assert_eq!(down["current_revision"], Value::Null);
        cleanup_neo4j(&uri, &[label]).await;
    }

    // PostgreSQL 19: the same BOM-prefixed SQL file is applied as real DDL.
    if require_or_skip("PostgreSQL 19", 5456) {
        let _guard = acquire_pg19_test_guard().await;
        let uri = format!(
            "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
            host()
        );
        let table = "zz_migbom_t";
        cleanup_pg(&uri, None, &[table], "public.").await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        fs::write(
            tmp.path().join("0001_zz_bom_pg.up.sql"),
            format!(
                "{BOM}-- @voyager id: 0001_zz_bom_pg\n\
                 -- @voyager direction: upgrade\n\
                 -- @voyager dialect: sql\n\
                 CREATE TABLE public.{table} (id TEXT PRIMARY KEY);\n"
            ),
        )
        .unwrap();
        fs::write(
            tmp.path().join("0001_zz_bom_pg.down.sql"),
            format!(
                "-- @voyager id: 0001_zz_bom_pg\n\
                 -- @voyager direction: downgrade\n\
                 -- @voyager dialect: sql\n\
                 -- @voyager safety: destructive\n\
                 DROP TABLE IF EXISTS public.{table};\n"
            ),
        )
        .unwrap();

        cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);
        let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);
        assert_eq!(applied["applied_revisions"], json!(["0001_zz_bom_pg"]));

        let mut conn = connect_any(&uri).await.unwrap();
        let res = conn
            .execute_with_mode(
                &format!("SELECT count(*) FROM public.{table}"),
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .expect("query BOM-created table");
        assert_eq!(res.result_rows.as_ref().unwrap()[0][0], ResultValue::Int(0));
        let _ = conn.close().await;

        let down = cli_ok_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--allow-destructive",
        ]);
        assert_eq!(down["current_revision"], Value::Null);
        cleanup_pg(&uri, None, &[table], "public.").await;
    }
}

#[tokio::test]
async fn live_neo4j_cli_guardrails_warnings_secrets_and_recovery_commands() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    let _guard = acquire_neo4j_test_guard().await;
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let lbl = format!("ZzFix1202Warn{}", std::process::id());
    cleanup_neo4j(&uri, &[&lbl]).await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    // Revision 1: includes NOT NULL (unsupported on Neo4j Community) + raw statement with planted secret literal.
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_warn",
            "parent": null,
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": lbl,
                    "labels": [lbl],
                    "properties": {
                        "uid": {"type": "STRING", "unique": true, "nullable": false}
                    }
                },
                {
                    "kind": "raw",
                    "dialect": "cypher",
                    "statement": "RETURN 'PLANTED_RAW_SECRET_999' AS ok"
                }
            ],
            "downgrade": [{
                "kind": "drop_node",
                "name": lbl,
                "labels": [lbl],
                "properties": {"uid": {"type": "STRING", "unique": true, "nullable": false}}
            }]
        }),
    );

    // F3: --read-only refuses without creating lock or bookkeeping nodes.
    let (_, ro_err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--read-only",
    ]);
    assert_eq!(ro_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");
    let mut check_conn = connect_any(&uri).await.unwrap();
    let lock_rows = check_conn
        .execute_with_mode(
            "MATCH (l:__VoyagerMigrationLock) RETURN count(l)",
            &HashMap::new(),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        lock_rows.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );
    let _ = check_conn.close().await;

    // F23 + F8: apply with -vv --allow-unsupported prints step warning to stderr, never leaks secrets!
    let apply_loud = run_cli(&[
        "-vv",
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--allow-unsupported",
    ]);
    assert!(
        apply_loud.status.success(),
        "{}",
        String::from_utf8_lossy(&apply_loud.stderr)
    );
    let loud_err = String::from_utf8_lossy(&apply_loud.stderr);
    let loud_out = String::from_utf8_lossy(&apply_loud.stdout);
    assert!(
        loud_err.contains("warning: [0001_zz_warn step 0"),
        "expected step/unsupported warning on stderr: {loud_err}"
    );
    assert!(!loud_err.contains("PLANTED_RAW_SECRET_999"), "{loud_err}");
    assert!(!loud_out.contains("PLANTED_RAW_SECRET_999"), "{loud_out}");
    assert!(!loud_err.contains("voyagerpass123"), "{loud_err}");
    assert!(!loud_out.contains("voyagerpass123"), "{loud_out}");

    // F7: `migrate plan --uri ... --protected` enforces guardrails just like offline `--dialect`.
    let (_, plan_err) = cli_err_json(&[
        "migrate",
        "plan",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--direction",
        "downgrade",
        "--to",
        "base",
        "--protected",
        "--allow-unsupported",
    ]);
    assert_eq!(plan_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    // F23: -q suppresses stderr warnings on downgrade too.
    let quiet_down = run_cli(&[
        "-q",
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--allow-unsupported",
        "--yes",
    ]);
    assert!(
        quiet_down.status.success(),
        "{}",
        String::from_utf8_lossy(&quiet_down.stderr)
    );
    let quiet_err = String::from_utf8_lossy(&quiet_down.stderr);
    assert!(!quiet_err.contains("warning"), "{quiet_err}");

    // F1: `migrate unlock --force` and `migrate progress clear` recover stuck lock/progress nodes.
    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, None, "stuck-owner", 60)
        .await
        .unwrap();
    let mut inj = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut inj,
        "MERGE (p:__VoyagerMigrationProgress {revision_id: '0001_zz_warn'}) \
         SET p.direction = 'upgrade', p.plan_hash = 'x', p.completed_steps = 1, \
             p.total_steps = 2, p.status = 'bookkeeping_pending', p.updated_at_ms = 1000",
    )
    .await;
    let _ = inj.close().await;

    let unlocked = cli_ok_json(&["migrate", "unlock", "--uri", &uri, "--force"]);
    assert_eq!(unlocked["released"], Value::Bool(true));
    let cleared = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
    assert_eq!(cleared["cleared"], json!(1));

    cleanup_neo4j(&uri, &[&lbl]).await;
}

#[tokio::test]
async fn live_postgres19_read_only_no_writes_and_downgrade_base_resume() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let tbl = format!("zz_fix1202_pg_{}", std::process::id());
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    cleanup_pg(&uri, None, &[&tbl], "").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    fs::write(
        tmp.path().join("0001_zz_tbl.up.sql"),
        format!(
            "-- @voyager id: 0001_zz_tbl\n\
             -- @voyager direction: upgrade\n\
             -- @voyager dialect: sql\n\
             CREATE TABLE IF NOT EXISTS {tbl} (id INTEGER PRIMARY KEY);\n"
        ),
    )
    .unwrap();
    // Step 0 creates a marker table, step 1 intentionally references missing table so downgrade fails mid-way!
    fs::write(
        tmp.path().join("0001_zz_tbl.down.json"),
        json!({
            "schema_version": 1,
            "id": "0001_zz_tbl",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": "sql",
                "statement": format!("CREATE TABLE IF NOT EXISTS {tbl} (id INTEGER PRIMARY KEY)")
            }],
            "downgrade": [
                {
                    "kind": "raw",
                    "dialect": "sql",
                    "statement": format!("DROP TABLE IF EXISTS {tbl}"),
                    "safety": "destructive"
                },
                {
                    "kind": "raw",
                    "dialect": "sql",
                    "statement": "SELECT * FROM zz_fix1202_missing_gate_tbl",
                    "safety": "caution"
                }
            ]
        })
        .to_string(),
    )
    .unwrap();
    // Use JSON file only (remove .up.sql so ID doesn't collide).
    fs::remove_file(tmp.path().join("0001_zz_tbl.up.sql")).unwrap();
    fs::rename(
        tmp.path().join("0001_zz_tbl.down.json"),
        tmp.path().join("0001_zz_tbl.json"),
    )
    .unwrap();

    // F3: --read-only must NOT create __voyager_migrations / lock / progress tables on PG19!
    let (_, ro_err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--read-only",
    ]);
    assert_eq!(ro_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");
    let mut check_conn = connect_any(&uri).await.unwrap();
    for tbl_name in [
        "__voyager_migrations",
        "__voyager_migration_lock",
        "__voyager_migration_progress",
    ] {
        let reg = check_conn
            .execute_with_mode(
                &format!("SELECT to_regclass('{tbl_name}')::text"),
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(
            reg.result_rows.as_ref().unwrap()[0][0],
            ResultValue::Null,
            "{tbl_name} must not exist after --read-only refusal"
        );
    }
    let _ = check_conn.close().await;

    // F3: a dry run with --read-only previews the plan instead of being refused.
    let dry_ro = cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--dry-run",
        "--read-only",
    ]);
    assert_eq!(dry_ro["dry_run"], Value::Bool(true));
    assert_eq!(dry_ro["plan"]["revisions"].as_array().unwrap().len(), 1);
    let dry_ro_down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--dry-run",
        "--read-only",
    ]);
    assert_eq!(dry_ro_down["dry_run"], Value::Bool(true));

    // F4: unknown downgrade targets fail at base in both apply and plan.
    let (_, unknown_down) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "no_such_rev",
        "--yes",
    ]);
    assert_eq!(unknown_down["code"], "MIGRATION_ERROR");
    assert!(
        unknown_down["message"]
            .as_str()
            .unwrap()
            .contains("Target revision 'no_such_rev' does not exist"),
        "{unknown_down}"
    );
    let (_, unknown_plan) = cli_err_json(&[
        "migrate",
        "plan",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--direction",
        "downgrade",
        "--to",
        "no_such_rev",
    ]);
    assert_eq!(unknown_plan["code"], "MIGRATION_ERROR");

    // Apply rev 1, then run `downgrade --to base` which fails at step 1, fix step 1 (create missing table), and `--resume`!
    cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);

    // F7: --check reports the missing manifest and --allow-missing-sum opts out.
    let (_, missing_sum) =
        cli_err_json(&["migrate", "status", "--uri", &uri, "--dir", dir, "--check"]);
    assert_eq!(missing_sum["code"], "MIGRATION_CHECK_FAILED");
    assert!(
        missing_sum["message"]
            .as_str()
            .unwrap()
            .contains("missing voyager.sum checksum manifest"),
        "{missing_sum}"
    );
    cli_ok_json(&[
        "migrate",
        "status",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--check",
        "--allow-missing-sum",
    ]);

    // F6: --force releases a lock even when --owner names a different holder.
    let parsed_uri = ParsedUri::parse(&uri).unwrap();
    acquire_migration_lock(&parsed_uri, None, "zz_fix576_holder", 60)
        .await
        .unwrap();
    let unlocked = cli_ok_json(&[
        "migrate", "unlock", "--uri", &uri, "--owner", "wrong", "--force",
    ]);
    assert_eq!(unlocked["released"], Value::Bool(true), "{unlocked}");
    assert_eq!(unlocked["forced"], Value::Bool(true), "{unlocked}");
    release_migration_lock(&parsed_uri, None, "zz_fix576_holder")
        .await
        .unwrap();
    let (_, down_fail) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
        "--yes",
    ]);
    // SQLSTATE 42P01 ("relation ... does not exist") maps to UNKNOWN_NODE_LABEL via SEMANTIC_PATTERNS.
    assert_eq!(down_fail["code"], "UNKNOWN_NODE_LABEL");

    let mut gate_conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut gate_conn,
        "CREATE TABLE IF NOT EXISTS zz_fix1202_missing_gate_tbl (id INTEGER)",
    )
    .await;
    let _ = gate_conn.close().await;

    // F2: `downgrade --to base --resume` MUST resume cleanly to base without target mismatch!
    let resumed = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--resume",
        "--allow-destructive",
    ]);
    assert_eq!(resumed["current_revision"], Value::Null);
    assert_eq!(resumed["resumed_from_step"], json!(1));

    let mut drop_gate = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut drop_gate,
        "DROP TABLE IF EXISTS zz_fix1202_missing_gate_tbl",
    )
    .await;
    let _ = drop_gate.close().await;
    cleanup_pg(&uri, None, &[&tbl], "").await;
}

#[tokio::test]
async fn live_neo4j_and_pg19_offline_plan_hash_parity_and_mismatch() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }

    // 1. Neo4j: offline `plan --dialect neo4j_community --database neo4j` == online `apply --uri .../neo4j --plan-hash`.
    {
        let _guard = acquire_neo4j_test_guard().await;
        let uri = format!("bolt://neo4j:voyagerpass123@{}:7687/neo4j", host());
        let lbl = format!("ZzFix1204ParityN4j{}", std::process::id());
        cleanup_neo4j(&uri, &[&lbl]).await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        write_rev(
            tmp.path(),
            &json!({
                "schema_version": 1,
                "id": "0001_zz_parity_n4j",
                "parent": null,
                "upgrade": [{
                    "kind": "create_node",
                    "name": lbl,
                    "labels": [lbl],
                    "properties": {"uid": {"type": "STRING", "unique": true}}
                }],
                "downgrade": [{
                    "kind": "drop_node",
                    "name": lbl,
                    "labels": [lbl],
                    "properties": {"uid": {"type": "STRING", "unique": true}}
                }]
            }),
        );
        cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);

        let off_plan = cli_ok_json(&[
            "migrate",
            "plan",
            "--dir",
            dir,
            "--dialect",
            "neo4j_community",
            "--database",
            "neo4j",
        ]);
        assert_eq!(off_plan["database"], "neo4j");
        let off_hash = off_plan["plan_hash"].as_str().unwrap().to_string();

        let applied = cli_ok_json(&[
            "migrate",
            "apply",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--plan-hash",
            &off_hash,
        ]);
        assert_eq!(applied["applied_revisions"], json!(["0001_zz_parity_n4j"]));

        let down = cli_ok_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--allow-destructive",
        ]);
        assert_eq!(down["current_revision"], Value::Null);
        cleanup_neo4j(&uri, &[&lbl]).await;
    }

    // 2. PG19: offline `plan --dialect postgres19 --database voyager_graph` == online `apply --uri .../voyager_graph --plan-hash`,
    // and offline default ("postgres") vs online ("voyager_graph") names both databases in error.
    {
        let _guard = acquire_pg19_test_guard().await;
        let uri = format!(
            "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
            host()
        );
        let tbl = format!("zz_fix1204_parity_pg_{}", std::process::id());
        cleanup_pg(&uri, None, &[&tbl], "").await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        write_rev(
            tmp.path(),
            &json!({
                "schema_version": 1,
                "id": "0001_zz_parity_pg",
                "parent": null,
                "upgrade": [{
                    "kind": "create_node",
                    "name": tbl,
                    "labels": [tbl],
                    "primary_key": "id",
                    "properties": {"id": {"type": "STRING", "primary_key": true}}
                }],
                "downgrade": [{
                    "kind": "drop_node",
                    "name": tbl,
                    "labels": [tbl],
                    "primary_key": "id",
                    "properties": {"id": {"type": "STRING", "primary_key": true}}
                }]
            }),
        );
        cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);

        let off_default =
            cli_ok_json(&["migrate", "plan", "--dir", dir, "--dialect", "postgres19"]);
        assert_eq!(off_default["database"], "postgres");
        let default_hash = off_default["plan_hash"].as_str().unwrap().to_string();

        let (_, mismatch_err) = cli_err_json(&[
            "migrate",
            "apply",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--plan-hash",
            &default_hash,
        ]);
        assert_eq!(mismatch_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");
        let msg = mismatch_err["message"].as_str().unwrap_or("");
        assert!(msg.contains("postgres"), "expected 'postgres' in {msg}");
        assert!(
            msg.contains("voyager_graph"),
            "expected 'voyager_graph' in {msg}"
        );

        let off_vg = cli_ok_json(&[
            "migrate",
            "plan",
            "--dir",
            dir,
            "--dialect",
            "postgres19",
            "--database",
            "voyager_graph",
        ]);
        assert_eq!(off_vg["database"], "voyager_graph");
        let vg_hash = off_vg["plan_hash"].as_str().unwrap().to_string();

        let applied = cli_ok_json(&[
            "migrate",
            "apply",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--plan-hash",
            &vg_hash,
        ]);
        assert_eq!(applied["applied_revisions"], json!(["0001_zz_parity_pg"]));

        let down = cli_ok_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--allow-destructive",
        ]);
        assert_eq!(down["current_revision"], Value::Null);
        cleanup_pg(&uri, None, &[&tbl], "").await;
    }
}

#[tokio::test]
async fn live_pg19_and_neo4j_failing_raw_secret_redacted_from_logs_and_progress() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    if !require_or_skip("Neo4j", 7687) {
        return;
    }

    // PG19 failing raw statement containing a planted secret literal.
    {
        let _guard = acquire_pg19_test_guard().await;
        let uri = format!(
            "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
            host()
        );
        cleanup_pg(&uri, None, &[], "").await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        let secret = "PLANTED_PG_RAW_SECRET_N3_999";
        write_rev(
            tmp.path(),
            &json!({
                "schema_version": 1,
                "id": "0001_zz_pg_fail",
                "parent": null,
                "upgrade": [{
                    "kind": "raw",
                    "dialect": "sql",
                    "statement": format!("SELECT 1 FROM '{secret}'")
                }],
                "downgrade": []
            }),
        );
        let out = run_cli(&[
            "-vv", "migrate", "apply", "--uri", &uri, "--dir", dir, "--format", "json",
        ]);
        assert!(!out.status.success());
        let stdout_s = String::from_utf8_lossy(&out.stdout);
        let stderr_s = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout_s.contains(secret), "{stdout_s}");
        assert!(!stderr_s.contains(secret), "{stderr_s}");
        assert!(stderr_s.contains("SQLSTATE 42601"), "{stderr_s}");

        let mut conn = connect_any(&uri).await.unwrap();
        let res = conn
            .execute_with_mode(
                "SELECT last_error FROM \"__voyager_migration_progress\" WHERE revision_id = '0001_zz_pg_fail'",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        let last_err = match &res.result_rows.as_ref().unwrap()[0][0] {
            ResultValue::Str(s) => s.to_string(),
            other => panic!("expected string last_error, got {other:?}"),
        };
        let _ = conn.close().await;
        assert!(!last_err.contains(secret), "{last_err}");
        assert!(!last_err.contains("LINE 1:"), "{last_err}");
        assert!(last_err.contains("SQLSTATE 42601"), "{last_err}");
        cleanup_pg(&uri, None, &[], "").await;
    }

    // Neo4j failing raw statement containing a planted secret literal.
    {
        let _guard = acquire_neo4j_test_guard().await;
        let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
        cleanup_neo4j(&uri, &[]).await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        let secret = "PLANTED_NEO4J_RAW_SECRET_N3_999";
        write_rev(
            tmp.path(),
            &json!({
                "schema_version": 1,
                "id": "0001_zz_n4j_fail",
                "parent": null,
                "upgrade": [{
                    "kind": "raw",
                    "dialect": "cypher",
                    "statement": format!("RETURN '{secret}' +")
                }],
                "downgrade": []
            }),
        );
        let out = run_cli(&[
            "-vv", "migrate", "apply", "--uri", &uri, "--dir", dir, "--format", "json",
        ]);
        assert!(!out.status.success());
        let stdout_s = String::from_utf8_lossy(&out.stdout);
        let stderr_s = String::from_utf8_lossy(&out.stderr);
        assert!(!stdout_s.contains(secret), "{stdout_s}");
        assert!(!stderr_s.contains(secret), "{stderr_s}");
        assert!(stderr_s.contains("SyntaxError"), "{stderr_s}");

        let mut conn = connect_any(&uri).await.unwrap();
        let res = conn
            .execute_with_mode(
                "MATCH (p:__VoyagerMigrationProgress {revision_id: '0001_zz_n4j_fail'}) RETURN p.last_error",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        let last_err = match &res.result_rows.as_ref().unwrap()[0][0] {
            ResultValue::Str(s) => s.to_string(),
            other => panic!("expected string last_error, got {other:?}"),
        };
        let _ = conn.close().await;
        assert!(!last_err.contains(secret), "{last_err}");
        assert!(last_err.contains("SyntaxError"), "{last_err}");
        cleanup_neo4j(&uri, &[]).await;
    }
}

#[tokio::test]
async fn live_pg19_and_neo4j_protected_stale_progress_read_only_and_clear_count() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    if !require_or_skip("Neo4j", 7687) {
        return;
    }

    // 1. PG19: protected refusal with settled stale progress writes NO lock and leaves progress intact;
    // progress clear counts deleted rows accurately; read_only profile blocks unlock/progress clear unless overridden.
    {
        let _guard = acquire_pg19_test_guard().await;
        let uri = format!(
            "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
            host()
        );
        let tbl = format!("zz_fix1204_n5n6_pg_{}", std::process::id());
        cleanup_pg(&uri, None, &[&tbl], "").await;

        let tmp = tempdir().unwrap();
        let dir = tmp.path().to_str().unwrap();
        write_rev(
            tmp.path(),
            &json!({
                "schema_version": 1,
                "id": "0001_zz_init",
                "parent": null,
                "upgrade": [{
                    "kind": "create_node",
                    "name": tbl,
                    "labels": [tbl],
                    "primary_key": "id",
                    "properties": {"id": {"type": "STRING", "primary_key": true}}
                }],
                "downgrade": [{
                    "kind": "drop_node",
                    "name": tbl,
                    "labels": [tbl],
                    "primary_key": "id",
                    "properties": {"id": {"type": "STRING", "primary_key": true}}
                }]
            }),
        );
        cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);

        // Inject settled stale progress for 0001_zz_init and drop lock table to prove protected refusal writes nothing.
        let mut conn = connect_any(&uri).await.unwrap();
        exec_ignore(
            &mut conn,
            "DROP TABLE IF EXISTS \"__voyager_migration_lock\"",
        )
        .await;
        exec_ignore(
            &mut conn,
            "INSERT INTO \"__voyager_migration_progress\" \
             (revision_id, direction, checksum, plan_hash, completed_steps, total_steps, status, updated_at_ms) \
             VALUES ('0001_zz_init', 'upgrade', 'c', 'stale', 1, 1, 'in_progress', 2000) \
             ON CONFLICT (revision_id) DO UPDATE SET status = 'in_progress', updated_at_ms = 2000",
        )
        .await;
        let _ = conn.close().await;

        let (_, prot_err) = cli_err_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--protected",
            "--yes",
        ]);
        assert_eq!(prot_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

        let mut check_conn = connect_any(&uri).await.unwrap();
        let lock_reg = check_conn
            .execute_with_mode(
                "SELECT to_regclass('__voyager_migration_lock')::text",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(
            lock_reg.result_rows.as_ref().unwrap()[0][0],
            ResultValue::Null,
            "protected refusal must not create lock table even with settled stale progress"
        );
        let prog_cnt = check_conn
            .execute_with_mode(
                "SELECT count(*) FROM \"__voyager_migration_progress\" WHERE revision_id = '0001_zz_init'",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(
            prog_cnt.result_rows.as_ref().unwrap()[0][0],
            ResultValue::Int(1)
        );

        // Multi-row progress clear count (N6): insert older non-latest row and verify exact counts.
        exec_ignore(
            &mut check_conn,
            "INSERT INTO \"__voyager_migration_progress\" \
             (revision_id, direction, checksum, plan_hash, completed_steps, total_steps, status, updated_at_ms) \
             VALUES ('0000_zz_older', 'upgrade', 'c', 'h', 0, 1, 'failed', 1000)",
        )
        .await;
        let _ = check_conn.close().await;

        let cleared_older = cli_ok_json(&[
            "migrate",
            "progress",
            "clear",
            "--uri",
            &uri,
            "--revision",
            "0000_zz_older",
        ]);
        assert_eq!(cleared_older["cleared"], json!(1));

        let mut reinject = connect_any(&uri).await.unwrap();
        exec_ignore(
            &mut reinject,
            "INSERT INTO \"__voyager_migration_progress\" \
             (revision_id, direction, checksum, plan_hash, completed_steps, total_steps, status, updated_at_ms) \
             VALUES ('0000_zz_older', 'upgrade', 'c', 'h', 0, 1, 'failed', 1000)",
        )
        .await;
        let _ = reinject.close().await;
        let cleared_all = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_all["cleared"], json!(2));

        // read_only profile blocks unlock and progress clear unless --no-read-only is passed.
        let parsed_uri = ParsedUri::parse(&uri).unwrap();
        acquire_migration_lock(&parsed_uri, None, "ro-lock-holder", 30)
            .await
            .unwrap();
        let mut prog_conn = connect_any(&uri).await.unwrap();
        exec_ignore(
            &mut prog_conn,
            "INSERT INTO \"__voyager_migration_progress\" \
             (revision_id, direction, checksum, plan_hash, completed_steps, total_steps, status, updated_at_ms) \
             VALUES ('0001_zz_init', 'upgrade', 'c', 'h', 0, 1, 'failed', 1000)",
        )
        .await;
        let _ = prog_conn.close().await;

        let ro_uri = format!("postgresql://{}:5456/voyager_graph", host());
        fs::write(
            tmp.path().join("voyager.toml"),
            format!(
                "[profiles.ro]\nuri = \"{ro_uri}\"\nusername = \"postgres\"\npassword_env = \"VOYAGER_ZZ_FIX1204_PG_PASSWORD\"\nread_only = true\n"
            ),
        )
        .unwrap();
        let run_in_repo = |args: &[&str]| {
            Command::new(bin())
                .current_dir(tmp.path())
                .args(args)
                .env("HOME", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
                .env("VOYAGER_ZZ_FIX1204_PG_PASSWORD", "voyagerpass123")
                .env_remove("VOYAGER_URI")
                .env_remove("VOYAGER_PROFILE")
                .output()
                .unwrap()
        };
        let ro_unlock = run_in_repo(&[
            "migrate",
            "unlock",
            "--profile",
            "ro",
            "--force",
            "--format",
            "json",
        ]);
        assert!(!ro_unlock.status.success());
        let ro_unlock_err: Value = serde_json::from_slice(&ro_unlock.stderr).unwrap();
        assert_eq!(ro_unlock_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

        let ro_clear = run_in_repo(&[
            "migrate",
            "progress",
            "clear",
            "--profile",
            "ro",
            "--format",
            "json",
        ]);
        assert!(!ro_clear.status.success());
        let ro_clear_err: Value = serde_json::from_slice(&ro_clear.stderr).unwrap();
        assert_eq!(ro_clear_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

        let ok_unlock = run_in_repo(&[
            "migrate",
            "unlock",
            "--profile",
            "ro",
            "--no-read-only",
            "--force",
            "--yes",
            "--format",
            "json",
        ]);
        assert!(ok_unlock.status.success());
        let ok_unlock_val: Value = serde_json::from_slice(&ok_unlock.stdout).unwrap();
        assert_eq!(ok_unlock_val["released"], Value::Bool(true));

        let ok_clear = run_in_repo(&[
            "migrate",
            "progress",
            "clear",
            "--profile",
            "ro",
            "--no-read-only",
            "--yes",
            "--format",
            "json",
        ]);
        assert!(ok_clear.status.success());
        let ok_clear_val: Value = serde_json::from_slice(&ok_clear.stdout).unwrap();
        assert_eq!(ok_clear_val["cleared"], json!(1));

        cli_ok_json(&[
            "migrate",
            "downgrade",
            "--uri",
            &uri,
            "--dir",
            dir,
            "--to",
            "base",
            "--allow-destructive",
        ]);
        cleanup_pg(&uri, None, &[&tbl], "").await;
    }

    // 2. Neo4j: multi-node progress clear counts accurately.
    {
        let _guard = acquire_neo4j_test_guard().await;
        let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
        cleanup_neo4j(&uri, &[]).await;
        let mut conn = connect_any(&uri).await.unwrap();
        exec_ignore(
            &mut conn,
            "CREATE (:__VoyagerMigrationProgress {revision_id: 'r_old', updated_at_ms: 100}), \
             (:__VoyagerMigrationProgress {revision_id: 'r_new', updated_at_ms: 200})",
        )
        .await;
        let _ = conn.close().await;

        let cleared_one = cli_ok_json(&[
            "migrate",
            "progress",
            "clear",
            "--uri",
            &uri,
            "--revision",
            "r_old",
        ]);
        assert_eq!(cleared_one["cleared"], json!(1));
        let cleared_rest = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_rest["cleared"], json!(1));
        let cleared_zero = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_zero["cleared"], json!(0));
        cleanup_neo4j(&uri, &[]).await;
    }
}

#[tokio::test]
async fn live_graph_finalization_null_branches_neo4j_memgraph_falkordb() {
    let run_null_branch_checks = |uri_str: String, graph_name: Option<String>| async move {
        let parsed = ParsedUri::parse(&uri_str).unwrap();
        let rev_id = format!("zz_fix1204_n7_{}", std::process::id());

        // 1. Upgrade finalization when NO progress node exists (OPTIONAL MATCH p IS NULL -> DELETE p).
        __test_finalize_revision_bookkeeping(
            &parsed,
            graph_name.as_deref(),
            MigrationDirection::Upgrade,
            &rev_id,
            None,
            "sha256:n7test",
            1,
        )
        .await
        .expect("upgrade finalization with null progress node must succeed");

        let mut conn = connect_any(&uri_str).await.unwrap();
        let res = conn
            .execute_with_mode(
                &format!("MATCH (m:__VoyagerMigration {{id: '{rev_id}'}}) RETURN count(m)"),
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(res.result_rows.as_ref().unwrap()[0][0], ResultValue::Int(1));
        let _ = conn.close().await;

        // 2. Downgrade finalization when m exists and NO progress node exists (p IS NULL -> DELETE m, p).
        __test_finalize_revision_bookkeeping(
            &parsed,
            graph_name.as_deref(),
            MigrationDirection::Downgrade,
            &rev_id,
            None,
            "sha256:n7test",
            1,
        )
        .await
        .expect("downgrade finalization with null progress node must succeed");

        // 3. Downgrade finalization when NEITHER m nor p exists (m IS NULL, p IS NULL -> DELETE m, p).
        __test_finalize_revision_bookkeeping(
            &parsed,
            graph_name.as_deref(),
            MigrationDirection::Downgrade,
            &rev_id,
            None,
            "sha256:n7test",
            1,
        )
        .await
        .expect("downgrade finalization with neither node must succeed");
    };

    if require_or_skip("Neo4j", 7687) {
        let _guard = acquire_neo4j_test_guard().await;
        let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
        cleanup_neo4j(&uri, &[]).await;
        run_null_branch_checks(uri.clone(), None).await;
        cleanup_neo4j(&uri, &[]).await;
    }

    if require_or_skip("Memgraph", 7688) {
        let _guard = acquire_memgraph_test_guard().await;
        let uri = format!("bolt://{}:7688", host());
        cleanup_memgraph(&uri, &[]).await;
        run_null_branch_checks(uri.clone(), None).await;
        cleanup_memgraph(&uri, &[]).await;
    }

    if require_or_skip("FalkorDB", 6379) {
        let graph = format!("zz_fix1204_n7_fk_{}", std::process::id());
        let uri = format!("redis://{}:6379?graph={graph}", host());
        if let Ok(mut conn) = connect_any(&uri).await {
            exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
            let _ = conn.close().await;
        }
        run_null_branch_checks(uri.clone(), Some(graph.clone())).await;
        if let Ok(mut conn) = connect_any(&uri).await {
            exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
            let _ = conn.close().await;
        }
    }
}

#[test]
fn require_or_skip_with_fails_on_closed_port_when_live_required() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    assert!(!require_or_skip_with(
        "ClosedTestEngine",
        closed_port,
        false
    ));
    let panicked =
        std::panic::catch_unwind(|| require_or_skip_with("ClosedTestEngine", closed_port, true));
    assert!(
        panicked.is_err(),
        "expected panic when VOYAGER_LIVE_REQUIRED is active"
    );
}

#[tokio::test]
async fn live_falkordb_and_memgraph_progress_clear_counts() {
    if !require_or_skip("Memgraph", 7688) {
        return;
    }
    if !require_or_skip("FalkorDB", 6379) {
        return;
    }

    // 1. Memgraph: multi-node progress clear counts accurately.
    {
        let _guard = acquire_memgraph_test_guard().await;
        let uri = format!("bolt://{}:7688", host());
        cleanup_memgraph(&uri, &[]).await;
        let mut conn = connect_any(&uri).await.unwrap();
        exec_ignore(
            &mut conn,
            "CREATE (:__VoyagerMigrationProgress {revision_id: 'zz_fix1206_mg_old', updated_at_ms: 100}), \
             (:__VoyagerMigrationProgress {revision_id: 'zz_fix1206_mg_new', updated_at_ms: 200})",
        )
        .await;
        let _ = conn.close().await;

        let cleared_one = cli_ok_json(&[
            "migrate",
            "progress",
            "clear",
            "--uri",
            &uri,
            "--revision",
            "zz_fix1206_mg_old",
        ]);
        assert_eq!(cleared_one["cleared"], json!(1));
        let cleared_rest = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_rest["cleared"], json!(1));
        let cleared_zero = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_zero["cleared"], json!(0));
        cleanup_memgraph(&uri, &[]).await;
    }

    // 2. FalkorDB: multi-node progress clear counts accurately.
    {
        let graph = format!("zz_fix1206_fk_clear_{}", std::process::id());
        let uri = format!("redis://{}:6379?graph={graph}", host());
        if let Ok(mut conn) = connect_any(&uri).await {
            exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
            exec_ignore(
                &mut conn,
                "CREATE (:__VoyagerMigrationProgress {revision_id: 'zz_fix1206_fk_old', updated_at_ms: 100}), \
                 (:__VoyagerMigrationProgress {revision_id: 'zz_fix1206_fk_new', updated_at_ms: 200})",
            )
            .await;
            let _ = conn.close().await;
        }

        let cleared_one = cli_ok_json(&[
            "migrate",
            "progress",
            "clear",
            "--uri",
            &uri,
            "--revision",
            "zz_fix1206_fk_old",
        ]);
        assert_eq!(cleared_one["cleared"], json!(1));
        let cleared_rest = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_rest["cleared"], json!(1));
        let cleared_zero = cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
        assert_eq!(cleared_zero["cleared"], json!(0));

        if let Ok(mut conn) = connect_any(&uri).await {
            exec_ignore(&mut conn, &format!("GRAPH.DELETE {graph}")).await;
            let _ = conn.close().await;
        }
    }
}

#[tokio::test]
async fn live_falkordb_and_age_target_identity_parity_and_database_retarget() {
    if !require_or_skip("FalkorDB", 6379) {
        return;
    }
    if !require_or_skip("Apache AGE", 5455) {
        return;
    }

    // 1. FalkorDB: profile with ?graph=g, path /g, and --database h retargeting.
    {
        let pid = std::process::id();
        let g_query = format!("zz_fix1206_fk_q_{pid}");
        let g_path = format!("zz_fix1206_fk_p_{pid}");
        let g_retarget = format!("zz_fix1206_fk_h_{pid}");
        let tag = format!("ZzFix1206FkPar{pid}");

        for g in [&g_query, &g_path, &g_retarget] {
            let u = format!("redis://{}:6379?graph={g}", host());
            if let Ok(mut conn) = connect_any(&u).await {
                exec_ignore(&mut conn, &format!("GRAPH.DELETE {g}")).await;
                let _ = conn.close().await;
            }
        }

        let tmp = tempdir().unwrap();
        let mig_dir = tmp.path().join("migrations");
        fs::create_dir_all(&mig_dir).unwrap();
        write_rev(
            &mig_dir,
            &json!({
                "schema_version": 1,
                "id": "0001_zz_fk_par",
                "parent": null,
                "upgrade": [{
                    "kind": "create_node",
                    "name": tag,
                    "labels": [tag],
                    "properties": {"uid": {"type": "STRING", "unique": true}}
                }],
                "downgrade": [{
                    "kind": "drop_node",
                    "name": tag,
                    "labels": [tag],
                    "properties": {"uid": {"type": "STRING", "unique": true}}
                }]
            }),
        );
        let dir = mig_dir.to_str().unwrap();
        cli_ok_json(&["migrate", "validate", "--dir", dir, "--write-sum"]);

        fs::write(
            tmp.path().join("voyager.toml"),
            format!(
                "[profiles.fk_query]\nuri = \"redis://{}:6379?graph={g_query}\"\ndialect = \"falkordb\"\n\
                 [profiles.fk_path]\nuri = \"redis://{}:6379/{g_path}\"\ndialect = \"falkordb\"\n",
                host(),
                host()
            ),
        )
        .unwrap();

        let run_in_repo = |args: &[&str]| {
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
            assert!(
                out.status.success(),
                "failed {:?}\nstdout: {}\nstderr: {}",
                args,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };

        // (a) ?graph= profile: offline plan == online apply.
        let off_q = run_in_repo(&[
            "migrate",
            "plan",
            "--profile",
            "fk_query",
            "--dialect",
            "falkordb",
            "--format",
            "json",
        ]);
        assert_eq!(off_q["graph_name"], g_query);
        assert_eq!(off_q["database"], g_query);
        let off_q_hash = off_q["plan_hash"].as_str().unwrap().to_string();
        let on_q = run_in_repo(&[
            "migrate",
            "apply",
            "--profile",
            "fk_query",
            "--plan-hash",
            &off_q_hash,
            "--format",
            "json",
        ]);
        assert_eq!(on_q["plan"]["plan_hash"], off_q_hash);
        assert_eq!(on_q["applied_revisions"], json!(["0001_zz_fk_par"]));

        // (b) path /g profile: offline plan == online apply.
        let off_p = run_in_repo(&[
            "migrate",
            "plan",
            "--profile",
            "fk_path",
            "--dialect",
            "falkordb",
            "--format",
            "json",
        ]);
        assert_eq!(off_p["graph_name"], g_path);
        assert_eq!(off_p["database"], g_path);
        let off_p_hash = off_p["plan_hash"].as_str().unwrap().to_string();
        let on_p = run_in_repo(&[
            "migrate",
            "apply",
            "--profile",
            "fk_path",
            "--plan-hash",
            &off_p_hash,
            "--format",
            "json",
        ]);
        assert_eq!(on_p["plan"]["plan_hash"], off_p_hash);
        assert_eq!(on_p["applied_revisions"], json!(["0001_zz_fk_par"]));

        // (c) --graph-name h on a ?graph=g profile retargets BOTH the plan hash and
        // the actual execution graph to h; --database is only a fallback when no
        // graph name is otherwise set.
        let off_database_fallback = run_in_repo(&[
            "migrate",
            "plan",
            "--profile",
            "fk_query",
            "--dialect",
            "falkordb",
            "--database",
            &g_retarget,
            "--format",
            "json",
        ]);
        assert_eq!(off_database_fallback["graph_name"], g_query);
        assert_eq!(off_database_fallback["plan_hash"], off_q_hash);

        let off_retarget = run_in_repo(&[
            "migrate",
            "plan",
            "--profile",
            "fk_query",
            "--dialect",
            "falkordb",
            "--graph-name",
            &g_retarget,
            "--format",
            "json",
        ]);
        assert_eq!(off_retarget["graph_name"], g_retarget);
        assert_eq!(off_retarget["database"], g_retarget);
        let retarget_hash = off_retarget["plan_hash"].as_str().unwrap().to_string();
        let on_retarget = run_in_repo(&[
            "migrate",
            "apply",
            "--profile",
            "fk_query",
            "--graph-name",
            &g_retarget,
            "--plan-hash",
            &retarget_hash,
            "--format",
            "json",
        ]);
        assert_eq!(on_retarget["plan"]["plan_hash"], retarget_hash);
        assert_eq!(on_retarget["applied_revisions"], json!(["0001_zz_fk_par"]));

        // Verify g_retarget actually holds the applied migration node!
        let check_uri = format!("redis://{}:6379?graph={g_retarget}", host());
        let mut check_conn = connect_any(&check_uri).await.unwrap();
        let rows = check_conn
            .execute_with_mode(
                "MATCH (m:__VoyagerMigration) RETURN m.id AS id",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(rows.result_rows.as_ref().map(|r| r.len()), Some(1));
        let _ = check_conn.close().await;

        for g in [&g_query, &g_path, &g_retarget] {
            let u = format!("redis://{}:6379?graph={g}", host());
            if let Ok(mut conn) = connect_any(&u).await {
                exec_ignore(&mut conn, &format!("GRAPH.DELETE {g}")).await;
                let _ = conn.close().await;
            }
        }
    }

    // 2. AGE: ?graph= profile offline plan == online apply.
    {
        let _guard = acquire_age_test_guard().await;
        let pid = std::process::id();
        let age_graph = format!("zz_fix1206_age_g_{pid}");
        let table = format!("zz_fix1206_age_tbl_{pid}");
        let cleanup_uri = format!(
            "postgresql://postgres:voyagerpass123@{}:5455/voyager_graph",
            host()
        );
        cleanup_pg(&cleanup_uri, None, &[&table], "public.").await;

        let tmp = tempdir().unwrap();
        let mig_dir = tmp.path().join("migrations");
        fs::create_dir_all(&mig_dir).unwrap();
        write_rev(
            &mig_dir,
            &json!({
                "schema_version": 1,
                "id": "0001_zz_age_par",
                "parent": null,
                "upgrade": [{
                    "kind": "raw",
                    "dialect": "age",
                    "statement": format!("CREATE TABLE IF NOT EXISTS public.\"{table}\" (id TEXT PRIMARY KEY);")
                }],
                "downgrade": [{
                    "kind": "raw",
                    "dialect": "age",
                    "statement": format!("DROP TABLE IF EXISTS public.\"{table}\";")
                }]
            }),
        );
        cli_ok_json(&[
            "migrate",
            "validate",
            "--dir",
            mig_dir.to_str().unwrap(),
            "--write-sum",
        ]);
        fs::write(
            tmp.path().join("voyager.toml"),
            format!(
                "[profiles.age_g]\nuri = \"age://postgres@{}:5455/voyager_graph?graph={age_graph}\"\npassword_env = \"VOYAGER_ZZ_FIX1206_AGE_PASSWORD\"\ndialect = \"age\"\n",
                host()
            ),
        )
        .unwrap();

        let run_age = |args: &[&str]| {
            let out = Command::new(bin())
                .current_dir(tmp.path())
                .args(args)
                .env("HOME", tmp.path())
                .env("XDG_CONFIG_HOME", tmp.path().join("xdg"))
                .env("VOYAGER_ZZ_FIX1206_AGE_PASSWORD", "voyagerpass123")
                .env_remove("VOYAGER_URI")
                .env_remove("VOYAGER_PROFILE")
                .env_remove("VOYAGER_DIALECT")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "failed {:?}\nstdout: {}\nstderr: {}",
                args,
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };

        let off_age = run_age(&[
            "migrate",
            "plan",
            "--profile",
            "age_g",
            "--dialect",
            "age",
            "--format",
            "json",
        ]);
        assert_eq!(off_age["graph_name"], age_graph);
        assert_eq!(off_age["database"], "voyager_graph");
        let off_hash = off_age["plan_hash"].as_str().unwrap().to_string();

        let on_age = run_age(&[
            "migrate",
            "apply",
            "--profile",
            "age_g",
            "--plan-hash",
            &off_hash,
            "--format",
            "json",
        ]);
        assert_eq!(on_age["plan"]["plan_hash"], off_hash);
        assert_eq!(on_age["applied_revisions"], json!(["0001_zz_age_par"]));

        run_age(&[
            "migrate",
            "downgrade",
            "--profile",
            "age_g",
            "--to",
            "base",
            "--allow-destructive",
            "--yes",
            "--format",
            "json",
        ]);
        cleanup_pg(&cleanup_uri, None, &[&table], "public.").await;
    }
}

#[tokio::test]
async fn live_pg19_protected_refusal_with_non_settled_progress_never_takes_lock() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    let tbl = format!("zz_fix1206_f8_pg_{}", std::process::id());
    cleanup_pg(&uri, None, &[&tbl], "").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_init",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": tbl,
                "labels": [tbl],
                "primary_key": "id",
                "properties": {"id": {"type": "STRING", "primary_key": true}}
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": tbl,
                "labels": [tbl],
                "primary_key": "id",
                "properties": {"id": {"type": "STRING", "primary_key": true}}
            }]
        }),
    );
    cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", dir]);

    // Inject a NON-SETTLED progress row (applying downgrade) and drop the lock table.
    let mut conn = connect_any(&uri).await.unwrap();
    exec_ignore(
        &mut conn,
        "DROP TABLE IF EXISTS \"__voyager_migration_lock\"",
    )
    .await;
    exec_ignore(
        &mut conn,
        "INSERT INTO \"__voyager_migration_progress\" \
         (revision_id, direction, checksum, plan_hash, completed_steps, total_steps, status, updated_at_ms) \
         VALUES ('0001_zz_init', 'downgrade', 'c', 'stale', 0, 1, 'applying', 2000) \
         ON CONFLICT (revision_id) DO UPDATE SET direction = 'downgrade', status = 'applying', updated_at_ms = 2000",
    )
    .await;
    let _ = conn.close().await;

    let (_, prot_err) = cli_err_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--protected",
        "--yes",
    ]);
    assert_eq!(prot_err["code"], "MIGRATION_GUARDRAIL_BLOCKED");

    let mut check_conn = connect_any(&uri).await.unwrap();
    let lock_reg = check_conn
        .execute_with_mode(
            "SELECT to_regclass('__voyager_migration_lock')::text",
            &HashMap::new(),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        lock_reg.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Null,
        "protected refusal with non-settled progress must not create lock table"
    );
    let _ = check_conn.close().await;

    cli_ok_json(&["migrate", "progress", "clear", "--uri", &uri]);
    cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        dir,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    cleanup_pg(&uri, None, &[&tbl], "").await;
}

#[test]
fn parse_live_required_matches_python_case_insensitively() {
    for truthy in ["1", "true", "True", "TRUE", "yes", "Yes", "YES", " True "] {
        assert!(
            parse_live_required(Some(truthy)),
            "expected '{truthy}' to be truthy"
        );
    }
    for falsy in ["", "0", "false", "False", "no", "NO", "maybe"] {
        assert!(
            !parse_live_required(Some(falsy)),
            "expected '{falsy}' to be falsy"
        );
    }
    assert!(!parse_live_required(None));
}

#[tokio::test]
async fn live_pg19_invalid_input_syntax_double_quoted_value_redacted_from_logs_and_progress() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    cleanup_pg(&uri, None, &[], "").await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    let secret = "ZZ_FIX1207_PLANTED_VALUE_SECRET_999";
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_fix1207_pg_cast_fail",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": "sql",
                "statement": format!("SELECT '{secret}'::int")
            }],
            "downgrade": []
        }),
    );
    let out = run_cli(&[
        "-vv", "migrate", "apply", "--uri", &uri, "--dir", dir, "--format", "json",
    ]);
    assert!(!out.status.success());
    let stdout_s = String::from_utf8_lossy(&out.stdout);
    let stderr_s = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout_s.contains(secret), "{stdout_s}");
    assert!(!stderr_s.contains(secret), "{stderr_s}");
    assert!(stderr_s.contains("SQLSTATE 22P02"), "{stderr_s}");
    assert!(stderr_s.contains("\"***\""), "{stderr_s}");

    let mut conn = connect_any(&uri).await.unwrap();
    let res = conn
        .execute_with_mode(
            "SELECT last_error FROM \"__voyager_migration_progress\" WHERE revision_id = '0001_zz_fix1207_pg_cast_fail'",
            &HashMap::new(),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    let last_err = match &res.result_rows.as_ref().unwrap()[0][0] {
        ResultValue::Str(s) => s.to_string(),
        other => panic!("expected string last_error, got {other:?}"),
    };
    let _ = conn.close().await;
    assert!(!last_err.contains(secret), "{last_err}");
    assert!(last_err.contains("SQLSTATE 22P02"), "{last_err}");
    assert!(last_err.contains("\"***\""), "{last_err}");
    cleanup_pg(&uri, None, &[], "").await;
}

#[tokio::test]
async fn live_neo4j_database_flag_selects_execution_database_and_rejects_missing() {
    if !require_or_skip("Neo4j", 7687) {
        return;
    }
    let _guard = acquire_neo4j_test_guard().await;
    let uri_no_db = format!("bolt://neo4j:voyagerpass123@{}:7687", host());
    let uri_with_neo4j = format!("bolt://neo4j:voyagerpass123@{}:7687/neo4j", host());
    let label = format!("ZzFix1207DbNode{}", std::process::id());
    cleanup_neo4j(&uri_no_db, &[&label]).await;

    let tmp = tempdir().unwrap();
    let dir = tmp.path().to_str().unwrap();
    write_rev(
        tmp.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_fix1207_db",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": label,
                "labels": [label],
                "properties": {"id": {"type": "STRING", "unique": true}}
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": label,
                "labels": [label],
                "properties": {"id": {"type": "STRING", "unique": true}}
            }]
        }),
    );

    // 1. Default URI vs --database neo4j produce identical database and plan_hash.
    let default_plan = cli_ok_json(&["migrate", "plan", "--uri", &uri_no_db, "--dir", dir]);
    let neo4j_plan = cli_ok_json(&[
        "migrate",
        "plan",
        "--uri",
        &uri_no_db,
        "--dir",
        dir,
        "--database",
        "neo4j",
    ]);
    assert_eq!(default_plan["database"], "neo4j");
    assert_eq!(neo4j_plan["database"], "neo4j");
    assert_eq!(default_plan["plan_hash"], neo4j_plan["plan_hash"]);

    // 2. --database with a non-existent database fails clearly even when URI names /neo4j,
    //    and leaves `neo4j` untouched.
    let missing_db = format!("zz_fix1207_missing_{}", std::process::id());
    let (_, missing_err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri_with_neo4j,
        "--dir",
        dir,
        "--database",
        &missing_db,
    ]);
    let missing_msg = missing_err["message"].as_str().unwrap_or("");
    assert!(
        missing_msg.contains("DatabaseNotFound") || missing_msg.contains(&missing_db),
        "expected clear non-existent database failure, got: {missing_err}"
    );
    let status_before = cli_ok_json(&["migrate", "status", "--uri", &uri_no_db, "--dir", dir]);
    assert_eq!(status_before["applied"].as_array().unwrap().len(), 0);

    // 3. Apply with --database neo4j succeeds and records in neo4j, then clean downgrade.
    let applied = cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri_no_db,
        "--dir",
        dir,
        "--database",
        "neo4j",
    ]);
    assert_eq!(applied["applied_revisions"], json!(["0001_zz_fix1207_db"]));
    let downgraded = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri_no_db,
        "--dir",
        dir,
        "--to",
        "base",
        "--database",
        "neo4j",
        "--allow-destructive",
    ]);
    assert_eq!(
        downgraded["applied_revisions"],
        json!(["0001_zz_fix1207_db"])
    );
    cleanup_neo4j(&uri_no_db, &[&label]).await;
}

#[tokio::test]
async fn live_pg19_refuses_multi_statement_raw_step_and_applies_round_trip() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let pid = std::process::id();
    let probe_table_a = format!("zz_ddlpr5b_pg_probe_a_{pid}");
    let probe_table_b = format!("zz_ddlpr5b_pg_probe_b_{pid}");
    let graph = format!("zz_ddlpr5b_pg_g_{pid}");
    let label = format!("ZzDdlpr5bPgUser{pid}");
    let table = label.to_ascii_lowercase();
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph?graph={graph}",
        host()
    );
    cleanup_pg(
        &uri,
        Some(&graph),
        &[&probe_table_a, &probe_table_b, &table],
        "",
    )
    .await;

    // 1. Multi-statement raw step must be refused before step 0 or bookkeeping runs.
    let bad_dir = tempdir().unwrap();
    write_rev(
        bad_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b_multi",
            "parent": null,
            "upgrade": [
                {
                    "kind": "raw",
                    "dialect": "sql",
                    "statements": [format!("CREATE TABLE IF NOT EXISTS public.\"{probe_table_a}\" (id INT);")]
                },
                {
                    "kind": "raw",
                    "dialect": "sql",
                    "statements": [format!(
                        "SELECT 1; CREATE TABLE IF NOT EXISTS public.\"{probe_table_b}\" (id INT);"
                    )]
                }
            ],
            "downgrade": []
        }),
    );
    let (_, err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        bad_dir.path().to_str().unwrap(),
    ]);
    assert_eq!(err["code"], "MIGRATION_ERROR", "{err}");

    let mut conn = connect_any(&uri).await.unwrap();
    for tbl in [&probe_table_a, &probe_table_b] {
        let check = conn
            .execute_with_mode(
                "SELECT to_regclass($tbl)::text AS reg",
                &HashMap::from([(
                    "tbl".to_string(),
                    voyager_drivers::ParamValue::Json(json!(format!("public.\"{tbl}\""))),
                )]),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        let reg = &check.result_rows.as_ref().unwrap()[0][0];
        assert_eq!(
            reg,
            &ResultValue::Null,
            "{tbl} must not be created: {reg:?}"
        );
    }
    let _ = conn.close().await;

    // 2. Normal declarative migration plans, applies, and downgrades cleanly.
    let ok_dir = tempdir().unwrap();
    let ok_dir_str = ok_dir.path().to_str().unwrap();
    write_rev(
        ok_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b_node",
            "parent": null,
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": label,
                    "labels": [label],
                    "primary_key": "id",
                    "properties": {
                        "id": {"type": "STRING", "primary_key": true, "nullable": false},
                        "email": {"type": "STRING", "unique": true, "indexed": true}
                    }
                },
                {
                    "kind": "add_property",
                    "entity": "node",
                    "label_or_type": label,
                    "property": "bio",
                    "type": "STRING",
                    "nullable": true,
                    "indexed": true
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_property",
                    "entity": "node",
                    "label_or_type": label,
                    "property": "bio"
                },
                {
                    "kind": "drop_node",
                    "name": label,
                    "labels": [label],
                    "primary_key": "id",
                    "properties": {
                        "id": {"type": "STRING", "primary_key": true, "nullable": false},
                        "email": {"type": "STRING", "unique": true, "indexed": true}
                    }
                }
            ]
        }),
    );

    let planned = cli_ok_json(&["migrate", "plan", "--uri", &uri, "--dir", ok_dir_str]);
    assert_eq!(planned["revisions"].as_array().unwrap().len(), 1);
    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", ok_dir_str]);
    assert_eq!(
        applied["applied_revisions"],
        json!(["0001_zz_ddlpr5b_node"])
    );
    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        ok_dir_str,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_pg(
        &uri,
        Some(&graph),
        &[&probe_table_a, &probe_table_b, &table],
        "",
    )
    .await;
}

#[tokio::test]
async fn live_age_refuses_multi_statement_raw_step_and_applies_round_trip() {
    if !require_or_skip("Apache AGE", 5455) {
        return;
    }
    let _guard = acquire_age_test_guard().await;
    let pid = std::process::id();
    let probe_table_a = format!("zz_ddlpr5b_age_probe_a_{pid}");
    let probe_table_b = format!("zz_ddlpr5b_age_probe_b_{pid}");
    let ok_table = format!("zz_ddlpr5b_age_ok_{pid}");
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    let cleanup_uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );
    cleanup_pg(
        &cleanup_uri,
        None,
        &[&probe_table_a, &probe_table_b, &ok_table],
        "public.",
    )
    .await;

    // 1. Multi-statement raw step must be refused before step 0 or bookkeeping runs.
    let bad_dir = tempdir().unwrap();
    write_rev(
        bad_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b_age_multi",
            "parent": null,
            "upgrade": [
                {
                    "kind": "raw",
                    "dialect": "age",
                    "statements": [format!("CREATE TABLE IF NOT EXISTS public.\"{probe_table_a}\" (id INT);")]
                },
                {
                    "kind": "raw",
                    "dialect": "age",
                    "statements": [format!(
                        "SELECT 1; CREATE TABLE IF NOT EXISTS public.\"{probe_table_b}\" (id INT);"
                    )]
                }
            ],
            "downgrade": []
        }),
    );
    let (_, err) = cli_err_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        bad_dir.path().to_str().unwrap(),
    ]);
    assert_eq!(err["code"], "MIGRATION_ERROR", "{err}");

    let mut conn = connect_any(&cleanup_uri).await.unwrap();
    for tbl in [&probe_table_a, &probe_table_b] {
        let check = conn
            .execute_with_mode(
                "SELECT to_regclass($tbl)::text AS reg",
                &HashMap::from([(
                    "tbl".to_string(),
                    voyager_drivers::ParamValue::Json(json!(format!("public.\"{tbl}\""))),
                )]),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        let reg = &check.result_rows.as_ref().unwrap()[0][0];
        assert_eq!(
            reg,
            &ResultValue::Null,
            "{tbl} must not be created: {reg:?}"
        );
    }
    let _ = conn.close().await;

    // 2. Normal AGE migration plans, applies, and downgrades cleanly.
    let ok_dir = tempdir().unwrap();
    let ok_dir_str = ok_dir.path().to_str().unwrap();
    write_rev(
        ok_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b_age_ok",
            "parent": null,
            "upgrade": [{
                "kind": "raw",
                "dialect": "age",
                "statement": format!("CREATE TABLE IF NOT EXISTS public.\"{ok_table}\" (id TEXT PRIMARY KEY);")
            }],
            "downgrade": [{
                "kind": "raw",
                "dialect": "age",
                "statement": format!("DROP TABLE IF EXISTS public.\"{ok_table}\";")
            }]
        }),
    );

    let planned = cli_ok_json(&["migrate", "plan", "--uri", &uri, "--dir", ok_dir_str]);
    assert_eq!(planned["revisions"].as_array().unwrap().len(), 1);
    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", ok_dir_str]);
    assert_eq!(
        applied["applied_revisions"],
        json!(["0001_zz_ddlpr5b_age_ok"])
    );
    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        ok_dir_str,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], Value::Null);
    cleanup_pg(
        &cleanup_uri,
        None,
        &[&probe_table_a, &probe_table_b, &ok_table],
        "public.",
    )
    .await;
}

#[tokio::test]
async fn live_pg19_camelcase_constraint_and_index_idempotent_and_drop() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let pid = std::process::id();
    let graph = format!("zz_ddlpr5b2_pg_g_{pid}");
    let label = format!("ZzDdlpr5b2PgCamel{pid}");
    let table = label.to_ascii_lowercase();
    let uq_name = format!("uq_{table}_firstName");
    let idx_name = format!("idx_{table}_nickName");
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph?graph={graph}",
        host()
    );
    cleanup_pg(&uri, Some(&graph), &[&table], "").await;

    let mig_dir = tempdir().unwrap();
    let mig_dir_str = mig_dir.path().to_str().unwrap();
    write_rev(
        mig_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b2_table",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": label,
                "labels": [label],
                "primary_key": "id",
                "properties": {
                    "id": {"type": "STRING", "primary_key": true, "nullable": false},
                    "firstName": {"type": "STRING", "nullable": true},
                    "nickName": {"type": "STRING", "nullable": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": label,
                "labels": [label],
                "primary_key": "id",
                "properties": {
                    "id": {"type": "STRING", "primary_key": true, "nullable": false},
                    "firstName": {"type": "STRING", "nullable": true},
                    "nickName": {"type": "STRING", "nullable": true}
                }
            }]
        }),
    );
    write_rev(
        mig_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0002_zz_ddlpr5b2_camel_ddl",
            "parent": "0001_zz_ddlpr5b2_table",
            "upgrade": [
                {
                    "kind": "add_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["firstName"],
                    "constraint_kind": "unique"
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["nickName"],
                    "index_type": "BTREE"
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["nickName"],
                    "index_type": "BTREE"
                },
                {
                    "kind": "drop_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["firstName"],
                    "constraint_kind": "unique"
                }
            ]
        }),
    );

    let plan = cli_ok_json(&["migrate", "plan", "--uri", &uri, "--dir", mig_dir_str]);
    let rev2_steps = plan["revisions"][1]["steps"].as_array().unwrap();
    let uq_stmt = rev2_steps[0]["statements"][0].as_str().unwrap().to_string();
    let idx_stmt = rev2_steps[1]["statements"][0].as_str().unwrap().to_string();
    assert!(
        uq_stmt.contains(&format!("ADD CONSTRAINT \"{uq_name}\" UNIQUE")),
        "{uq_stmt}"
    );
    assert!(
        idx_stmt.contains(&format!("CREATE INDEX IF NOT EXISTS \"{idx_name}\"")),
        "{idx_stmt}"
    );

    let applied = cli_ok_json(&["migrate", "apply", "--uri", &uri, "--dir", mig_dir_str]);
    assert_eq!(
        applied["applied_revisions"],
        json!(["0001_zz_ddlpr5b2_table", "0002_zz_ddlpr5b2_camel_ddl"])
    );

    let mut conn = connect_any(&uri).await.unwrap();
    // Re-executing the compiled DO $voyager$ constraint block and CREATE INDEX must be idempotent.
    conn.execute(&uq_stmt, &HashMap::new()).await.unwrap();
    conn.execute(&idx_stmt, &HashMap::new()).await.unwrap();

    let con_check = conn
        .execute_with_mode(
            "SELECT conname::text FROM pg_constraint WHERE conrelid = $tbl::regclass AND conname = $cname",
            &HashMap::from([
                (
                    "tbl".to_string(),
                    voyager_drivers::ParamValue::Json(json!(format!("\"{table}\""))),
                ),
                (
                    "cname".to_string(),
                    voyager_drivers::ParamValue::Json(json!(uq_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(con_check.result_rows.as_ref().unwrap().len(), 1);

    let idx_check = conn
        .execute_with_mode(
            "SELECT indexname::text FROM pg_indexes WHERE tablename = $tbl AND indexname = $iname",
            &HashMap::from([
                (
                    "tbl".to_string(),
                    voyager_drivers::ParamValue::Json(json!(table)),
                ),
                (
                    "iname".to_string(),
                    voyager_drivers::ParamValue::Json(json!(idx_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(idx_check.result_rows.as_ref().unwrap().len(), 1);

    // Downgrade rev 2 drops both mixed-case objects.
    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        mig_dir_str,
        "--to",
        "0001_zz_ddlpr5b2_table",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], json!("0001_zz_ddlpr5b2_table"));

    for (sql, param) in [
        (
            "SELECT count(*) FROM pg_constraint WHERE conrelid = $tbl::regclass AND conname = $name",
            &uq_name,
        ),
        (
            "SELECT count(*) FROM pg_indexes WHERE tablename = $t AND indexname = $name",
            &idx_name,
        ),
    ] {
        let res = conn
            .execute_with_mode(
                sql,
                &HashMap::from([
                    (
                        "tbl".to_string(),
                        voyager_drivers::ParamValue::Json(json!(format!("\"{table}\""))),
                    ),
                    (
                        "t".to_string(),
                        voyager_drivers::ParamValue::Json(json!(table)),
                    ),
                    (
                        "name".to_string(),
                        voyager_drivers::ParamValue::Json(json!(param)),
                    ),
                ]),
                ResultMode::Rows,
            )
            .await
            .unwrap();
        assert_eq!(res.result_rows.as_ref().unwrap()[0][0], ResultValue::Int(0));
    }

    // Also verify an object created with the previous quoted mixed-case form is found and dropped by DROP.
    conn.execute(
        &format!("ALTER TABLE \"{table}\" ADD CONSTRAINT \"{uq_name}\" UNIQUE (\"firstName\");"),
        &HashMap::new(),
    )
    .await
    .unwrap();
    conn.execute(
        &format!("CREATE INDEX \"{idx_name}\" ON \"{table}\" (\"nickName\");"),
        &HashMap::new(),
    )
    .await
    .unwrap();

    let drop_legacy_dir = tempdir().unwrap();
    let drop_legacy_str = drop_legacy_dir.path().to_str().unwrap();
    write_rev(
        drop_legacy_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b2_drop_legacy",
            "parent": null,
            "upgrade": [
                {
                    "kind": "drop_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["firstName"],
                    "constraint_kind": "unique"
                },
                {
                    "kind": "drop_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["nickName"],
                    "index_type": "BTREE"
                }
            ],
            "downgrade": []
        }),
    );
    // Reset migration table so drop_legacy runs cleanly on the existing table.
    exec_ignore(&mut conn, "TRUNCATE TABLE \"__voyager_migrations\";").await;
    cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        drop_legacy_str,
        "--allow-destructive",
    ]);

    let con_after = conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_constraint WHERE conrelid = $tbl::regclass AND conname = $name",
            &HashMap::from([
                (
                    "tbl".to_string(),
                    voyager_drivers::ParamValue::Json(json!(format!("\"{table}\""))),
                ),
                (
                    "name".to_string(),
                    voyager_drivers::ParamValue::Json(json!(uq_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        con_after.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );
    let idx_after = conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_indexes WHERE tablename = $t AND indexname = $name",
            &HashMap::from([
                (
                    "t".to_string(),
                    voyager_drivers::ParamValue::Json(json!(table)),
                ),
                (
                    "name".to_string(),
                    voyager_drivers::ParamValue::Json(json!(idx_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        idx_after.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );
    let _ = conn.close().await;
    cleanup_pg(&uri, Some(&graph), &[&table], "").await;
}

#[tokio::test]
async fn live_age_camelcase_fulltext_index_idempotent_and_drop() {
    if !require_or_skip("Apache AGE", 5455) {
        return;
    }
    let _guard = acquire_age_test_guard().await;
    let pid = std::process::id();
    let graph = format!("zz_ddlpr5b2_age_g_{pid}");
    let label = format!("ZzDdlpr5b2AgeUser{pid}");
    let idx_name = format!("idx_{label}_firstName_fts");
    let age_uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph?graph={graph}",
        host()
    );
    let pg_uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5455/voyager_graph",
        host()
    );

    let mut pg_conn = connect_any(&pg_uri).await.unwrap();
    exec_ignore(&mut pg_conn, "LOAD 'age';").await;
    exec_ignore(
        &mut pg_conn,
        "SET search_path = ag_catalog, \"$user\", public;",
    )
    .await;
    exec_ignore(
        &mut pg_conn,
        &format!("SELECT ag_catalog.drop_graph('{graph}', true);"),
    )
    .await;
    pg_conn
        .execute(
            &format!("SELECT ag_catalog.create_graph('{graph}');"),
            &HashMap::new(),
        )
        .await
        .unwrap();
    pg_conn
        .execute(
            &format!(
                "SELECT * FROM ag_catalog.cypher('{graph}', $$ CREATE (n:{label} {{id: '1', firstName: 'Ada'}}) RETURN n $$) AS (n ag_catalog.agtype);"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();
    cleanup_pg(&pg_uri, None, &[], "public.").await;

    let mig_dir = tempdir().unwrap();
    let mig_dir_str = mig_dir.path().to_str().unwrap();
    write_rev(
        mig_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b2_age_ft",
            "parent": null,
            "upgrade": [{
                "kind": "add_index",
                "entity": "node",
                "labels_or_types": [label],
                "properties": ["firstName"],
                "index_type": "FULLTEXT",
                "name": idx_name
            }],
            "downgrade": [{
                "kind": "drop_index",
                "entity": "node",
                "labels_or_types": [label],
                "properties": ["firstName"],
                "index_type": "FULLTEXT",
                "name": idx_name
            }]
        }),
    );

    let plan = cli_ok_json(&["migrate", "plan", "--uri", &age_uri, "--dir", mig_dir_str]);
    let create_stmt = plan["revisions"][0]["steps"][0]["statements"][0]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        create_stmt.starts_with(&format!(
            "CREATE INDEX IF NOT EXISTS \"{idx_name}\" ON \"{graph}\".\"{label}\""
        )),
        "{create_stmt}"
    );

    cli_ok_json(&["migrate", "apply", "--uri", &age_uri, "--dir", mig_dir_str]);
    // Re-executing CREATE INDEX IF NOT EXISTS is idempotent.
    pg_conn
        .execute(&create_stmt, &HashMap::new())
        .await
        .unwrap();

    let present = pg_conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = $g AND indexname = $i",
            &HashMap::from([
                (
                    "g".to_string(),
                    voyager_drivers::ParamValue::Json(json!(graph)),
                ),
                (
                    "i".to_string(),
                    voyager_drivers::ParamValue::Json(json!(idx_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        present.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(1)
    );

    // Downgrade drops the mixed-case index.
    cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &age_uri,
        "--dir",
        mig_dir_str,
        "--to",
        "base",
        "--allow-destructive",
    ]);
    let gone = pg_conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = $g AND indexname = $i",
            &HashMap::from([
                (
                    "g".to_string(),
                    voyager_drivers::ParamValue::Json(json!(graph)),
                ),
                (
                    "i".to_string(),
                    voyager_drivers::ParamValue::Json(json!(idx_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        gone.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );

    // Create using previous quoted mixed-case form, then drop via migration DropIndex.
    pg_conn
        .execute(
            &format!(
                "CREATE INDEX \"{idx_name}\" ON \"{graph}\".\"{label}\" USING gin (to_tsvector('english', (properties->>'firstName'::text)));"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();

    let drop_dir = tempdir().unwrap();
    let drop_dir_str = drop_dir.path().to_str().unwrap();
    write_rev(
        drop_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b2_age_drop_legacy",
            "parent": null,
            "upgrade": [{
                "kind": "drop_index",
                "entity": "node",
                "labels_or_types": [label],
                "properties": ["firstName"],
                "index_type": "FULLTEXT",
                "name": idx_name
            }],
            "downgrade": []
        }),
    );
    cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &age_uri,
        "--dir",
        drop_dir_str,
        "--allow-destructive",
    ]);
    let gone_legacy = pg_conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_indexes WHERE schemaname = $g AND indexname = $i",
            &HashMap::from([
                (
                    "g".to_string(),
                    voyager_drivers::ParamValue::Json(json!(graph)),
                ),
                (
                    "i".to_string(),
                    voyager_drivers::ParamValue::Json(json!(idx_name)),
                ),
            ]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        gone_legacy.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );

    exec_ignore(
        &mut pg_conn,
        &format!("SELECT ag_catalog.drop_graph('{graph}', true);"),
    )
    .await;
    let _ = pg_conn.close().await;
    cleanup_pg(&pg_uri, None, &[], "public.").await;
}

#[tokio::test]
async fn live_pg19_unreserved_keyword_object_names_stay_caution_and_drop() {
    if !require_or_skip("PostgreSQL 19", 5456) {
        return;
    }
    let _guard = acquire_pg19_test_guard().await;
    let pid = std::process::id();
    let label = format!("ZzDdlpr5b3PgKw{pid}");
    let table = label.to_ascii_lowercase();
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph",
        host()
    );
    cleanup_pg(&uri, None, &[&table], "").await;

    let mig_dir = tempdir().unwrap();
    let mig_dir_str = mig_dir.path().to_str().unwrap();
    write_rev(
        mig_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0001_zz_ddlpr5b3_table",
            "parent": null,
            "upgrade": [{
                "kind": "create_node",
                "name": label,
                "labels": [label],
                "properties": {
                    "id": {"type": "STRING", "nullable": false},
                    "email": {"type": "STRING", "nullable": true},
                    "tag": {"type": "STRING", "nullable": true},
                    "body": {"type": "STRING", "nullable": true}
                }
            }],
            "downgrade": [{
                "kind": "drop_node",
                "name": label,
                "labels": [label],
                "properties": {
                    "id": {"type": "STRING", "nullable": false},
                    "email": {"type": "STRING", "nullable": true},
                    "tag": {"type": "STRING", "nullable": true},
                    "body": {"type": "STRING", "nullable": true}
                }
            }]
        }),
    );
    write_rev(
        mig_dir.path(),
        &json!({
            "schema_version": 1,
            "id": "0002_zz_ddlpr5b3_kw_objects",
            "parent": "0001_zz_ddlpr5b3_table",
            "upgrade": [
                {
                    "kind": "add_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["id"],
                    "constraint_kind": "key",
                    "name": "update"
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["email", "tag"],
                    "index_type": "BTREE",
                    "name": "delete"
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["body"],
                    "index_type": "FULLTEXT",
                    "name": "return"
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["body"],
                    "index_type": "FULLTEXT",
                    "name": "return"
                },
                {
                    "kind": "drop_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["email", "tag"],
                    "index_type": "BTREE",
                    "name": "delete"
                },
                {
                    "kind": "drop_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["id"],
                    "constraint_kind": "key",
                    "name": "update"
                }
            ]
        }),
    );

    let plan = cli_ok_json(&[
        "migrate",
        "plan",
        "--uri",
        &uri,
        "--dir",
        mig_dir_str,
        "--protected",
    ]);
    let rev2_steps = plan["revisions"][1]["steps"].as_array().unwrap();
    assert_eq!(rev2_steps[0]["safety"], "caution");
    assert_eq!(rev2_steps[1]["safety"], "safe");
    assert_eq!(rev2_steps[2]["safety"], "safe");
    let stmts_0: Vec<&str> = rev2_steps[0]["statements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s.as_str())
        .collect();
    let stmts_1: Vec<&str> = rev2_steps[1]["statements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s.as_str())
        .collect();
    let stmts_2: Vec<&str> = rev2_steps[2]["statements"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|s| s.as_str())
        .collect();
    assert!(
        stmts_0
            .iter()
            .any(|s| s.contains("ADD CONSTRAINT \"update\" PRIMARY KEY")),
        "{stmts_0:?}"
    );
    assert!(
        stmts_1
            .iter()
            .any(|s| s.contains("CREATE INDEX IF NOT EXISTS \"delete\"")),
        "{stmts_1:?}"
    );
    assert!(
        stmts_2
            .iter()
            .any(|s| s.contains("CREATE INDEX IF NOT EXISTS \"return\"")),
        "{stmts_2:?}"
    );

    let applied = cli_ok_json(&[
        "migrate",
        "apply",
        "--uri",
        &uri,
        "--dir",
        mig_dir_str,
        "--protected",
    ]);
    assert_eq!(
        applied["applied_revisions"],
        json!(["0001_zz_ddlpr5b3_table", "0002_zz_ddlpr5b3_kw_objects"])
    );

    let mut conn = connect_any(&uri).await.unwrap();
    let con_check = conn
        .execute_with_mode(
            "SELECT conname::text FROM pg_constraint WHERE conrelid = $tbl::regclass AND conname = 'update'",
            &HashMap::from([(
                "tbl".to_string(),
                voyager_drivers::ParamValue::Json(json!(format!("\"{table}\""))),
            )]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(con_check.result_rows.as_ref().unwrap().len(), 1);

    let idx_check = conn
        .execute_with_mode(
            "SELECT indexname::text FROM pg_indexes WHERE tablename = $tbl AND indexname IN ('delete', 'return') ORDER BY 1",
            &HashMap::from([(
                "tbl".to_string(),
                voyager_drivers::ParamValue::Json(json!(table)),
            )]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(idx_check.result_rows.as_ref().unwrap().len(), 2);

    let down = cli_ok_json(&[
        "migrate",
        "downgrade",
        "--uri",
        &uri,
        "--dir",
        mig_dir_str,
        "--to",
        "0001_zz_ddlpr5b3_table",
        "--allow-destructive",
    ]);
    assert_eq!(down["current_revision"], json!("0001_zz_ddlpr5b3_table"));

    let idx_gone = conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_indexes WHERE tablename = $tbl AND indexname IN ('delete', 'return')",
            &HashMap::from([(
                "tbl".to_string(),
                voyager_drivers::ParamValue::Json(json!(table)),
            )]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        idx_gone.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );

    let con_gone = conn
        .execute_with_mode(
            "SELECT count(*) FROM pg_constraint WHERE conrelid = $tbl::regclass AND conname = 'update'",
            &HashMap::from([(
                "tbl".to_string(),
                voyager_drivers::ParamValue::Json(json!(format!("\"{table}\""))),
            )]),
            ResultMode::Rows,
        )
        .await
        .unwrap();
    assert_eq!(
        con_gone.result_rows.as_ref().unwrap()[0][0],
        ResultValue::Int(0)
    );

    let _ = conn.close().await;
    cleanup_pg(&uri, None, &[&table], "").await;
}
