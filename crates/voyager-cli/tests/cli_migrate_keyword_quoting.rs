//! Offline CLI tests for quoting SQL keyword constraint and index object names.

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
    let dir = std::env::temp_dir().join(format!(
        "voyager-cli-kw-quoting-{}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_voyager")
}

fn run(args: &[&str]) -> Output {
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

#[test]
fn migrate_plan_protected_quotes_unreserved_sql_keyword_object_names_as_caution() {
    let pg_keywords = [
        "update", "delete", "copy", "merge", "set", "alter", "truncate", "execute", "call",
        "match", "return",
    ];
    let duck_keywords = [
        "update", "delete", "copy", "merge", "set", "alter", "truncate", "execute", "call", "match",
    ];

    let tmp = tempdir().unwrap();
    let pg_dir = tmp.path().join("pg");
    fs::create_dir_all(&pg_dir).unwrap();
    let mut pg_steps = Vec::new();
    for (idx, kw) in pg_keywords.iter().enumerate() {
        let label = format!("User{idx}");
        pg_steps.push(json!({
            "kind": "add_constraint",
            "entity": "node",
            "label_or_type": label,
            "properties": ["id"],
            "constraint_kind": "key",
            "name": kw
        }));
        pg_steps.push(json!({
            "kind": "add_index",
            "entity": "node",
            "labels_or_types": [label],
            "properties": ["email", "tag"],
            "index_type": "BTREE",
            "name": kw
        }));
        pg_steps.push(json!({
            "kind": "add_index",
            "entity": "node",
            "labels_or_types": [label],
            "properties": ["email"],
            "index_type": "FULLTEXT",
            "name": kw
        }));
    }
    fs::write(
        pg_dir.join("0001_kw_objects.json"),
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "id": "0001_kw_objects",
            "parent": null,
            "upgrade": pg_steps,
            "downgrade": []
        }))
        .unwrap(),
    )
    .unwrap();

    let pg_out = run(&[
        "migrate",
        "plan",
        "--dir",
        pg_dir.to_str().unwrap(),
        "--dialect",
        "postgres_pgq",
        "--protected",
        "-f",
        "json",
    ]);
    assert!(
        pg_out.status.success(),
        "postgres_pgq plan failed: {}",
        String::from_utf8_lossy(&pg_out.stderr)
    );
    let pg_json: Value = serde_json::from_slice(&pg_out.stdout).unwrap();
    let steps = pg_json["revisions"][0]["steps"].as_array().unwrap();
    assert_eq!(steps.len(), pg_keywords.len() * 3);
    for (idx, kw) in pg_keywords.iter().enumerate() {
        let table = format!("user{idx}");
        let base = idx * 3;
        assert_eq!(steps[base]["safety"], "caution");
        assert_eq!(
            steps[base]["statements"][0],
            format!("ALTER TABLE \"{table}\" ADD CONSTRAINT \"{kw}\" PRIMARY KEY (\"id\");")
        );
        assert_eq!(steps[base + 1]["safety"], "safe");
        assert_eq!(
            steps[base + 1]["statements"][0],
            format!("CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\", \"tag\");")
        );
        assert_eq!(steps[base + 2]["safety"], "safe");
        assert_eq!(
            steps[base + 2]["statements"][0],
            format!(
                "CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" USING gin (to_tsvector('english', \"email\"));"
            )
        );
    }

    let duck_dir = tmp.path().join("duck");
    fs::create_dir_all(&duck_dir).unwrap();
    let mut duck_steps = Vec::new();
    for (idx, kw) in duck_keywords.iter().enumerate() {
        let label = format!("User{idx}");
        duck_steps.push(json!({
            "kind": "add_constraint",
            "entity": "node",
            "label_or_type": label,
            "properties": ["email"],
            "constraint_kind": "unique",
            "name": kw
        }));
        duck_steps.push(json!({
            "kind": "add_index",
            "entity": "node",
            "labels_or_types": [label],
            "properties": ["email", "tag"],
            "index_type": "BTREE",
            "name": kw
        }));
    }
    fs::write(
        duck_dir.join("0001_kw_objects.json"),
        serde_json::to_string_pretty(&json!({
            "schema_version": 1,
            "id": "0001_kw_objects",
            "parent": null,
            "upgrade": duck_steps,
            "downgrade": []
        }))
        .unwrap(),
    )
    .unwrap();

    let duck_out = run(&[
        "migrate",
        "plan",
        "--dir",
        duck_dir.to_str().unwrap(),
        "--dialect",
        "duck_pgq",
        "--protected",
        "-f",
        "json",
    ]);
    assert!(
        duck_out.status.success(),
        "duck_pgq plan failed: {}",
        String::from_utf8_lossy(&duck_out.stderr)
    );
    let duck_json: Value = serde_json::from_slice(&duck_out.stdout).unwrap();
    let duck_steps_json = duck_json["revisions"][0]["steps"].as_array().unwrap();
    assert_eq!(duck_steps_json.len(), duck_keywords.len() * 2);
    for (idx, kw) in duck_keywords.iter().enumerate() {
        let table = format!("user{idx}");
        let base = idx * 2;
        assert_eq!(duck_steps_json[base]["safety"], "caution");
        assert_eq!(
            duck_steps_json[base]["statements"][0],
            format!("CREATE UNIQUE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\");")
        );
        assert_eq!(duck_steps_json[base + 1]["safety"], "safe");
        assert_eq!(
            duck_steps_json[base + 1]["statements"][0],
            format!("CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\", \"tag\");")
        );
    }
}
