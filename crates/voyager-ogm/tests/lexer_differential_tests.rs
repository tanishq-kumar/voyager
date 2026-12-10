#![cfg(feature = "serde")]

//! Differential checks across `spec/corpus/`, `test_data/`, and `tests/data/migration_oracle/`
//! against a frozen branch-base snapshot (a7e0128) (`tests/data/lexer_origin_snapshot.json`).
//!
//! Regenerate the branch-base snapshot (a7e0128) with `python3 scripts/regenerate_lexer_snapshot.py`.
//! Also pins every intended lexical fix and newly refused/relabelled input.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voyager_ogm::ast::{
    GovernanceSyntax, StatementMutationInfo, classify_statement_governance,
    classify_statement_governance_for_syntax, classify_statement_mutations,
};
use voyager_ogm::compile::Dialect;
use voyager_ogm::migrations::{
    CompileMigrationOptions, LoadedRevision, MIGRATION_SCHEMA_VERSION, MigrationChain,
    MigrationDirection, MigrationRevision, MigrationStep, SqlTokenKind, StepSafety, compile_plan,
    scan_sql_statements, scan_sql_statements_checked, sha256_hex, split_raw_statements,
    split_raw_statements_for_dialect, split_raw_statements_for_dialect_checked,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::topology::GraphTopology;

const EXPECTED_GENERATOR_VERSION: u32 = 3;
const EXPECTED_BASELINE_COMMIT: &str = "a7e01289e17f426707d79e034d99d3a1057ae711";

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
struct SnapshotToken {
    kind: String,
    text: String,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct SnapshotGov {
    contains_mutation: bool,
    contains_destructive_mutation: bool,
    mutation_clause: Option<String>,
    destructive_clause: Option<String>,
    recognized: bool,
}

impl From<StatementMutationInfo> for SnapshotGov {
    fn from(info: StatementMutationInfo) -> Self {
        Self {
            contains_mutation: info.contains_mutation,
            contains_destructive_mutation: info.contains_destructive_mutation,
            mutation_clause: info.mutation_clause.map(str::to_string),
            destructive_clause: info.destructive_clause.map(str::to_string),
            recognized: info.recognized,
        }
    }
}

#[derive(Debug, Deserialize)]
struct SnapshotEntry {
    path: String,
    split_dialect: Option<String>,
    engine_target: String,
    is_cypher: bool,
    split_sha256: String,
    scanned_sha256: String,
    #[serde(default)]
    split: Option<Vec<String>>,
    #[serde(default)]
    scanned: Option<Vec<Vec<SnapshotToken>>>,
    gov_target: SnapshotGov,
    gov_unknown: SnapshotGov,
    mutations: SnapshotGov,
    migration_safety: String,
    topo_nodes: usize,
    topo_edges: usize,
}

#[derive(Debug, Deserialize)]
struct SnapshotDocument {
    generator_version: u32,
    baseline_commit: String,
    entries: Vec<SnapshotEntry>,
}

/// Explicit allow-list of `(relative_path, field_name, expected_new_sha256)` tuples
/// where an intentional lexical fix changes the output relative to the pinned baseline.
const ALLOWLISTED_DELTAS: &[(&str, &str, &str)] = &[
    // Cypher seed fixture contains Cypher `\'` inside `'Jerry O\'Connell'`, which
    // flips quote parity under PostgreSQL `standard_conforming_strings = on`
    // (`SQL_POSTGRES`) and makes a later `"` look unterminated; `scan_sql_statements`
    // now fails open by dropping the unterminated tail instead of emitting an unclosed
    // `QuotedIdent` token.
    (
        "test_data/movies/seed.cypher",
        "scanned",
        "233e8178714c9873fad0cce26dd03da07a9969ea8c42ef08e6f12d90ae0d3a73",
    ),
];

fn allowlisted_new_sha(path: &str, field: &str) -> Option<&'static str> {
    ALLOWLISTED_DELTAS
        .iter()
        .find(|(p, f, _)| *p == path && *f == field)
        .map(|(_, _, sha)| *sha)
}

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn collect_corpus_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap_or_else(|err| panic!("failed to read {}: {err}", dir.display()))
        .map(|entry| entry.expect("dir entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_corpus_files(&path, out);
        } else if let Some(name) = path.file_name().and_then(|n| n.to_str())
            && (name.starts_with("expected.")
                || name.ends_with(".sql")
                || name.ends_with(".cypher"))
        {
            out.push(path);
        }
    }
}

fn token_kind_name(kind: SqlTokenKind) -> &'static str {
    match kind {
        SqlTokenKind::Ident => "Ident",
        SqlTokenKind::QuotedIdent => "QuotedIdent",
        SqlTokenKind::StringLiteral => "StringLiteral",
        SqlTokenKind::LParen => "LParen",
        SqlTokenKind::RParen => "RParen",
        SqlTokenKind::Other => "Other",
    }
}

fn safety_name(safety: StepSafety) -> &'static str {
    match safety {
        StepSafety::Safe => "safe",
        StepSafety::Caution => "caution",
        StepSafety::Destructive => "destructive",
    }
}

fn parse_engine_target(raw: &str) -> EngineTarget {
    EngineTarget::parse(raw, None).unwrap_or_else(|err| panic!("unknown target {raw}: {err}"))
}

#[test]
fn corpus_and_seed_queries_match_branch_base_snapshot() {
    let root = repo_root();
    let snapshot_path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/lexer_origin_snapshot.json");
    let snapshot_json = fs::read_to_string(&snapshot_path).unwrap_or_else(|err| {
        panic!(
            "failed to read frozen branch-base snapshot (a7e0128) {}: {err}",
            snapshot_path.display()
        )
    });
    let snapshot: SnapshotDocument =
        serde_json::from_str(&snapshot_json).expect("parse branch-base snapshot (a7e0128)");
    assert_eq!(
        snapshot.generator_version, EXPECTED_GENERATOR_VERSION,
        "branch-base snapshot (a7e0128) generator_version mismatch; run scripts/regenerate_lexer_snapshot.py"
    );
    assert_eq!(
        snapshot.baseline_commit, EXPECTED_BASELINE_COMMIT,
        "branch-base snapshot (a7e0128) baseline_commit mismatch (expected {EXPECTED_BASELINE_COMMIT}); run scripts/regenerate_lexer_snapshot.py"
    );
    assert!(
        snapshot.entries.len() >= 500,
        "expected >= 500 branch-base snapshot (a7e0128) entries, got {}",
        snapshot.entries.len()
    );
    let destructive_entries = snapshot
        .entries
        .iter()
        .filter(|e| e.migration_safety == "destructive")
        .count();
    assert!(
        destructive_entries >= 6,
        "branch-base snapshot (a7e0128) must exercise destructive migration_safety entries, got {destructive_entries}"
    );

    let mut files = Vec::new();
    collect_corpus_files(&root.join("spec/corpus"), &mut files);
    collect_corpus_files(&root.join("test_data"), &mut files);
    collect_corpus_files(
        &root.join("crates/voyager-ogm/tests/data/migration_oracle"),
        &mut files,
    );
    let current_rel_paths: Vec<String> = files
        .iter()
        .map(|p| {
            p.strip_prefix(&root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    let snapshot_by_path: HashMap<&str, &SnapshotEntry> = snapshot
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e))
        .collect();
    assert_eq!(
        current_rel_paths.len(),
        snapshot.entries.len(),
        "corpus/seed/oracle file count changed since branch-base snapshot (a7e0128) ({}); run scripts/regenerate_lexer_snapshot.py",
        snapshot.baseline_commit
    );

    let mut unexpected_diffs = Vec::new();

    for (path, rel) in files.iter().zip(current_rel_paths.iter()) {
        let Some(expected) = snapshot_by_path.get(rel.as_str()) else {
            unexpected_diffs.push(format!(
                "{rel}: missing from branch-base snapshot (a7e0128)"
            ));
            continue;
        };
        // The snapshot was taken from LF checkouts; Windows checkouts may
        // convert the corpus files to CRLF, which would change every digest.
        let text = fs::read_to_string(path).unwrap().replace("\r\n", "\n");
        let syntax = if expected.is_cypher {
            GovernanceSyntax::Cypher
        } else {
            GovernanceSyntax::Sql
        };
        let split_dialect = expected.split_dialect.as_deref();

        let checked_split = split_raw_statements_for_dialect_checked(&text, split_dialect)
            .unwrap_or_else(|err| panic!("{rel}: checked split failed: {err}"));
        let actual_split = split_raw_statements_for_dialect(&text, split_dialect);
        assert_eq!(
            checked_split, actual_split,
            "{rel}: checked vs wrapper split"
        );
        let actual_split_sha256 = sha256_hex(&serde_json::to_vec(&actual_split).unwrap());
        if actual_split_sha256 != expected.split_sha256 {
            match allowlisted_new_sha(rel, "split") {
                Some(pinned_sha) if pinned_sha == actual_split_sha256 => {}
                Some(pinned_sha) => unexpected_diffs.push(format!(
                    "{rel}: allowlisted split digest changed (expected new {pinned_sha}, got {actual_split_sha256})"
                )),
                None => unexpected_diffs.push(format!(
                    "{rel}: split digest mismatch:\n  old_sha={}\n  new_sha={actual_split_sha256}\n  old={:?}\n  new={:?}",
                    expected.split_sha256, expected.split, actual_split
                )),
            }
        } else if let Some(expected_split) = &expected.split
            && actual_split != *expected_split
        {
            unexpected_diffs.push(format!(
                "{rel}: full split mismatch despite matching sha256"
            ));
        }

        let to_snapshot_tokens = |stmts: Vec<Vec<voyager_ogm::migrations::SqlToken<'_>>>| {
            stmts
                .into_iter()
                .map(|stmt| {
                    stmt.into_iter()
                        .map(|tok| SnapshotToken {
                            kind: token_kind_name(tok.kind).to_string(),
                            text: tok.text.to_string(),
                        })
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
        };
        let actual_scanned = to_snapshot_tokens(scan_sql_statements(&text));
        if !expected.is_cypher {
            let checked_scan = scan_sql_statements_checked(&text)
                .unwrap_or_else(|err| panic!("{rel}: checked SQL scan failed: {err}"));
            let actual_checked_scanned = to_snapshot_tokens(checked_scan);
            assert_eq!(
                actual_scanned, actual_checked_scanned,
                "{rel}: checked vs unchecked scan tokens"
            );
        } else if rel == "test_data/movies/seed.cypher" {
            assert!(
                scan_sql_statements_checked(&text).is_err(),
                "{rel}: scan_sql_statements_checked must fail closed on Cypher \\' quote parity flip"
            );
        }
        let actual_scanned_sha256 = sha256_hex(&serde_json::to_vec(&actual_scanned).unwrap());
        if actual_scanned_sha256 != expected.scanned_sha256 {
            match allowlisted_new_sha(rel, "scanned") {
                Some(pinned_sha) => {
                    assert!(
                        expected.scanned.is_some(),
                        "{rel}: allowlisted snapshot entry must retain full baseline `scanned` payload"
                    );
                    if pinned_sha != actual_scanned_sha256 {
                        unexpected_diffs.push(format!(
                            "{rel}: allowlisted scanned digest changed (expected new {pinned_sha}, got {actual_scanned_sha256})"
                        ));
                    }
                }
                None => unexpected_diffs.push(format!(
                    "{rel}: scan_sql_statements digest mismatch (old={}, new={actual_scanned_sha256})",
                    expected.scanned_sha256
                )),
            }
        } else if let Some(expected_scanned) = &expected.scanned
            && actual_scanned != *expected_scanned
        {
            unexpected_diffs.push(format!(
                "{rel}: full scanned mismatch despite matching sha256"
            ));
        }

        let gov_target: SnapshotGov =
            classify_statement_governance_for_syntax(&text, syntax).into();
        if gov_target != expected.gov_target && allowlisted_new_sha(rel, "gov_target").is_none() {
            unexpected_diffs.push(format!(
                "{rel}: gov_target mismatch: old={:?} new={:?}",
                expected.gov_target, gov_target
            ));
        }

        let gov_unknown: SnapshotGov =
            classify_statement_governance_for_syntax(&text, GovernanceSyntax::Unknown).into();
        if gov_unknown != expected.gov_unknown && allowlisted_new_sha(rel, "gov_unknown").is_none()
        {
            unexpected_diffs.push(format!(
                "{rel}: gov_unknown mismatch: old={:?} new={:?}",
                expected.gov_unknown, gov_unknown
            ));
        }

        let mutations: SnapshotGov = classify_statement_mutations(&text).into();
        if mutations != expected.mutations && allowlisted_new_sha(rel, "mutations").is_none() {
            unexpected_diffs.push(format!(
                "{rel}: mutations mismatch: old={:?} new={:?}",
                expected.mutations, mutations
            ));
        }

        let target = parse_engine_target(&expected.engine_target);
        let chain = MigrationChain {
            revisions: vec![LoadedRevision {
                revision: MigrationRevision {
                    schema_version: MIGRATION_SCHEMA_VERSION,
                    id: "0001_snapshot".to_string(),
                    parent: None,
                    description: None,
                    upgrade: vec![MigrationStep::Raw {
                        dialect: expected.split_dialect.clone(),
                        statement: None,
                        statements: actual_split,
                        statements_by_dialect: BTreeMap::new(),
                        safety: None,
                    }],
                    downgrade: Vec::new(),
                },
                checksum: "sha256:snapshot".to_string(),
                source_path: path.clone(),
                raw_files: BTreeMap::new(),
            }],
        };
        let plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            target,
            &CompileMigrationOptions::default(),
        )
        .unwrap_or_else(|err| panic!("{rel}: compile_plan failed: {err}"));
        let actual_safety = safety_name(plan.revisions[0].steps[0].safety);
        if actual_safety != expected.migration_safety
            && allowlisted_new_sha(rel, "migration_safety").is_none()
        {
            unexpected_diffs.push(format!(
                "{rel}: migration_safety mismatch: old={} new={}",
                expected.migration_safety, actual_safety
            ));
        }

        let topo = GraphTopology::from_query_str(&text);
        assert_eq!(topo.version, 1, "{rel}: topology version");
        if (topo.nodes.len() != expected.topo_nodes || topo.edges.len() != expected.topo_edges)
            && allowlisted_new_sha(rel, "topology").is_none()
        {
            unexpected_diffs.push(format!(
                "{rel}: topology mismatch: old=({},{}) new=({},{})",
                expected.topo_nodes,
                expected.topo_edges,
                topo.nodes.len(),
                topo.edges.len()
            ));
        }
    }

    assert!(
        unexpected_diffs.is_empty(),
        "unexpected differential regressions against branch-base snapshot (a7e0128) {} ({}):\n{}",
        snapshot.baseline_commit,
        unexpected_diffs.len(),
        unexpected_diffs.join("\n")
    );
}

#[test]
fn differential_records_intentional_lexical_fixes() {
    // 1. Cypher `--` is an undirected relationship, not a line comment (loader & dialect topology),
    // while default `from_query_str` keeps stripping `--` for SQL/PGQ and ISO GQL text.
    let cypher_undirected = "MATCH (a)--(b) RETURN count(a); RETURN 2;";
    assert_eq!(
        split_raw_statements_for_dialect(cypher_undirected, Some("cypher")),
        vec!["MATCH (a)--(b) RETURN count(a)", "RETURN 2"]
    );
    let topo_cypher = GraphTopology::from_query_str_for_dialect(
        "MATCH (a:Person)--(b:Person) RETURN a, b",
        Dialect::Cypher,
    );
    assert_eq!(topo_cypher.nodes.len(), 2);
    assert_eq!(topo_cypher.edges.len(), 1);
    let topo_comment = GraphTopology::from_query_str(
        "MATCH (a:Person) -- comment with (c:Dummy)\n-[:KNOWS]->(b:Person) RETURN a, b",
    );
    assert_eq!(topo_comment.nodes.len(), 2);
    assert_eq!(topo_comment.edges.len(), 1);

    // 2. AGE topology lexes outer SQL with SQL_POSTGRES and `cypher()` body with CYPHER_AGE_BODY.
    let topo_age = GraphTopology::from_query_str_for_dialect(
        "SELECT * FROM ag_catalog.cypher('g', $$ MATCH (a:Person)--(b:Person) RETURN a, b $$) AS (a agtype, b agtype)",
        Dialect::age("g"),
    );
    assert_eq!(topo_age.nodes.len(), 2);
    assert_eq!(topo_age.edges.len(), 1);

    // 3. Cypher `/* ... */` does not nest.
    let cypher_comment = "MATCH (a) /* outer /* inner */ RETURN a; RETURN 2;";
    assert_eq!(
        split_raw_statements_for_dialect(cypher_comment, Some("cypher")),
        vec!["MATCH (a)  RETURN a", "RETURN 2"]
    );

    // 4. Cypher `$tag$` is a parameter followed by `$`, not a dollar quote.
    let cypher_param = "MATCH (n) WHERE n.x = $tag$ RETURN n; RETURN 2;";
    assert_eq!(
        split_raw_statements_for_dialect(cypher_param, Some("cypher")),
        vec!["MATCH (n) WHERE n.x = $tag$ RETURN n", "RETURN 2"]
    );

    // 5. Cypher `''` / `""` are not doubled escapes; unterminated tail fails closed.
    assert!(
        split_raw_statements_for_dialect_checked("RETURN 'a'' ; RETURN 2", Some("cypher")).is_err()
    );
    assert!(
        split_raw_statements_for_dialect_checked("RETURN \"a\"\" ; RETURN 2", Some("cypher"))
            .is_err()
    );

    // 6. SQL unterminated strings/comments/dollar quotes fail closed in checked APIs
    // and return empty in `split_raw_statements` instead of silently running to EOF.
    for unterminated in [
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT /* unterminated",
        "SELECT $$unterminated",
    ] {
        assert!(split_raw_statements_for_dialect_checked(unterminated, Some("sql")).is_err());
        assert!(split_raw_statements(unterminated).is_empty());
        assert!(scan_sql_statements_checked(unterminated).is_err());
    }

    // 7. `scan_sql_statements` preserves exact single-character `Other` token boundaries.
    let scanned: Vec<Vec<(SqlTokenKind, &str)>> =
        scan_sql_statements("MATCH (a)-[r]->(b) WHERE a.x >= 0.95 AND a.k = $__v0; SELECT 0x1f")
            .into_iter()
            .map(|stmt| stmt.into_iter().map(|t| (t.kind, t.text)).collect())
            .collect();
    assert_eq!(
        scanned[0],
        vec![
            (SqlTokenKind::Ident, "MATCH"),
            (SqlTokenKind::LParen, "("),
            (SqlTokenKind::Ident, "a"),
            (SqlTokenKind::RParen, ")"),
            (SqlTokenKind::Other, "-"),
            (SqlTokenKind::Other, "["),
            (SqlTokenKind::Ident, "r"),
            (SqlTokenKind::Other, "]"),
            (SqlTokenKind::Other, "-"),
            (SqlTokenKind::Other, ">"),
            (SqlTokenKind::LParen, "("),
            (SqlTokenKind::Ident, "b"),
            (SqlTokenKind::RParen, ")"),
            (SqlTokenKind::Ident, "WHERE"),
            (SqlTokenKind::Ident, "a"),
            (SqlTokenKind::Other, "."),
            (SqlTokenKind::Ident, "x"),
            (SqlTokenKind::Other, ">"),
            (SqlTokenKind::Other, "="),
            (SqlTokenKind::Other, "0"),
            (SqlTokenKind::Other, "."),
            (SqlTokenKind::Other, "95"),
            (SqlTokenKind::Ident, "AND"),
            (SqlTokenKind::Ident, "a"),
            (SqlTokenKind::Other, "."),
            (SqlTokenKind::Ident, "k"),
            (SqlTokenKind::Other, "="),
            (SqlTokenKind::Other, "$"),
            (SqlTokenKind::Ident, "__v0"),
        ]
    );
    assert_eq!(
        scanned[1],
        vec![
            (SqlTokenKind::Ident, "SELECT"),
            (SqlTokenKind::Other, "0"),
            (SqlTokenKind::Ident, "x1f"),
        ]
    );

    // 8. AST governance: `1$$a$$`, NBSP/BOM, quoted procedure names, and trailing-comma SET lists.
    let digit_dollar = classify_statement_governance_for_syntax(
        "SELECT 1$$DELETE FROM t$$",
        GovernanceSyntax::Sql,
    );
    assert!(digit_dollar.contains_destructive_mutation);
    assert!(
        !classify_statement_governance_for_syntax("SELECT\u{00A0}1", GovernanceSyntax::Sql)
            .recognized
    );
    assert!(!classify_statement_governance("\u{FEFF}SELECT 1").recognized);
    assert!(
        classify_statement_governance_for_syntax("CALL `db.labels`()", GovernanceSyntax::Cypher)
            .recognized
    );
    assert!(
        !classify_statement_governance_for_syntax("CALL \"db.labels\"()", GovernanceSyntax::Sql)
            .recognized
    );
    assert!(
        classify_statement_mutations("MATCH (n) SET n.p = [1, ]").contains_destructive_mutation
    );

    // 9. Fail-closed regression cases: invisible/format/space-like chars in unquoted identifiers
    // or parameters and `1$$...$$` dollar-quote shapes across both classifiers, while Cypher
    // whitespace (e.g. NBSP) does not by itself make dual-dialect reads unrecognized.
    for destructive_high_byte in [
        "\u{FEFF}DROP TABLE t",
        "\u{200B}DROP TABLE t",
        "\u{200C}DROP TABLE t",
        "\u{200D}DROP TABLE t",
        "\u{2060}DROP TABLE t",
    ] {
        let mut_info = classify_statement_mutations(destructive_high_byte);
        assert!(
            mut_info.contains_destructive_mutation && !mut_info.recognized,
            "{destructive_high_byte:?}: mutations={mut_info:?}"
        );
        let gov_info = classify_statement_governance(destructive_high_byte);
        assert!(
            gov_info.contains_destructive_mutation && !gov_info.recognized,
            "{destructive_high_byte:?}: gov={gov_info:?}"
        );
    }
    for nbsp_drop in ["\u{00A0}DROP TABLE t", "DROP\u{00A0}TABLE t"] {
        let mut_info = classify_statement_mutations(nbsp_drop);
        assert!(
            mut_info.contains_destructive_mutation && mut_info.recognized,
            "{nbsp_drop:?}: mutations={mut_info:?}"
        );
        let gov_info = classify_statement_governance(nbsp_drop);
        assert!(
            gov_info.contains_destructive_mutation && !gov_info.recognized,
            "{nbsp_drop:?}: gov={gov_info:?}"
        );
    }
    for nbsp_read in ["SELECT\u{00A0}1", "MATCH\u{00A0}(n)\u{00A0}RETURN\u{00A0}n"] {
        assert!(
            classify_statement_mutations(nbsp_read).recognized,
            "{nbsp_read:?} must stay recognized in classify_statement_mutations"
        );
        assert!(
            classify_statement_governance(nbsp_read).recognized,
            "{nbsp_read:?} must stay recognized in Unknown governance"
        );
    }
    assert!(
        !classify_statement_governance_for_syntax(
            "MATCH\u{00A0}(n)\u{00A0}RETURN\u{00A0}n",
            GovernanceSyntax::Sql
        )
        .recognized
    );
    for glued_dollar in [
        "SELECT 1$$INSERT INTO t VALUES (1)$$",
        "SELECT 1$$CREATE (n)$$",
        "SELECT 1$$MERGE (n:Label {id: 1})$$",
    ] {
        assert!(!classify_statement_mutations(glued_dollar).recognized);
        assert!(!classify_statement_governance(glued_dollar).recognized);
    }

    // 10. Unicode identifiers, combining marks, parameter names, and quoted/backticked forms
    // pinned to their exact branch-base snapshot (a7e0128) mutation and governance verdicts.
    let unicode_oracle_cases: &[(&str, SnapshotGov, SnapshotGov)] = &[
        (
            "MATCH (n:Personne) RETURN n.prénom",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:`Ünï`) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "CREATE (n:Café {nom:'é'})",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CREATE".to_string()),
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CREATE".to_string()),
                destructive_clause: None,
                recognized: false,
            },
        ),
        (
            "SELECT prénom FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n) WHERE n.名前 = $名前 RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:Personne) WHERE n.pre\u{0301}nom = $pre\u{0301}nom RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:`Ünï ©`) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT \"a\u{00A0}b\" FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT 'a\u{FEFF}b' FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT * FROM cypher('g', $$MATCH (n) RETURN 1$$) AS (v agtype)",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT 1 -- \u{1F600}",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT 'x' -- \u{00A9}",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n) RETURN n // \u{1F600}",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:ZzRevlex21 {id: 1}) WITH n AS CALLé SET CALLé.p = null RETURN CALLé.p",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("SET".to_string()),
                destructive_clause: Some("SET".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("SET".to_string()),
                destructive_clause: Some("SET".to_string()),
                recognized: true,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé CALL apoc.periodic.iterate('MATCH (n) RETURN n','CREATE (m) RETURN m',{})",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("CALL".to_string()),
                destructive_clause: Some("CALL".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("CALL".to_string()),
                destructive_clause: Some("CALL".to_string()),
                recognized: false,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé CALL db.createLabel('X')",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CALL".to_string()),
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CALL".to_string()),
                destructive_clause: None,
                recognized: false,
            },
        ),
        (
            "MATCH (n:Setúbal) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT Setúbal FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:`DROPé`) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT `DROPé` FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé DELETE n",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DELETE".to_string()),
                destructive_clause: Some("DELETE".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DELETE".to_string()),
                destructive_clause: Some("DELETE".to_string()),
                recognized: true,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé REMOVE n.p",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("REMOVE".to_string()),
                destructive_clause: Some("REMOVE".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("REMOVE".to_string()),
                destructive_clause: Some("REMOVE".to_string()),
                recognized: true,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé MERGE (m:L {id: 1})",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("MERGE".to_string()),
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("MERGE".to_string()),
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n) WITH n AS CALLé CREATE (m:L)",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CREATE".to_string()),
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: false,
                mutation_clause: Some("CREATE".to_string()),
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:SETé) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "DROP\u{0300} TABLE t",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DROP".to_string()),
                destructive_clause: Some("DROP".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DROP".to_string()),
                destructive_clause: Some("DROP".to_string()),
                recognized: false,
            },
        ),
        (
            "MATCH (n) DETACH\u{0301}DELETE n",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DETACH DELETE".to_string()),
                destructive_clause: Some("DETACH DELETE".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("DETACH DELETE".to_string()),
                destructive_clause: Some("DETACH DELETE".to_string()),
                recognized: true,
            },
        ),
        (
            "MATCH (n:Setu\u{0301}bal) RETURN n",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "SELECT Setu\u{0301}bal FROM t",
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: false,
                contains_destructive_mutation: false,
                mutation_clause: None,
                destructive_clause: None,
                recognized: true,
            },
        ),
        (
            "MATCH (n:ZzLexNfd {id: 1}) WITH n AS CALLe\u{0301} SET CALLe\u{0301}.p = null RETURN CALLe\u{0301}.p",
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("SET".to_string()),
                destructive_clause: Some("SET".to_string()),
                recognized: true,
            },
            SnapshotGov {
                contains_mutation: true,
                contains_destructive_mutation: true,
                mutation_clause: Some("SET".to_string()),
                destructive_clause: Some("SET".to_string()),
                recognized: true,
            },
        ),
    ];
    for (stmt, expected_mut, expected_gov) in unicode_oracle_cases {
        assert_eq!(
            SnapshotGov::from(classify_statement_mutations(stmt)),
            *expected_mut,
            "mutations oracle mismatch for {stmt:?}"
        );
        assert_eq!(
            SnapshotGov::from(classify_statement_governance(stmt)),
            *expected_gov,
            "governance oracle mismatch for {stmt:?}"
        );
    }
}
