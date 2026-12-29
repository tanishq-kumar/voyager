//! Unit tests for migration ordering, checksums, plan hashes, guardrails, compilation, and drift.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::checksum::ChecksumManifest;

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
        std::env::temp_dir().join(format!("voyager-mig-ogm-test-{}-{id}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(TempDir(dir))
}
use super::*;
use crate::EntityKind;
use crate::error::ErrorCode;
use crate::schema_diff::EngineTarget;
use crate::schema_ir::SchemaDocument;

fn write_json(dir: &Path, filename: &str, rev: &MigrationRevision) {
    let body = serde_json::to_string_pretty(rev).expect("serialize revision");
    fs::write(dir.join(filename), format!("{body}\n")).expect("write revision file");
}

fn sample_rev1() -> MigrationRevision {
    let mut props = BTreeMap::new();
    props.insert(
        "uid".to_string(),
        PropertyStepSpec {
            type_name: Some("STRING".to_string()),
            nullable: false,
            primary_key: true,
            ..PropertyStepSpec::default()
        },
    );
    props.insert(
        "email".to_string(),
        PropertyStepSpec {
            type_name: Some("STRING".to_string()),
            unique: true,
            ..PropertyStepSpec::default()
        },
    );
    let node_spec = NodeStepSpec {
        name: "ZzMig120User".to_string(),
        labels: vec!["ZzMig120User".to_string()],
        primary_key: Some("uid".to_string()),
        properties: props,
        fulltext_indexes: Vec::new(),
        description: None,
    };
    MigrationRevision {
        schema_version: MIGRATION_SCHEMA_VERSION,
        id: "0001_user".to_string(),
        parent: None,
        description: Some("Create user".to_string()),
        upgrade: vec![MigrationStep::CreateNode(node_spec.clone())],
        downgrade: vec![MigrationStep::DropNode(node_spec)],
    }
}

fn sample_rev2() -> MigrationRevision {
    MigrationRevision {
        schema_version: MIGRATION_SCHEMA_VERSION,
        id: "0002_idx".to_string(),
        parent: Some("0001_user".to_string()),
        description: Some("Add bio index".to_string()),
        upgrade: vec![MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["ZzMig120User".to_string()],
            properties: vec!["bio".to_string()],
            index_type: "BTREE".to_string(),
            name: None,
            options: None,
        }],
        downgrade: vec![MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["ZzMig120User".to_string()],
            properties: vec!["bio".to_string()],
            index_type: "BTREE".to_string(),
            name: None,
        }],
    }
}

#[test]
fn ordering_follows_parent_links_regardless_of_filenames() {
    let tmp = tempdir().expect("tempdir");
    // Reverse filename sort order: `z_first.json` is root, `a_second.json` depends on it.
    write_json(tmp.path(), "z_first.json", &sample_rev1());
    write_json(tmp.path(), "a_second.json", &sample_rev2());

    let chain = load_migrations_dir(tmp.path()).expect("load ordered chain");
    let ids: Vec<&str> = chain
        .revisions
        .iter()
        .map(|r| r.revision.id.as_str())
        .collect();
    assert_eq!(ids, vec!["0001_user", "0002_idx"]);
}

#[test]
fn ordering_rejects_cycles_missing_parents_branches_and_multiple_roots() {
    // Missing parent
    let tmp_missing = tempdir().expect("tempdir");
    write_json(tmp_missing.path(), "0002.json", &sample_rev2());
    let err = load_migrations_dir(tmp_missing.path()).expect_err("missing parent must fail");
    assert_eq!(err.code(), ErrorCode::MigrationError);

    // Cycle
    let tmp_cycle = tempdir().expect("tempdir");
    let mut r1 = sample_rev1();
    r1.parent = Some("0002_idx".to_string());
    write_json(tmp_cycle.path(), "0001.json", &r1);
    write_json(tmp_cycle.path(), "0002.json", &sample_rev2());
    let err = load_migrations_dir(tmp_cycle.path()).expect_err("cycle must fail");
    assert_eq!(err.code(), ErrorCode::MigrationError);

    // Branching (two children pointing to 0001_user)
    let tmp_branch = tempdir().expect("tempdir");
    write_json(tmp_branch.path(), "0001.json", &sample_rev1());
    write_json(tmp_branch.path(), "0002a.json", &sample_rev2());
    let mut r2b = sample_rev2();
    r2b.id = "0002_branch".to_string();
    write_json(tmp_branch.path(), "0002b.json", &r2b);
    let err = load_migrations_dir(tmp_branch.path()).expect_err("branching must fail");
    assert_eq!(err.code(), ErrorCode::MigrationError);

    // Multiple roots
    let tmp_roots = tempdir().expect("tempdir");
    write_json(tmp_roots.path(), "0001a.json", &sample_rev1());
    let mut r1b = sample_rev1();
    r1b.id = "0001_other_root".to_string();
    write_json(tmp_roots.path(), "0001b.json", &r1b);
    let err = load_migrations_dir(tmp_roots.path()).expect_err("multiple roots must fail");
    assert_eq!(err.code(), ErrorCode::MigrationError);
}

#[test]
fn sha256_and_voyager_sum_detect_tampering_and_additions() {
    assert_eq!(
        sha256_prefixed(b""),
        "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        sha256_prefixed(b"abc"),
        "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
        "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
    );

    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());
    write_json(tmp.path(), "0002_idx.json", &sample_rev2());

    let chain = load_migrations_dir(tmp.path()).expect("load");
    assert!(!verify_voyager_sum_if_present(tmp.path(), &chain).expect("verify absent"));
    write_voyager_sum(tmp.path(), &chain).expect("write sum");
    assert!(verify_voyager_sum_if_present(tmp.path(), &chain).expect("verify present"));

    // CRLF vs LF produces the same normalized checksum when reloaded.
    let raw_lf = fs::read_to_string(tmp.path().join("0001_user.json")).expect("read");
    fs::write(
        tmp.path().join("0001_user.json"),
        raw_lf.replace('\n', "\r\n"),
    )
    .expect("write crlf");
    let chain_crlf = load_migrations_dir(tmp.path()).expect("reload crlf");
    assert!(verify_voyager_sum_if_present(tmp.path(), &chain_crlf).expect("crlf invariant"));

    // Editing a summed revision triggers MigrationChecksumMismatch.
    let mut edited = sample_rev1();
    edited.description = Some("Edited!".to_string());
    write_json(tmp.path(), "0001_user.json", &edited);
    let tampered = load_migrations_dir(tmp.path()).expect("load tampered");
    let err = verify_voyager_sum_if_present(tmp.path(), &tampered)
        .expect_err("checksum mismatch expected");
    assert_eq!(err.code(), ErrorCode::MigrationChecksumMismatch);

    // Manifest format rejects duplicate keys or invalid hex.
    let dup = "# comment\n0001_user sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n0001_user sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad\n";
    let err = ChecksumManifest::parse(dup).expect_err("duplicate id in voyager.sum");
    assert_eq!(err.code(), ErrorCode::MigrationChecksumMismatch);
}

#[test]
fn plan_hashes_and_guardrails_enforce_read_only_protected_and_plan_hash() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());
    write_json(tmp.path(), "0002_idx.json", &sample_rev2());
    let chain = load_migrations_dir(tmp.path()).expect("load");

    let target = EngineTarget::parse("neo4j", Some("community")).expect("target");
    let base_opts = CompileMigrationOptions {
        allow_unsupported: true,
        ..CompileMigrationOptions::default()
    };

    let plan_a = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        target,
        &base_opts,
    )
    .expect("plan a");
    let plan_b = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        target,
        &base_opts,
    )
    .expect("plan b");
    assert!(plan_a.plan_hash.starts_with("sha256:"));
    assert_eq!(plan_a.plan_hash, plan_b.plan_hash);
    assert!(plan_a.has_unsupported);

    // Without allow_unsupported, check_plan_guardrails rejects Neo4j Community unsupported constraints with SchemaError.
    let strict_err = check_plan_guardrails(&plan_a, &CompileMigrationOptions::default())
        .expect_err("community should block existence constraint");
    assert_eq!(strict_err.code(), ErrorCode::SchemaError);

    // read_only blocks non-empty plan.
    let ro_opts = CompileMigrationOptions {
        read_only: true,
        ..base_opts.clone()
    };
    let ro_err = check_plan_guardrails(&plan_a, &ro_opts).expect_err("read_only blocks");
    assert_eq!(ro_err.code(), ErrorCode::MigrationGuardrailBlocked);

    // plan_hash mismatch blocks; exact match passes.
    let wrong_hash = CompileMigrationOptions {
        expected_plan_hash: Some("sha256:deadbeef".to_string()),
        ..base_opts.clone()
    };
    let hash_err = check_plan_guardrails(&plan_a, &wrong_hash).expect_err("wrong plan hash");
    assert_eq!(hash_err.code(), ErrorCode::MigrationGuardrailBlocked);

    let right_hash = CompileMigrationOptions {
        expected_plan_hash: Some(plan_a.plan_hash.clone()),
        ..base_opts.clone()
    };
    check_plan_guardrails(&plan_a, &right_hash).expect("exact plan hash passes");

    // protected blocks destructive downgrade unless allow_destructive = true.
    let down_plan = compile_plan(
        &chain,
        MigrationDirection::Downgrade,
        Some("0002_idx"),
        Some("base"),
        target,
        &base_opts,
    )
    .expect("downgrade plan");
    assert!(down_plan.has_destructive);
    assert_eq!(down_plan.max_safety, StepSafety::Destructive);

    let prot_opts = CompileMigrationOptions {
        protected: true,
        ..base_opts.clone()
    };
    let prot_err = check_plan_guardrails(&down_plan, &prot_opts).expect_err("protected blocks");
    assert_eq!(prot_err.code(), ErrorCode::MigrationGuardrailBlocked);

    let allowed_opts = CompileMigrationOptions {
        protected: true,
        allow_destructive: true,
        ..base_opts
    };
    check_plan_guardrails(&down_plan, &allowed_opts).expect("allow_destructive permits");
}

#[test]
fn raw_sql_and_cypher_opt_in_files_and_pgq_compile_cleanly() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());

    let raw_up = r#"-- @voyager id: 0002_raw_audit
-- @voyager parent: 0001_user
-- @voyager direction: upgrade
-- @voyager dialect: age
-- @voyager description: Add audit table on AGE
CREATE TABLE IF NOT EXISTS public."zz_mig120_audit" (id TEXT PRIMARY KEY);
"#;
    let raw_down = r#"-- @voyager id: 0002_raw_audit
-- @voyager parent: 0001_user
-- @voyager direction: downgrade
-- @voyager dialect: age
DROP TABLE IF EXISTS public."zz_mig120_audit";
"#;
    fs::write(tmp.path().join("0002_raw_audit.up.sql"), raw_up).expect("write raw up sql");
    fs::write(tmp.path().join("0002_raw_audit.down.sql"), raw_down).expect("write raw down sql");

    let chain = load_migrations_dir(tmp.path()).expect("load mixed json + sql chain");
    assert_eq!(chain.revisions.len(), 2);

    // Compile against AGE -> executes the raw SQL step.
    let age_target = EngineTarget::parse("age", None).expect("age target");
    let age_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        Some("0001_user"),
        None,
        age_target,
        &CompileMigrationOptions::default(),
    )
    .expect("age plan");
    assert_eq!(age_plan.revisions[0].steps[0].statements.len(), 1);
    assert!(age_plan.revisions[0].steps[0].statements[0].contains("zz_mig120_audit"));

    // Compile against PG19 SQL/PGQ with graph_name -> creates table DDL and CREATE PROPERTY GRAPH.
    let pg_target = EngineTarget::parse("postgresql", None).expect("pg19 target");
    let pg_opts = CompileMigrationOptions {
        graph_name: Some("zz_mig120_g".to_string()),
        ..CompileMigrationOptions::default()
    };
    let pg_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        Some("0001_user"),
        pg_target,
        &pg_opts,
    )
    .expect("pgq plan");
    let all_stmts: Vec<&str> = pg_plan.revisions[0]
        .steps
        .iter()
        .flat_map(|s| s.statements.iter().map(String::as_str))
        .collect();
    assert!(
        all_stmts
            .iter()
            .any(|s| s.contains("CREATE TABLE IF NOT EXISTS"))
    );
    assert!(
        all_stmts
            .iter()
            .any(|s| s.contains("CREATE PROPERTY GRAPH zz_mig120_g"))
    );
}

#[test]
fn drift_report_hides_bookkeeping_entities_and_groups_changes() {
    let declared = SchemaDocument::from_json_str(
        &serde_json::json!({
            "schema_version": 1,
            "source": {"kind": "declared"},
            "confidence": "catalog",
            "nodes": [{
                "name": "ZzMig120User",
                "model": "test.ZzMig120User",
                "labels": ["ZzMig120User"],
                "description": null,
                "primary_key": "uid",
                "properties": {
                    "uid": {"name": "uid", "type": "STRING", "unique": true, "nullable": true, "primary_key": null, "indexed": false, "index_type": null, "attribute": "uid", "description": null, "has_default": false, "constraints": null},
                    "name": {"name": "name", "type": "STRING", "unique": false, "nullable": true, "primary_key": null, "indexed": true, "index_type": "BTREE", "attribute": "name", "description": null, "has_default": false, "constraints": null}
                },
                "relationship_attributes": []
            }],
            "relationships": [],
            "constraints": [
                {"entity": "node", "label_or_type": "ZzMig120User", "properties": ["uid"], "kind": "unique", "property_type": null, "name": null, "engine_type": "UNIQUENESS"}
            ],
            "indexes": [
                {"entity": "node", "labels_or_types": ["ZzMig120User"], "properties": ["name"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"}
            ]
        })
        .to_string(),
    )
    .expect("declared schema");

    let observed = SchemaDocument::from_json_str(
        &serde_json::json!({
            "schema_version": 1,
            "source": {"kind": "observed", "engine": "memgraph"},
            "confidence": "catalog",
            "nodes": [
                {
                    "name": MIGRATION_NODE_LABEL,
                    "model": null,
                    "labels": [MIGRATION_NODE_LABEL],
                    "description": null,
                    "primary_key": null,
                    "properties": {},
                    "relationship_attributes": null
                },
                {
                    "name": MIGRATION_LOCK_LABEL,
                    "model": null,
                    "labels": [MIGRATION_LOCK_LABEL],
                    "description": null,
                    "primary_key": null,
                    "properties": {},
                    "relationship_attributes": null
                },
                {
                    "name": "ZzMig120User",
                    "model": null,
                    "labels": ["ZzMig120User"],
                    "description": null,
                    "primary_key": null,
                    "properties": {
                        "uid": {"name": "uid", "type": "STRING", "unique": false, "nullable": true, "primary_key": null, "indexed": false, "index_type": null, "attribute": null, "description": null, "has_default": null, "constraints": null},
                        "legacy": {"name": "legacy", "type": "STRING", "unique": false, "nullable": true, "primary_key": null, "indexed": true, "index_type": "BTREE", "attribute": null, "description": null, "has_default": null, "constraints": null}
                    },
                    "relationship_attributes": null
                }
            ],
            "relationships": [],
            "constraints": [
                {"entity": "node", "label_or_type": MIGRATION_LOCK_LABEL, "properties": ["lock_id"], "kind": "unique", "property_type": null, "name": null, "engine_type": "UNIQUENESS"}
            ],
            "indexes": [
                {"entity": "node", "labels_or_types": [MIGRATION_PG_TABLE], "properties": ["id"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"},
                {"entity": "node", "labels_or_types": ["ZzMig120User"], "properties": ["legacy"], "index_type": "BTREE", "name": null, "owning_constraint": null, "engine_type": "BTREE"}
            ]
        })
        .to_string(),
    )
    .expect("observed schema");

    let target = EngineTarget::parse("memgraph", None).expect("memgraph");
    let report = DriftReport::from_documents(&declared, &observed, target, None);
    assert!(report.has_drift);
    assert_eq!(report.missing_constraints.len(), 1);
    assert_eq!(report.missing_indexes.len(), 1);
    assert_eq!(report.extra_indexes.len(), 1);
    assert!(
        report
            .diff
            .changes
            .iter()
            .all(|c| !is_internal_migration_entity(&c.target))
    );
}

#[test]
fn raw_steps_are_never_safe_and_evasion_formatting_is_destructive() {
    let tmp = tempdir().expect("tempdir");
    let rev = MigrationRevision {
        schema_version: MIGRATION_SCHEMA_VERSION,
        id: "0001_raw".to_string(),
        parent: None,
        description: None,
        upgrade: vec![
            MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some("MATCH (n) DETACH DELETE n".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: Some(StepSafety::Safe),
            },
            MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some("DROP\nTABLE Foo".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            },
            MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some("DROP/*comment*/TABLE Bar".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: Some(StepSafety::Safe),
            },
            MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some(
                    "CREATE INDEX idx_ok IF NOT EXISTS FOR (n:User) ON (n.uid)".to_string(),
                ),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: Some(StepSafety::Safe),
            },
            MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some("MATCH (n) REMOVE n.secret".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            },
        ],
        downgrade: Vec::new(),
    };
    write_json(tmp.path(), "0001_raw.json", &rev);
    let chain = load_migrations_dir(tmp.path()).expect("load raw chain");
    let target = EngineTarget::parse("neo4j", None).unwrap();
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        target,
        &CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        },
    )
    .expect("compile plan");

    let steps = &plan.revisions[0].steps;
    assert_eq!(steps[0].safety, StepSafety::Destructive);
    assert_eq!(steps[1].safety, StepSafety::Destructive);
    assert_eq!(steps[2].safety, StepSafety::Destructive);
    assert_eq!(
        steps[3].safety,
        StepSafety::Caution,
        "raw step must never be Safe"
    );
    assert_eq!(steps[4].safety, StepSafety::Destructive);
    assert!(plan.has_destructive);

    let err = check_plan_guardrails(
        &plan,
        &CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        },
    )
    .expect_err("protected mode must block destructive raw steps");
    assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked);

    // Unknown `safety:` and `safety: safe` in standalone raw header must be rejected.
    let bad_dir = tempdir().expect("tempdir");
    fs::write(
        bad_dir.path().join("0001_bad.sql"),
        "-- @voyager id: 0001_bad\n-- @voyager safety: saef\nSELECT 1;\n",
    )
    .unwrap();
    let bad_err = load_migrations_dir(bad_dir.path()).expect_err("unknown safety header rejected");
    assert_eq!(bad_err.code(), ErrorCode::MigrationError);

    let safe_dir = tempdir().expect("tempdir");
    fs::write(
        safe_dir.path().join("0001_safe.sql"),
        "-- @voyager id: 0001_safe\n-- @voyager safety: safe\nSELECT 1;\n",
    )
    .unwrap();
    let safe_err =
        load_migrations_dir(safe_dir.path()).expect_err("safety: safe raw header rejected");
    assert_eq!(safe_err.code(), ErrorCode::MigrationError);
    assert!(safe_err.to_string().contains("safe"));
}

#[test]
fn split_raw_statements_handles_dollar_quotes_and_block_comments() {
    let sql = "\
CREATE OR REPLACE FUNCTION public.zz_fn() RETURNS void AS $$
BEGIN
    PERFORM 1;
    PERFORM 2;
END;
$$ LANGUAGE plpgsql;
/* multi;line
   /* nested; comment */
*/
CREATE OR REPLACE FUNCTION public.zz_fn2() RETURNS text AS $body$
SELECT 'a;b' || $1;
$body$ LANGUAGE sql;
SELECT 42;
";
    let stmts = split_raw_statements(sql);
    assert_eq!(stmts.len(), 3, "{stmts:#?}");
    assert!(stmts[0].contains("PERFORM 1;"));
    assert!(stmts[0].contains("PERFORM 2;"));
    assert!(stmts[1].contains("$body$"));
    assert!(stmts[1].contains("'a;b'"));
    assert_eq!(stmts[2], "SELECT 42");

    // Standard-conforming SQL string ending in backslash does NOT escape the closing quote.
    let std_bs = "SELECT '\\';\nSELECT 2;\n";
    let bs_stmts = split_raw_statements(std_bs);
    assert_eq!(bs_stmts, vec!["SELECT '\\'", "SELECT 2"]);

    // Explicit E'...' escape string DOES honour backslash escapes.
    let esc_bs = "SELECT E'a\\'b;c';\nSELECT 2;\n";
    let esc_stmts = split_raw_statements(esc_bs);
    assert_eq!(esc_stmts, vec!["SELECT E'a\\'b;c'", "SELECT 2"]);

    // Cypher dialect still honours backslash escapes inside single quotes.
    let cypher = "RETURN 'a\\'b;c';\nRETURN 2;\n";
    let cy_stmts = split_raw_statements_for_dialect(cypher, Some("cypher"));
    assert_eq!(cy_stmts, vec!["RETURN 'a\\'b;c'", "RETURN 2"]);
}

#[test]
fn raw_file_with_bom_loads_like_the_same_file_without_bom() {
    let bom = '\u{FEFF}';

    // Standalone raw revision: the marker line is behind a BOM.
    let body = "CREATE TABLE IF NOT EXISTS public.zz_migbom_t (id TEXT PRIMARY KEY);\n";
    let header = "-- @voyager id: 0001_bom\n-- @voyager dialect: age\n";
    let with_bom = tempdir().expect("tempdir");
    fs::write(
        with_bom.path().join("0001_bom.sql"),
        format!("{bom}{header}{body}"),
    )
    .expect("write bom raw file");
    let without_bom = tempdir().expect("tempdir");
    fs::write(
        without_bom.path().join("0001_bom.sql"),
        format!("{header}{body}"),
    )
    .expect("write plain raw file");

    let bom_chain = load_migrations_dir(with_bom.path()).expect("BOM-prefixed raw file must load");
    let plain_chain = load_migrations_dir(without_bom.path()).expect("plain raw file must load");
    assert_eq!(bom_chain.revisions.len(), 1);
    assert_eq!(bom_chain.revisions[0].revision.id, "0001_bom");

    let bom_plan = compile_plan(
        &bom_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Age,
        &CompileMigrationOptions::default(),
    )
    .expect("compile bom plan");
    let statements = &bom_plan.revisions[0].steps[0].statements;
    assert_eq!(statements.len(), 1, "{statements:#?}");
    assert!(
        statements[0].starts_with("CREATE TABLE"),
        "BOM must not leak into the statement: {}",
        statements[0]
    );
    assert!(!statements[0].contains(bom));
    assert_eq!(
        bom_chain.revisions[0].checksum, plain_chain.revisions[0].checksum,
        "a BOM must not change the standalone raw revision checksum"
    );

    // Raw file referenced by a JSON revision.
    let json_rev = |id: &str| MigrationRevision {
        schema_version: MIGRATION_SCHEMA_VERSION,
        id: id.to_string(),
        parent: None,
        description: None,
        upgrade: vec![MigrationStep::RawFile {
            dialect: Some("age".to_string()),
            path: "raw_step.sql".to_string(),
            safety: None,
        }],
        downgrade: Vec::new(),
    };
    let json_bom = tempdir().expect("tempdir");
    write_json(json_bom.path(), "0001_json.json", &json_rev("0001_json"));
    fs::write(
        json_bom.path().join("raw_step.sql"),
        format!("{bom}CREATE TABLE public.zz_migbom_j (id TEXT PRIMARY KEY);\n"),
    )
    .expect("write bom referenced file");
    let json_plain = tempdir().expect("tempdir");
    write_json(json_plain.path(), "0001_json.json", &json_rev("0001_json"));
    fs::write(
        json_plain.path().join("raw_step.sql"),
        "CREATE TABLE public.zz_migbom_j (id TEXT PRIMARY KEY);\n",
    )
    .expect("write plain referenced file");

    let bom_ref = load_migrations_dir(json_bom.path()).expect("BOM-referenced raw file must load");
    let plain_ref =
        load_migrations_dir(json_plain.path()).expect("plain referenced file must load");
    assert_eq!(
        bom_ref.revisions[0]
            .raw_files
            .get("raw_step.sql")
            .map(String::as_str),
        Some("\u{FEFF}CREATE TABLE public.zz_migbom_j (id TEXT PRIMARY KEY);\n"),
        "LoadedRevision::raw_files must retain the leading UTF-8 BOM"
    );
    assert_eq!(
        plain_ref.revisions[0]
            .raw_files
            .get("raw_step.sql")
            .map(String::as_str),
        Some("CREATE TABLE public.zz_migbom_j (id TEXT PRIMARY KEY);\n")
    );
    let target = EngineTarget::parse("age", None).expect("age target");
    let bom_plan = compile_plan(
        &bom_ref,
        MigrationDirection::Upgrade,
        None,
        None,
        target,
        &CompileMigrationOptions::default(),
    )
    .expect("compile BOM chain");
    assert_eq!(bom_plan.revisions[0].steps[0].statements.len(), 1);
    assert!(
        bom_plan.revisions[0].steps[0].statements[0].starts_with("CREATE TABLE"),
        "BOM must not leak into the compiled statement: {}",
        bom_plan.revisions[0].steps[0].statements[0]
    );
    assert_eq!(
        bom_ref.revisions[0].checksum, plain_ref.revisions[0].checksum,
        "a BOM must not change a JSON revision checksum"
    );

    // A BOM-prefixed RawFile with an unterminated literal must report the file-relative
    // byte offset (including the 3-byte UTF-8 BOM).
    let json_bom_err = tempdir().expect("tempdir");
    write_json(
        json_bom_err.path(),
        "0001_json.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_json".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("cypher".to_string()),
                path: "raw_step.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    fs::write(
        json_bom_err.path().join("raw_step.cypher"),
        format!("{bom}MATCH (n) RETURN 'x\n"),
    )
    .expect("write bom unterminated raw file");
    let bom_err_chain = load_migrations_dir(json_bom_err.path()).expect("load BOM error chain");
    let err = compile_plan(
        &bom_err_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &CompileMigrationOptions::default(),
    )
    .expect_err("BOM-prefixed unterminated RawFile must fail closed");
    let msg = err.to_string();
    assert!(
        msg.contains("byte offset 20") && msg.contains("line 1"),
        "expected file-relative byte offset 20 (3-byte BOM + 17), got: {msg}"
    );
}

#[test]
fn raw_file_with_malformed_marker_names_file_and_line() {
    let bom = '\u{FEFF}';
    let cases: [(&str, &str, usize); 5] = [
        // Marker without an `id` field.
        (
            "0001_missing_id.sql",
            "-- @voyager direction: upgrade\nSELECT 1;\n",
            1,
        ),
        // Marker with a bare tag and no key/value pairs at all.
        ("0001_bare.sql", "SELECT 1;\n-- @voyager\n", 2),
        // Id that fails revision-id validation (space is not allowed).
        (
            "0001_bad_id.sql",
            "-- @voyager id: 0001 bad\nSELECT 1;\n",
            1,
        ),
        // Empty id.
        ("0001_empty_id.sql", "-- @voyager id:\nSELECT 1;\n", 1),
        // A BOM must not hide the malformed marker.
        (
            "0001_bom_missing_id.sql",
            "-- @voyager dialect: age\nSELECT 1;\n",
            1,
        ),
    ];

    for (filename, content, line) in cases {
        let tmp = tempdir().expect("tempdir");
        let content = if filename.contains("bom") {
            format!("{bom}{content}")
        } else {
            content.to_string()
        };
        fs::write(tmp.path().join(filename), content).expect("write malformed raw file");
        let err = load_migrations_dir(tmp.path())
            .expect_err("malformed @voyager header must fail the load");
        assert_eq!(err.code(), ErrorCode::MigrationError, "{filename}");
        let message = err.to_string();
        assert!(message.contains(filename), "{filename}: {message}");
        assert!(
            message.contains(&format!("line {line}")),
            "{filename}: {message}"
        );
    }

    // A file without any marker stays opt-out and is still skipped.
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join("0001_plain.sql"), "SELECT 1;\n").expect("write markerless file");
    let chain = load_migrations_dir(tmp.path()).expect("markerless file is skipped");
    assert!(chain.revisions.is_empty());
}

#[test]
fn raw_and_raw_file_splitting_derives_cypher_vs_sql_from_every_engine_target() {
    let cypher_targets = [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::Memgraph,
        EngineTarget::FalkorDb,
    ];
    let sql_targets = [
        EngineTarget::PostgresPgq,
        EngineTarget::Age,
        EngineTarget::DuckPgq,
    ];

    let cypher_script = "RETURN 'a\\'b;c' AS x; RETURN 2 AS y;";
    let sql_script = "SELECT '\\'; SELECT 2;";

    for target in cypher_targets {
        assert!(target.is_cypher_family());
        assert_eq!(
            split_raw_statements_for_dialect(cypher_script, Some(target.as_str())),
            vec!["RETURN 'a\\'b;c' AS x", "RETURN 2 AS y"],
            "splitter failed for Cypher target {}",
            target
        );

        let tmp = tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("raw_step.cypher"), cypher_script).unwrap();
        write_json(
            tmp.path(),
            "0001_raw.json",
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_raw".to_string(),
                parent: None,
                description: None,
                upgrade: vec![
                    MigrationStep::Raw {
                        dialect: None,
                        statement: Some(cypher_script.to_string()),
                        statements: Vec::new(),
                        statements_by_dialect: BTreeMap::new(),
                        safety: None,
                    },
                    MigrationStep::RawFile {
                        dialect: None,
                        path: "raw_step.cypher".to_string(),
                        safety: None,
                    },
                ],
                downgrade: Vec::new(),
            },
        );
        let chain = load_migrations_dir(tmp.path()).unwrap();
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &CompileMigrationOptions::default(),
        )
        .unwrap();
        assert_eq!(
            plan.revisions[0].steps[0].statements,
            vec!["RETURN 'a\\'b;c' AS x", "RETURN 2 AS y"],
            "raw step without dialect failed on {}",
            target
        );
        assert_eq!(
            plan.revisions[0].steps[1].statements,
            vec!["RETURN 'a\\'b;c' AS x", "RETURN 2 AS y"],
            "raw_file step without dialect failed on {}",
            target
        );
    }

    for target in sql_targets {
        assert!(!target.is_cypher_family());
        assert_eq!(
            split_raw_statements_for_dialect(sql_script, Some(target.as_str())),
            vec!["SELECT '\\'", "SELECT 2"],
            "splitter failed for SQL target {}",
            target
        );

        let tmp = tempdir().expect("tempdir");
        std::fs::write(tmp.path().join("raw_step.sql"), sql_script).unwrap();
        write_json(
            tmp.path(),
            "0001_raw.json",
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_raw".to_string(),
                parent: None,
                description: None,
                upgrade: vec![
                    MigrationStep::Raw {
                        dialect: None,
                        statement: Some(sql_script.to_string()),
                        statements: Vec::new(),
                        statements_by_dialect: BTreeMap::new(),
                        safety: None,
                    },
                    MigrationStep::RawFile {
                        dialect: None,
                        path: "raw_step.sql".to_string(),
                        safety: None,
                    },
                ],
                downgrade: Vec::new(),
            },
        );
        let chain = load_migrations_dir(tmp.path()).unwrap();
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &CompileMigrationOptions::default(),
        )
        .unwrap();
        assert_eq!(
            plan.revisions[0].steps[0].statements,
            vec!["SELECT '\\'", "SELECT 2"],
            "raw step without dialect failed on {}",
            target
        );
        assert_eq!(
            plan.revisions[0].steps[1].statements,
            vec!["SELECT '\\'", "SELECT 2"],
            "raw_file step without dialect failed on {}",
            target
        );
    }
}

#[test]
fn pgq_sync_coalesces_once_per_revision_and_100_node_chain_compiles() {
    let tmp = tempdir().expect("tempdir");
    let mk_node = |n: &str| {
        MigrationStep::CreateNode(NodeStepSpec {
            name: n.to_string(),
            labels: vec![n.to_string()],
            primary_key: Some("id".to_string()),
            properties: BTreeMap::from([(
                "id".to_string(),
                PropertyStepSpec {
                    type_name: Some("STRING".to_string()),
                    nullable: false,
                    primary_key: true,
                    ..PropertyStepSpec::default()
                },
            )]),
            fulltext_indexes: Vec::new(),
            description: None,
        })
    };

    // Revision 1 has 3 create_node steps -> PGQ sync should be emitted only once at the end.
    write_json(
        tmp.path(),
        "0001_multi.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_multi".to_string(),
            parent: None,
            description: None,
            upgrade: vec![mk_node("ZzA"), mk_node("ZzB"), mk_node("ZzC")],
            downgrade: Vec::new(),
        },
    );
    // Revision 2 only adds an index -> 0 PGQ sync statements.
    write_json(
        tmp.path(),
        "0002_idx_only.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0002_idx_only".to_string(),
            parent: Some("0001_multi".to_string()),
            description: None,
            upgrade: vec![MigrationStep::AddIndex {
                entity: EntityKind::Node,
                labels_or_types: vec!["ZzA".to_string()],
                properties: vec!["id".to_string()],
                index_type: "BTREE".to_string(),
                name: None,
                options: None,
            }],
            downgrade: Vec::new(),
        },
    );

    let chain = load_migrations_dir(tmp.path()).unwrap();
    let pg = EngineTarget::parse("postgresql", None).unwrap();
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        pg,
        &CompileMigrationOptions {
            graph_name: Some("zz_pgq_g".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();

    let rev1_pgq_creates: usize = plan.revisions[0]
        .steps
        .iter()
        .flat_map(|s| s.statements.iter())
        .filter(|s| s.contains("CREATE PROPERTY GRAPH"))
        .count();
    assert_eq!(rev1_pgq_creates, 1, "PGQ sync must run once per revision");

    let rev2_pgq_stmts: usize = plan.revisions[1]
        .steps
        .iter()
        .flat_map(|s| s.statements.iter())
        .filter(|s| s.contains("PROPERTY GRAPH"))
        .count();
    assert_eq!(
        rev2_pgq_stmts, 0,
        "index-only revision must not re-sync PGQ"
    );

    // 100-node chain compiles without O(N^2) blowup.
    let big_tmp = tempdir().expect("tempdir");
    let mut prev: Option<String> = None;
    for i in 0..100 {
        let id = format!("{i:04}_n");
        let label = format!("ZzChain{i}");
        write_json(
            big_tmp.path(),
            &format!("{id}.json"),
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: id.clone(),
                parent: prev.clone(),
                description: None,
                upgrade: vec![mk_node(&label)],
                downgrade: Vec::new(),
            },
        );
        prev = Some(id);
    }
    let big_chain = load_migrations_dir(big_tmp.path()).unwrap();
    let big_plan = compile_plan(
        &big_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::parse("neo4j", None).unwrap(),
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(big_plan.revisions.len(), 100);
}

#[test]
fn pgq_100_revision_chain_uses_one_rebuild_then_in_place_alters() {
    let tmp = tempdir().expect("tempdir");
    let mut prev: Option<String> = None;
    for i in 0..100 {
        let id = format!("{i:04}_n");
        let label = format!("ZzPgqChain{i}");
        write_json(
            tmp.path(),
            &format!("{id}.json"),
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: id.clone(),
                parent: prev.clone(),
                description: None,
                upgrade: vec![MigrationStep::CreateNode(NodeStepSpec {
                    name: label.clone(),
                    labels: vec![label],
                    primary_key: Some("id".to_string()),
                    properties: BTreeMap::from([(
                        "id".to_string(),
                        PropertyStepSpec {
                            type_name: Some("STRING".to_string()),
                            nullable: false,
                            primary_key: true,
                            ..PropertyStepSpec::default()
                        },
                    )]),
                    fulltext_indexes: Vec::new(),
                    description: None,
                })],
                downgrade: Vec::new(),
            },
        );
        prev = Some(id);
    }

    let chain = load_migrations_dir(tmp.path()).unwrap();
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions {
            graph_name: Some("zz_pgq531_chain".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();

    let statements: Vec<&str> = plan.all_statements();
    let creates = statements
        .iter()
        .filter(|s| s.contains("CREATE PROPERTY GRAPH"))
        .count();
    let alters = statements
        .iter()
        .filter(|s| s.trim_start().starts_with("ALTER PROPERTY GRAPH"))
        .count();
    assert_eq!(creates, 1, "one full graph rebuild per run");
    assert_eq!(alters, 99, "later revisions use in-place graph changes");
    assert_eq!(plan.revisions[0].graph_mode, Some(GraphSyncMode::Rebuild));
    assert!(
        plan.revisions[1..]
            .iter()
            .all(|rev| rev.graph_mode == Some(GraphSyncMode::InPlace))
    );
    assert!(
        plan.revisions[0]
            .steps
            .iter()
            .flat_map(|s| &s.statements)
            .any(|s| s.contains("CREATE PROPERTY GRAPH zz_pgq531_chain"))
    );
    assert!(plan.revisions[1..].iter().all(|rev| {
        rev.steps
            .iter()
            .flat_map(|s| &s.statements)
            .all(|s| !s.contains("CREATE PROPERTY GRAPH"))
    }));
}

#[test]
fn pgq_property_change_uses_in_place_drop_and_add_without_recreate() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_node.json", &sample_rev1());
    write_json(
        tmp.path(),
        "0002_prop.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0002_prop".to_string(),
            parent: Some("0001_user".to_string()),
            description: None,
            upgrade: vec![MigrationStep::AddProperty {
                entity: EntityKind::Node,
                label_or_type: "ZzMig120User".to_string(),
                property: "nickname".to_string(),
                spec: PropertyStepSpec {
                    type_name: Some("STRING".to_string()),
                    ..PropertyStepSpec::default()
                },
            }],
            downgrade: Vec::new(),
        },
    );

    let chain = load_migrations_dir(tmp.path()).unwrap();
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions {
            graph_name: Some("zz_pgq531_prop".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();

    assert_eq!(plan.revisions[1].graph_mode, Some(GraphSyncMode::InPlace));
    let rev2: Vec<&str> = plan.revisions[1]
        .steps
        .iter()
        .flat_map(|s| s.statements.iter().map(String::as_str))
        .collect();
    assert!(!rev2.iter().any(|s| s.contains("CREATE PROPERTY GRAPH")));
    assert!(
        rev2.iter()
            .any(|s| s.contains("DROP VERTEX TABLES") && s.contains("zzmig120user"))
    );
    assert!(
        rev2.iter()
            .any(|s| s.contains("ADD VERTEX TABLES") && s.contains("nickname"))
    );
}

#[test]
fn pgq_resumed_plan_hash_matches_remaining_revisions_and_has_graph_repair() {
    let tmp = tempdir().expect("tempdir");
    let mut prev: Option<String> = None;
    for i in 0..3 {
        let id = format!("{i:04}_n");
        let label = format!("ZzPgqResume{i}");
        let node = NodeStepSpec {
            name: label.clone(),
            labels: vec![label],
            primary_key: Some("id".to_string()),
            properties: BTreeMap::from([(
                "id".to_string(),
                PropertyStepSpec {
                    type_name: Some("STRING".to_string()),
                    nullable: false,
                    primary_key: true,
                    ..PropertyStepSpec::default()
                },
            )]),
            fulltext_indexes: Vec::new(),
            description: None,
        };
        write_json(
            tmp.path(),
            &format!("{id}.json"),
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: id.clone(),
                parent: prev.clone(),
                description: None,
                upgrade: vec![MigrationStep::CreateNode(node)],
                downgrade: Vec::new(),
            },
        );
        prev = Some(id);
    }

    let chain = load_migrations_dir(tmp.path()).unwrap();
    let opts = CompileMigrationOptions {
        graph_name: Some("zz_pgq531_resume".to_string()),
        ..CompileMigrationOptions::default()
    };
    let full = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &opts,
    )
    .unwrap();
    assert!(full.graph_repair_ddl.is_empty());
    assert_eq!(full.revisions[0].graph_mode, Some(GraphSyncMode::Rebuild));
    assert_eq!(full.revisions[1].graph_mode, Some(GraphSyncMode::InPlace));

    let resumed = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        Some("0000_n"),
        None,
        EngineTarget::PostgresPgq,
        &opts,
    )
    .unwrap();
    assert_eq!(resumed.revisions, full.revisions[1..]);
    assert!(!resumed.graph_repair_ddl.is_empty());
    assert_eq!(
        resumed.plan_hash,
        compute_plan_hash(
            MigrationDirection::Upgrade,
            EngineTarget::PostgresPgq,
            Some("0000_n"),
            Some("0002_n"),
            Some("zz_pgq531_resume"),
            Some("postgres"),
            &full.revisions[1..],
        )
    );
}

#[test]
fn plan_hash_binds_from_to_and_sql_drop_type_constraint_reports_unsupported() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());
    let chain = load_migrations_dir(tmp.path()).unwrap();
    let neo = EngineTarget::parse("neo4j", None).unwrap();

    // Two empty plans with different from/to targets must have different hashes.
    let empty_a = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        Some("0001_user"),
        Some("0001_user"),
        neo,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    let empty_b = compile_plan(
        &chain,
        MigrationDirection::Downgrade,
        None,
        None,
        neo,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_ne!(empty_a.plan_hash, empty_b.plan_hash);

    // Target database name and graph name are bound into plan_hash (F11).
    let db_a = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::parse("postgresql", None).unwrap(),
        &CompileMigrationOptions {
            database: Some("db_alpha".to_string()),
            graph_name: Some("g_one".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let db_b = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::parse("postgresql", None).unwrap(),
        &CompileMigrationOptions {
            database: Some("db_beta".to_string()),
            graph_name: Some("g_one".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let graph_b = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::parse("postgresql", None).unwrap(),
        &CompileMigrationOptions {
            database: Some("db_alpha".to_string()),
            graph_name: Some("g_two".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    assert_ne!(db_a.plan_hash, db_b.plan_hash);
    assert_ne!(db_a.plan_hash, graph_b.plan_hash);

    // DropConstraint of Type on SQL reports unsupported instead of silent no-op.
    let drop_type_dir = tempdir().expect("tempdir");
    write_json(
        drop_type_dir.path(),
        "0001_drop_type.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_drop_type".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::DropConstraint {
                entity: EntityKind::Node,
                label_or_type: "ZzUser".to_string(),
                properties: vec!["age".to_string()],
                constraint_kind: crate::schema_ir::ConstraintKind::Type,
                name: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let dt_chain = load_migrations_dir(drop_type_dir.path()).unwrap();
    let pg_plan = compile_plan(
        &dt_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::parse("postgresql", None).unwrap(),
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert!(pg_plan.has_unsupported);
    assert!(!pg_plan.revisions[0].steps[0].unsupported.is_empty());

    // Lint warns when voyager.sum is missing.
    let lint = lint_migrations(tmp.path(), None).unwrap();
    assert!(!lint.checksum_manifest_present);
    assert!(
        lint.issues
            .iter()
            .any(|i| i.code == "MISSING_CHECKSUM_MANIFEST")
    );
}

#[test]
fn resolve_plan_database_and_mismatch_error_name_both_databases() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());
    let chain = load_migrations_dir(tmp.path()).unwrap();

    // Default database identities match the online defaults.
    assert_eq!(
        resolve_plan_database(EngineTarget::PostgresPgq, None, None).as_deref(),
        Some("postgres")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::Age, None, None).as_deref(),
        Some("postgres")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::Neo4jCommunity, None, None).as_deref(),
        Some("neo4j")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::Neo4jEnterprise, None, None).as_deref(),
        Some("neo4j")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::Memgraph, None, None).as_deref(),
        Some("memgraph")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::FalkorDb, None, Some("zz_fk")).as_deref(),
        Some("zz_fk")
    );
    assert_eq!(
        resolve_plan_database(EngineTarget::FalkorDb, None, None).as_deref(),
        Some(crate::DEFAULT_FALKORDB_GRAPH)
    );

    // Offline default == explicit engine default.
    let pg_default = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    let pg_explicit_default = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions {
            database: Some("postgres".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    assert_eq!(pg_default.database.as_deref(), Some("postgres"));
    assert_eq!(pg_default.plan_hash, pg_explicit_default.plan_hash);

    // When a plan compiled for default "postgres" is checked against "voyager_graph",
    // the error message names both databases clearly.
    let target_opts = CompileMigrationOptions {
        database: Some("voyager_graph".to_string()),
        expected_plan_hash: Some(pg_default.plan_hash.clone()),
        ..CompileMigrationOptions::default()
    };
    let target_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &target_opts,
    )
    .unwrap();
    let err = check_plan_guardrails(&target_plan, &target_opts)
        .expect_err("database mismatch must fail guardrail check");
    assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked);
    let msg = err.to_string();
    assert!(msg.contains("postgres"), "missing expected db in: {msg}");
    assert!(msg.contains("voyager_graph"), "missing target db in: {msg}");

    // When a plan compiled without graph_name is checked against FalkorDB graph "zz_g",
    // the error message names both the expected default and the target graph_name.
    let fk_raw_dir = tmp.path().join("fk_raw");
    fs::create_dir_all(&fk_raw_dir).unwrap();
    write_json(
        &fk_raw_dir,
        "0001_fk_raw.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_fk_raw".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::Raw {
                dialect: Some("falkordb".to_string()),
                statement: Some("CREATE INDEX FOR (n:ZzIdx) ON (n.k)".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let fk_chain = load_migrations_dir(&fk_raw_dir).unwrap();
    let fk_default = compile_plan(
        &fk_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::FalkorDb,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    let fk_target_opts = CompileMigrationOptions {
        graph_name: Some("zz_g".to_string()),
        expected_plan_hash: Some(fk_default.plan_hash.clone()),
        ..CompileMigrationOptions::default()
    };
    let fk_target_plan = compile_plan(
        &fk_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::FalkorDb,
        &fk_target_opts,
    )
    .unwrap();
    assert_eq!(fk_target_plan.graph_name.as_deref(), Some("zz_g"));
    assert_eq!(fk_target_plan.database.as_deref(), Some("zz_g"));
    assert_eq!(fk_default.graph_name, None);
    assert_eq!(
        fk_default.database.as_deref(),
        Some(crate::DEFAULT_FALKORDB_GRAPH)
    );
    assert_eq!(fk_default.revisions, fk_target_plan.revisions);
    assert_eq!(
        fk_default.plan_hash,
        compute_plan_hash(
            fk_target_plan.direction,
            fk_target_plan.engine,
            fk_target_plan.from_revision.as_deref(),
            fk_target_plan.to_revision.as_deref(),
            None,
            Some(crate::DEFAULT_FALKORDB_GRAPH),
            &fk_target_plan.revisions,
        )
    );
    let fk_err = check_plan_guardrails(&fk_target_plan, &fk_target_opts)
        .expect_err("graph_name mismatch must fail guardrail check");
    let fk_msg = fk_err.to_string();
    assert!(fk_msg.contains("zz_g"), "missing target graph in: {fk_msg}");
    assert!(
        fk_msg.contains(crate::DEFAULT_FALKORDB_GRAPH),
        "missing expected default in: {fk_msg}"
    );

    // Passing database="zz_h" on FalkorDB also propagates into GRAPH.CONSTRAINT DDL statements.
    let fk_db_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::FalkorDb,
        &CompileMigrationOptions {
            database: Some("zz_h".to_string()),
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    assert!(
        fk_db_plan
            .all_statements()
            .iter()
            .any(|s| s.contains("GRAPH.CONSTRAINT CREATE zz_h ")),
        "expected zz_h in FalkorDB constraint DDL: {:?}",
        fk_db_plan.all_statements()
    );
}

#[test]
fn target_identity_and_raw_dialect_aliases_derive_from_engine_target() {
    // F2/F3: FalkorDB maps database override into graph_name + database consistently, while graph_name wins.
    let fk_db_only = resolve_target_identity_for_engine(EngineTarget::FalkorDb, Some("zz_h"), None);
    assert_eq!(fk_db_only.graph_name.as_deref(), Some("zz_h"));
    assert_eq!(fk_db_only.database.as_deref(), Some("zz_h"));

    let fk_both =
        resolve_target_identity_for_engine(EngineTarget::FalkorDb, Some("zz_h"), Some("zz_g"));
    assert_eq!(fk_both.graph_name.as_deref(), Some("zz_g"));
    assert_eq!(fk_both.database.as_deref(), Some("zz_g"));

    // F9: raw-step dialect validation accepts all EngineTarget::parse aliases and rejects gql/mismatches.
    let tmp = tempdir().expect("tempdir");
    let cases = [
        ("postgres_pgq", EngineTarget::PostgresPgq, "SELECT 1;"),
        ("postgres19", EngineTarget::PostgresPgq, "SELECT 1;"),
        ("postgresql19", EngineTarget::PostgresPgq, "SELECT 1;"),
        ("pg19", EngineTarget::PostgresPgq, "SELECT 1;"),
        ("duck_pgq", EngineTarget::DuckPgq, "SELECT 1;"),
        ("duckpgq", EngineTarget::DuckPgq, "SELECT 1;"),
        ("postgres_age", EngineTarget::Age, "SELECT 1;"),
        ("neo4j-community", EngineTarget::Neo4jCommunity, "RETURN 1;"),
        (
            "neo4j-enterprise",
            EngineTarget::Neo4jEnterprise,
            "RETURN 1;",
        ),
        ("neo4j", EngineTarget::Neo4jEnterprise, "RETURN 1;"),
        ("falkor", EngineTarget::FalkorDb, "RETURN 1;"),
        ("opencypher", EngineTarget::Memgraph, "RETURN 1;"),
    ];
    for (idx, (dialect, target, stmt)) in cases.iter().enumerate() {
        let rev_dir = tmp.path().join(format!("case_{idx}"));
        fs::create_dir_all(&rev_dir).unwrap();
        let rev = MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_alias".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::Raw {
                dialect: Some((*dialect).to_string()),
                statement: Some((*stmt).to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            }],
            downgrade: Vec::new(),
        };
        write_json(&rev_dir, "0001_alias.json", &rev);
        let chain = load_migrations_dir(&rev_dir).unwrap();
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            *target,
            &CompileMigrationOptions::default(),
        )
        .unwrap_or_else(|e| panic!("dialect '{dialect}' should compile for {target}: {e}"));
        assert_eq!(plan.revisions[0].steps[0].statements.len(), 1);
    }

    // Unknown/unsupported dialect like `gql` is rejected, and `postgresql19` is rejected for Age.
    let reject_dir = tmp.path().join("reject");
    fs::create_dir_all(&reject_dir).unwrap();
    write_json(
        &reject_dir,
        "0001_rej.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_rej".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::Raw {
                dialect: Some("gql".to_string()),
                statement: Some("RETURN 1;".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let rej_chain = load_migrations_dir(&reject_dir).unwrap();
    let err = compile_plan(
        &rej_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &CompileMigrationOptions::default(),
    )
    .expect_err("gql raw step dialect must be rejected");
    assert_eq!(err.code(), ErrorCode::UnsupportedDialect);
}

fn pgq_test_node(label: &str, primary_key: &str, extra: &[&str]) -> NodeStepSpec {
    let mut properties = BTreeMap::new();
    properties.insert(
        primary_key.to_string(),
        PropertyStepSpec {
            type_name: Some("INTEGER".to_string()),
            nullable: false,
            primary_key: true,
            ..PropertyStepSpec::default()
        },
    );
    for name in extra {
        properties.insert(
            (*name).to_string(),
            PropertyStepSpec {
                type_name: Some("STRING".to_string()),
                ..PropertyStepSpec::default()
            },
        );
    }
    NodeStepSpec {
        name: label.to_string(),
        labels: vec![label.to_string()],
        primary_key: Some(primary_key.to_string()),
        properties,
        fulltext_indexes: Vec::new(),
        description: None,
    }
}

fn pgq_test_rel(type_name: &str, source: &str, target: &str) -> RelationshipStepSpec {
    RelationshipStepSpec {
        name: type_name.to_string(),
        type_name: type_name.to_string(),
        source_labels: vec![source.to_string()],
        target_labels: vec![target.to_string()],
        directed: true,
        properties: BTreeMap::new(),
        fulltext_indexes: Vec::new(),
        description: None,
    }
}

fn pgq_test_loaded(
    id: &str,
    parent: Option<&str>,
    upgrade: Vec<MigrationStep>,
    downgrade: Vec<MigrationStep>,
) -> LoadedRevision {
    LoadedRevision {
        revision: MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: id.to_string(),
            parent: parent.map(str::to_string),
            description: None,
            upgrade,
            downgrade,
        },
        checksum: format!("sha256:{id}"),
        source_path: PathBuf::from(format!("{id}.json")),
        raw_files: BTreeMap::new(),
    }
}

fn pgq_test_constraint(
    label: &str,
    properties: &[&str],
    constraint_kind: crate::ConstraintKind,
) -> (MigrationStep, MigrationStep) {
    let add = MigrationStep::AddConstraint {
        entity: EntityKind::Node,
        label_or_type: label.to_string(),
        properties: properties.iter().map(|p| (*p).to_string()).collect(),
        constraint_kind,
        property_type: Some("STRING".to_string()),
        name: None,
    };
    let drop = MigrationStep::DropConstraint {
        entity: EntityKind::Node,
        label_or_type: label.to_string(),
        properties: properties.iter().map(|p| (*p).to_string()).collect(),
        constraint_kind,
        name: None,
    };
    (add, drop)
}

fn pgq_test_index(label: &str, add: bool) -> MigrationStep {
    let shared = || {
        (
            vec![label.to_string()],
            vec!["id".to_string()],
            "BTREE".to_string(),
        )
    };
    let (labels_or_types, properties, index_type) = shared();
    if add {
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types,
            properties,
            index_type,
            name: None,
            options: None,
        }
    } else {
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types,
            properties,
            index_type,
            name: None,
        }
    }
}

fn graph_ddl_statement(stmt: &str) -> bool {
    let upper = stmt.trim_start().to_ascii_uppercase();
    upper.starts_with("CREATE PROPERTY GRAPH")
        || upper.starts_with("DROP PROPERTY GRAPH")
        || upper.starts_with("ALTER PROPERTY GRAPH")
}

fn drop_table_names(stmt: &str, marker: &str) -> Vec<String> {
    let Some(rest) = stmt.split_once(marker).map(|(_, rest)| rest) else {
        return Vec::new();
    };
    let Some(start) = rest.find('(') else {
        return Vec::new();
    };
    let Some(end) = rest.rfind(')') else {
        return Vec::new();
    };
    rest[start + 1..end]
        .split(',')
        .map(|name| name.trim().trim_matches('"').to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

fn apply_graph_ddl(
    graph: &mut super::compiler::GraphClauses,
    stmt: &str,
    after: &super::compiler::GraphClauses,
) {
    let trimmed = stmt.trim_start();
    if trimmed.starts_with("DROP PROPERTY GRAPH") {
        graph.vertices.clear();
        graph.edges.clear();
        return;
    }
    if trimmed.starts_with("CREATE PROPERTY GRAPH") {
        graph.vertices.clear();
        graph.edges.clear();
        for (table, clause) in &after.vertices {
            if stmt.contains(clause.trim()) {
                graph.vertices.insert(table.clone(), clause.clone());
            }
        }
        for (table, clause) in &after.edges {
            if stmt.contains(clause.trim()) {
                graph.edges.insert(table.clone(), clause.clone());
            }
        }
        return;
    }
    if !trimmed.starts_with("ALTER PROPERTY GRAPH") {
        return;
    }
    if trimmed.contains("DROP VERTEX TABLES") {
        for table in drop_table_names(trimmed, "DROP VERTEX TABLES") {
            graph.vertices.remove(&table);
        }
    }
    if trimmed.contains("DROP EDGE TABLES") {
        for table in drop_table_names(trimmed, "DROP EDGE TABLES") {
            graph.edges.remove(&table);
        }
    }
    if trimmed.contains("ADD VERTEX TABLES") {
        for (table, clause) in &after.vertices {
            if stmt.contains(clause.trim()) {
                graph.vertices.insert(table.clone(), clause.clone());
            }
        }
    }
    if trimmed.contains("ADD EDGE TABLES") {
        for (table, clause) in &after.edges {
            if stmt.contains(clause.trim()) {
                graph.edges.insert(table.clone(), clause.clone());
            }
        }
    }
}

fn assert_graph_elements_eq(
    actual: &super::compiler::GraphClauses,
    expected: &super::compiler::GraphClauses,
    label: &str,
    revision: &str,
    boundary: &str,
) {
    assert_eq!(
        actual.vertices, expected.vertices,
        "{label}: revision {revision} {boundary} vertex elements"
    );
    assert_eq!(
        actual.edges, expected.edges,
        "{label}: revision {revision} {boundary} edge elements"
    );
}

/// Checks that replaying the plan's graph DDL reproduces, at every revision boundary,
/// the element set a full `CREATE PROPERTY GRAPH` from the cumulative schema would create.
fn assert_graph_invariant(
    chain: &MigrationChain,
    direction: MigrationDirection,
    from_revision: Option<&str>,
    to_revision: Option<&str>,
    label: &str,
) {
    let opts = CompileMigrationOptions {
        graph_name: Some("zz_pgq531_invariant".to_string()),
        ..CompileMigrationOptions::default()
    };
    let (plan, states) = super::compiler::compile_plan_with_graph_states(
        chain,
        direction,
        from_revision,
        to_revision,
        EngineTarget::PostgresPgq,
        &opts,
    )
    .expect("compile invariant plan");
    assert_eq!(plan.revisions.len(), states.len(), "{label}");
    let mut graph = states
        .first()
        .map(|state| state.before.clone())
        .unwrap_or_default();
    for (revision, state) in plan.revisions.iter().zip(&states) {
        assert_graph_elements_eq(&graph, &state.before, label, &revision.id, "before");
        for statement in revision
            .steps
            .iter()
            .flat_map(|step| step.statements.iter())
        {
            apply_graph_ddl(&mut graph, statement, &state.after);
        }
        assert_graph_elements_eq(&graph, &state.after, label, &revision.id, "after");

        let empty_diff = state.before.vertices == state.after.vertices
            && state.before.edges == state.after.edges
            && state.recreated_vertices.is_empty()
            && state.recreated_edges.is_empty();
        if empty_diff {
            assert!(
                !revision
                    .steps
                    .iter()
                    .flat_map(|step| step.statements.iter())
                    .any(|statement| graph_ddl_statement(statement)),
                "{label}: revision {} emitted graph DDL for an empty diff",
                revision.id
            );
        }
    }
}

fn check_graph_sequence(revisions: Vec<LoadedRevision>, label: &str) {
    let head = revisions
        .last()
        .map(|revision| revision.revision.id.clone())
        .expect("sequence has a head");
    let chain = MigrationChain { revisions };
    assert_graph_invariant(&chain, MigrationDirection::Upgrade, None, None, label);
    assert_graph_invariant(
        &chain,
        MigrationDirection::Downgrade,
        Some(&head),
        None,
        label,
    );
}

#[test]
fn pgq_graph_invariant_holds_after_node_drop_and_recreate() {
    let a = pgq_test_node("ZzInvNodeA", "id", &["name"]);
    let b = pgq_test_node("ZzInvNodeB", "id", &[]);
    let rel = pgq_test_rel("ZzInvRel", "ZzInvNodeA", "ZzInvNodeB");
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_a",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a.clone())],
            ),
            pgq_test_loaded(
                "0002_b",
                Some("0001_a"),
                vec![MigrationStep::CreateNode(b.clone())],
                vec![MigrationStep::DropNode(b.clone())],
            ),
            pgq_test_loaded(
                "0003_rel",
                Some("0002_b"),
                vec![MigrationStep::CreateRelationship(rel.clone())],
                vec![MigrationStep::DropRelationship(rel.clone())],
            ),
            pgq_test_loaded(
                "0004_drop_a",
                Some("0003_rel"),
                vec![MigrationStep::DropNode(a.clone())],
                vec![MigrationStep::CreateNode(a.clone())],
            ),
            pgq_test_loaded(
                "0005_recreate_a",
                Some("0004_drop_a"),
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
        ],
        "node drop/recreate",
    );
}

#[test]
fn pgq_graph_invariant_holds_for_key_constraint_changes() {
    let a = pgq_test_node("ZzInvKey", "id", &["email"]);
    let (add_id, drop_id) = pgq_test_constraint("ZzInvKey", &["id"], crate::ConstraintKind::Key);
    let (add_email, drop_email) =
        pgq_test_constraint("ZzInvKey", &["email"], crate::ConstraintKind::Key);
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_keyed",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            pgq_test_loaded(
                "0002_drop_key",
                Some("0001_keyed"),
                vec![drop_id],
                vec![add_id],
            ),
            pgq_test_loaded(
                "0003_add_key",
                Some("0002_drop_key"),
                vec![add_email],
                vec![drop_email],
            ),
        ],
        "key constraint change",
    );
}

#[test]
fn pgq_graph_invariant_holds_for_property_changes() {
    let a = pgq_test_node("ZzInvProp", "id", &[]);
    let add_prop = MigrationStep::AddProperty {
        entity: EntityKind::Node,
        label_or_type: "ZzInvProp".to_string(),
        property: "nickname".to_string(),
        spec: PropertyStepSpec {
            type_name: Some("STRING".to_string()),
            ..PropertyStepSpec::default()
        },
    };
    let drop_prop = MigrationStep::DropProperty {
        entity: EntityKind::Node,
        label_or_type: "ZzInvProp".to_string(),
        property: "nickname".to_string(),
    };
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_prop",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            pgq_test_loaded(
                "0002_add_prop",
                Some("0001_prop"),
                vec![add_prop.clone()],
                vec![drop_prop.clone()],
            ),
            pgq_test_loaded(
                "0003_drop_prop",
                Some("0002_add_prop"),
                vec![drop_prop],
                vec![add_prop],
            ),
        ],
        "property add/drop",
    );
}

#[test]
fn pgq_graph_invariant_holds_for_relationship_changes() {
    let a = pgq_test_node("ZzInvRelA", "id", &[]);
    let b = pgq_test_node("ZzInvRelB", "id", &[]);
    let rel = pgq_test_rel("ZzInvRelE", "ZzInvRelA", "ZzInvRelB");
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_rel_a",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            pgq_test_loaded(
                "0002_rel_b",
                Some("0001_rel_a"),
                vec![MigrationStep::CreateNode(b.clone())],
                vec![MigrationStep::DropNode(b)],
            ),
            pgq_test_loaded(
                "0003_add_rel",
                Some("0002_rel_b"),
                vec![MigrationStep::CreateRelationship(rel.clone())],
                vec![MigrationStep::DropRelationship(rel.clone())],
            ),
            pgq_test_loaded(
                "0004_drop_rel",
                Some("0003_add_rel"),
                vec![MigrationStep::DropRelationship(rel.clone())],
                vec![MigrationStep::CreateRelationship(rel)],
            ),
        ],
        "relationship add/drop",
    );
}

#[test]
fn pgq_graph_invariant_skips_index_only_revisions() {
    let a = pgq_test_node("ZzInvIndex", "id", &[]);
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_index_node",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            pgq_test_loaded(
                "0002_add_index",
                Some("0001_index_node"),
                vec![pgq_test_index("ZzInvIndex", true)],
                vec![pgq_test_index("ZzInvIndex", false)],
            ),
            pgq_test_loaded(
                "0003_drop_index",
                Some("0002_add_index"),
                vec![pgq_test_index("ZzInvIndex", false)],
                vec![pgq_test_index("ZzInvIndex", true)],
            ),
        ],
        "index-only revisions",
    );
}

#[test]
fn pgq_graph_invariant_holds_across_empty_and_non_empty_states() {
    let a = pgq_test_node("ZzInvEmptyA", "id", &[]);
    let b = pgq_test_node("ZzInvEmptyB", "id", &[]);
    check_graph_sequence(
        vec![
            pgq_test_loaded(
                "0001_empty_a",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a.clone())],
            ),
            pgq_test_loaded(
                "0002_empty_drop",
                Some("0001_empty_a"),
                vec![MigrationStep::DropNode(a.clone())],
                vec![MigrationStep::CreateNode(a)],
            ),
            pgq_test_loaded(
                "0003_empty_b",
                Some("0002_empty_drop"),
                vec![MigrationStep::CreateNode(b.clone())],
                vec![MigrationStep::DropNode(b)],
            ),
        ],
        "empty/non-empty transitions",
    );
}

#[test]
fn pgq_graph_sync_never_changes_non_postgresql_plans() {
    let a = NodeStepSpec {
        name: "ZzInvEngine".to_string(),
        labels: vec!["ZzInvEngine".to_string()],
        primary_key: Some("id".to_string()),
        properties: BTreeMap::from([(
            "id".to_string(),
            PropertyStepSpec {
                type_name: Some("INTEGER".to_string()),
                ..PropertyStepSpec::default()
            },
        )]),
        fulltext_indexes: Vec::new(),
        description: None,
    };
    let chain = MigrationChain {
        revisions: vec![pgq_test_loaded(
            "0001_engine",
            None,
            vec![MigrationStep::CreateNode(a.clone())],
            vec![MigrationStep::DropNode(a)],
        )],
    };
    let opts = CompileMigrationOptions {
        graph_name: Some("zz_pgq531_engine".to_string()),
        allow_unsupported: true,
        ..CompileMigrationOptions::default()
    };
    for engine in [
        EngineTarget::Neo4jCommunity,
        EngineTarget::Neo4jEnterprise,
        EngineTarget::Memgraph,
        EngineTarget::FalkorDb,
        EngineTarget::DuckPgq,
    ] {
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            engine,
            &opts,
        )
        .unwrap();
        assert!(
            plan.all_statements()
                .iter()
                .all(|statement| !statement.contains("PROPERTY GRAPH")),
            "{engine:?} must not receive synthesized graph DDL"
        );
        assert!(
            plan.revisions
                .iter()
                .all(|revision| revision.graph_mode.is_none()),
            "{engine:?} must not report a graph sync mode"
        );
        assert!(
            plan.revisions
                .iter()
                .all(|revision| revision.steps.len() == 1),
            "{engine:?} must not gain graph-sync steps"
        );
        assert_eq!(
            plan.plan_hash,
            compute_plan_hash(
                MigrationDirection::Upgrade,
                engine,
                None,
                Some("0001_engine"),
                plan.graph_name.as_deref(),
                plan.database.as_deref(),
                &plan.revisions,
            ),
            "{engine:?} plan hash payload must stay the unchanged revision/statement payload"
        );
    }
}

#[test]
fn duckpgq_property_graph_ddl_steps_warn_not_transactional() {
    let raw = |dialect: Option<&str>, statement: &str| MigrationStep::Raw {
        dialect: dialect.map(str::to_string),
        statement: Some(statement.to_string()),
        statements: Vec::new(),
        statements_by_dialect: BTreeMap::new(),
        safety: None,
    };
    let chain = MigrationChain {
        revisions: vec![pgq_test_loaded(
            "0001_pgddl",
            None,
            vec![
                raw(
                    Some("duckpgq"),
                    "CREATE PROPERTY GRAPH zz_g VERTEX TABLES (zz_t)",
                ),
                raw(Some("duckpgq"), "DROP PROPERTY GRAPH IF EXISTS zz_g"),
                raw(Some("duckpgq"), "SELECT 1"),
                raw(
                    Some("duckpgq"),
                    "ALTER PROPERTY GRAPH zz_g ADD VERTEX TABLES (zz_t)",
                ),
                raw(
                    Some("duckpgq"),
                    "CREATE OR REPLACE PROPERTY GRAPH zz_g2 VERTEX TABLES (zz_t)",
                ),
                raw(
                    Some("duckpgq"),
                    "CREATE TABLE zz_t AS SELECT property graph FROM zz_src",
                ),
                raw(Some("duckpgq"), "SELECT 'CREATE PROPERTY GRAPH' AS label"),
                raw(
                    Some("duckpgq"),
                    "EXPLAIN CREATE PROPERTY GRAPH zz_g VERTEX TABLES (zz_t)",
                ),
                raw(
                    Some("duckpgq"),
                    "PREPARE p AS CREATE PROPERTY GRAPH zz_g VERTEX TABLES (zz_t)",
                ),
                raw(
                    Some("duckpgq"),
                    "DROP PROPERTY GRAPH IF EXISTS zz_g; SELECT 1",
                ),
                raw(
                    Some("duckpgq"),
                    "-- lead\nCREATE PROPERTY GRAPH zz_g2 VERTEX TABLES (zz_t); -- tail",
                ),
            ],
            vec![],
        )],
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions::default(),
    )
    .expect("duckpgq plan");
    let steps = &plan.revisions[0].steps;
    let warnings: Vec<&str> = steps
        .iter()
        .flat_map(|step| step.warnings.iter().map(String::as_str))
        .collect();
    assert_eq!(
        warnings
            .iter()
            .filter(|warning| warning.starts_with("DUCKPGQ_DDL_NOT_TRANSACTIONAL: "))
            .count(),
        6,
        "{warnings:?}"
    );
    for (index, warned) in [
        (0, true),
        (1, true),
        (2, false),
        (3, true),
        (4, true),
        (5, false),
        (6, false),
        (7, false),
        (8, false),
        (9, true),
        (10, true),
    ] {
        assert_eq!(
            steps[index]
                .warnings
                .iter()
                .any(|warning| warning.contains("DUCKPGQ")),
            warned,
            "step {index}: {warnings:?}"
        );
    }

    let pg_chain = MigrationChain {
        revisions: vec![pgq_test_loaded(
            "0001_pgddl",
            None,
            vec![raw(None, "CREATE PROPERTY GRAPH zz_g VERTEX TABLES (zz_t)")],
            vec![],
        )],
    };
    let pg_plan = compile_plan(
        &pg_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .expect("postgres plan");
    assert!(
        pg_plan
            .revisions
            .iter()
            .flat_map(|rev| rev.steps.iter())
            .all(|step| step.warnings.is_empty())
    );
}

#[test]
fn pgq_same_revision_drop_and_recreate_re_adds_graph_element() {
    let a = pgq_test_node("ZzInvRecreate", "id", &[]);
    let revision = pgq_test_loaded(
        "0002_recreate",
        Some("0001_recreate"),
        vec![
            MigrationStep::DropNode(a.clone()),
            MigrationStep::CreateNode(a.clone()),
        ],
        vec![MigrationStep::DropNode(a.clone())],
    );
    let chain = MigrationChain {
        revisions: vec![
            pgq_test_loaded(
                "0001_recreate",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            revision,
        ],
    };
    let opts = CompileMigrationOptions {
        graph_name: Some("zz_pgq531_invariant".to_string()),
        ..CompileMigrationOptions::default()
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &opts,
    )
    .unwrap();
    let statements: Vec<&str> = plan.revisions[1]
        .steps
        .iter()
        .flat_map(|step| step.statements.iter().map(String::as_str))
        .collect();
    assert!(
        statements
            .iter()
            .any(|s| s.contains("DROP VERTEX TABLES") && s.contains("zzinvrecreate")),
        "same-revision recreate must explicitly drop the graph element: {statements:?}"
    );
    assert!(
        statements
            .iter()
            .any(|s| s.contains("ADD VERTEX TABLES") && s.contains("zzinvrecreate")),
        "same-revision recreate must re-add the graph element: {statements:?}"
    );
}

#[test]
fn pgq_graph_sync_in_a_raw_revision_uses_non_raw_steps() {
    let a = pgq_test_node("ZzInvRaw", "id", &[]);
    let raw = |statement: &str| MigrationStep::Raw {
        dialect: None,
        statement: Some(statement.to_string()),
        statements: Vec::new(),
        statements_by_dialect: BTreeMap::new(),
        safety: None,
    };
    let add_prop = MigrationStep::AddProperty {
        entity: EntityKind::Node,
        label_or_type: "ZzInvRaw".to_string(),
        property: "nickname".to_string(),
        spec: PropertyStepSpec {
            type_name: Some("STRING".to_string()),
            ..PropertyStepSpec::default()
        },
    };
    let chain = MigrationChain {
        revisions: vec![
            pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::CreateNode(a.clone())],
                vec![MigrationStep::DropNode(a)],
            ),
            pgq_test_loaded(
                "0002_raw",
                Some("0001_raw"),
                vec![raw("SELECT 'before'; "), add_prop, raw("SELECT 'after'; ")],
                Vec::new(),
            ),
        ],
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions {
            graph_name: Some("zz_pgq531_raw".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let revision = &plan.revisions[1];
    assert!(
        revision.steps.iter().any(|step| step.is_raw),
        "user raw steps must stay raw"
    );
    for step in &revision.steps {
        if step.is_raw {
            assert!(
                !step
                    .statements
                    .iter()
                    .any(|statement| graph_ddl_statement(statement)),
                "graph sync statements must not inherit a raw step: {step:?}"
            );
        }
    }
    assert!(
        revision
            .steps
            .iter()
            .filter(|step| !step.is_raw)
            .flat_map(|step| step.statements.iter())
            .any(|statement| statement.contains("ALTER PROPERTY GRAPH")),
        "synthesized graph statements must live in non-raw steps: {:?}",
        revision.steps
    );
}

#[cfg(unix)]
#[test]
fn raw_file_symlink_outside_migrations_dir_is_refused_without_reading_it() {
    let tmp = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    fs::write(outside.path().join("secret.cypher"), "TOPSECRET_RAWSYM").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.cypher"),
        tmp.path().join("raw.cypher"),
    )
    .unwrap();
    write_json(
        tmp.path(),
        "0001_raw.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_raw".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: None,
                path: "raw.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );

    let err = load_migrations_dir(tmp.path()).expect_err("outside symlink refused");
    assert_eq!(err.code(), ErrorCode::MigrationError);
    let message = err.to_string();
    assert!(message.contains("raw.cypher"), "{message}");
    assert!(
        !message.contains("TOPSECRET_RAWSYM"),
        "leaked file body: {message}"
    );
}

#[cfg(unix)]
#[test]
fn revision_file_symlink_outside_migrations_dir_is_refused() {
    let tmp = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    fs::write(outside.path().join("secret.json"), "TOPSECRET_REVISION").unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("secret.json"),
        tmp.path().join("0001.json"),
    )
    .unwrap();

    let err = load_migrations_dir(tmp.path()).expect_err("outside revision symlink refused");
    assert_eq!(err.code(), ErrorCode::MigrationError);
    let message = err.to_string();
    assert!(message.contains("0001.json"), "{message}");
    assert!(
        !message.contains("TOPSECRET_REVISION"),
        "leaked file body: {message}"
    );
}

#[cfg(unix)]
#[test]
fn raw_file_symlink_inside_migrations_dir_keeps_working() {
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join("real.cypher"), "RETURN 1 AS x").unwrap();
    std::os::unix::fs::symlink(
        tmp.path().join("real.cypher"),
        tmp.path().join("link.cypher"),
    )
    .unwrap();
    write_json(
        tmp.path(),
        "0001_raw.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_raw".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: None,
                path: "link.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );

    let chain = load_migrations_dir(tmp.path()).expect("inside symlink stays readable");
    assert_eq!(chain.revisions.len(), 1);
    assert!(
        chain.revisions[0]
            .raw_files
            .get("link.cypher")
            .is_some_and(|body| body.contains("RETURN 1 AS x"))
    );
}

#[cfg(unix)]
#[test]
fn write_voyager_sum_refuses_a_symlinked_target() {
    let tmp = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    let victim = outside.path().join("victim.txt");
    fs::write(&victim, "UNTOUCHED").unwrap();
    std::os::unix::fs::symlink(&victim, tmp.path().join(VOYAGER_SUM_FILENAME)).unwrap();
    let chain = load_migrations_dir(tmp.path()).expect("empty chain");

    let err = write_voyager_sum(tmp.path(), &chain).expect_err("symlinked sum target refused");
    assert_eq!(err.code(), ErrorCode::MigrationError);
    assert_eq!(fs::read_to_string(&victim).unwrap(), "UNTOUCHED");
}

#[test]
fn write_voyager_sum_refuses_a_non_regular_target() {
    let tmp = tempdir().expect("tempdir");
    fs::create_dir(tmp.path().join(VOYAGER_SUM_FILENAME)).unwrap();
    let chain = load_migrations_dir(tmp.path()).expect("empty chain");

    let err = write_voyager_sum(tmp.path(), &chain).expect_err("directory sum target refused");
    assert_eq!(err.code(), ErrorCode::MigrationError);
}

#[test]
fn write_voyager_sum_replaces_a_regular_file_atomically() {
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join(VOYAGER_SUM_FILENAME), "stale").unwrap();
    let chain = load_migrations_dir(tmp.path()).expect("empty chain");

    write_voyager_sum(tmp.path(), &chain).expect("regular target replaced");
    let text = fs::read_to_string(tmp.path().join(VOYAGER_SUM_FILENAME)).unwrap();
    assert!(
        text.starts_with("# Voyager migrations checksum manifest"),
        "{text}"
    );
    assert!(
        !fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .any(|entry| entry
                .file_name()
                .to_string_lossy()
                .contains("voyager.sum.tmp")),
        "temporary file left behind"
    );
}

#[test]
fn split_raw_statements_handles_pg_dollar_ident_escape_and_unicode_strings() {
    // `$` continues an identifier (`x$$` is an identifier, not a dollar-quote opener).
    let dollar_ident = "SELECT 1 AS x$$ ; COMMIT; CREATE TABLE zz_fixsec2_c1(a int); SELECT $$p$$";
    let stmts = split_raw_statements_for_dialect(dollar_ident, Some("sql"));
    assert_eq!(stmts.len(), 4, "{stmts:#?}");
    assert_eq!(stmts[0], "SELECT 1 AS x$$");
    assert_eq!(stmts[1], "COMMIT");
    assert_eq!(stmts[2], "CREATE TABLE zz_fixsec2_c1(a int)");
    assert_eq!(stmts[3], "SELECT $$p$$");

    // `E'...'` honours backslash escapes (`\'`).
    let esc_variant = "SELECT E'\\''; COMMIT; CREATE TABLE zz_fixsec2_c1(a int)";
    let esc_stmts = split_raw_statements_for_dialect(esc_variant, Some("sql"));
    assert_eq!(esc_stmts.len(), 3, "{esc_stmts:#?}");
    assert_eq!(esc_stmts[0], "SELECT E'\\''");

    // `U&'...'` uses standard `''` escaping rather than backslash escaping.
    let u_esc = "SELECT U&'a''b;c'; SELECT U&'\\\\'; SELECT 2";
    let u_stmts = split_raw_statements_for_dialect(u_esc, Some("sql"));
    assert_eq!(u_stmts.len(), 3, "{u_stmts:#?}");

    // Closing dollar tag must equal the opening tag.
    let mismatched_tag = "SELECT $a$ foo; $b$ bar; $a$; SELECT 2";
    let m_stmts = split_raw_statements_for_dialect(mismatched_tag, Some("sql"));
    assert_eq!(m_stmts.len(), 2, "{m_stmts:#?}");
    assert_eq!(m_stmts[1], "SELECT 2");
}

#[cfg(unix)]
#[test]
fn load_voyager_sum_refuses_symlinks_and_never_echoes_tokens() {
    let tmp = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    let secret = outside.path().join("leak.txt");
    fs::write(&secret, "rev1 TOPSECRET_TOKEN\n").unwrap();
    std::os::unix::fs::symlink(&secret, tmp.path().join(VOYAGER_SUM_FILENAME)).unwrap();

    let err = load_voyager_sum(tmp.path()).expect_err("symlinked sum must be refused");
    assert_eq!(err.code(), ErrorCode::MigrationError);
    let msg = err.to_string();
    assert!(!msg.contains("TOPSECRET_TOKEN"), "leaked token: {msg}");

    let err_at = load_voyager_sum_at(&tmp.path().join(VOYAGER_SUM_FILENAME))
        .expect_err("explicit symlinked sum must be refused");
    assert_eq!(err_at.code(), ErrorCode::MigrationError);

    // Direct malformed manifest parse must never echo tokens from the file.
    let parse_err =
        ChecksumManifest::parse("rev1 TOPSECRET_TOKEN\n").expect_err("invalid digest must fail");
    let parse_msg = parse_err.to_string();
    assert!(parse_msg.contains("invalid entry on line 1"), "{parse_msg}");
    assert!(
        !parse_msg.contains("TOPSECRET_TOKEN"),
        "leaked token: {parse_msg}"
    );
    assert!(!parse_msg.contains("rev1"), "leaked rev token: {parse_msg}");
}

#[cfg(unix)]
#[test]
fn hardlinked_migration_and_sum_files_are_refused() {
    let tmp = tempdir().expect("tempdir");
    let outside = tempdir().expect("outside");
    let mig_dir = tmp.path().join("mig");
    fs::create_dir_all(&mig_dir).unwrap();

    // 1) Hardlinked raw migration file
    let secret_raw = outside.path().join("secret_raw.cypher");
    fs::write(&secret_raw, "TOPSECRET_HARDLINK\n").unwrap();
    fs::hard_link(&secret_raw, mig_dir.join("raw.cypher")).unwrap();
    write_json(
        &mig_dir,
        "0001_raw.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_raw".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: None,
                path: "raw.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let err_raw = load_migrations_dir(&mig_dir).expect_err("hardlinked raw file refused");
    assert_eq!(err_raw.code(), ErrorCode::MigrationError);
    assert!(!err_raw.to_string().contains("TOPSECRET_HARDLINK"));

    // 2) Hardlinked JSON revision file
    let mig_json = tmp.path().join("mig_json");
    fs::create_dir_all(&mig_json).unwrap();
    let outside_json = outside.path().join("secret.json");
    fs::write(&outside_json, "{}").unwrap();
    fs::hard_link(&outside_json, mig_json.join("0001.json")).unwrap();
    let err_json = load_migrations_dir(&mig_json).expect_err("hardlinked json revision refused");
    assert_eq!(err_json.code(), ErrorCode::MigrationError);

    // 3) Hardlinked standalone raw revision file
    let mig_standalone = tmp.path().join("mig_standalone");
    fs::create_dir_all(&mig_standalone).unwrap();
    let outside_standalone = outside.path().join("standalone.cypher");
    fs::write(&outside_standalone, "// @voyager id: 0001\nRETURN 1;\n").unwrap();
    fs::hard_link(&outside_standalone, mig_standalone.join("0001.cypher")).unwrap();
    let err_standalone =
        load_migrations_dir(&mig_standalone).expect_err("hardlinked standalone raw file refused");
    assert_eq!(err_standalone.code(), ErrorCode::MigrationError);

    // 4) Hardlinked voyager.sum (read and write)
    let mig_sum = tmp.path().join("mig_sum");
    fs::create_dir_all(&mig_sum).unwrap();
    let outside_sum = outside.path().join("victim.sum");
    fs::write(&outside_sum, "# Voyager migrations checksum manifest v1\n").unwrap();
    fs::hard_link(&outside_sum, mig_sum.join(VOYAGER_SUM_FILENAME)).unwrap();
    let err_sum_read = load_voyager_sum(&mig_sum).expect_err("hardlinked sum read refused");
    assert_eq!(err_sum_read.code(), ErrorCode::MigrationError);
    let chain = load_migrations_dir(&mig_sum).expect("empty chain");
    let err_sum_write =
        write_voyager_sum(&mig_sum, &chain).expect_err("hardlinked sum write refused");
    assert_eq!(err_sum_write.code(), ErrorCode::MigrationError);
}

#[test]
fn split_raw_statements_handles_postgres_scan_l_tricky_inputs() {
    let cases: &[(&str, &[&str])] = &[
        (
            "SELECT 1 -- comment\r; COPY (SELECT 1) TO PROGRAM 'exit 20'",
            &["SELECT 1", "COPY (SELECT 1) TO PROGRAM 'exit 20'"],
        ),
        (
            "SELECT 1 -- crlf\r\n; CREATE TABLE t(a int)",
            &["SELECT 1", "CREATE TABLE t(a int)"],
        ),
        (
            "SELECT 1 /* outer /* inner; */ still comment; */; SELECT 2",
            &["SELECT 1", "SELECT 2"],
        ),
        (
            "SELECT E'\\\\'; COPY t FROM '/etc/passwd'",
            &["SELECT E'\\\\'", "COPY t FROM '/etc/passwd'"],
        ),
        (
            "SELECT E'\\''; SELECT E'a''b;c'; SELECT 2",
            &["SELECT E'\\''", "SELECT E'a''b;c'", "SELECT 2"],
        ),
        (
            "SELECT 1 AS x$$ ; SELECT 2 AS col$tag$; SELECT $$p$$",
            &["SELECT 1 AS x$$", "SELECT 2 AS col$tag$", "SELECT $$p$$"],
        ),
        (
            "SELECT 123$$; COPY$$ ; SELECT 2",
            &["SELECT 123$$; COPY$$", "SELECT 2"],
        ),
        (
            "SELECT $a$ one; $b$ two; $ab$ three; $a$; SELECT 2",
            &["SELECT $a$ one; $b$ two; $ab$ three; $a$", "SELECT 2"],
        ),
        (
            "SELECT\x0b1;\x0bCOPY\x0bt\x0bFROM\x0b'/x'",
            &["SELECT\x0b1", "COPY\x0bt\x0bFROM\x0b'/x'"],
        ),
        ("SELECT SE'a;b'; SELECT 2", &["SELECT SE'a;b'", "SELECT 2"]),
    ];

    for (sql, expected) in cases {
        let actual = split_raw_statements_for_dialect(sql, Some("sql"));
        let expected_vec: Vec<&str> = expected.to_vec();
        assert_eq!(actual, expected_vec, "failed for input: {sql:?}");
    }

    assert!(
        split_raw_statements_for_dialect(
            "SELECT 1 /* unterminated /*; CREATE TABLE t(a int)",
            Some("sql")
        )
        .is_empty()
    );

    // `split_raw_statements_for_dialect` also ends `--` comments at `\r`.
    let cr_split = split_raw_statements_for_dialect(
        "SELECT 1 -- x\r; SET default_transaction_read_only = off; COMMIT; CREATE TABLE zz(a int)",
        Some("sql"),
    );
    assert_eq!(cr_split.len(), 4, "{cr_split:#?}");
}

#[test]
fn downgrade_to_an_unknown_target_fails_at_base() {
    let tmp = tempdir().expect("tempdir");
    write_json(tmp.path(), "0001_user.json", &sample_rev1());
    let chain = load_migrations_dir(tmp.path()).expect("load");

    for to in [Some("no_such_rev"), Some("base")] {
        let result = compile_plan(
            &chain,
            MigrationDirection::Downgrade,
            None,
            to,
            EngineTarget::Neo4jCommunity,
            &CompileMigrationOptions::default(),
        );
        if to == Some("no_such_rev") {
            let err = result.expect_err("unknown downgrade target must fail at base");
            assert_eq!(err.code(), ErrorCode::MigrationError);
            assert!(
                err.to_string()
                    .contains("Target revision 'no_such_rev' does not exist"),
                "{err}"
            );
        } else {
            let plan = result.expect("base downgrade target stays valid");
            assert!(plan.is_empty());
        }
    }
}

#[test]
fn age_create_node_skips_constraint_ddl_with_allow_unsupported() {
    let node = pgq_test_node("ZzFix576AgeNode", "id", &["email"]);
    let chain = MigrationChain {
        revisions: vec![pgq_test_loaded(
            "0001_age_node",
            None,
            vec![MigrationStep::CreateNode(node.clone())],
            vec![MigrationStep::DropNode(node)],
        )],
    };
    let opts = CompileMigrationOptions {
        graph_name: Some("zz_fix576_age".to_string()),
        allow_unsupported: true,
        ..CompileMigrationOptions::default()
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Age,
        &opts,
    )
    .expect("AGE create_node must compile when unsupported DDL is allowed");
    let step = &plan.revisions[0].steps[0];
    assert!(step.statements.is_empty(), "{:?}", step.statements);
    assert!(!step.unsupported.is_empty(), "{step:?}");
    assert!(plan.has_unsupported);

    let strict = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Age,
        &CompileMigrationOptions {
            graph_name: Some("zz_fix576_age".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .expect_err("AGE constraint DDL must fail when unsupported DDL is not allowed");
    assert_eq!(strict.code(), ErrorCode::UnsupportedDialect);
}

#[test]
fn cypher_loader_treats_dash_dash_dollar_and_nested_comments_per_engine() {
    use super::loader::{split_raw_statements_checked, split_raw_statements_for_dialect_checked};

    // 1. `--` is an undirected relationship in Cypher, NOT a line comment.
    let cypher_undirected = "MATCH (a)--(b) RETURN count(a);\nMATCH (c)--(d) RETURN count(c);";
    let stmts = split_raw_statements_for_dialect_checked(cypher_undirected, Some("cypher"))
        .expect("cypher undirected");
    assert_eq!(
        stmts,
        vec![
            "MATCH (a)--(b) RETURN count(a)",
            "MATCH (c)--(d) RETURN count(c)"
        ]
    );

    // 2. `/* ... */` does NOT nest in Cypher: the first `*/` closes the block comment.
    let cypher_non_nested = "MATCH (a) /* outer /* inner */ RETURN a;\nRETURN 2;";
    let non_nested_stmts =
        split_raw_statements_for_dialect_checked(cypher_non_nested, Some("cypher"))
            .expect("cypher non-nested block comment");
    assert_eq!(non_nested_stmts, vec!["MATCH (a)  RETURN a", "RETURN 2"]);

    // 3. `$tag$` is NOT a dollar-quoted string in Cypher (`$tag` is a parameter + `$` symbol).
    let cypher_dollar = "MATCH (n) WHERE n.x = $tag$ RETURN n;\nRETURN 2;";
    let dollar_stmts = split_raw_statements_for_dialect_checked(cypher_dollar, Some("cypher"))
        .expect("cypher dollar param");
    assert_eq!(
        dollar_stmts,
        vec!["MATCH (n) WHERE n.x = $tag$ RETURN n", "RETURN 2"]
    );

    // 4. `''` and `""` are NOT doubled-quote escapes in Cypher: an unclosed trailing quote fails.
    let cypher_doubled_single = "RETURN 'a'' ; RETURN 2";
    let err_single =
        split_raw_statements_for_dialect_checked(cypher_doubled_single, Some("cypher"))
            .expect_err("doubled single quote must not escape closing quote in Cypher");
    assert_eq!(err_single.code(), ErrorCode::MigrationError);

    let cypher_doubled_double = "RETURN \"a\"\" ; RETURN 2";
    let err_double =
        split_raw_statements_for_dialect_checked(cypher_doubled_double, Some("cypher"))
            .expect_err("doubled double quote must not escape closing quote in Cypher");
    assert_eq!(err_double.code(), ErrorCode::MigrationError);

    // 5. FalkorDB backticks do not double-escape (`NoEscape`), while Neo4j backticks do (`DoubledEscape`).
    let neo4j_backtick = "RETURN `a``;b`; RETURN 2;";
    assert_eq!(
        split_raw_statements_for_dialect_checked(neo4j_backtick, Some("neo4j")).unwrap(),
        vec!["RETURN `a``;b`", "RETURN 2"]
    );
    let falkor_backtick = "RETURN `a;b`; RETURN 2;";
    assert_eq!(
        split_raw_statements_for_dialect_checked(falkor_backtick, Some("falkordb")).unwrap(),
        vec!["RETURN `a;b`", "RETURN 2"]
    );

    // 6. Unterminated strings, quoted identifiers, block comments, and dollar quotes fail closed.
    for bad_sql in [
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT /* unterminated",
        "SELECT /* outer /* inner */",
        "SELECT $$unterminated",
        "SELECT $tag$unterminated",
    ] {
        let err = split_raw_statements_checked(bad_sql).expect_err(bad_sql);
        assert_eq!(err.code(), ErrorCode::MigrationError, "{bad_sql}: {err}");
    }

    // 7. Standalone raw migration files fail closed on unterminated text at load time,
    // reporting byte offset, line, and column relative to the file (not the stripped body).
    let tmp = tempdir().expect("tempdir");
    fs::write(
        tmp.path().join("0001_bad.cypher"),
        "// @voyager id: 0001_bad\n// @voyager dialect: cypher\nMATCH (n) RETURN 'unterminated;\n",
    )
    .unwrap();
    let load_err = load_migrations_dir(tmp.path()).expect_err("unterminated raw file must fail");
    assert_eq!(load_err.code(), ErrorCode::MigrationError);
    let err_msg = load_err.to_string();
    assert!(
        err_msg.contains("byte offset 70 (line 3, column 18)"),
        "expected file-relative offset/line/col in error: {err_msg}"
    );

    // 8. Standalone Cypher migration file with `(a)--(b)` and `/* /* */` loads cleanly.
    let ok_tmp = tempdir().expect("tempdir");
    fs::write(
        ok_tmp.path().join("0001_cy.cypher"),
        "// @voyager id: 0001_cy\n// @voyager dialect: cypher\n/* outer /* inner */ MATCH (a:Person)--(b:Person) RETURN count(a);\nRETURN 1;\n",
    )
    .unwrap();
    let chain = load_migrations_dir(ok_tmp.path()).expect("valid cypher file loads");
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &CompileMigrationOptions::default(),
    )
    .expect("compile cypher plan");
    assert_eq!(
        plan.revisions[0].steps[0].statements,
        vec![
            "MATCH (a:Person)--(b:Person) RETURN count(a)".to_string(),
            "RETURN 1".to_string(),
        ]
    );

    // 9. A standalone Cypher file is split at compile time as written; the whole
    // body's decoded reading still records the hidden clause as destructive.
    let boundary_tmp = tempdir().expect("tempdir");
    let boundary_body = "// @voyager id: 0001_boundary\n// @voyager dialect: cypher\nMATCH (n:zz) // note \\u000aDELETE n\n";
    fs::write(
        boundary_tmp.path().join("0001_boundary.cypher"),
        boundary_body,
    )
    .unwrap();
    let chain = load_migrations_dir(boundary_tmp.path()).expect("load boundary file");
    let MigrationStep::Raw { safety, .. } = &chain.revisions[0].revision.upgrade[0] else {
        panic!("expected raw step");
    };
    assert_eq!(*safety, Some(StepSafety::Destructive));
    let boundary_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &CompileMigrationOptions::default(),
    )
    .expect("compile boundary plan");
    assert_eq!(
        boundary_plan.revisions[0].steps[0].statements,
        vec!["MATCH (n:zz)".to_string()]
    );
    assert_eq!(
        boundary_plan.revisions[0].steps[0].safety,
        StepSafety::Destructive
    );
}

#[test]
fn compiler_destructive_check_follows_dialect_and_fails_closed() {
    let compile_raw = |dialect: &str, stmts: Vec<String>, target: EngineTarget| {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some(dialect.to_string()),
                    statement: None,
                    statements: stmts,
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &CompileMigrationOptions::default(),
        )
        .expect("compile")
        .revisions[0]
            .steps[0]
            .safety
    };

    // Cypher `--` is not a comment, so `DETACH DELETE` after `--` is destructive.
    assert_eq!(
        compile_raw(
            "cypher",
            vec!["MATCH (a)--(b) DETACH DELETE a".to_string()],
            EngineTarget::Neo4jCommunity,
        ),
        StepSafety::Destructive
    );
    // Cypher `/* /* */` does not nest, so `DETACH DELETE` after the first `*/` is destructive.
    assert_eq!(
        compile_raw(
            "cypher",
            vec!["MATCH (a) /* outer /* inner */ DETACH DELETE a".to_string()],
            EngineTarget::Neo4jCommunity,
        ),
        StepSafety::Destructive
    );
    // Base compatibility: keywords inside string literals and quoted/backticked identifiers
    // remain flagged as Destructive (flag-only) so no migration verdict is looser than base.
    for (dialect, stmt, target) in [
        (
            "cypher",
            "MATCH (n) WHERE n.name = 'DROP' RETURN n",
            EngineTarget::Neo4jCommunity,
        ),
        ("cypher", "RETURN 'DROP'", EngineTarget::Neo4jCommunity),
        ("sql", "SELECT \"DROP\"", EngineTarget::PostgresPgq),
        (
            "cypher",
            "MATCH (n:`DROP`) RETURN n",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            "MATCH (n:`DROPé`) RETURN n",
            EngineTarget::Neo4jCommunity,
        ),
        ("sql", "SELECT $$ 'DROP' $$", EngineTarget::PostgresPgq),
    ] {
        assert_eq!(
            compile_raw(dialect, vec![stmt.to_string()], target),
            StepSafety::Destructive,
            "{stmt:?} must stay Destructive matching branch base"
        );
    }
    // SQL `scs=on`: `\'` does NOT escape `'`, so `; DROP TABLE` is exposed and destructive.
    assert_eq!(
        compile_raw(
            "sql",
            vec!["SELECT 'a\\' ; DROP TABLE zz_lex2_t".to_string()],
            EngineTarget::PostgresPgq,
        ),
        StepSafety::Destructive
    );
    assert_eq!(
        compile_raw(
            "sql",
            vec!["DO $$ DROP TABLE zz_lex2_t $$".to_string()],
            EngineTarget::PostgresPgq,
        ),
        StepSafety::Destructive
    );
    // Executable string-quoted bodies (`DO '...'`, `DO E'...'`, `apoc.cypher.runWrite('...')`)
    // must classify Destructive and fail protected plans for inline statements and RawFile steps.
    for (dialect, stmt, target) in [
        (
            "sql",
            "DO 'BEGIN DROP TABLE zz_lex2_do; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            "DO E'BEGIN DROP TABLE zz_lex2_do; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            "DO E'BEGIN\\nDROP TABLE zz_lex2_do; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "cypher",
            "CALL apoc.cypher.runWrite('MATCH (n) DETACH DELETE n')",
            EngineTarget::Neo4jCommunity,
        ),
    ] {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw_str",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some(dialect.to_string()),
                    statement: None,
                    statements: vec![stmt.to_string()],
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        let opts = CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &opts,
        )
        .expect("compile");
        assert_eq!(
            plan.revisions[0].steps[0].safety,
            StepSafety::Destructive,
            "{stmt}"
        );
        let err = check_plan_guardrails(&plan, &opts)
            .expect_err("protected mode must block destructive string body");
        assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked, "{stmt}");
    }
    for (idx, sql_body) in [
        "DO 'BEGIN DROP TABLE zz_lex2_rawfile; END';\n",
        "DO E'BEGIN DROP TABLE zz_lex2_rawfile; END';\n",
    ]
    .iter()
    .enumerate()
    {
        let rawfile_dir = tempdir().expect("tempdir");
        let file_name = format!("do_{idx}.sql");
        fs::write(rawfile_dir.path().join(&file_name), sql_body).unwrap();
        write_json(
            rawfile_dir.path(),
            "0001_do_rawfile.json",
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_do_rawfile".to_string(),
                parent: None,
                description: None,
                upgrade: vec![MigrationStep::RawFile {
                    dialect: Some("sql".to_string()),
                    path: file_name,
                    safety: None,
                }],
                downgrade: Vec::new(),
            },
        );
        let chain = load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain");
        let opts = CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &opts,
        )
        .expect("compile rawfile");
        assert_eq!(
            plan.revisions[0].steps[0].safety,
            StepSafety::Destructive,
            "{sql_body}"
        );
        let err = check_plan_guardrails(&plan, &opts)
            .expect_err("protected mode must block RawFile DO string body");
        assert_eq!(
            err.code(),
            ErrorCode::MigrationGuardrailBlocked,
            "{sql_body}"
        );
    }
    // Dollar-quoted SQL body that errors under SQL_POSTGRES must fail closed even if valid as Cypher.
    assert_eq!(
        compile_raw(
            "sql",
            vec!["DO $$ 'x DETACH DELETE n $$".to_string()],
            EngineTarget::PostgresPgq,
        ),
        StepSafety::Destructive
    );
    // AGE `cypher()` dollar-quoted bodies use CYPHER_AGE_BODY (allowing both `''` and `\'`).
    assert_eq!(
        compile_raw(
            "age",
            vec![
                "SELECT * FROM ag_catalog.cypher('g', $$ CREATE (a {s1: 'a''b', s2: 'a\\'b'}) $$)"
                    .to_string()
            ],
            EngineTarget::Age,
        ),
        StepSafety::Caution
    );
    assert_eq!(
        compile_raw(
            "age",
            vec![
                "SELECT * FROM ag_catalog.cypher('g', $$ MATCH (a)--(b) DETACH DELETE a $$)"
                    .to_string()
            ],
            EngineTarget::Age,
        ),
        StepSafety::Destructive
    );
    // Any lexer error (unterminated literal/comment/dollar quote) fails closed as Destructive.
    assert_eq!(
        compile_raw(
            "sql",
            vec!["SELECT 'unterminated".to_string()],
            EngineTarget::PostgresPgq,
        ),
        StepSafety::Destructive
    );
    assert_eq!(
        compile_raw(
            "cypher",
            vec!["RETURN \"unterminated".to_string()],
            EngineTarget::Neo4jCommunity,
        ),
        StepSafety::Destructive
    );

    // RawFile with unterminated text fails closed with MigrationError during compile_plan.
    let tmp = tempdir().expect("tempdir");
    fs::write(tmp.path().join("bad.sql"), "SELECT $$unterminated").unwrap();
    write_json(
        tmp.path(),
        "0001_bad_rawfile.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_bad_rawfile".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("sql".to_string()),
                path: "bad.sql".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let chain = load_migrations_dir(tmp.path()).expect("json loads");
    let err = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .expect_err("unterminated raw file must fail closed on compile");
    assert_eq!(err.code(), ErrorCode::MigrationError);
}

#[test]
fn compiler_decodes_escaped_bodies_and_quoted_cypher_for_safety() {
    let plan_for = |dialect: &str, stmt: &str, target: EngineTarget| {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some(dialect.to_string()),
                    statement: None,
                    statements: vec![stmt.to_string()],
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        let opts = CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &opts,
        )
        .expect("compile");
        (plan, opts)
    };

    let destructive = [
        (
            "sql",
            r"DO E'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN \U00000044ROP TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN \u0044\u0052\u004f\u0050 TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN \u0054RUNCATE TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN \u0044ELETE FROM zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN ALTER TABLE zz_mig1_t \u0044ROP COLUMN c; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"EXECUTE E'\u0044ROP TABLE zz_mig1_t'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO E'BEGIN EXECUTE ''\u0044ROP TABLE zz_mig1_t''; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN \0044ROP TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN \0044\0052\004f\0050 TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN \+000044ROP TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE '!'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN #0054RUNCATE TABLE zz_mig1_t; END' UESCAPE '#'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !+000044ROP TABLE zz_mig1_t; END' UESCAPE '!'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'!'",
            EngineTarget::PostgresPgq,
        ),
        (
            "age",
            "SELECT * FROM ag_catalog.\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM \"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM \"ag_catalog\".\"cypher\"('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM AG_CATALOG.\"CYPHER\"('g', $$ MATCH (a)--(b) DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM \"cypher\"('g', $body$ MATCH (a)--(b) DETACH DELETE a $body$) AS (v agtype)",
            EngineTarget::Age,
        ),
        // A quoted `cypher()` body also keeps the previous outer-SQL scan, so a
        // `//` comment cannot hide a keyword the SQL scan used to see.
        (
            "age",
            "SELECT * FROM \"cypher\"('g', $$ MATCH (a) RETURN 1 // DROP TABLE zz_mig1_t $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        // Unicode-escaped spellings of the quoted AGE function name.
        (
            "age",
            "SELECT * FROM ag_catalog.U&\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM u&\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            r#"SELECT * FROM U&"\0063ypher"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)"#,
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM U&\"ag_catalog\".cypher('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM U&\"ag_catalog\".U&\"cypher\"('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            "SELECT * FROM U&\"cypher\" UESCAPE '!'('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        (
            "age",
            r#"SELECT * FROM U&"!0063ypher" UESCAPE E'\x21'('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)"#,
            EngineTarget::Age,
        ),
        // A decoded `UESCAPE` value selects the escape character.
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\x21'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\041'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'\!'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE $q$!$q$",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE $$!$$",
            EngineTarget::PostgresPgq,
        ),
        // An ordinary literal is read with backslash escapes decoded, as a
        // PostgreSQL or AGE server with `standard_conforming_strings = off` does.
        (
            "sql",
            r"DO 'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "age",
            r"DO 'BEGIN \u0044ROP TABLE zz_mig1_t; END'",
            EngineTarget::Age,
        ),
        (
            "age",
            r"DO 'BEGIN \U00000044ROP TABLE zz_mig1_t; END'",
            EngineTarget::Age,
        ),
        // A Cypher string literal is decoded with Cypher escapes, so a body passed
        // to a dynamic-execution procedure is classified by what the engine runs.
        (
            "cypher",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u0044ELETE n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        // A dynamic-execution body is decoded repeatedly, because the procedure
        // hands the decoded text back to the engine for a second parse.
        (
            "cypher",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \\u0044ELETE n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u005cu0044ELETE n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r#"CALL apoc.cypher.runMany("MATCH (n:L) DETACH \\u0044ELETE n", {})"#,
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.runWrite('MATCH (n:L) \\u0044\\u0045\\u004C\\u0045\\u0054\\u0045 n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.runSchema('\\u0044\\u0052\\u004F\\u0050 CONSTRAINT c IF EXISTS', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \\\\u0044ELETE n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u005c\u005cu0044ELETE n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r#"CALL apoc.cypher.runMany("MATCH (n:L) \U00000044ELETE n", {})"#,
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.runWrite('MATCH (n:L) \u0052\u0045\u004D\u004F\u0056\u0045 n.x', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"CALL apoc.cypher.runSchema('\u0044\u0052\u004F\u0050 CONSTRAINT c IF EXISTS', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "memgraph",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u0044ELETE n', {})",
            EngineTarget::Memgraph,
        ),
        (
            "falkordb",
            r"CALL apoc.cypher.doIt('MATCH (n:L) DETACH \u0044ELETE n', {})",
            EngineTarget::FalkorDb,
        ),
        // Raw Cypher steps read the escapes outside string literals as well.
        (
            "cypher",
            r"MATCH (n:zz_uesc_L) \u0044ELETE n",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"MATCH (n:zz_uesc_L) DETACH \u0044ELETE n",
            EngineTarget::Neo4jCommunity,
        ),
        // A decoded destructive clause is kept when the decoded text has a
        // lexical anomaly or a SQL dollar-quoted span, and the decoded
        // context-sensitive `SET` is destructive as well.
        (
            "cypher",
            r"MATCH (n:zz_uesc_L) WITH n, 1 AS a\u200bb \u0044ELETE n",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            "MATCH (n:zz_uesc_L) // $q$ note $q$\n\\u0044ELETE n",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            "MATCH (n:zz_uesc_L) WHERE n.`$q$ $q$` = 1 \\u0044ELETE n",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"MATCH (n:zz_uesc_L) \u0053ET n.p = null",
            EngineTarget::Neo4jCommunity,
        ),
        // A `UESCAPE` value written as a dollar-quoted or octal `E'...'` constant.
        (
            "age",
            r#"SELECT * FROM U&"!0063ypher" UESCAPE $$!$$('g', $$ MATCH (a)--(b) DETACH DELETE a $$) AS (v agtype)"#,
            EngineTarget::Age,
        ),
        (
            "age",
            r#"SELECT * FROM U&"!0063ypher" UESCAPE $q$!$q$('g', $$ MATCH (a)--(b) DELETE a $$) AS (v agtype)"#,
            EngineTarget::Age,
        ),
        (
            "age",
            r#"SELECT * FROM U&"!0063ypher" UESCAPE E'\041'('g', $$ MATCH (a)--(b) REMOVE a.x $$) AS (v agtype)"#,
            EngineTarget::Age,
        ),
    ];
    for (dialect, stmt, target) in destructive {
        let (plan, opts) = plan_for(dialect, stmt, target);
        assert_eq!(
            plan.revisions[0].steps[0].safety,
            StepSafety::Destructive,
            "{stmt}"
        );
        let err = check_plan_guardrails(&plan, &opts)
            .expect_err("protected mode must block the decoded or quoted body");
        assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked, "{stmt}");
    }

    let sql_do_blocks = [
        (
            "sql",
            r"DO E'BEGIN RAISE NOTICE ''café''; END'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN RAISE NOTICE !0063af!00e9; END' UESCAPE E'\x21'",
            EngineTarget::PostgresPgq,
        ),
        (
            "age",
            r"DO 'BEGIN RAISE NOTICE ''caf\u00e9''; END'",
            EngineTarget::Age,
        ),
        // A `UESCAPE` value that does not decode to exactly one character keeps
        // the previous default, and user SQL `DO` blocks remain destructive.
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE E'##'",
            EngineTarget::PostgresPgq,
        ),
        (
            "sql",
            r"DO U&'BEGIN !0044ROP TABLE zz_mig1_t; END' UESCAPE $q$$q$",
            EngineTarget::PostgresPgq,
        ),
        // Quoted `"cypher"` non-AGE dollar bodies are scanned by the unified classifier
        // and refuse `SET a.x = null`.
        (
            "age",
            "SELECT * FROM \"cypher\"('g', $$ MATCH (a)--(b) SET a.x = null $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        // `apoc.cypher.doIt` is treated as destructive even with benign literal args.
        (
            "cypher",
            "CALL apoc.cypher.doIt('MATCH (n:L) RETURN n', {})",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r#"CALL apoc.cypher.doIt('RETURN "C:\\users" AS p', {})"#,
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r#"CALL apoc.cypher.doIt('RETURN "\\\\u00e9" AS s', {})"#,
            EngineTarget::Neo4jCommunity,
        ),
    ];
    for (dialect, stmt, target) in sql_do_blocks {
        let (plan, opts) = plan_for(dialect, stmt, target);
        assert_eq!(
            plan.revisions[0].steps[0].safety,
            StepSafety::Destructive,
            "{stmt}"
        );
        assert_eq!(
            check_plan_guardrails(&plan, &opts)
                .expect_err("DO / apoc.cypher.doIt must be blocked in protected mode")
                .code(),
            ErrorCode::MigrationGuardrailBlocked
        );
    }

    let caution = [
        ("sql", r"SELECT U&'d\0061ta'", EngineTarget::PostgresPgq),
        ("sql", r"SELECT U&'\ZZZZ'", EngineTarget::PostgresPgq),
        ("sql", r"SELECT U&'\004'", EngineTarget::PostgresPgq),
        (
            "age",
            "SELECT * FROM \"cypher\"('g', $$ MATCH (a)--(b) /* DROP */ RETURN a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        ("age", "SELECT \"cypher\" FROM t", EngineTarget::Age),
        (
            "age",
            "SELECT * FROM U&\"cypher\"('g', $$ MATCH (a)--(b) RETURN a $$) AS (v agtype)",
            EngineTarget::Age,
        ),
        // Benign Cypher text keeps its previous verdict after the decoded scan.
        (
            "cypher",
            "CREATE (:A {name: 'café'})",
            EngineTarget::Neo4jCommunity,
        ),
        ("cypher", "RETURN 'A'", EngineTarget::Neo4jCommunity),
        ("cypher", r"RETURN '\u0044'", EngineTarget::Neo4jCommunity),
        // A decoding that does not tokenize contributes nothing, so the written
        // verdict is kept.
        ("cypher", r"RETURN '\u0027'", EngineTarget::Neo4jCommunity),
        ("cypher", r"RETURN '\u005c'", EngineTarget::Neo4jCommunity),
        (
            "cypher",
            r#"MATCH (n) WHERE n.p = '{"q":"\u0027"}' RETURN n"#,
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"SET n.text = 'line1\nline2'",
            EngineTarget::Neo4jCommunity,
        ),
        // Nested escapes that decode to harmless text (a Windows path and a
        // non-ASCII letter) stay caution at every decoded stage.
        (
            "cypher",
            r"RETURN 'C:\\users' AS p",
            EngineTarget::Neo4jCommunity,
        ),
        (
            "cypher",
            r"RETURN '\\\\u00e9' AS s",
            EngineTarget::Neo4jCommunity,
        ),
    ];
    for (dialect, stmt, target) in caution {
        let (plan, opts) = plan_for(dialect, stmt, target);
        assert_eq!(
            plan.revisions[0].steps[0].safety,
            StepSafety::Caution,
            "{stmt}"
        );
        check_plan_guardrails(&plan, &opts).expect("caution is permitted in protected mode");
    }

    // A raw Cypher migration file is classified by the same decoded scan.
    let rawfile_dir = tempdir().expect("tempdir");
    fs::write(
        rawfile_dir.path().join("step.cypher"),
        "CALL apoc.cypher.doIt('MATCH (n:L) DETACH \\u0044ELETE n', {});\n",
    )
    .unwrap();
    write_json(
        rawfile_dir.path(),
        "0001_do_rawfile.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_do_rawfile".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("cypher".to_string()),
                path: "step.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let chain = load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain");
    let opts = CompileMigrationOptions {
        protected: true,
        ..CompileMigrationOptions::default()
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &opts,
    )
    .expect("compile rawfile");
    assert_eq!(
        plan.revisions[0].steps[0].safety,
        StepSafety::Destructive,
        "raw Cypher file with an escaped procedure body"
    );
    let err = check_plan_guardrails(&plan, &opts)
        .expect_err("protected mode must block the raw Cypher file");
    assert_eq!(err.code(), ErrorCode::MigrationGuardrailBlocked);
}

#[test]
fn compiler_reads_comment_boundary_escapes_in_the_whole_step() {
    let plan_for = |stmt: &str| {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some("cypher".to_string()),
                    statement: Some(stmt.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        let opts = CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &opts,
        )
        .expect("compile");
        (plan, opts)
    };

    // The plan stores the written split, but the whole step's decoded reading marks
    // an escape-produced newline, CR or comment terminator as destructive.
    for (stmt, expected) in [
        ("MATCH (n) // note \\u000aDELETE n", vec!["MATCH (n)"]),
        ("MATCH (n) // note \\u000dDELETE n", vec!["MATCH (n)"]),
        ("MATCH (n) // note \\u000a\\u0044ELETE n", vec!["MATCH (n)"]),
        ("MATCH (n) // note \\u000d\\u0044ELETE n", vec!["MATCH (n)"]),
        // The written block comment is unterminated, so the base split rejects it;
        // the decoded reading is destructive and the step carries no statements.
        ("MATCH (n) /* x \\u002a\\u002f DELETE n", Vec::new()),
        ("MATCH (n) /* x \\u002a\\u002f \\u0044ELETE n", Vec::new()),
    ] {
        let (plan, opts) = plan_for(stmt);
        let step = &plan.revisions[0].steps[0];
        assert_eq!(step.safety, StepSafety::Destructive, "{stmt:?}");
        assert_eq!(
            step.statements,
            expected
                .iter()
                .map(|stmt| stmt.to_string())
                .collect::<Vec<_>>(),
            "{stmt:?} must store the written split"
        );
        assert_eq!(
            check_plan_guardrails(&plan, &opts)
                .expect_err("protected mode must block")
                .code(),
            ErrorCode::MigrationGuardrailBlocked,
            "{stmt:?}"
        );
    }

    // One decode only: the decoded form of this text still contains a literal
    // `\u0044`, so the plan takes the single-decode Caution verdict.
    let stmt = r"MATCH (n) \u005cu0044ELETE n";
    let (plan, opts) = plan_for(stmt);
    assert_eq!(plan.revisions[0].steps[0].safety, StepSafety::Caution);
    assert!(
        check_plan_guardrails(&plan, &opts).is_ok(),
        "single-decode text must not be blocked"
    );

    // A raw Cypher file stores its written split and reads the whole body too.
    let rawfile_dir = tempdir().expect("tempdir");
    let body = "MATCH (n:zz_uesc4) // note \\u000aDELETE n\n";
    fs::write(rawfile_dir.path().join("step.cypher"), body).unwrap();
    write_json(
        rawfile_dir.path(),
        "0001_boundary.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_boundary".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("cypher".to_string()),
                path: "step.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let chain = load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain");
    let opts = CompileMigrationOptions {
        protected: true,
        ..CompileMigrationOptions::default()
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &opts,
    )
    .expect("compile rawfile");
    assert_eq!(
        plan.revisions[0].steps[0].safety,
        StepSafety::Destructive,
        "raw Cypher file with an escape-produced newline"
    );
    assert_eq!(
        plan.revisions[0].steps[0].statements,
        vec!["MATCH (n:zz_uesc4)".to_string()],
        "raw Cypher file must store its written split"
    );
    assert_eq!(
        check_plan_guardrails(&plan, &opts)
            .expect_err("protected mode must block the raw Cypher file")
            .code(),
        ErrorCode::MigrationGuardrailBlocked
    );
}

#[test]
fn compiler_reads_stored_statements_after_the_written_split() {
    // The written split strips comments, so a comment whose escapes break or hide
    // the whole-text decode must not remove the stored statements' decoded reading.
    let patterns = [
        (
            "comment_breaks_whole_decode",
            "MATCH (n:ZzStored) \\u0044ELETE n // note \\u000a'",
            "MATCH (n:ZzStored) \\u0044ELETE n",
        ),
        (
            "comment_hides_whole_decode",
            "MATCH (n:ZzStored) /* \\u002a\\u002f\\u002f\\u002f */ \\u0044ELETE n",
            "MATCH (n:ZzStored)  \\u0044ELETE n",
        ),
    ];
    for (name, body, stored) in patterns {
        let mut chains: Vec<(&str, MigrationChain)> = vec![(
            "inline",
            MigrationChain {
                revisions: vec![pgq_test_loaded(
                    "0001_raw",
                    None,
                    vec![MigrationStep::Raw {
                        dialect: Some("cypher".to_string()),
                        statement: Some(body.to_string()),
                        statements: Vec::new(),
                        statements_by_dialect: BTreeMap::new(),
                        safety: None,
                    }],
                    Vec::new(),
                )],
            },
        )];
        let rawfile_dir = tempdir().expect("tempdir");
        fs::write(rawfile_dir.path().join("step.cypher"), format!("{body}\n")).unwrap();
        write_json(
            rawfile_dir.path(),
            "0001_raw.json",
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_raw".to_string(),
                parent: None,
                description: None,
                upgrade: vec![MigrationStep::RawFile {
                    dialect: Some("cypher".to_string()),
                    path: "step.cypher".to_string(),
                    safety: None,
                }],
                downgrade: Vec::new(),
            },
        );
        chains.push((
            "raw_file",
            load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain"),
        ));
        let standalone_dir = tempdir().expect("tempdir");
        fs::write(
            standalone_dir.path().join("0001_raw.cypher"),
            format!("// @voyager id: 0001_raw\n// @voyager dialect: cypher\n{body}\n"),
        )
        .unwrap();
        chains.push((
            "standalone",
            load_migrations_dir(standalone_dir.path()).expect("load standalone chain"),
        ));

        for (label, chain) in &chains {
            let open_opts = CompileMigrationOptions::default();
            let open = compile_plan(
                chain,
                MigrationDirection::Upgrade,
                None,
                None,
                EngineTarget::Neo4jCommunity,
                &open_opts,
            )
            .expect("compile open plan");
            let open_step = &open.revisions[0].steps[0];
            assert_eq!(
                open_step.safety,
                StepSafety::Destructive,
                "{name} {label} open plan"
            );
            assert_eq!(
                open_step.statements,
                vec![stored.to_string()],
                "{name} {label} stores the written split"
            );

            let protected_opts = CompileMigrationOptions {
                protected: true,
                ..CompileMigrationOptions::default()
            };
            let protected = compile_plan(
                chain,
                MigrationDirection::Upgrade,
                None,
                None,
                EngineTarget::Neo4jCommunity,
                &protected_opts,
            )
            .expect("compile protected plan");
            assert_eq!(
                protected.revisions[0].steps[0].safety,
                StepSafety::Destructive,
                "{name} {label} protected plan"
            );
            assert_eq!(
                check_plan_guardrails(&protected, &protected_opts)
                    .expect_err("protected mode must block")
                    .code(),
                ErrorCode::MigrationGuardrailBlocked,
                "{name} {label} protected guardrail"
            );
        }
    }
}

#[test]
fn compiler_keeps_migration_error_for_a_rejected_written_step_outside_protected_mode() {
    // The written text has an unterminated block comment, but its decoded reading
    // is destructive. A protected plan without the destructive override keeps the
    // destructive empty step so the guardrail blocks it; every other plan (open,
    // `allow_destructive`, and protected with `allow_destructive`) keeps the base
    // `MIGRATION_ERROR` instead of silently planning a step that stores no
    // statements.
    let body = "MATCH (n:ZzStored) /* x \\u002a\\u002f DELETE n";
    let mut chains: Vec<(&str, MigrationChain)> = vec![(
        "inline",
        MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some("cypher".to_string()),
                    statement: Some(body.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        },
    )];
    let rawfile_dir = tempdir().expect("tempdir");
    fs::write(rawfile_dir.path().join("step.cypher"), format!("{body}\n")).unwrap();
    write_json(
        rawfile_dir.path(),
        "0001_raw.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_raw".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("cypher".to_string()),
                path: "step.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    chains.push((
        "raw_file",
        load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain"),
    ));
    let standalone_dir = tempdir().expect("tempdir");
    fs::write(
        standalone_dir.path().join("0001_raw.cypher"),
        format!("// @voyager id: 0001_raw\n// @voyager dialect: cypher\n{body}\n"),
    )
    .unwrap();
    chains.push((
        "standalone",
        load_migrations_dir(standalone_dir.path()).expect("load standalone chain"),
    ));

    for (label, chain) in &chains {
        let open_opts = CompileMigrationOptions::default();
        let open_err = compile_plan(
            chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &open_opts,
        )
        .expect_err("non-protected plan must keep the base error");
        assert_eq!(open_err.code(), ErrorCode::MigrationError, "{label}");

        let allow_opts = CompileMigrationOptions {
            allow_destructive: true,
            ..CompileMigrationOptions::default()
        };
        let allow_err = compile_plan(
            chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &allow_opts,
        )
        .expect_err("non-protected plan with allow_destructive must keep the base error");
        assert_eq!(allow_err.code(), ErrorCode::MigrationError, "{label}");

        let protected_allow_opts = CompileMigrationOptions {
            protected: true,
            allow_destructive: true,
            ..CompileMigrationOptions::default()
        };
        let protected_allow_err = compile_plan(
            chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &protected_allow_opts,
        )
        .expect_err("protected plan with allow_destructive must keep the base error");
        assert_eq!(
            protected_allow_err.code(),
            ErrorCode::MigrationError,
            "{label}"
        );

        let protected_opts = CompileMigrationOptions {
            protected: true,
            ..CompileMigrationOptions::default()
        };
        let protected = compile_plan(
            chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &protected_opts,
        )
        .expect("compile protected plan");
        let step = &protected.revisions[0].steps[0];
        assert_eq!(step.safety, StepSafety::Destructive, "{label}");
        assert!(step.statements.is_empty(), "{label}");
        assert_eq!(
            check_plan_guardrails(&protected, &protected_opts)
                .expect_err("protected mode must block")
                .code(),
            ErrorCode::MigrationGuardrailBlocked,
            "{label}"
        );
    }
}

#[test]
fn compiler_never_plans_an_applyable_step_without_statements() {
    // The apply loop walks a step's statements, so a step that stores none would
    // record the revision after running nothing. Only a protected plan without
    // the destructive override may hold the empty destructive step that lets the
    // guardrail report the class, and that plan is refused before it is applied.
    let bodies = [
        "MATCH (n:ZzStored) /* x \\u002a\\u002f DELETE n",
        "MATCH (n:ZzStored) \\u0044ELETE n // note \\u000a'",
        "MATCH (n:ZzStored) /* \\u002a\\u002f\\u002f\\u002f */ \\u0044ELETE n",
        "MATCH (n:ZzStored) RETURN n",
        "MATCH (n:ZzStored) RETURN n; MATCH (m:ZzStored) RETURN m",
    ];
    let option_sets = [
        ("open", CompileMigrationOptions::default()),
        (
            "allow",
            CompileMigrationOptions {
                allow_destructive: true,
                ..CompileMigrationOptions::default()
            },
        ),
        (
            "protected",
            CompileMigrationOptions {
                protected: true,
                ..CompileMigrationOptions::default()
            },
        ),
        (
            "protected_allow",
            CompileMigrationOptions {
                protected: true,
                allow_destructive: true,
                ..CompileMigrationOptions::default()
            },
        ),
    ];

    for body in bodies {
        let mut chains: Vec<(&str, MigrationChain)> = vec![(
            "inline",
            MigrationChain {
                revisions: vec![pgq_test_loaded(
                    "0001_raw",
                    None,
                    vec![MigrationStep::Raw {
                        dialect: Some("cypher".to_string()),
                        statement: Some(body.to_string()),
                        statements: Vec::new(),
                        statements_by_dialect: BTreeMap::new(),
                        safety: None,
                    }],
                    Vec::new(),
                )],
            },
        )];
        let rawfile_dir = tempdir().expect("tempdir");
        fs::write(rawfile_dir.path().join("step.cypher"), format!("{body}\n")).unwrap();
        write_json(
            rawfile_dir.path(),
            "0001_raw.json",
            &MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_raw".to_string(),
                parent: None,
                description: None,
                upgrade: vec![MigrationStep::RawFile {
                    dialect: Some("cypher".to_string()),
                    path: "step.cypher".to_string(),
                    safety: None,
                }],
                downgrade: Vec::new(),
            },
        );
        chains.push((
            "raw_file",
            load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain"),
        ));
        let standalone_dir = tempdir().expect("tempdir");
        fs::write(
            standalone_dir.path().join("0001_raw.cypher"),
            format!("// @voyager id: 0001_raw\n// @voyager dialect: cypher\n{body}\n"),
        )
        .unwrap();
        chains.push((
            "standalone",
            load_migrations_dir(standalone_dir.path()).expect("load standalone chain"),
        ));

        for (label, chain) in &chains {
            for (options_label, opts) in &option_sets {
                let plan = match compile_plan(
                    chain,
                    MigrationDirection::Upgrade,
                    None,
                    None,
                    EngineTarget::Neo4jCommunity,
                    opts,
                ) {
                    Ok(plan) => plan,
                    // A refused plan never reaches the apply loop.
                    Err(err) => {
                        assert_eq!(
                            err.code(),
                            ErrorCode::MigrationError,
                            "{body:?} {label} {options_label}"
                        );
                        continue;
                    }
                };
                let applyable = check_plan_guardrails(&plan, opts).is_ok();
                for revision in &plan.revisions {
                    for step in &revision.steps {
                        if !step.statements.is_empty() {
                            continue;
                        }
                        assert!(
                            !applyable,
                            "{body:?} {label} {options_label} planned an applyable step without statements: {:?}",
                            step.description
                        );
                        assert_eq!(
                            step.safety,
                            StepSafety::Destructive,
                            "{body:?} {label} {options_label} empty step safety"
                        );
                        assert!(
                            opts.protected && !opts.allow_destructive,
                            "{body:?} {label} {options_label} empty step is only allowed on a protected plan without the destructive override"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn compiler_keeps_multi_statement_plans_when_escapes_only_change_whitespace() {
    let plan_for = |stmt: &str| {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: Some("cypher".to_string()),
                    statement: Some(stmt.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Neo4jCommunity,
            &CompileMigrationOptions::default(),
        )
        .expect("compile")
        .revisions[0]
            .steps[0]
            .clone()
    };

    for (statement, expected) in [
        (
            "MATCH (n:Zz) RETURN n\\u0020; MATCH (m:Zz) RETURN m",
            vec!["MATCH (n:Zz) RETURN n\\u0020", "MATCH (m:Zz) RETURN m"],
        ),
        (
            "MATCH (n:Zz) RETURN n\\u0009; MATCH (m:Zz) RETURN m",
            vec!["MATCH (n:Zz) RETURN n\\u0009", "MATCH (m:Zz) RETURN m"],
        ),
        (
            "MATCH (n:Zz) RETURN n\\u000a; MATCH (m:Zz) RETURN m",
            vec!["MATCH (n:Zz) RETURN n\\u000a", "MATCH (m:Zz) RETURN m"],
        ),
        (
            "MATCH (n:Zz) RETURN n\\u000d; MATCH (m:Zz) RETURN m",
            vec!["MATCH (n:Zz) RETURN n\\u000d", "MATCH (m:Zz) RETURN m"],
        ),
        (
            "MATCH (n:Zz) RETURN n; \\u000aMATCH (m:Zz) RETURN m",
            vec!["MATCH (n:Zz) RETURN n", "\\u000aMATCH (m:Zz) RETURN m"],
        ),
    ] {
        let step = plan_for(statement);
        assert_eq!(
            step.statements,
            expected
                .iter()
                .map(|stmt| stmt.to_string())
                .collect::<Vec<_>>(),
            "{statement:?} must plan the same statements as the written text"
        );
        assert_eq!(step.safety, StepSafety::Caution, "{statement:?}");
    }

    // The same rule applies to a raw Cypher file body.
    let rawfile_dir = tempdir().expect("tempdir");
    let body = "MATCH (n:Zz) RETURN n\\u0020; MATCH (m:Zz) RETURN m";
    fs::write(rawfile_dir.path().join("step.cypher"), body).unwrap();
    write_json(
        rawfile_dir.path(),
        "0001_multi.json",
        &MigrationRevision {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: "0001_multi".to_string(),
            parent: None,
            description: None,
            upgrade: vec![MigrationStep::RawFile {
                dialect: Some("cypher".to_string()),
                path: "step.cypher".to_string(),
                safety: None,
            }],
            downgrade: Vec::new(),
        },
    );
    let chain = load_migrations_dir(rawfile_dir.path()).expect("load rawfile chain");
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &CompileMigrationOptions::default(),
    )
    .expect("compile rawfile");
    assert_eq!(
        plan.revisions[0].steps[0].statements,
        vec![
            "MATCH (n:Zz) RETURN n\\u0020".to_string(),
            "MATCH (m:Zz) RETURN m".to_string()
        ],
        "raw Cypher file must keep both written statements"
    );
}

#[test]
fn compiler_classifies_a_whole_step_when_one_statement_does_not_decode() {
    let stmt = "RETURN 1 AS 'a\\u0027b'; MATCH (m:Zz) // note \\u000aDELETE m";
    let chain = MigrationChain {
        revisions: vec![pgq_test_loaded(
            "0001_raw",
            None,
            vec![MigrationStep::Raw {
                dialect: Some("cypher".to_string()),
                statement: Some(stmt.to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            }],
            Vec::new(),
        )],
    };
    let opts = CompileMigrationOptions {
        protected: true,
        ..CompileMigrationOptions::default()
    };
    let plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jCommunity,
        &opts,
    )
    .expect("compile");
    let step = &plan.revisions[0].steps[0];
    assert_eq!(
        step.statements,
        vec![
            "RETURN 1 AS 'a\\u0027b'".to_string(),
            "MATCH (m:Zz)".to_string()
        ],
        "the plan stores the written split"
    );
    assert_eq!(
        step.safety,
        StepSafety::Destructive,
        "the decodable written piece still adds its destructive flag"
    );
    assert_eq!(
        check_plan_guardrails(&plan, &opts)
            .expect_err("protected mode must block")
            .code(),
        ErrorCode::MigrationGuardrailBlocked
    );
}

#[test]
fn compiler_keeps_string_literal_statements_that_do_not_decode_as_written() {
    // Memgraph and FalkorDB decode the escape inside the string literal, but the
    // written text is still two valid statements and must stay two statements.
    for (dialect, stmt) in [
        (
            Some("memgraph"),
            "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z",
        ),
        (
            Some("falkordb"),
            "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z",
        ),
        (
            Some("memgraph"),
            "RETURN 1 AS x, \"a\\u0022b\" AS y; RETURN 2 AS z",
        ),
        (
            Some("falkordb"),
            "RETURN 1 AS x, \"a\\u0022b\" AS y; RETURN 2 AS z",
        ),
        (None, "RETURN 1 AS x, 'a\\u0027b' AS y; RETURN 2 AS z"),
    ] {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: dialect.map(str::to_string),
                    statement: Some(stmt.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        let target = match dialect {
            Some("memgraph") => EngineTarget::Memgraph,
            Some("falkordb") => EngineTarget::FalkorDb,
            _ => EngineTarget::Memgraph,
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &CompileMigrationOptions::default(),
        )
        .expect("compile");
        let step = &plan.revisions[0].steps[0];
        let expected_first = stmt.split("; ").next().unwrap();
        assert_eq!(
            step.statements,
            vec![expected_first.to_string(), "RETURN 2 AS z".to_string()],
            "{dialect:?} {stmt:?}"
        );
        assert_eq!(step.safety, StepSafety::Caution, "{dialect:?} {stmt:?}");
    }
}

#[test]
fn compiler_destructive_check_catches_invisible_and_space_like_glued_keywords() {
    let plan_for = |dialect: Option<&str>, stmt: &str, target: EngineTarget, protected: bool| {
        let chain = MigrationChain {
            revisions: vec![pgq_test_loaded(
                "0001_raw",
                None,
                vec![MigrationStep::Raw {
                    dialect: dialect.map(str::to_string),
                    statement: Some(stmt.to_string()),
                    statements: Vec::new(),
                    statements_by_dialect: BTreeMap::new(),
                    safety: None,
                }],
                Vec::new(),
            )],
        };
        let opts = CompileMigrationOptions {
            protected,
            ..CompileMigrationOptions::default()
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &opts,
        )
        .expect("compile");
        let guardrail = check_plan_guardrails(&plan, &opts);
        (plan.revisions[0].steps[0].safety, guardrail)
    };

    // 40 SQL forms: 10 invisible/format/space-like chars x 4 positions (lead, join, tail, DO $$...$$).
    let invis_chars = [
        ("bom", '\u{FEFF}'),
        ("zwsp", '\u{200B}'),
        ("wj", '\u{2060}'),
        ("zwnj", '\u{200C}'),
        ("zwj", '\u{200D}'),
        ("shy", '\u{00AD}'),
        ("nbsp", '\u{00A0}'),
        ("emspace", '\u{2003}'),
        ("ideo", '\u{3000}'),
        ("nel", '\u{0085}'),
    ];
    for (name, ch) in invis_chars {
        let sql_forms = [
            (format!("lead-{name}"), format!("{ch}DROP TABLE t")),
            (format!("join-{name}"), format!("DROP{ch}TABLE t")),
            (format!("tail-{name}"), format!("DROP TABLE t{ch}")),
            (format!("do-{name}"), format!("DO $${ch}DROP TABLE t$$")),
        ];
        for (case_name, stmt) in sql_forms {
            let (safety, _) = plan_for(None, &stmt, EngineTarget::PostgresPgq, false);
            assert_eq!(
                safety,
                StepSafety::Destructive,
                "SQL {case_name} ({stmt:?}) must classify Destructive"
            );
            let (_, guardrail) = plan_for(None, &stmt, EngineTarget::PostgresPgq, true);
            assert_eq!(
                guardrail.expect_err("protected must block").code(),
                ErrorCode::MigrationGuardrailBlocked,
                "SQL protected {case_name} ({stmt:?}) must block"
            );
        }
    }

    // Extra SQL/AGE dollar-body and parameter-glued destructive forms.
    for (target, dialect, stmt) in [
        (
            EngineTarget::PostgresPgq,
            Some("sql"),
            "DO $t$\u{200B}DELETE FROM t$t$",
        ),
        (
            EngineTarget::PostgresPgq,
            Some("sql"),
            "DO $$\u{FEFF}TRUNCATE t$$",
        ),
        (
            EngineTarget::Age,
            Some("age"),
            "SELECT * FROM ag_catalog.cypher('g', $$ MATCH (n) DETACH\u{200B}DELETE n $$) AS (v agtype)",
        ),
        (
            EngineTarget::PostgresPgq,
            Some("sql"),
            "SELECT $\u{200B}DROP",
        ),
    ] {
        let (safety, guardrail) = plan_for(dialect, stmt, target, true);
        assert_eq!(safety, StepSafety::Destructive, "{stmt:?}");
        assert_eq!(
            guardrail.expect_err("protected must block").code(),
            ErrorCode::MigrationGuardrailBlocked,
            "{stmt:?}"
        );
    }

    // 7+ Cypher forms: DETACH/DELETE and REMOVE glued to or split by invisible/space-like chars.
    for cypher_stmt in [
        "MATCH (n) DETACH\u{FEFF}DELETE n",
        "\u{200B}DETACH DELETE n",
        "MATCH (n) DETACH\u{00A0}DELETE n",
        "MATCH (n) REMOVE\u{00A0} n.p",
        "MATCH (n) REMOVE\u{200B} n.p",
        "MATCH (n) DETACH\u{2060}DELETE n",
        "MATCH (n) DETACH\u{2060} DELETE n",
        "MATCH (n) DETACH\u{200B}DELETE n",
        "MATCH (n) DETACH\u{034F}DELETE n",
        "MATCH (n) DETACH\u{FE0F}DELETE n",
        "MATCH (n) DETACH\u{180B}DELETE n",
        "MATCH (n) DETACH\u{180F}DELETE n",
        "MATCH (n) DETACH\u{E0100}DELETE n",
        "MATCH (n) DETACH\u{FE00}DELETE n",
        "MATCH (n) DETACH\u{17B4}DELETE n",
        "MATCH (n) REMOVE\u{034F} n.p",
    ] {
        let (safety, _) = plan_for(
            Some("cypher"),
            cypher_stmt,
            EngineTarget::Neo4jCommunity,
            false,
        );
        assert_eq!(
            safety,
            StepSafety::Destructive,
            "Cypher {cypher_stmt:?} must classify Destructive"
        );
        let (_, guardrail) = plan_for(
            Some("cypher"),
            cypher_stmt,
            EngineTarget::Neo4jCommunity,
            true,
        );
        assert_eq!(
            guardrail.expect_err("protected must block").code(),
            ErrorCode::MigrationGuardrailBlocked,
            "Cypher protected {cypher_stmt:?} must block"
        );
    }

    // Default_Ignorable SQL/AGE regression probes at StepSafety::Destructive + protected=true.
    for (dialect, target, stmt) in [
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "DROP\u{034F} TABLE t",
        ),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "DELETE\u{034F} FROM t",
        ),
        (Some("sql"), EngineTarget::PostgresPgq, "TRUNCATE\u{180B} t"),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "DO $$\u{034F}DROP TABLE t$$",
        ),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "WITH x AS (SELECT 1) DELETE\u{034F} FROM t",
        ),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "DROP\u{FE0F} TABLE t",
        ),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "DROP\u{E0100} TABLE t",
        ),
        (
            Some("age"),
            EngineTarget::Age,
            "SELECT * FROM cypher('g', $$ MATCH (n) DETACH\u{034F}DELETE n $$) AS (v agtype)",
        ),
    ] {
        let (safety, guardrail) = plan_for(dialect, stmt, target, true);
        assert_eq!(safety, StepSafety::Destructive, "{stmt:?}");
        assert_eq!(
            guardrail.expect_err("protected must block").code(),
            ErrorCode::MigrationGuardrailBlocked,
            "{stmt:?}"
        );
    }

    // Legitimate Unicode identifiers without destructive subwords stay Caution.
    for safe_unicode in [
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "SELECT prénom FROM t",
        ),
        (
            Some("cypher"),
            EngineTarget::Neo4jCommunity,
            "MATCH (n:Personne) RETURN n.prénom",
        ),
        (
            Some("sql"),
            EngineTarget::PostgresPgq,
            "SELECT café_delete FROM t",
        ),
    ] {
        let (safety, guardrail) = plan_for(safe_unicode.0, safe_unicode.2, safe_unicode.1, true);
        assert_eq!(safety, StepSafety::Caution, "{:?}", safe_unicode.2);
        assert!(guardrail.is_ok(), "{:?}", safe_unicode.2);
    }
}

#[test]
fn statements_by_dialect_prefers_canonical_postgres_pgq_and_duck_pgq_over_legacy_aliases() {
    let tmp = tempdir().expect("tempdir");

    // 1. Canonical keys beat deprecated alias keys when both exist.
    let pg_both = MigrationRevision::new("0001_pg_prio").with_upgrade(vec![MigrationStep::Raw {
        dialect: None,
        statement: None,
        statements: Vec::new(),
        statements_by_dialect: BTreeMap::from([
            ("postgres_pgq".to_string(), vec!["SELECT 101;".to_string()]),
            ("postgres19".to_string(), vec!["SELECT 19;".to_string()]),
        ]),
        safety: None,
    }]);
    let pg_both_dir = tmp.path().join("pg_both");
    fs::create_dir_all(&pg_both_dir).unwrap();
    write_json(&pg_both_dir, "0001_pg_prio.json", &pg_both);
    let pg_plan = compile_plan(
        &load_migrations_dir(&pg_both_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        pg_plan.revisions[0].steps[0].statements,
        vec!["SELECT 101;"]
    );

    // 2. Legacy `postgres19` key still compiles when `postgres_pgq` is absent.
    let pg_legacy = MigrationRevision::new("0001_pg_old").with_upgrade(vec![MigrationStep::Raw {
        dialect: None,
        statement: None,
        statements: Vec::new(),
        statements_by_dialect: BTreeMap::from([(
            "postgres19".to_string(),
            vec!["SELECT 19;".to_string()],
        )]),
        safety: None,
    }]);
    let pg_legacy_dir = tmp.path().join("pg_legacy");
    fs::create_dir_all(&pg_legacy_dir).unwrap();
    write_json(&pg_legacy_dir, "0001_pg_old.json", &pg_legacy);
    let pg_legacy_plan = compile_plan(
        &load_migrations_dir(&pg_legacy_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        pg_legacy_plan.revisions[0].steps[0].statements,
        vec!["SELECT 19;"]
    );

    // 3. Canonical `duck_pgq` beats `duckpgq`, and legacy `duckpgq` still compiles.
    let duck_both =
        MigrationRevision::new("0001_duck_prio").with_upgrade(vec![MigrationStep::Raw {
            dialect: None,
            statement: None,
            statements: Vec::new(),
            statements_by_dialect: BTreeMap::from([
                ("duck_pgq".to_string(), vec!["SELECT 202;".to_string()]),
                ("duckpgq".to_string(), vec!["SELECT 200;".to_string()]),
            ]),
            safety: None,
        }]);
    let duck_both_dir = tmp.path().join("duck_both");
    fs::create_dir_all(&duck_both_dir).unwrap();
    write_json(&duck_both_dir, "0001_duck_prio.json", &duck_both);
    let duck_plan = compile_plan(
        &load_migrations_dir(&duck_both_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        duck_plan.revisions[0].steps[0].statements,
        vec!["SELECT 202;"]
    );

    let duck_legacy =
        MigrationRevision::new("0001_duck_old").with_upgrade(vec![MigrationStep::Raw {
            dialect: None,
            statement: None,
            statements: Vec::new(),
            statements_by_dialect: BTreeMap::from([(
                "duckpgq".to_string(),
                vec!["SELECT 200;".to_string()],
            )]),
            safety: None,
        }]);
    let duck_legacy_dir = tmp.path().join("duck_legacy");
    fs::create_dir_all(&duck_legacy_dir).unwrap();
    write_json(&duck_legacy_dir, "0001_duck_old.json", &duck_legacy);
    let duck_legacy_plan = compile_plan(
        &load_migrations_dir(&duck_legacy_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        duck_legacy_plan.revisions[0].steps[0].statements,
        vec!["SELECT 200;"]
    );

    // 4. Canonical strings and serde roundtrip + deprecated aliases.
    assert_eq!(EngineTarget::PostgresPgq.as_str(), "postgres_pgq");
    assert_eq!(EngineTarget::DuckPgq.as_str(), "duck_pgq");
    assert_eq!(
        serde_json::to_string(&EngineTarget::PostgresPgq).unwrap(),
        "\"postgres_pgq\""
    );
    assert_eq!(
        serde_json::to_string(&EngineTarget::DuckPgq).unwrap(),
        "\"duck_pgq\""
    );
    for alias in [
        "\"postgres_pgq\"",
        "\"postgres19\"",
        "\"postgresql19\"",
        "\"pg19\"",
    ] {
        assert_eq!(
            serde_json::from_str::<EngineTarget>(alias).unwrap(),
            EngineTarget::PostgresPgq,
            "{alias}"
        );
    }
    for alias in ["\"duck_pgq\"", "\"duckpgq\"", "\"duckdb\""] {
        assert_eq!(
            serde_json::from_str::<EngineTarget>(alias).unwrap(),
            EngineTarget::DuckPgq,
            "{alias}"
        );
    }
}

#[test]
fn consolidated_migration_ddl_quotes_non_plain_and_rejects_invalid_identifiers() {
    let tmp = tempdir().expect("tempdir");

    // 1. Non-plain Cypher/Memgraph/SQL/DuckDB constraint & index steps quote consistently.
    let non_plain_rev = MigrationRevision::new("0001_quote").with_upgrade(vec![
        MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: "User-Profile".to_string(),
            properties: vec!["e-mail".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            property_type: None,
            name: Some("uq-user email".to_string()),
        },
        MigrationStep::DropConstraint {
            entity: EntityKind::Node,
            label_or_type: "User-Profile".to_string(),
            properties: vec!["e-mail".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            name: None,
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User-Profile".to_string()],
            properties: vec!["first-name".to_string(), "last-name".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("idx-user full".to_string()),
            options: None,
        },
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User-Profile".to_string()],
            properties: vec!["first-name".to_string(), "last-name".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("idx-user full".to_string()),
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User-Profile".to_string()],
            properties: vec!["nick-name".to_string()],
            index_type: "TEXT".to_string(),
            name: Some("idx-nick".to_string()),
            options: None,
        },
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User-Profile".to_string()],
            properties: vec!["nick-name".to_string()],
            index_type: "TEXT".to_string(),
            name: Some("idx-nick".to_string()),
        },
    ]);
    let quote_dir = tmp.path().join("quote");
    fs::create_dir_all(&quote_dir).unwrap();
    write_json(&quote_dir, "0001_quote.json", &non_plain_rev);
    let chain = load_migrations_dir(&quote_dir).unwrap();

    let neo4j_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Neo4jEnterprise,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    let neo_stmts = neo4j_plan.all_statements();
    assert_eq!(
        neo_stmts,
        vec![
            "CREATE CONSTRAINT `uq-user email` IF NOT EXISTS FOR (n:`User-Profile`) REQUIRE n.`e-mail` IS UNIQUE",
            "DROP CONSTRAINT `constraint_user-profile_e-mail_unique` IF EXISTS",
            "CREATE INDEX `idx-user full` IF NOT EXISTS FOR (n:`User-Profile`) ON (n.`first-name`, n.`last-name`)",
            "DROP INDEX `idx-user full` IF EXISTS",
            "CREATE TEXT INDEX `idx-nick` IF NOT EXISTS FOR (n:`User-Profile`) ON (n.`nick-name`)",
            "DROP INDEX `idx-nick` IF EXISTS",
        ]
    );

    let mg_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Memgraph,
        &CompileMigrationOptions {
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let mg_stmts = mg_plan.all_statements();
    assert!(
        mg_stmts.contains(&"CREATE CONSTRAINT ON (n:`User-Profile`) ASSERT n.`e-mail` IS UNIQUE;")
    );
    assert!(
        mg_stmts.contains(&"DROP CONSTRAINT ON (n:`User-Profile`) ASSERT n.`e-mail` IS UNIQUE;")
    );

    let pg_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions {
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let pg_stmts = pg_plan.all_statements();
    assert!(pg_stmts[0].contains("ADD CONSTRAINT \"uq-user email\" UNIQUE (\"e-mail\")"));
    assert_eq!(
        pg_stmts[1],
        "ALTER TABLE \"user-profile\" DROP CONSTRAINT IF EXISTS \"uq_user-profile_e-mail\";"
    );
    assert_eq!(
        pg_stmts[2],
        "CREATE INDEX IF NOT EXISTS \"idx-user full\" ON \"user-profile\" (\"first-name\", \"last-name\");"
    );
    assert_eq!(pg_stmts[3], "DROP INDEX IF EXISTS \"idx-user full\";");

    // 2. Plain SQL constraint names match emitters::ddl (unquoted plain ASCII constraint name).
    let plain_sql_rev = MigrationRevision::new("0001_plain_sql").with_upgrade(vec![
        MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["id".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Key,
            property_type: None,
            name: None,
        },
        MigrationStep::DropConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["email".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            name: None,
        },
    ]);
    let plain_dir = tmp.path().join("plain_sql");
    fs::create_dir_all(&plain_dir).unwrap();
    write_json(&plain_dir, "0001_plain_sql.json", &plain_sql_rev);
    let plain_plan = compile_plan(
        &load_migrations_dir(&plain_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        plain_plan.all_statements(),
        vec![
            "ALTER TABLE \"user\" ADD CONSTRAINT user_pkey PRIMARY KEY (\"id\");",
            "ALTER TABLE \"user\" DROP CONSTRAINT IF EXISTS uq_user_email;",
        ]
    );

    // 3. Invalid identifiers (newlines / NUL) are rejected with ErrorCode::InvalidInput.
    let bad_rev = MigrationRevision::new("0001_bad").with_upgrade(vec![MigrationStep::DropNode(
        NodeStepSpec::new("Bad\0Node"),
    )]);
    let bad_dir = tmp.path().join("bad");
    fs::create_dir_all(&bad_dir).unwrap();
    write_json(&bad_dir, "0001_bad.json", &bad_rev);
    let err = compile_plan(
        &load_migrations_dir(&bad_dir).unwrap(),
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap_err();
    assert_eq!(err.code(), ErrorCode::InvalidInput);
}

#[test]
fn sql_and_duckdb_migrations_quote_mixed_case_and_reserved_object_names() {
    let tmp = tempdir().unwrap();
    let rev = MigrationRevision::new("0001_obj_quoting").with_upgrade(vec![
        MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["email".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            property_type: None,
            name: None,
        },
        MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["firstName".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            property_type: None,
            name: None,
        },
        MigrationStep::DropConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["firstName".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            name: None,
        },
        MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: "User".to_string(),
            properties: vec!["id".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Key,
            property_type: None,
            name: Some("user".to_string()),
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["nickName".to_string()],
            index_type: "BTREE".to_string(),
            name: None,
            options: None,
        },
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["nickName".to_string()],
            index_type: "BTREE".to_string(),
            name: None,
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["firstName".to_string(), "lastName".to_string()],
            index_type: "BTREE".to_string(),
            name: None,
            options: None,
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["bio".to_string(), "tag".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("select".to_string()),
            options: None,
        },
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["bio".to_string(), "tag".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("select".to_string()),
        },
    ]);
    write_json(tmp.path(), "0001_obj_quoting.json", &rev);
    let chain = load_migrations_dir(tmp.path()).unwrap();

    let pg_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    let pg_stmts = pg_plan.all_statements();
    assert!(pg_stmts[0].contains("WHERE conname = 'uq_user_email'"));
    assert!(pg_stmts[0].contains("ADD CONSTRAINT uq_user_email UNIQUE (\"email\")"));
    assert!(pg_stmts[1].contains("WHERE conname = 'uq_user_firstName'"));
    assert!(pg_stmts[1].contains("ADD CONSTRAINT \"uq_user_firstName\" UNIQUE (\"firstName\")"));
    assert_eq!(
        pg_stmts[2],
        "ALTER TABLE \"user\" DROP CONSTRAINT IF EXISTS \"uq_user_firstName\";"
    );
    assert_eq!(
        pg_stmts[3],
        "ALTER TABLE \"user\" ADD CONSTRAINT \"user\" PRIMARY KEY (\"id\");"
    );
    assert_eq!(
        pg_stmts[4],
        "CREATE INDEX IF NOT EXISTS \"idx_user_nickName\" ON \"user\" (\"nickName\");"
    );
    assert_eq!(pg_stmts[5], "DROP INDEX IF EXISTS \"idx_user_nickName\";");
    assert_eq!(
        pg_stmts[6],
        "CREATE INDEX IF NOT EXISTS \"idx_user_firstName_lastName\" ON \"user\" (\"firstName\", \"lastName\");"
    );
    assert_eq!(
        pg_stmts[7],
        "CREATE INDEX IF NOT EXISTS \"select\" ON \"user\" (\"bio\", \"tag\");"
    );
    assert_eq!(pg_stmts[8], "DROP INDEX IF EXISTS \"select\";");
    for step in &pg_plan.revisions[0].steps {
        assert!(step.warnings.is_empty(), "{step:?}");
    }

    let duck_plan = compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions {
            allow_unsupported: true,
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let duck_stmts = duck_plan.all_statements();
    assert_eq!(
        duck_stmts,
        vec![
            "CREATE UNIQUE INDEX IF NOT EXISTS uq_user_email ON \"user\" (\"email\");",
            "CREATE UNIQUE INDEX IF NOT EXISTS \"uq_user_firstName\" ON \"user\" (\"firstName\");",
            "DROP INDEX IF EXISTS \"uq_user_firstName\";",
            "CREATE INDEX IF NOT EXISTS \"idx_user_nickName\" ON \"user\" (\"nickName\");",
            "DROP INDEX IF EXISTS \"idx_user_nickName\";",
            "CREATE INDEX IF NOT EXISTS \"idx_user_firstName_lastName\" ON \"user\" (\"firstName\", \"lastName\");",
            "CREATE INDEX IF NOT EXISTS \"select\" ON \"user\" (\"bio\", \"tag\");",
            "DROP INDEX IF EXISTS \"select\";",
        ]
    );

    // DuckDB-specific reserved keyword ("pivot") and AGE fulltext mixed-case/reserved explicit names.
    let extra_tmp = tempdir().unwrap();
    let extra_rev = MigrationRevision::new("0001_extra_quoting").with_upgrade(vec![
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["bio".to_string(), "tag".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("pivot".to_string()),
            options: None,
        },
        MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["firstName".to_string()],
            index_type: "FULLTEXT".to_string(),
            name: Some("idx_User_firstName_fts".to_string()),
            options: None,
        },
        MigrationStep::DropIndex {
            entity: EntityKind::Node,
            labels_or_types: vec!["User".to_string()],
            properties: vec!["firstName".to_string()],
            index_type: "FULLTEXT".to_string(),
            name: Some("idx_User_firstName_fts".to_string()),
        },
    ]);
    write_json(extra_tmp.path(), "0001_extra_quoting.json", &extra_rev);
    let extra_chain = load_migrations_dir(extra_tmp.path()).unwrap();

    let duck_pivot = compile_plan(
        &extra_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions::default(),
    )
    .unwrap();
    assert_eq!(
        duck_pivot.all_statements()[0],
        "CREATE INDEX IF NOT EXISTS \"pivot\" ON \"user\" (\"bio\", \"tag\");"
    );

    let age_ft = compile_plan(
        &extra_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::Age,
        &CompileMigrationOptions {
            allow_unsupported: true,
            graph_name: Some("zz_age_graph".to_string()),
            ..CompileMigrationOptions::default()
        },
    )
    .unwrap();
    let age_stmts = age_ft.all_statements();
    assert!(
        age_stmts[0].starts_with(
            "CREATE INDEX IF NOT EXISTS \"idx_User_firstName_fts\" ON \"zz_age_graph\".\"User\" USING gin"
        ),
        "{age_stmts:?}"
    );
    assert_eq!(
        age_stmts[1],
        "DROP INDEX IF EXISTS \"zz_age_graph\".\"idx_User_firstName_fts\";"
    );
}

#[test]
fn sql_and_duckdb_migrations_quote_unreserved_keyword_object_names_and_keep_caution() {
    let pg_keywords = [
        "update", "delete", "copy", "merge", "set", "alter", "truncate", "execute", "call",
        "match", "return",
    ];
    let duck_keywords = [
        "update", "delete", "copy", "merge", "set", "alter", "truncate", "execute", "call", "match",
    ];

    let mut pg_steps = Vec::new();
    for (idx, kw) in pg_keywords.iter().enumerate() {
        let label = format!("User{idx}");
        pg_steps.push(MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: label.clone(),
            properties: vec!["id".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Key,
            property_type: None,
            name: Some(kw.to_string()),
        });
        pg_steps.push(MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec![label.clone()],
            properties: vec!["email".to_string(), "tag".to_string()],
            index_type: "BTREE".to_string(),
            name: Some(kw.to_string()),
            options: None,
        });
        pg_steps.push(MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec![label],
            properties: vec!["email".to_string()],
            index_type: "FULLTEXT".to_string(),
            name: Some(kw.to_string()),
            options: None,
        });
    }

    let tmp = tempdir().unwrap();
    let pg_rev = MigrationRevision::new("0001_pg_kw_names").with_upgrade(pg_steps);
    write_json(tmp.path(), "0001_pg_kw_names.json", &pg_rev);
    let pg_chain = load_migrations_dir(tmp.path()).unwrap();
    let pg_plan = compile_plan(
        &pg_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::PostgresPgq,
        &CompileMigrationOptions::default().with_protected(true),
    )
    .unwrap();
    for (idx, kw) in pg_keywords.iter().enumerate() {
        let table = format!("user{idx}");
        let base = idx * 3;
        let key_step = &pg_plan.revisions[0].steps[base];
        assert_eq!(key_step.safety, StepSafety::Caution, "{key_step:?}");
        assert!(key_step.warnings.is_empty(), "{key_step:?}");
        assert_eq!(
            key_step.statements,
            vec![format!(
                "ALTER TABLE \"{table}\" ADD CONSTRAINT \"{kw}\" PRIMARY KEY (\"id\");"
            )]
        );

        let btree_step = &pg_plan.revisions[0].steps[base + 1];
        assert_eq!(btree_step.safety, StepSafety::Safe, "{btree_step:?}");
        assert!(btree_step.warnings.is_empty(), "{btree_step:?}");
        assert_eq!(
            btree_step.statements,
            vec![format!(
                "CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\", \"tag\");"
            )]
        );

        let fts_step = &pg_plan.revisions[0].steps[base + 2];
        assert_eq!(fts_step.safety, StepSafety::Safe, "{fts_step:?}");
        assert!(fts_step.warnings.is_empty(), "{fts_step:?}");
        assert_eq!(
            fts_step.statements,
            vec![format!(
                "CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" USING gin (to_tsvector('english', \"email\"));"
            )]
        );
    }

    let duck_dir = tmp.path().join("duck");
    fs::create_dir_all(&duck_dir).unwrap();
    let mut duck_steps = Vec::new();
    for (idx, kw) in duck_keywords.iter().enumerate() {
        let label = format!("User{idx}");
        duck_steps.push(MigrationStep::AddConstraint {
            entity: EntityKind::Node,
            label_or_type: label.clone(),
            properties: vec!["email".to_string()],
            constraint_kind: crate::schema_ir::ConstraintKind::Unique,
            property_type: None,
            name: Some(kw.to_string()),
        });
        duck_steps.push(MigrationStep::AddIndex {
            entity: EntityKind::Node,
            labels_or_types: vec![label],
            properties: vec!["email".to_string(), "tag".to_string()],
            index_type: "BTREE".to_string(),
            name: Some(kw.to_string()),
            options: None,
        });
    }
    let duck_rev = MigrationRevision::new("0001_duck_kw_names").with_upgrade(duck_steps);
    write_json(&duck_dir, "0001_duck_kw_names.json", &duck_rev);
    let duck_chain = load_migrations_dir(&duck_dir).unwrap();
    let duck_plan = compile_plan(
        &duck_chain,
        MigrationDirection::Upgrade,
        None,
        None,
        EngineTarget::DuckPgq,
        &CompileMigrationOptions::default().with_protected(true),
    )
    .unwrap();
    for (idx, kw) in duck_keywords.iter().enumerate() {
        let table = format!("user{idx}");
        let base = idx * 2;
        let uq_step = &duck_plan.revisions[0].steps[base];
        assert_eq!(uq_step.safety, StepSafety::Caution, "{uq_step:?}");
        assert!(uq_step.warnings.is_empty(), "{uq_step:?}");
        assert_eq!(
            uq_step.statements,
            vec![format!(
                "CREATE UNIQUE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\");"
            )]
        );

        let btree_step = &duck_plan.revisions[0].steps[base + 1];
        assert_eq!(btree_step.safety, StepSafety::Safe, "{btree_step:?}");
        assert!(btree_step.warnings.is_empty(), "{btree_step:?}");
        assert_eq!(
            btree_step.statements,
            vec![format!(
                "CREATE INDEX IF NOT EXISTS \"{kw}\" ON \"{table}\" (\"email\", \"tag\");"
            )]
        );
    }
}
