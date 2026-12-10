"""Regenerate the frozen branch-base snapshot (a7e0128) for lexer differential tests.

Extracts a pinned branch-base commit (default ``a7e01289e17f426707d79e034d99d3a1057ae711``)
into a temporary directory under ``target/`` via read-only ``git archive`` and runs
the baseline ``voyager-ogm`` scanners across all corpus, test-data, and migration-oracle
files to produce ``crates/voyager-ogm/tests/data/lexer_origin_snapshot.json``.
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

DEFAULT_BASELINE_COMMIT = "a7e01289e17f426707d79e034d99d3a1057ae711"
GENERATOR_VERSION = 3

RUST_EMITTER = r"""
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use voyager_ogm::ast::{
    GovernanceSyntax, StatementMutationInfo, classify_statement_governance_for_syntax,
    classify_statement_mutations,
};
use voyager_ogm::migrations::{
    CompileMigrationOptions, LoadedRevision, MigrationChain, MigrationDirection, MigrationRevision,
    MigrationStep, SqlTokenKind, StepSafety, compile_plan, scan_sql_statements, sha256_hex,
    split_raw_statements_for_dialect, MIGRATION_SCHEMA_VERSION,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::topology::GraphTopology;

const ALLOWLISTED_FULL_FILES: &[&str] = &["test_data/movies/seed.cypher"];

#[derive(Serialize)]
struct SnapshotToken {
    kind: &'static str,
    text: String,
}

#[derive(Serialize)]
struct SnapshotGov {
    contains_mutation: bool,
    contains_destructive_mutation: bool,
    mutation_clause: Option<&'static str>,
    destructive_clause: Option<&'static str>,
    recognized: bool,
}

impl From<StatementMutationInfo> for SnapshotGov {
    fn from(info: StatementMutationInfo) -> Self {
        Self {
            contains_mutation: info.contains_mutation,
            contains_destructive_mutation: info.contains_destructive_mutation,
            mutation_clause: info.mutation_clause,
            destructive_clause: info.destructive_clause,
            recognized: info.recognized,
        }
    }
}

#[derive(Serialize)]
struct SnapshotEntry {
    path: String,
    split_dialect: Option<String>,
    engine_target: String,
    is_cypher: bool,
    split_sha256: String,
    scanned_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    split: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scanned: Option<Vec<Vec<SnapshotToken>>>,
    gov_target: SnapshotGov,
    gov_unknown: SnapshotGov,
    mutations: SnapshotGov,
    migration_safety: String,
    topo_nodes: usize,
    topo_edges: usize,
}

#[derive(Serialize)]
struct SnapshotDocument {
    generator_version: u32,
    baseline_commit: String,
    entries: Vec<SnapshotEntry>,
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

fn safety_name(safety: StepSafety) -> String {
    match safety {
        StepSafety::Safe => "safe".to_string(),
        StepSafety::Caution => "caution".to_string(),
        StepSafety::Destructive => "destructive".to_string(),
    }
}

fn main() {
    let generator_version: u32 = std::env::var("VOYAGER_SNAPSHOT_GENERATOR_VERSION")
        .expect("VOYAGER_SNAPSHOT_GENERATOR_VERSION")
        .parse()
        .expect("numeric generator version");
    let baseline_commit = std::env::var("VOYAGER_SNAPSHOT_BASELINE_COMMIT")
        .expect("VOYAGER_SNAPSHOT_BASELINE_COMMIT");

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut files = Vec::new();
    collect_corpus_files(&root.join("spec/corpus"), &mut files);
    collect_corpus_files(&root.join("test_data"), &mut files);
    collect_corpus_files(
        &root.join("crates/voyager-ogm/tests/data/migration_oracle"),
        &mut files,
    );

    let mut entries = Vec::with_capacity(files.len());
    for path in &files {
        let rel = path.strip_prefix(&root).unwrap().to_string_lossy().replace('\\', "/");
        let text = fs::read_to_string(path).unwrap();
        let is_cypher =
            rel.ends_with(".cypher") || rel.ends_with(".gql") || rel.ends_with(".cypher_25");
        let syntax = if is_cypher {
            GovernanceSyntax::Cypher
        } else {
            GovernanceSyntax::Sql
        };
        let (split_dialect, engine_target) = if rel.ends_with(".age.sql") {
            (Some("age"), EngineTarget::Age)
        } else if is_cypher {
            (Some("cypher"), EngineTarget::Neo4jCommunity)
        } else {
            (Some("sql"), EngineTarget::Postgres19)
        };

        let split = split_raw_statements_for_dialect(&text, split_dialect);
        let scanned: Vec<Vec<SnapshotToken>> = scan_sql_statements(&text)
            .into_iter()
            .map(|stmt| {
                stmt.into_iter()
                    .map(|tok| SnapshotToken {
                        kind: token_kind_name(tok.kind),
                        text: tok.text.to_string(),
                    })
                    .collect()
            })
            .collect();
        let split_sha256 = sha256_hex(&serde_json::to_vec(&split).unwrap());
        let scanned_sha256 = sha256_hex(&serde_json::to_vec(&scanned).unwrap());
        let keep_full = ALLOWLISTED_FULL_FILES.contains(&rel.as_str());

        let gov_target = classify_statement_governance_for_syntax(&text, syntax).into();
        let gov_unknown =
            classify_statement_governance_for_syntax(&text, GovernanceSyntax::Unknown).into();
        let mutations = classify_statement_mutations(&text).into();

        let chain = MigrationChain {
            revisions: vec![LoadedRevision {
                revision: MigrationRevision {
                    schema_version: MIGRATION_SCHEMA_VERSION,
                    id: "0001_snapshot".to_string(),
                    parent: None,
                    description: None,
                    upgrade: vec![MigrationStep::Raw {
                        dialect: split_dialect.map(str::to_string),
                        statement: None,
                        statements: split.clone(),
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
            engine_target,
            &CompileMigrationOptions::default(),
        )
        .expect("compile_plan");
        let migration_safety = safety_name(plan.revisions[0].steps[0].safety);

        let topo = GraphTopology::from_query_str(&text);
        entries.push(SnapshotEntry {
            path: rel,
            split_dialect: split_dialect.map(str::to_string),
            engine_target: engine_target.as_str().to_string(),
            is_cypher,
            split_sha256,
            scanned_sha256,
            split: keep_full.then_some(split),
            scanned: keep_full.then_some(scanned),
            gov_target,
            gov_unknown,
            mutations,
            migration_safety,
            topo_nodes: topo.nodes.len(),
            topo_edges: topo.edges.len(),
        });
    }

    let doc = SnapshotDocument {
        generator_version,
        baseline_commit,
        entries,
    };
    println!("{}", serde_json::to_string(&doc).unwrap());
}
"""


def resolve_baseline_commit(repo_root: Path, ref: str) -> str:
    """Resolves a commit-ish to its 40-character commit SHA."""
    res = subprocess.run(
        ["git", "rev-parse", "--verify", f"{ref}^{{commit}}"],
        cwd=repo_root,
        check=True,
        capture_output=True,
        text=True,
    )
    return res.stdout.strip()


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--base-commit",
        default=DEFAULT_BASELINE_COMMIT,
        help=f"Explicit baseline commit SHA to snapshot (default: {DEFAULT_BASELINE_COMMIT})",
    )
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    baseline_sha = resolve_baseline_commit(repo_root, args.base_commit)
    out_path = repo_root / "crates/voyager-ogm/tests/data/lexer_origin_snapshot.json"
    out_path.parent.mkdir(parents=True, exist_ok=True)

    snap_root = repo_root / "target"
    snap_root.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(
        prefix="voyager-origin-snap-",
        dir=snap_root,
    ) as tmp_dir:
        src_dir = Path(tmp_dir) / "src"
        target_dir = Path(tmp_dir) / "target"
        src_dir.mkdir(parents=True, exist_ok=True)

        archive = subprocess.run(
            ["git", "archive", baseline_sha],
            cwd=repo_root,
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["tar", "-x", "-C", str(src_dir)],
            input=archive.stdout,
            check=True,
        )

        # Copy current spec/corpus, test_data, and migration_oracle fixtures so every file in
        # the working tree is covered.
        for folder in (
            "spec/corpus",
            "test_data",
            "crates/voyager-ogm/tests/data/migration_oracle",
        ):
            dst = src_dir / folder
            if dst.exists():
                shutil.rmtree(dst)
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copytree(repo_root / folder, dst)

        example_path = src_dir / "crates/voyager-ogm/examples/emit_lexer_snapshot.rs"
        example_path.parent.mkdir(parents=True, exist_ok=True)
        example_path.write_text(RUST_EMITTER, encoding="utf-8", newline="\n")

        env = os.environ.copy()
        env["CARGO_BUILD_JOBS"] = "3"
        env["CARGO_TARGET_DIR"] = str(target_dir)
        env["VOYAGER_SNAPSHOT_GENERATOR_VERSION"] = str(GENERATOR_VERSION)
        env["VOYAGER_SNAPSHOT_BASELINE_COMMIT"] = baseline_sha
        run = subprocess.run(
            [
                "cargo",
                "run",
                "--quiet",
                "-p",
                "voyager-ogm",
                "--example",
                "emit_lexer_snapshot",
            ],
            cwd=src_dir,
            env=env,
            check=True,
            capture_output=True,
            text=True,
        )
        out_path.write_text(run.stdout, encoding="utf-8", newline="\n")
        print(
            f"Wrote {out_path} ({out_path.stat().st_size} bytes, "
            f"branch-base snapshot ({baseline_sha[:7]}), commit {baseline_sha})"
        )


if __name__ == "__main__":
    main()
