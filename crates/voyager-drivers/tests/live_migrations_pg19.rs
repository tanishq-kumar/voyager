//! Live PostgreSQL 19 SQL/PGQ migration graph-synchronization tests.

#![cfg(feature = "postgres")]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use voyager_drivers::ParsedUri;
use voyager_drivers::migrations::{self, MigrationRunOptions};
use voyager_drivers::postgres::PostgresConnection;
use voyager_ogm::EntityKind;
use voyager_ogm::migrations::{
    MIGRATION_SCHEMA_VERSION, MigrationRevision, MigrationStep, NodeStepSpec, PropertyStepSpec,
    RelationshipStepSpec,
};

const HOST_ENV: &str = "VOYAGER_TEST_HOST";
const PASSWORD: &str = "voyagerpass123";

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

fn tempdir(tag: &str) -> std::io::Result<TempDir> {
    let dir = std::env::temp_dir().join(format!("voyager-mig-531-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

/// Removes the lock file on drop, including when the test panics.
struct CrossProcessLockGuard(PathBuf);

impl Drop for CrossProcessLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

static PG19_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Serializes with `crates/voyager-cli/tests/live_migrate.rs` through the same lock file.
async fn acquire_pg19_test_guard() -> (tokio::sync::MutexGuard<'static, ()>, CrossProcessLockGuard)
{
    let mem_guard = PG19_TEST_LOCK.lock().await;
    let lock_path = std::env::temp_dir().join("voyager-live-pg19-migrate.lock");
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

/// Best-effort cleanup that also runs when an assertion panics.
struct LiveCleanup {
    uri: String,
    graph: String,
    tables: Vec<String>,
}

impl Drop for LiveCleanup {
    fn drop(&mut self) {
        let uri = self.uri.clone();
        let graph = self.graph.clone();
        let tables = self.tables.clone();
        let _ = std::thread::spawn(move || {
            let Ok(runtime) = tokio::runtime::Runtime::new() else {
                return;
            };
            runtime.block_on(async move {
                let Ok(parsed) = ParsedUri::parse(&uri) else {
                    return;
                };
                if let Ok(mut conn) = PostgresConnection::connect(&parsed).await {
                    cleanup(&mut conn, &graph, &tables).await;
                }
            });
        })
        .join();
    }
}

fn node_revision(id: &str, parent: Option<&str>, label: &str) -> MigrationRevision {
    let node = NodeStepSpec {
        name: label.to_string(),
        labels: vec![label.to_string()],
        primary_key: Some("id".to_string()),
        properties: BTreeMap::from([(
            "id".to_string(),
            PropertyStepSpec {
                type_name: Some("INTEGER".to_string()),
                nullable: false,
                primary_key: true,
                ..PropertyStepSpec::default()
            },
        )]),
        fulltext_indexes: Vec::new(),
        description: None,
    };
    MigrationRevision {
        schema_version: MIGRATION_SCHEMA_VERSION,
        id: id.to_string(),
        parent: parent.map(str::to_string),
        description: None,
        upgrade: vec![MigrationStep::CreateNode(node.clone())],
        downgrade: vec![MigrationStep::DropNode(node)],
    }
}

fn write_revision(dir: &Path, revision: &MigrationRevision) {
    let body = serde_json::to_string_pretty(revision).expect("serialize revision");
    fs::write(
        dir.join(format!("{}.json", revision.id)),
        format!("{body}\n"),
    )
    .expect("write revision");
}

fn row_count(result: &voyager_drivers::engine::QueryResult) -> usize {
    result
        .result_rows
        .as_ref()
        .map(|rows| rows.len())
        .unwrap_or_else(|| result.row_count())
}

async fn graph_count(conn: &mut PostgresConnection, graph: &str, label: &str) -> usize {
    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({graph} MATCH (a IS \"{label}\") COLUMNS (a.id AS \"id\"));"
    );
    row_count(&conn.execute_simple(&sql).await.expect("graph query"))
}

async fn cleanup(conn: &mut PostgresConnection, graph: &str, tables: &[String]) {
    let _ = conn
        .execute_simple(&format!("DROP PROPERTY GRAPH IF EXISTS {graph} CASCADE;"))
        .await;
    for table in tables {
        let _ = conn
            .execute_simple(&format!("DROP TABLE IF EXISTS {table} CASCADE;"))
            .await;
    }
    for table in [
        "__voyager_migrations",
        "__voyager_migration_lock",
        "__voyager_migration_progress",
    ] {
        let _ = conn
            .execute_simple(&format!("DROP TABLE IF EXISTS \"{table}\" CASCADE;"))
            .await;
    }
}

#[tokio::test]
async fn test_live_pg19_in_place_graph_updates_crash_recovery_and_repair() {
    let host = std::env::var(HOST_ENV).unwrap_or_else(|_| "127.0.0.1".to_string());
    let base = format!("postgresql://postgres:{PASSWORD}@{host}:5456/voyager_graph");
    let parsed = ParsedUri::parse(&base).expect("base uri");
    let mut conn = match PostgresConnection::connect(&parsed).await {
        Ok(conn) => conn,
        Err(err) => {
            eprintln!("Skipping live PostgreSQL 19 migration test: {err}");
            return;
        }
    };

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tag = format!("{}_{nonce}", std::process::id());
    // Mixed case proves the existence check folds the unquoted graph name like PostgreSQL does.
    let graph = format!("zz_pgq531_Live_{tag}");
    let labels = [
        format!("ZzPgq531Live{tag}A"),
        format!("ZzPgq531Live{tag}B"),
        format!("ZzPgq531Live{tag}C"),
        format!("ZzPgq531Live{tag}D"),
    ];
    let rel_label = format!("ZzPgq531Live{tag}E");
    let rel_table = rel_label.to_ascii_lowercase();
    let tables: Vec<String> = labels.iter().map(|l| l.to_ascii_lowercase()).collect();
    let gate = format!("zz_pgq531_live_gate_{tag}");
    let all_tables = {
        let mut all = tables.clone();
        all.push(rel_table.clone());
        all.push(gate.clone());
        all
    };
    let _lock = acquire_pg19_test_guard().await;
    cleanup(&mut conn, &graph, &all_tables).await;
    let _cleanup = LiveCleanup {
        uri: base.clone(),
        graph: graph.clone(),
        tables: all_tables.clone(),
    };

    let dir = tempdir(&tag).expect("tempdir");
    write_revision(dir.path(), &node_revision("0001_a", None, &labels[0]));
    write_revision(
        dir.path(),
        &node_revision("0002_b", Some("0001_a"), &labels[1]),
    );
    let mut rev3 = node_revision("0003_c", Some("0002_b"), &labels[2]);
    rev3.upgrade.push(MigrationStep::Raw {
        dialect: None,
        statement: Some(format!("SELECT count(*) FROM {gate};")),
        statements: Vec::new(),
        statements_by_dialect: BTreeMap::new(),
        safety: None,
    });
    write_revision(dir.path(), &rev3);

    let uri = ParsedUri::parse(&format!("{base}?graph={graph}")).expect("graph uri");
    let mut options = MigrationRunOptions {
        migrations_dir: dir.path().to_path_buf(),
        graph_name: Some(graph.clone()),
        ..MigrationRunOptions::default()
    };

    // Apply r1 and r2, then fail inside r3 at the gate query. The failure leaves
    // the graph at the r2 boundary, which must still be valid and queryable.
    let err = migrations::upgrade(&uri, &options)
        .await
        .expect_err("r3 gate query must fail");
    assert!(format!("{err}").to_lowercase().contains("gate"));
    conn.execute_simple(&format!("INSERT INTO {} (id) VALUES (1);", tables[0]))
        .await
        .unwrap();
    conn.execute_simple(&format!("INSERT INTO {} (id) VALUES (2);", tables[1]))
        .await
        .unwrap();
    assert_eq!(graph_count(&mut conn, &graph, &labels[0]).await, 1);
    assert_eq!(graph_count(&mut conn, &graph, &labels[1]).await, 1);

    // Resume the same revision after opening the gate; its graph ADD is in place.
    conn.execute_simple(&format!(
        "CREATE TABLE {gate} (id INTEGER PRIMARY KEY); INSERT INTO {gate} VALUES (1);"
    ))
    .await
    .unwrap();
    options.resume = true;
    let resumed = migrations::upgrade(&uri, &options)
        .await
        .expect("resume r3");
    assert_eq!(resumed.applied_revisions, vec!["0003_c"]);
    assert!(
        !resumed.plan.graph_repair_ddl.is_empty(),
        "an in-place plan from a non-empty schema must carry repair DDL"
    );
    assert_eq!(
        resumed.executed_statements,
        resumed
            .plan
            .revisions
            .iter()
            .flat_map(|rev| rev.steps.iter())
            .skip(resumed.resumed_from_step.unwrap_or(0))
            .map(|step| step.statements.len())
            .sum::<usize>(),
        "an existing mixed-case graph must not be rebuilt or counted as repair statements"
    );
    conn.execute_simple(&format!("INSERT INTO {} (id) VALUES (3);", tables[2]))
        .await
        .unwrap();
    assert_eq!(graph_count(&mut conn, &graph, &labels[2]).await, 1);

    // A missing graph before an in-place run is rebuilt from the recorded schema.
    conn.execute_simple(&format!("DROP PROPERTY GRAPH {graph};"))
        .await
        .unwrap();
    write_revision(
        dir.path(),
        &node_revision("0004_d", Some("0003_c"), &labels[3]),
    );
    let repaired = migrations::upgrade(&uri, &options)
        .await
        .expect("repair missing graph and apply r4");
    assert_eq!(repaired.applied_revisions, vec!["0004_d"]);
    assert!(
        !repaired.plan.graph_repair_ddl.is_empty(),
        "in-place plan must carry graph repair DDL"
    );
    assert_eq!(
        repaired.executed_statements,
        repaired.plan.all_statements().len() + repaired.plan.graph_repair_ddl.len(),
        "repair statements must be counted in executed_statements"
    );
    conn.execute_simple(&format!("INSERT INTO {} (id) VALUES (4);", tables[3]))
        .await
        .unwrap();
    for (label, expected) in [
        (&labels[0], 1),
        (&labels[1], 1),
        (&labels[2], 1),
        (&labels[3], 1),
    ] {
        assert_eq!(graph_count(&mut conn, &graph, label).await, expected);
    }

    // Relationship creation adds an edge table in place.
    let relationship = RelationshipStepSpec {
        name: rel_label.clone(),
        type_name: rel_label.clone(),
        source_labels: vec![labels[0].clone()],
        target_labels: vec![labels[2].clone()],
        directed: true,
        properties: BTreeMap::new(),
        fulltext_indexes: Vec::new(),
        description: None,
    };
    write_revision(
        dir.path(),
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0005_rel".to_string(),
            parent: Some("0004_d".to_string()),
            description: None,
            upgrade: vec![MigrationStep::CreateRelationship(relationship.clone())],
            downgrade: vec![MigrationStep::DropRelationship(relationship.clone())],
        },
    );
    let created = migrations::upgrade(&uri, &options)
        .await
        .expect("create relationship");
    assert_eq!(created.applied_revisions, vec!["0005_rel"]);
    conn.execute_simple(&format!(
        "INSERT INTO {rel_table} (src_id, dst_id) VALUES (1, 3);"
    ))
    .await
    .unwrap();
    assert_eq!(
        relationship_count(&mut conn, &graph, &labels[0], &rel_label, &labels[2]).await,
        1
    );

    // Property changes replace the vertex table element (and its dependent edge)
    // in place without dropping the whole graph.
    write_revision(
        dir.path(),
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0006_prop".to_string(),
            parent: Some("0005_rel".to_string()),
            description: None,
            upgrade: vec![MigrationStep::AddProperty {
                entity: EntityKind::Node,
                label_or_type: labels[0].clone(),
                property: "extra".to_string(),
                spec: PropertyStepSpec {
                    type_name: Some("INTEGER".to_string()),
                    ..PropertyStepSpec::default()
                },
            }],
            downgrade: Vec::new(),
        },
    );
    let added_prop = migrations::upgrade(&uri, &options)
        .await
        .expect("add property");
    assert_eq!(added_prop.applied_revisions, vec!["0006_prop"]);
    assert_eq!(
        relationship_count(&mut conn, &graph, &labels[0], &rel_label, &labels[2]).await,
        1
    );
    conn.execute_simple(&format!(
        "UPDATE {} SET extra = 42 WHERE id = 1;",
        tables[0]
    ))
    .await
    .unwrap();
    let extra = conn
        .execute_simple(&format!(
            "SELECT * FROM GRAPH_TABLE ({graph} MATCH (a IS \"{}\") COLUMNS (a.extra AS \"extra\"));",
            labels[0]
        ))
        .await
        .expect("graph property query");
    assert_eq!(row_count(&extra), 1);

    write_revision(
        dir.path(),
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0007_drop_prop".to_string(),
            parent: Some("0006_prop".to_string()),
            description: None,
            upgrade: vec![MigrationStep::DropProperty {
                entity: EntityKind::Node,
                label_or_type: labels[0].clone(),
                property: "extra".to_string(),
            }],
            downgrade: Vec::new(),
        },
    );
    let dropped_prop = migrations::upgrade(&uri, &options)
        .await
        .expect("drop property");
    assert_eq!(dropped_prop.applied_revisions, vec!["0007_drop_prop"]);
    assert_eq!(
        relationship_count(&mut conn, &graph, &labels[0], &rel_label, &labels[2]).await,
        1
    );

    // Dropping the relationship removes the edge table from the graph before the
    // edge table itself is dropped.
    write_revision(
        dir.path(),
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0008_drop_rel".to_string(),
            parent: Some("0007_drop_prop".to_string()),
            description: None,
            upgrade: vec![MigrationStep::DropRelationship(relationship)],
            downgrade: Vec::new(),
        },
    );
    let dropped_rel = migrations::upgrade(&uri, &options)
        .await
        .expect("drop relationship");
    assert_eq!(dropped_rel.applied_revisions, vec!["0008_drop_rel"]);
    assert_eq!(graph_count(&mut conn, &graph, &labels[0]).await, 1);
}

async fn relationship_count(
    conn: &mut PostgresConnection,
    graph: &str,
    source: &str,
    relationship: &str,
    target: &str,
) -> usize {
    let sql = format!(
        "SELECT * FROM GRAPH_TABLE ({graph} MATCH (a IS \"{source}\")-[r IS \"{relationship}\"]->(b IS \"{target}\") COLUMNS (a.id AS \"aid\", b.id AS \"bid\"));"
    );
    row_count(
        &conn
            .execute_simple(&sql)
            .await
            .expect("graph relationship query"),
    )
}
