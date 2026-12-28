#!/usr/bin/env python3
"""Differential governance harness (Layers A, B, C, D) and verdict diff checker.

Compares statement classification, CLI offline governance, in-crate driver/CLI
guards, and Python SDK/bridge behaviour between the pinned branch base and the
current working tree across ``test_data/governance_corpus/`` and any optional
extra corpus directory (``--extra-corpus-dir`` / ``VOYAGER_EXTRA_CORPUS_DIR``).

Usage examples:
    # Full base-vs-new comparison across all layers:
    uv run --no-sync python scripts/diff_governance_verdicts.py compare

    # Include an untracked local corpus directory:
    uv run --no-sync python scripts/diff_governance_verdicts.py compare \\
        --extra-corpus-dir /path/to/pending_corpus

    # Record working-tree verdicts to a JSONL file:
    uv run --no-sync python scripts/diff_governance_verdicts.py record \\
        --which new --output target/verdicts_new.jsonl

    # Diff two recorded verdict JSONL files:
    uv run --no-sync python scripts/diff_governance_verdicts.py diff \\
        target/verdicts_base.jsonl target/verdicts_new.jsonl \\
        [--expected-deltas expected_deltas.json]
"""

from __future__ import annotations

import argparse
import concurrent.futures
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from collections import defaultdict
from pathlib import Path
from typing import Any

DEFAULT_BASE_COMMIT = "db71403"
REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_CORPUS_DIR = REPO_ROOT / "test_data" / "governance_corpus"

SAFETY_RANK = {"safe": 0, "caution": 1, "destructive": 5, "error": 5}


def resolve_commit(ref: str) -> str:
    res = subprocess.run(
        ["git", "rev-parse", "--verify", f"{ref}^{{commit}}"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return res.stdout.strip()


def _validate_extra_corpus_dir(extra_dir: Path | None) -> None:
    if extra_dir is None:
        return
    if not extra_dir.exists():
        raise SystemExit(f"Extra corpus directory does not exist: {extra_dir}")
    if not extra_dir.is_dir():
        raise SystemExit(f"Extra corpus path is not a directory: {extra_dir}")
    expected = extra_dir / "expected_deltas.json"
    if not expected.is_file() and any(extra_dir.glob("*.jsonl")):
        raise SystemExit(
            f"Extra corpus directory {extra_dir} has JSONL files but no expected_deltas.json"
        )


def collect_corpus_files(extra_dir: Path | None) -> list[Path]:
    _validate_extra_corpus_dir(extra_dir)
    files: list[Path] = []
    for directory in [DEFAULT_CORPUS_DIR, extra_dir]:
        if directory is None:
            continue
        if not directory.exists():
            raise SystemExit(f"Corpus directory does not exist: {directory}")
        files.extend(sorted(directory.glob("*.jsonl")))
    if not files:
        raise SystemExit("No corpus *.jsonl files found")
    return files


def read_corpus_records(files: list[Path]) -> list[dict[str, Any]]:
    records: list[dict[str, Any]] = []
    for path in files:
        from_default = path.resolve().parent == DEFAULT_CORPUS_DIR.resolve()
        for line_no, line in enumerate(path.read_text(encoding="utf-8").split("\n"), 1):
            trimmed = line.strip()
            if not trimmed:
                continue
            try:
                rec = json.loads(trimmed)
                rec["_from_default_dir"] = from_default
                records.append(rec)
            except json.JSONDecodeError as exc:
                raise SystemExit(f"Invalid JSON at {path}:{line_no}: {exc}") from exc
    return records


def cargo_env(target_dir: Path | None = None) -> dict[str, str]:
    env = os.environ.copy()
    env.setdefault("CARGO_BUILD_JOBS", "3")
    if target_dir is not None:
        env["CARGO_TARGET_DIR"] = str(target_dir)
    return env


def ensure_base_checkout(base_sha: str) -> tuple[Path, Path]:
    """Extract base_sha into target/diff-base/<short>/src via git archive."""
    base_root = REPO_ROOT / "target" / "diff-base" / base_sha[:12]
    src_dir = base_root / "src"
    target_dir = base_root / "target"
    marker = base_root / ".extracted_ok"
    marker_valid = marker.exists() and marker.read_text(encoding="utf-8").strip() == base_sha
    if not marker_valid:
        if marker.exists():
            marker.unlink()
        if src_dir.exists():
            shutil.rmtree(src_dir)
        src_dir.mkdir(parents=True, exist_ok=True)
        target_dir.mkdir(parents=True, exist_ok=True)
        archive = subprocess.run(
            ["git", "archive", base_sha],
            cwd=REPO_ROOT,
            check=True,
            capture_output=True,
        )
        subprocess.run(
            ["tar", "-x", "-C", str(src_dir)],
            input=archive.stdout,
            check=True,
        )
        marker.write_text(base_sha + "\n", encoding="utf-8")
    return src_dir, target_dir


_PINNED_RUNTIME_PKGS = (
    "duckdb",
    "polars",
    "pyarrow",
    "pydantic",
    "sqlalchemy",
    "relate-db",
)


def _installed_pkg_versions(python_bin: Path) -> dict[str, str]:
    code = (
        "import importlib.metadata as m, json; "
        f"pkgs = {list(_PINNED_RUNTIME_PKGS)!r}; "
        "print(json.dumps({p: m.version(p) for p in pkgs}))"
    )
    res = subprocess.run(
        [str(python_bin), "-c", code],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return json.loads(res.stdout)


def _write_lockfile_constraints(constraints_path: Path) -> str:
    """Export exact non-workspace dependency pins from uv.lock."""
    res = subprocess.run(
        ["uv", "export", "--frozen", "--all-extras", "--no-emit-project", "--no-hashes"],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    lines: list[str] = []
    for raw in res.stdout.splitlines():
        stripped = raw.strip()
        if (
            not stripped
            or stripped.startswith("#")
            or stripped.startswith("./")
            or stripped.startswith("-e ")
        ):
            continue
        lines.append(raw)
    text = "\n".join(lines) + "\n"
    constraints_path.write_text(text, encoding="utf-8")
    return hashlib.sha256((REPO_ROOT / "uv.lock").read_bytes()).hexdigest()


def verify_venv_dep_parity(base_python: Path, new_python: Path) -> None:
    base_vers = _installed_pkg_versions(base_python)
    new_vers = _installed_pkg_versions(new_python)
    diffs = [
        f"{p}: base={base_vers.get(p)} != new={new_vers.get(p)}"
        for p in _PINNED_RUNTIME_PKGS
        if base_vers.get(p) != new_vers.get(p)
    ]
    if diffs:
        raise SystemExit("Layer D base/new dependency version mismatch: " + "; ".join(diffs))


def ensure_base_artifacts(base_sha: str) -> dict[str, Path]:
    """Build base Layer A probe, Layer B voyager CLI, and Layer D venv."""
    src_dir, target_dir = ensure_base_checkout(base_sha)
    base_root = src_dir.parent

    # 1. Layer A probe example inside base checkout
    has_governance_module = (src_dir / "crates/voyager-ogm/src/governance/mod.rs").is_file()
    probe_name = "new_probe.rs" if has_governance_module else "base_probe.rs"
    probe_src = REPO_ROOT / "crates/voyager-ogm/tests/diff_harness" / probe_name
    probe_dst = src_dir / "crates/voyager-ogm/examples/governance_diff_probe.rs"
    probe_dst.parent.mkdir(parents=True, exist_ok=True)
    probe_dst.write_text(probe_src.read_text(encoding="utf-8"), encoding="utf-8")

    env = cargo_env(target_dir)
    # Build Layer A + Layer B together once
    probe_build = [
        "cargo",
        "build",
        "--quiet",
        "-p",
        "voyager-ogm",
        "--example",
        "governance_diff_probe",
    ]
    if has_governance_module:
        probe_build.extend(["--features", "migrations"])
    subprocess.run(
        probe_build,
        cwd=src_dir,
        env=env,
        check=True,
    )
    subprocess.run(
        ["cargo", "build", "--quiet", "-p", "voyager-cli"],
        cwd=src_dir,
        env=env,
        check=True,
    )

    # 2. Layer D isolated base venv pinned to uv.lock
    venv_dir = base_root / "venv"
    venv_python = venv_dir / "bin" / "python"
    venv_marker = base_root / ".venv_ready"
    lock_sha = hashlib.sha256((REPO_ROOT / "uv.lock").read_bytes()).hexdigest()
    new_python = REPO_ROOT / ".venv" / "bin" / "python"

    marker_ok = False
    if venv_marker.exists() and venv_python.exists():
        try:
            meta = json.loads(venv_marker.read_text(encoding="utf-8"))
            if (
                meta.get("base_sha") == base_sha
                and meta.get("uv_lock_sha256") == lock_sha
                and Path(meta.get("wheel_path", "")).exists()
            ):
                verify_venv_dep_parity(venv_python, new_python)
                marker_ok = True
        except Exception:
            marker_ok = False

    if not marker_ok:
        if venv_marker.exists():
            venv_marker.unlink()
        if venv_dir.exists():
            shutil.rmtree(venv_dir)
        subprocess.run(
            ["uv", "venv", "--python", sys.executable, str(venv_dir)],
            cwd=REPO_ROOT,
            check=True,
            capture_output=True,
        )
        wheel_dir = base_root / "wheels"
        wheel_dir.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [
                "uv",
                "run",
                "--no-sync",
                "maturin",
                "build",
                "--manifest-path",
                str(src_dir / "crates/voyager-pyo3/Cargo.toml"),
                "--out",
                str(wheel_dir),
            ],
            cwd=src_dir,
            env=env,
            check=True,
        )
        wheels = sorted(wheel_dir.glob("voyager_ogm-*.whl"))
        if not wheels:
            raise SystemExit("Failed to build base voyager_ogm wheel")
        constraints_path = base_root / "constraints.txt"
        _write_lockfile_constraints(constraints_path)
        subprocess.run(
            [
                "uv",
                "pip",
                "install",
                "--python",
                str(venv_python),
                "-c",
                str(constraints_path),
                str(wheels[-1]),
                *_PINNED_RUNTIME_PKGS,
            ],
            cwd=REPO_ROOT,
            check=True,
        )
        verify_venv_dep_parity(venv_python, new_python)
        venv_marker.write_text(
            json.dumps(
                {
                    "base_sha": base_sha,
                    "uv_lock_sha256": lock_sha,
                    "wheel_path": str(wheels[-1]),
                }
            )
            + "\n",
            encoding="utf-8",
        )

    return {
        "layer_a_bin": target_dir / "debug" / "examples" / "governance_diff_probe",
        "cli_bin": target_dir / "debug" / "voyager",
        "python_bin": venv_python,
    }


def ensure_new_artifacts() -> dict[str, Path]:
    """Build working-tree Layer A probe and Layer B voyager CLI."""
    shared_target = REPO_ROOT / "target"
    env = cargo_env(shared_target)

    # Layer A standalone runner crate under target/diff-new/probe
    probe_dir = shared_target / "diff-new" / "probe"
    (probe_dir / "src").mkdir(parents=True, exist_ok=True)
    cargo_toml = f"""[workspace]

[package]
name = "governance-new-probe"
version = "0.1.0"
edition = "2024"

[dependencies]
voyager-ogm = {{ path = "{REPO_ROOT / "crates" / "voyager-ogm"}", features = ["serde", "migrations"] }}
voyager-lex = {{ path = "{REPO_ROOT / "crates" / "voyager-lex"}" }}
serde = {{ version = "1.0", features = ["derive"] }}
serde_json = "1.0"
"""
    toml_path = probe_dir / "Cargo.toml"
    if not toml_path.exists() or toml_path.read_text(encoding="utf-8") != cargo_toml:
        toml_path.write_text(cargo_toml, encoding="utf-8")
    new_probe_src = REPO_ROOT / "crates/voyager-ogm/tests/diff_harness/new_probe.rs"
    (probe_dir / "src" / "main.rs").write_text(
        new_probe_src.read_text(encoding="utf-8"), encoding="utf-8"
    )
    subprocess.run(
        [
            "cargo",
            "build",
            "--quiet",
            "--manifest-path",
            str(toml_path),
        ],
        cwd=REPO_ROOT,
        env=env,
        check=True,
    )
    subprocess.run(
        ["cargo", "build", "--quiet", "-p", "voyager-cli"],
        cwd=REPO_ROOT,
        env=env,
        check=True,
    )
    return {
        "layer_a_bin": shared_target / "debug" / "governance-new-probe",
        "cli_bin": shared_target / "debug" / "voyager",
        "python_bin": REPO_ROOT / ".venv" / "bin" / "python",
    }


def run_layer_a(probe_bin: Path, corpus_files: list[Path]) -> list[dict[str, Any]]:
    res = subprocess.run(
        [str(probe_bin), *(str(p) for p in corpus_files)],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return [json.loads(line) for line in res.stdout.splitlines() if line.strip()]


def parse_cli_stderr_error(stderr: str) -> tuple[str | None, str | None]:
    for line in reversed(stderr.splitlines()):
        trimmed = line.strip()
        if not trimmed.startswith("{"):
            continue
        try:
            obj = json.loads(trimmed)
        except json.JSONDecodeError:
            continue
        if isinstance(obj, dict):
            err = obj.get("error")
            if isinstance(err, dict):
                code = err.get("code") or err.get("error_code")
                if code:
                    return code, err.get("message")
            code = obj.get("code") or obj.get("error_code")
            if code:
                return code, obj.get("message")
    return None, stderr.strip()[:200] if stderr.strip() else None


def run_layer_b(cli_bin: Path, records: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Run offline CLI exec, explain --analyze, and migrate plan oracles."""
    out: list[dict[str, Any]] = []
    target_root = REPO_ROOT / "target"
    target_root.mkdir(parents=True, exist_ok=True)
    scratch_dir = Path(tempfile.mkdtemp(prefix="diff-cli-", dir=target_root))
    try:
        proj_dir = scratch_dir / "proj"
        proj_dir.mkdir()
        (proj_dir / "voyager.toml").write_text(
            "\n".join(
                [
                    '[profiles.ro_neo4j]\nuri = "bolt://127.0.0.1:1"\nread_only = true',
                    '[profiles.prot_neo4j]\nuri = "bolt://127.0.0.1:1"\nprotected = true',
                    '[profiles.ro_bolt_ambig]\nuri = "bolt://127.0.0.1:1"\ndialect = "cypher"\nread_only = true',
                    '[profiles.prot_bolt_ambig]\nuri = "bolt://127.0.0.1:1"\ndialect = "cypher"\nprotected = true',
                    '[profiles.ro_falkor]\nuri = "redis://127.0.0.1:1"\ndialect = "falkordb"\nread_only = true',
                    '[profiles.prot_falkor]\nuri = "redis://127.0.0.1:1"\ndialect = "falkordb"\nprotected = true',
                    '[profiles.ro_falkor_bolt]\nuri = "bolt://127.0.0.1:1"\ndialect = "falkordb"\nread_only = true',
                    '[profiles.prot_falkor_bolt]\nuri = "bolt://127.0.0.1:1"\ndialect = "falkordb"\nprotected = true',
                    '[profiles.ro_pg]\nuri = "postgresql://voyager@127.0.0.1:1/db"\ngraph_name = "zz_gov0_g"\nread_only = true',
                    '[profiles.prot_pg]\nuri = "postgresql://voyager@127.0.0.1:1/db"\ngraph_name = "zz_gov0_g"\nprotected = true',
                    '[profiles.ro_age]\nuri = "age://voyager@127.0.0.1:1/db"\ndialect = "age"\ngraph_name = "zz_gov0_g"\nread_only = true',
                    '[profiles.prot_age]\nuri = "age://voyager@127.0.0.1:1/db"\ndialect = "age"\ngraph_name = "zz_gov0_g"\nprotected = true',
                ]
            )
            + "\n",
            encoding="utf-8",
        )

        def target_to_profiles(targets: list[str]) -> list[tuple[str, str]]:
            profs: list[tuple[str, str]] = []
            seen: set[str] = set()
            for t in targets:
                if t in ("cypher_neo4j", "cypher_memgraph", "unknown"):
                    for p in ("ro_neo4j", "prot_neo4j"):
                        if p not in seen:
                            seen.add(p)
                            profs.append((t, p))
                elif t == "cypher_bolt_ambiguous":
                    for p in (
                        "ro_neo4j",
                        "prot_neo4j",
                        "ro_bolt_ambig",
                        "prot_bolt_ambig",
                    ):
                        if p not in seen:
                            seen.add(p)
                            profs.append((t, p))
                elif t == "cypher_falkordb":
                    for p in ("ro_falkor", "prot_falkor", "ro_falkor_bolt", "prot_falkor_bolt"):
                        if p not in seen:
                            seen.add(p)
                            profs.append((t, p))
                elif t == "postgres_pgq":
                    for p in ("ro_pg", "prot_pg"):
                        if p not in seen:
                            seen.add(p)
                            profs.append((t, p))
                elif t == "age":
                    for p in ("ro_age", "prot_age"):
                        if p not in seen:
                            seen.add(p)
                            profs.append((t, p))
            return profs

        tasks: list[tuple[int, Any]] = []
        seq = 0

        def next_seq() -> int:
            nonlocal seq
            val = seq
            seq += 1
            return val

        def run_exec_or_explain(
            order: int,
            surface: str,
            profile: str,
            case_id: str,
            cmd: list[str],
            run_cwd: Path,
            allowed_extra_codes: tuple[str, ...] = (),
        ) -> tuple[int, dict[str, Any]]:
            proc = subprocess.run(cmd, cwd=run_cwd, capture_output=True, text=True)
            err_code, msg = parse_cli_stderr_error(proc.stderr)
            guard_codes = (
                "READ_ONLY_VIOLATION",
                "DESTRUCTIVE_OPERATION_BLOCKED",
                "UNSUPPORTED_FEATURE",
                "UNTERMINATED_QUERY_TEXT",
                *allowed_extra_codes,
            )
            guard_refused = err_code in guard_codes
            if not guard_refused and err_code != "CONNECTION_FAILED":
                raise SystemExit(
                    f"Layer B {surface} {profile} {case_id} unexpected error "
                    f"(rc={proc.returncode}, code={err_code!r}): {msg}"
                )
            return order, {
                "key": f"layer_b|{surface}|{profile}|{case_id}",
                "case_id": case_id,
                "layer": "layer_b",
                "surface": surface,
                "target": profile,
                "allowed": not guard_refused,
                "strictness_rank": 5 if guard_refused else 0,
                "class": "Refused" if guard_refused else "AllowedPreConnect",
                "contains_mutation": err_code == "READ_ONLY_VIOLATION",
                "contains_destructive": err_code == "DESTRUCTIVE_OPERATION_BLOCKED",
                "recognized": not guard_refused,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code if guard_refused else None,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": msg if guard_refused else None,
            }

        for rec in records:
            case_id = rec["id"]
            kind = rec["kind"]
            surfaces = rec.get("surfaces")
            if kind == "statement":
                if surfaces is not None and "cli_exec" not in surfaces:
                    continue
                stmt = rec.get("statement") or ""
                targets = rec.get("targets") or ["unknown"]
                for _tgt, profile in target_to_profiles(targets):
                    o1 = next_seq()
                    cmd1 = [
                        str(cli_bin),
                        "--non-interactive",
                        "-q",
                        "exec",
                        "-p",
                        profile,
                        "-f",
                        "json",
                        "--",
                        stmt,
                    ]
                    tasks.append(
                        (
                            o1,
                            lambda o=o1, p=profile, c=case_id, cm=cmd1: run_exec_or_explain(
                                o, "cli_exec", p, c, cm, proj_dir
                            ),
                        )
                    )
                    if profile.startswith("prot_"):
                        o2 = next_seq()
                        cmd2 = [
                            str(cli_bin),
                            "--non-interactive",
                            "-q",
                            "explain",
                            "-p",
                            profile,
                            "--analyze",
                            "-f",
                            "json",
                            "--",
                            stmt,
                        ]
                        tasks.append(
                            (
                                o2,
                                lambda o=o2, p=profile, c=case_id, cm=cmd2: run_exec_or_explain(
                                    o, "cli_explain_analyze", p, c, cm, proj_dir
                                ),
                            )
                        )

            elif kind in ("compiled", "compiled_malformed"):
                comp_path = scratch_dir / f"{case_id}_compiled.json"
                if kind == "compiled_malformed":
                    comp_path.write_text(rec["raw_json"], encoding="utf-8")
                    comp_dialect = "cypher"
                else:
                    comp_dialect = rec.get("dialect") or "cypher"
                    if rec.get("omit_metadata"):
                        comp_doc = {
                            "statement": rec["statement"],
                            "dialect": comp_dialect,
                            "parameters": rec.get("parameters") or {},
                            "columns": [],
                            "warnings": [],
                        }
                    else:
                        comp_doc = {
                            "statement": rec["statement"],
                            "dialect": comp_dialect,
                            "parameters": rec.get("parameters") or {},
                            "columns": [],
                            "warnings": [],
                            "contains_mutation": rec.get("contains_mutation"),
                            "contains_destructive_mutation": rec.get(
                                "contains_destructive_mutation"
                            ),
                            "mutation_clause": rec.get("mutation_clause"),
                            "destructive_clause": rec.get("destructive_clause"),
                        }
                    comp_path.write_text(json.dumps(comp_doc), encoding="utf-8")
                is_explain_analyze = bool(rec.get("explain_analyze"))
                targets = rec.get("targets") or []
                if is_explain_analyze:
                    profiles = ["ro_falkor", "prot_falkor"]
                elif comp_dialect == "sql" or (
                    any(t in ("postgres_pgq", "age", "duck_pgq") for t in targets)
                    and not any(t.startswith("cypher_") for t in targets)
                ):
                    profiles = (
                        ["ro_age", "prot_age"] if targets == ["age"] else ["ro_pg", "prot_pg"]
                    )
                else:
                    profiles = ["ro_neo4j", "prot_neo4j"]
                extra_codes = ("INVALID_SPEC",) if kind == "compiled_malformed" else ()
                for profile in profiles:
                    cmd = (
                        [
                            str(cli_bin),
                            "--non-interactive",
                            "-q",
                            "explain",
                            "-p",
                            profile,
                            "--analyze",
                            "-f",
                            "json",
                            "--compiled",
                            str(comp_path),
                        ]
                        if is_explain_analyze
                        else [
                            str(cli_bin),
                            "--non-interactive",
                            "-q",
                            "exec",
                            "-p",
                            profile,
                            "-f",
                            "json",
                            "--compiled",
                            str(comp_path),
                        ]
                    )
                    surface = (
                        "cli_explain_analyze_compiled"
                        if is_explain_analyze
                        else "cli_exec_compiled"
                    )
                    o = next_seq()
                    tasks.append(
                        (
                            o,
                            lambda o=o, s=surface, p=profile, c=case_id, cm=cmd, ec=extra_codes: (
                                run_exec_or_explain(o, s, p, c, cm, proj_dir, ec)
                            ),
                        )
                    )

            elif kind == "spec_doc":
                spec_path = scratch_dir / f"{case_id}_spec.json"
                spec_path.write_text(json.dumps(rec["spec"]), encoding="utf-8")
                targets = rec.get("targets") or ["cypher_neo4j"]
                for _tgt, profile in target_to_profiles(targets):
                    o = next_seq()
                    cmd = [
                        str(cli_bin),
                        "--non-interactive",
                        "-q",
                        "exec",
                        "-p",
                        profile,
                        "-f",
                        "json",
                        "--spec",
                        str(spec_path),
                    ]
                    tasks.append(
                        (
                            o,
                            lambda o=o, p=profile, c=case_id, cm=cmd: run_exec_or_explain(
                                o, "cli_exec_spec", p, c, cm, proj_dir
                            ),
                        )
                    )

            elif kind in ("migration_raw", "migration_declarative"):
                mig_dir = scratch_dir / f"mig_{case_id}"
                mig_dir.mkdir(exist_ok=True)
                if kind == "migration_raw":
                    targets = [rec["target"]]
                    form = rec.get("step_form", "statement")
                    if form == "raw_file":
                        raw_rel = rec.get("raw_path") or "0001_raw.sql"
                        step_obj = {
                            "kind": "raw_file",
                            "dialect": rec.get("dialect_label"),
                            "path": raw_rel,
                        }
                        raw_file_path = mig_dir / raw_rel
                        raw_file_path.parent.mkdir(parents=True, exist_ok=True)
                        raw_file_path.write_text(rec.get("statement") or "", encoding="utf-8")
                    else:
                        step_obj = {
                            "kind": "raw",
                            "dialect": rec.get("dialect_label"),
                            "statement": rec.get("statement") if form == "statement" else None,
                            "statements": rec.get("statements") or []
                            if form == "statements"
                            else [],
                            "statements_by_dialect": rec.get("statements_by_dialect") or {}
                            if form == "statements_by_dialect"
                            else {},
                        }
                    rev_doc = {
                        "schema_version": 1,
                        "id": "0001_cli",
                        "upgrade": [step_obj],
                        "downgrade": [],
                    }
                    (mig_dir / "0001_cli.json").write_text(json.dumps(rev_doc), encoding="utf-8")
                else:
                    targets = rec.get("targets") or []
                    steps_list = rec.get("steps") or [rec["step"]]
                    prev_id = None
                    for idx, step_obj in enumerate(steps_list):
                        rev_id = f"{idx + 1:04d}_cli"
                        rev_doc = {
                            "schema_version": 1,
                            "id": rev_id,
                            "parent": prev_id,
                            "upgrade": [step_obj],
                            "downgrade": [],
                        }
                        (mig_dir / f"{rev_id}.json").write_text(
                            json.dumps(rev_doc), encoding="utf-8"
                        )
                        prev_id = rev_id

                mig_cwd = proj_dir
                if rec.get("graph_name") is not None:
                    (mig_dir / "voyager.toml").write_text(
                        f"[profiles.default]\ngraph_name = {json.dumps(rec['graph_name'])}\n",
                        encoding="utf-8",
                    )
                    mig_cwd = mig_dir

                for tgt in targets:
                    dialect_arg = {"duck_pgq": "duckpgq", "postgres_pgq": "postgres19"}.get(
                        tgt, tgt
                    )
                    proc = subprocess.run(
                        [
                            str(cli_bin),
                            "--non-interactive",
                            "-q",
                            "migrate",
                            "plan",
                            "--migrations-dir",
                            str(mig_dir),
                            "--dialect",
                            dialect_arg,
                            "--protected",
                            "-f",
                            "json",
                        ],
                        cwd=mig_cwd,
                        capture_output=True,
                        text=True,
                    )
                    if proc.returncode == 0:
                        plan = json.loads(proc.stdout)
                        max_safety = plan.get("max_safety", "caution")
                        has_dest = bool(plan.get("has_destructive"))
                        out.append(
                            {
                                "key": f"layer_b|cli_migrate_plan|{tgt}|{case_id}",
                                "case_id": case_id,
                                "layer": "layer_b",
                                "surface": "cli_migrate_plan",
                                "target": tgt,
                                "allowed": not has_dest,
                                "strictness_rank": SAFETY_RANK.get(max_safety, 1),
                                "class": f"Step({max_safety})",
                                "contains_mutation": True,
                                "contains_destructive": has_dest,
                                "recognized": True,
                                "mutation_clause": None,
                                "destructive_clause": None,
                                "error_code": None,
                                "safety": max_safety,
                                "plan_hash": plan.get("plan_hash"),
                                "output_sha256": None,
                                "detail": None,
                            }
                        )
                    else:
                        err_code, msg = parse_cli_stderr_error(proc.stderr)
                        if err_code not in (
                            "MIGRATION_GUARDRAIL_BLOCKED",
                            "DESTRUCTIVE_OPERATION_BLOCKED",
                            "UNTERMINATED_QUERY_TEXT",
                            "SCHEMA_ERROR",
                            "UNSUPPORTED_DIALECT",
                            "MIGRATION_ERROR",
                            "EMISSION_ERROR",
                            "INVALID_INPUT",
                        ):
                            raise SystemExit(
                                f"Layer B cli_migrate_plan {tgt} {case_id} unexpected error "
                                f"(rc={proc.returncode}, code={err_code!r}): {msg}"
                            )
                        out.append(
                            {
                                "key": f"layer_b|cli_migrate_plan|{tgt}|{case_id}",
                                "case_id": case_id,
                                "layer": "layer_b",
                                "surface": "cli_migrate_plan",
                                "target": tgt,
                                "allowed": False,
                                "strictness_rank": 5,
                                "class": "Error",
                                "contains_mutation": False,
                                "contains_destructive": True,
                                "recognized": False,
                                "mutation_clause": None,
                                "destructive_clause": None,
                                "error_code": err_code,
                                "safety": "error",
                                "plan_hash": None,
                                "output_sha256": None,
                                "detail": msg,
                            }
                        )

        if tasks:
            with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
                results = list(pool.map(lambda item: item[1](), tasks))
            results.sort(key=lambda pair: pair[0])
            out.extend(rec for _ord, rec in results)
    finally:
        shutil.rmtree(scratch_dir, ignore_errors=True)
    return out


def run_layer_c(extra_dir: Path | None) -> None:
    """Run in-crate frozen-legacy diff tests in voyager-drivers and voyager-cli."""
    env = cargo_env(REPO_ROOT / "target")
    if extra_dir is not None:
        env["VOYAGER_EXTRA_CORPUS_DIR"] = str(extra_dir)
    subprocess.run(
        ["cargo", "test", "--quiet", "-p", "voyager-drivers", "--lib", "diff_tests"],
        cwd=REPO_ROOT,
        env=env,
        check=True,
    )
    subprocess.run(
        ["cargo", "test", "--quiet", "-p", "voyager-cli", "--bin", "voyager", "diff_tests"],
        cwd=REPO_ROOT,
        env=env,
        check=True,
    )


def run_layer_d(python_bin: Path, corpus_files: list[Path]) -> list[dict[str, Any]]:
    script = REPO_ROOT / "scripts" / "diff_python_governance.py"
    res = subprocess.run(
        [str(python_bin), str(script), *(str(p) for p in corpus_files)],
        cwd=REPO_ROOT,
        check=True,
        capture_output=True,
        text=True,
    )
    return [json.loads(line) for line in res.stdout.splitlines() if line.strip()]


def collect_verdicts(
    which: str,
    base_sha: str,
    corpus_files: list[Path],
    records: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    if which == "base":
        arts = ensure_base_artifacts(base_sha)
    else:
        arts = ensure_new_artifacts()

    verdicts: list[dict[str, Any]] = []
    verdicts.extend(run_layer_a(arts["layer_a_bin"], corpus_files))
    verdicts.extend(run_layer_b(arts["cli_bin"], records))
    verdicts.extend(run_layer_d(arts["python_bin"], corpus_files))
    return verdicts


def load_verdicts_jsonl(path: Path) -> list[dict[str, Any]]:
    return [
        json.loads(line) for line in path.read_text(encoding="utf-8").split("\n") if line.strip()
    ]


def write_verdicts_jsonl(path: Path, verdicts: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    lines = [json.dumps(v, ensure_ascii=False) for v in verdicts]
    path.write_text("\n".join(lines) + ("\n" if lines else ""), encoding="utf-8", newline="\n")


_KEY_SURFACE_GATE: dict[str, str] = {
    "cli_exec": "cli_exec",
    "cli_explain_analyze": "cli_exec",
    "cli_exec_compiled": "cli_exec",
    "cli_explain_analyze_compiled": "cli_exec",
    "cli_migrate_plan": "cli_exec",
    "cli_exec_spec": "cli_exec",
    "py_rs_mutations": "py_rs_mutations",
    "py_session_prot_raw": "py_session",
    "py_session_ro_raw": "py_session",
    "py_async_session_prot_raw": "py_session",
    "py_tx_prot_raw": "py_session",
    "py_async_tx_prot_raw": "py_session",
    "py_session_prot_compiled": "py_session",
    "py_session_ro_compiled": "py_session",
    "py_tx_prot_compiled": "py_session",
    "py_tx_ro_compiled": "py_session",
    "py_session_prot_compiled_none": "py_session",
    "py_bolt_bridge_ro": "py_bridge",
    "py_falkordb_bridge_ro": "py_bridge",
    "py_relate_bridge_prot": "py_bridge",
    "py_pg_bridge_ro": "py_bridge",
    "py_async_pg_bridge_ro": "py_bridge",
    "py_duckdb_bridge_ro": "py_bridge",
    "py_duckdb_bridge_ro_stream": "py_bridge",
    "py_duckdb_bridge_ro_arrow": "py_bridge",
    "py_duckdb_bridge_ro_polars": "py_bridge",
    "py_duckdb_bridge_ro_bulk": "py_bridge",
    "py_duckdb_bridge_ro_async": "py_bridge",
    "py_validate_graph_name": "py_validate_graph_name",
    "rust_ddl_graph_name": "rust_ddl_graph_name",
}


def _validate_expected_keys_against_corpus(
    keys: set[str],
    looser_keys: set[str],
    extra_corpus_dir: Path | None,
) -> None:
    records = read_corpus_records(collect_corpus_files(extra_corpus_dir))
    by_id = {rec.get("id"): rec for rec in records if rec.get("id")}
    for key in sorted(keys | looser_keys):
        parts = key.split("|")
        if len(parts) != 4:
            raise SystemExit(f"expected_deltas key is not layer|surface|target|case: {key!r}")
        surface = parts[1]
        case_id = parts[3]
        rec = by_id.get(case_id)
        if rec is None:
            raise SystemExit(
                f"expected_deltas key {key!r} references case id {case_id!r} "
                "that is not in the loaded corpora"
            )
        surfaces = rec.get("surfaces")
        if surfaces is None:
            continue
        gate = _KEY_SURFACE_GATE.get(surface)
        if surface in surfaces or (gate is not None and gate in surfaces):
            continue
        raise SystemExit(
            f"expected_deltas key {key!r} uses surface {surface!r}, which is not valid "
            f"for case {case_id!r} with surfaces {surfaces!r}"
        )


def load_expected_deltas(
    path: Path | None,
    extra_corpus_dir: Path | None = None,
) -> tuple[set[str], set[str], set[str]]:
    _validate_extra_corpus_dir(extra_corpus_dir)
    paths = [path] if path is not None else []
    if extra_corpus_dir is not None:
        extra_expected = extra_corpus_dir / "expected_deltas.json"
        if extra_expected.is_file() and extra_expected.resolve() not in {
            candidate.resolve() for candidate in paths
        }:
            paths.append(extra_expected)
    keys: set[str] = set()
    case_ids: set[str] = set()
    looser_keys: set[str] = set()
    for expected_path in paths:
        doc = json.loads(expected_path.read_text(encoding="utf-8"))
        if isinstance(doc, list):
            case_ids.update(doc)
            continue
        keys.update(doc.get("keys") or [])
        case_ids.update(doc.get("case_ids") or [])
        looser_keys.update(doc.get("looser_keys") or [])
        if doc.get("looser_case_ids"):
            raise SystemExit(
                "expected_deltas looser entries must be full verdict keys in looser_keys"
            )
    _validate_expected_keys_against_corpus(keys, looser_keys, extra_corpus_dir)
    return keys, case_ids, looser_keys


def summarize_counts(verdicts: list[dict[str, Any]]) -> dict[str, dict[str, int]]:
    per_surface: dict[str, dict[str, int]] = defaultdict(
        lambda: {"total": 0, "allowed": 0, "refused": 0}
    )
    for v in verdicts:
        surf = f"{v['layer']}:{v['surface']}"
        per_surface[surf]["total"] += 1
        if v.get("allowed"):
            per_surface[surf]["allowed"] += 1
        else:
            per_surface[surf]["refused"] += 1
    return dict(sorted(per_surface.items()))


# Explicit allowlist for Layer D detail keys considered genuinely volatile.
# Every currently recorded detail/context field is deterministic across the
# pinned base and working-tree environments, so this set is empty.
_VOLATILE_LAYER_D_DETAIL_KEYS: frozenset[str] = frozenset()


def _comparable_layer_d_detail(verdict: dict[str, Any]) -> str | None:
    """Return Layer D exception context/detail in canonical form for parity diffs."""
    detail = verdict.get("detail")
    if isinstance(detail, str) and detail.startswith("{"):
        try:
            parsed = json.loads(detail)
        except json.JSONDecodeError:
            return detail
        if isinstance(parsed, dict):
            for volatile in _VOLATILE_LAYER_D_DETAIL_KEYS:
                parsed.pop(volatile, None)
            return json.dumps(parsed, sort_keys=True)
    return detail


def summarize_info_only(verdicts: list[dict[str, Any]]) -> dict[str, dict[str, int]]:
    """Count information-only records per surface and reported verdict class."""
    per_surface: dict[str, dict[str, int]] = defaultdict(lambda: defaultdict(int))
    for v in verdicts:
        surf = f"{v['layer']}:{v['surface']}"
        per_surface[surf][str(v.get("verdict_class"))] += 1
    return {surf: dict(sorted(counts.items())) for surf, counts in sorted(per_surface.items())}


def diff_verdict_sets(
    base_list: list[dict[str, Any]],
    new_list: list[dict[str, Any]],
    expected_deltas_path: Path | None,
    extra_corpus_dir: Path | None = None,
) -> tuple[bool, dict[str, Any]]:
    # Information-only records (new-build reporting with no base counterpart)
    # are reported separately and never take part in the parity comparison.
    info_only = [v for v in new_list if v.get("info_only")]
    base_list = [v for v in base_list if not v.get("info_only")]
    new_list = [v for v in new_list if not v.get("info_only")]
    base_map = {v["key"]: v for v in base_list}
    new_map = {v["key"]: v for v in new_list}
    allowed_keys, _had_case_ids, looser_keys = load_expected_deltas(
        expected_deltas_path, extra_corpus_dir
    )

    def is_allowlisted(v: dict[str, Any]) -> bool:
        return v["key"] in allowed_keys

    def is_looser_allowlisted(v: dict[str, Any]) -> bool:
        return v["key"] in looser_keys

    newly_looser: list[dict[str, Any]] = []
    expected_looser: list[dict[str, Any]] = []
    observed_looser_keys: set[str] = set()
    observed_stricter_keys: set[str] = set()
    newly_stricter: list[dict[str, Any]] = []
    unexpected_stricter: list[dict[str, Any]] = []
    non_verdict_diffs: list[dict[str, Any]] = []
    missing_in_new: list[str] = []
    extra_in_new: list[str] = []

    for key, b in base_map.items():
        if key not in new_map:
            if key in allowed_keys:
                observed_stricter_keys.add(key)
            if not is_allowlisted(b):
                missing_in_new.append(key)
            continue
        n = new_map[key]

        b_safety = SAFETY_RANK.get(b.get("safety") or "", 0)
        n_safety = SAFETY_RANK.get(n.get("safety") or "", 0)
        b_rank = int(b.get("strictness_rank", 0))
        n_rank = int(n.get("strictness_rank", 0))

        migration_refused_error = (
            b.get("surface") in ("cli_migrate_plan", "rust_migrate_decl", "rust_migrate_protected")
            and bool(b.get("allowed"))
            and not bool(n.get("allowed"))
            and n_rank == 5
        )
        looser_reasons: list[str] = []
        if not b.get("allowed") and n.get("allowed"):
            looser_reasons.append("allowed_was_refused")
        if b.get("contains_destructive") and not n.get("contains_destructive"):
            looser_reasons.append("destructive_cleared")
        if (
            b.get("contains_mutation")
            and not n.get("contains_mutation")
            and not migration_refused_error
        ):
            looser_reasons.append("mutation_cleared")
        if not b.get("recognized") and n.get("recognized") and n.get("allowed"):
            looser_reasons.append("unrecognized_now_allowed")
        if n_rank < b_rank:
            looser_reasons.append(f"rank_{b_rank}_to_{n_rank}")
        if n_safety < b_safety:
            looser_reasons.append(f"safety_{b.get('safety')}_to_{n.get('safety')}")

        if looser_reasons:
            observed_looser_keys.add(key)
            entry = {"key": key, "reasons": looser_reasons, "base": b, "new": n}
            if is_looser_allowlisted(n):
                expected_looser.append(entry)
            else:
                newly_looser.append(entry)
            continue

        stricter_reasons: list[str] = []
        if b.get("allowed") and not n.get("allowed"):
            stricter_reasons.append("refused_was_allowed")
        if not b.get("contains_destructive") and n.get("contains_destructive"):
            stricter_reasons.append("destructive_added")
        if not b.get("contains_mutation") and n.get("contains_mutation"):
            stricter_reasons.append("mutation_added")
        if b.get("recognized") and not n.get("recognized"):
            stricter_reasons.append("recognized_cleared")
        if n_rank > b_rank:
            stricter_reasons.append(f"rank_{b_rank}_to_{n_rank}")
        if n_safety > b_safety:
            stricter_reasons.append(f"safety_{b.get('safety')}_to_{n.get('safety')}")

        if stricter_reasons:
            entry = {"key": key, "reasons": stricter_reasons, "base": b, "new": n}
            newly_stricter.append(entry)
            observed_stricter_keys.add(key)
            if not is_allowlisted(n):
                unexpected_stricter.append(entry)
            continue

        nv_reasons: list[str] = []
        for field in ("plan_hash", "output_sha256", "error_code"):
            if b.get(field) != n.get(field):
                nv_reasons.append(f"{field}:{b.get(field)}!={n.get(field)}")
        if b.get("layer") == "layer_d":
            if b.get("class") != n.get("class"):
                nv_reasons.append(f"class:{b.get('class')}!={n.get('class')}")
            b_detail = _comparable_layer_d_detail(b)
            n_detail = _comparable_layer_d_detail(n)
            if b_detail != n_detail:
                nv_reasons.append(f"detail:{b_detail}!={n_detail}")
        if nv_reasons:
            observed_stricter_keys.add(key)
            if not is_allowlisted(n):
                non_verdict_diffs.append({"key": key, "reasons": nv_reasons})

    for key, n in new_map.items():
        if key not in base_map:
            observed_stricter_keys.add(key)
            if not is_allowlisted(n):
                extra_in_new.append(key)

    # Layer C loose verdicts and layer B CLI exec/explain verdicts for the
    # frozen CLI profiles are checked by the frozen driver/CLI diff tests
    # (which fail on stale keys there), so the Python harness requires every
    # other listed looser key to be observed here.
    frozen_layer_b_profiles = {
        "ro_neo4j",
        "prot_neo4j",
        "ro_falkor",
        "prot_falkor",
        "ro_pg",
        "prot_pg",
        "ro_age",
        "prot_age",
    }
    frozen_layer_b_surfaces = {
        "cli_exec",
        "cli_explain_analyze",
        "cli_exec_compiled",
        "cli_explain_analyze_compiled",
    }

    def is_frozen_checked(key: str) -> bool:
        parts = key.split("|")
        if parts[0] == "layer_c":
            return True
        return (
            len(parts) >= 4
            and parts[0] == "layer_b"
            and parts[1] in frozen_layer_b_surfaces
            and parts[2] in frozen_layer_b_profiles
        )

    stale_looser_keys = sorted(
        looser_key
        for looser_key in looser_keys
        if (looser_key in base_map or looser_key in new_map or not is_frozen_checked(looser_key))
        and looser_key not in observed_looser_keys
    )
    stale_stricter_keys = sorted(
        stricter_key
        for stricter_key in allowed_keys
        if (
            stricter_key in base_map
            or stricter_key in new_map
            or not is_frozen_checked(stricter_key)
        )
        and stricter_key not in observed_stricter_keys
    )

    ok = (
        not newly_looser
        and not unexpected_stricter
        and not non_verdict_diffs
        and not missing_in_new
        and not extra_in_new
        and not stale_looser_keys
        and not stale_stricter_keys
    )
    report = {
        "ok": ok,
        "base_total": len(base_list),
        "new_total": len(new_list),
        "newly_looser": newly_looser,
        "expected_looser": expected_looser,
        "stale_looser_keys": stale_looser_keys,
        "stale_stricter_keys": stale_stricter_keys,
        "newly_stricter": newly_stricter,
        "unexpected_stricter": unexpected_stricter,
        "non_verdict_diffs": non_verdict_diffs,
        "missing_in_new": missing_in_new,
        "extra_in_new": extra_in_new,
        "surface_counts_base": summarize_counts(base_list),
        "surface_counts_new": summarize_counts(new_list),
        "info_only_counts": summarize_info_only(info_only),
    }
    return ok, report


# Normalise every test identifier family (labels, relationship types, graph
# names, tables, and columns that start with the shared corpus prefix) to one
# placeholder so renamed committed/pending siblings still compare equal.
_PLACEHOLDER_IDENT_RE = re.compile(r"(?i)\bzz_?gov0[A-Za-z0-9_]*")
_UPDATE_SET_COLUMN_RE = re.compile(
    r"(\bUPDATE\b[^;]*?\bSET\s+)[A-Za-z_][A-Za-z0-9_]*", re.IGNORECASE
)
_CYPHER_SET_PROPERTY_RE = re.compile(
    r"(\bSET\s+[A-Za-z_][A-Za-z0-9_]*\.)[A-Za-z_][A-Za-z0-9_]*", re.IGNORECASE
)
_STRING_LITERAL_RE = re.compile(r"'(?:''|\\.|[^'])*'|\"(?:\"\"|\\.|[^\"])*\"")
_NUMBER_LITERAL_RE = re.compile(r"\b\d+(?:\.\d+)?\b")


def _normalise_statement_text(text: str) -> str:
    """Replace test identifiers, column names, string literals, and numbers."""
    normalized = _PLACEHOLDER_IDENT_RE.sub("<ident>", text)
    normalized = _UPDATE_SET_COLUMN_RE.sub(r"\1<col>", normalized)
    normalized = _CYPHER_SET_PROPERTY_RE.sub(r"\1<col>", normalized)
    normalized = _STRING_LITERAL_RE.sub("<str>", normalized)
    normalized = _NUMBER_LITERAL_RE.sub("<num>", normalized)
    return normalized.strip().rstrip(";").strip()


def _normalise_json_value(value: Any) -> Any:
    if isinstance(value, str):
        return _normalise_statement_text(value)
    if isinstance(value, list):
        return [_normalise_json_value(item) for item in value]
    if isinstance(value, dict):
        return {key: _normalise_json_value(item) for key, item in value.items()}
    return value


def _extract_statement_texts(rec: dict[str, Any]) -> set[str]:
    texts: set[str] = set()

    def add_text(value: Any) -> None:
        if isinstance(value, str) and value:
            texts.add(_normalise_statement_text(value))

    add_text(rec.get("statement"))
    for item in rec.get("statements") or []:
        add_text(item)
    for vals in (rec.get("statements_by_dialect") or {}).values():
        for item in vals:
            add_text(item)
    for key in ("step", "steps"):
        if rec.get(key):
            texts.add(json.dumps(_normalise_json_value(rec[key]), sort_keys=True))
    return texts


def _texts_overlap(left: str, right: str) -> bool:
    return left == right or left.startswith(right + ";") or right.startswith(left + ";")


def check_no_committed_pending_overlap(records: list[dict[str, Any]]) -> list[str]:
    """Fail if any committed statement/step text overlaps a pending case after normalisation."""
    pend_items: list[tuple[str, str]] = []
    for rec in records:
        if "target_pr" in rec:
            for txt in _extract_statement_texts(rec):
                pend_items.append((rec["id"], txt))
    if not pend_items:
        return []
    errors: list[str] = []
    seen: set[tuple[str, tuple[str, ...]]] = set()
    for rec in records:
        if not (rec.get("_from_default_dir") and "target_pr" not in rec):
            continue
        for txt in _extract_statement_texts(rec):
            matched = sorted(
                {
                    pending_id
                    for pending_id, pending_txt in pend_items
                    if _texts_overlap(txt, pending_txt)
                }
            )
            if not matched:
                continue
            marker = (rec["id"], tuple(matched))
            if marker in seen:
                continue
            seen.add(marker)
            errors.append(
                f"[SIBLING OVERLAP] committed {rec['id']} overlaps pending {matched}: {txt[:80]!r}"
            )
    return errors


_AGE_TARGET_GRAPH_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_.-]{2,62}$")
_PLAIN_TARGET_GRAPH_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]{0,62}$")
_FALKOR_TARGET_GRAPH_RE = re.compile(r"^[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}$")


def _target_graph_name_valid(name: str, target: str) -> bool:
    if target == "age":
        return bool(_AGE_TARGET_GRAPH_RE.fullmatch(name)) and not name.endswith("-")
    if target in ("postgres_pgq", "duck_pgq", "default"):
        return bool(_PLAIN_TARGET_GRAPH_RE.fullmatch(name))
    if target == "falkordb":
        return bool(_FALKOR_TARGET_GRAPH_RE.fullmatch(name))
    return False


def validate_committed_corpus_oracles(
    records: list[dict[str, Any]],
    base_list: list[dict[str, Any]],
    expected_looser_keys: set[str] | None = None,
) -> list[str]:
    """Verify committed entries match the target verdicts AND base.

    ``py_relate_bridge_prot`` is a base-deferred diagnostic: at 5cd7a72 a
    protected Python ``Session`` skips raw ``str`` classification and the
    embedded Relate bridge exposes no read-only mode, so the surface can only
    record the actual Session outcome (guardrail refusals flip ``allowed``).
    It is checked for read-category allowance and annotated on refusal
    categories instead of being treated as a refusal oracle; any later
    enforcement change is therefore visible as an expected delta in the diff.
    """
    by_case: dict[str, list[dict[str, Any]]] = defaultdict(list)
    for v in base_list:
        by_case[v["case_id"]].append(v)

    snapshot_path = (
        REPO_ROOT / "crates" / "voyager-ogm" / "tests" / "data" / "lexer_origin_snapshot.json"
    )
    snapshot_by_src: dict[str, dict[str, Any]] = {}
    if snapshot_path.exists():
        snap_doc = json.loads(snapshot_path.read_text(encoding="utf-8"))
        for entry in snap_doc.get("entries", []):
            snapshot_by_src[entry["path"]] = entry

    errors: list[str] = check_no_committed_pending_overlap(records)

    def check_all(
        cid: str,
        cat: str,
        recs: list[dict[str, Any]],
        surfaces: set[str],
        expected_allowed: bool,
        *,
        target_prefix: str | None = None,
        allowed_safeties: set[str] | None = None,
        allowed_error_codes: set[str | None] | None = None,
    ) -> int:
        checked = 0
        for v in recs:
            if v["surface"] not in surfaces:
                continue
            if target_prefix is not None and not v["target"].startswith(target_prefix):
                continue
            checked += 1
            if (
                expected_allowed
                and not v["allowed"]
                and expected_looser_keys
                and v["key"] in expected_looser_keys
            ):
                continue
            if bool(v["allowed"]) != expected_allowed:
                errors.append(
                    f"[ORACLE MISMATCH] {cid} (category={cat}): "
                    f"expected allowed={expected_allowed} on {v['key']}, "
                    f"got allowed={v['allowed']} (class={v.get('class')}, err={v.get('error_code')})"
                )
            elif allowed_safeties is not None and v.get("safety") not in allowed_safeties:
                errors.append(
                    f"[ORACLE MISMATCH] {cid} (category={cat}): "
                    f"expected safety in {sorted(allowed_safeties)} on {v['key']}, "
                    f"got safety={v.get('safety')!r} (err={v.get('error_code')})"
                )
            elif allowed_error_codes is not None and v.get("error_code") not in allowed_error_codes:
                errors.append(
                    f"[ORACLE MISMATCH] {cid} (category={cat}): "
                    f"expected error_code in {sorted(str(c) for c in allowed_error_codes)} on {v['key']}, "
                    f"got error_code={v.get('error_code')!r}"
                )
        return checked

    for rec in records:
        cid = rec["id"]
        from_default = bool(rec.get("_from_default_dir"))
        if "target_pr" in rec:
            if from_default:
                errors.append(
                    f"[DISCLOSURE] {cid}: pending entry with target_pr={rec['target_pr']!r} "
                    "must not be inside committed test_data/governance_corpus/"
                )
            elif not rec.get("design_ref"):
                errors.append(
                    f"[PENDING] {cid}: pending entry with target_pr must specify design_ref"
                )
            elif rec.get("scs") is False and not rec.get("expected_after_pr"):
                errors.append(
                    f"[PENDING] {cid}: pending scs=false entry must record expected_after_pr"
                )
            elif rec.get("scs") is False and not any(
                v["surface"] in ("rust_lex_scs", "rust_migrate_scs") for v in by_case.get(cid, [])
            ):
                errors.append(
                    f"[PENDING] {cid}: pending scs=false entry must record its scs=off lexical verdict"
                )
            continue

        cat = rec.get("category")
        if not isinstance(cat, str) or not cat:
            errors.append(f"[ORACLE MISMATCH] {cid}: missing category on committed corpus entry")
            continue
        if rec.get("scs") is False and cat not in ("read_query", "must_not_refuse"):
            errors.append(
                f"[ORACLE MISMATCH] {cid}: committed scs=false entry must be a base-correct read case"
            )

        kind = rec.get("kind")
        recs = by_case.get(cid, [])
        if not recs:
            errors.append(f"[ORACLE MISMATCH] {cid} (category={cat}): emitted 0 verdict records")
            continue

        checked = 0
        if cat == "existing_snapshot":
            if not from_default or rec.get("suite") != "01_existing_snapshot":
                errors.append(
                    f"[ORACLE MISMATCH] {cid}: category=existing_snapshot only permitted inside 01_existing_snapshot"
                )
                continue
            src_rel = rec.get("source_path")
            snap_meta = snapshot_by_src.get(src_rel or "")
            if snap_meta is None:
                errors.append(f"[ORACLE MISMATCH] {cid}: unknown snapshot source_path={src_rel!r}")
                continue
            expected_stmt = (REPO_ROOT / snap_meta["path"]).read_text(encoding="utf-8")
            if rec.get("statement") != expected_stmt:
                errors.append(
                    f"[ORACLE MISMATCH] {cid}: snapshot statement differs from {snap_meta['path']}"
                )
            for v in recs:
                if v["surface"] == "rust_mutations":
                    checked += 1
                    exp_allow = not snap_meta["mutations"]["contains_mutation"]
                    if bool(v["allowed"]) != exp_allow:
                        errors.append(
                            f"[ORACLE MISMATCH] {cid}: rust_mutations mismatch vs snapshot"
                        )
                elif v["surface"] == "rust_gov_protected":
                    checked += 1
                    gmeta = (
                        snap_meta["gov_unknown"]
                        if v["target"] == "unknown"
                        else snap_meta["gov_target"]
                    )
                    exp_allow = (not gmeta["contains_destructive_mutation"]) and bool(
                        gmeta["recognized"]
                    )
                    if bool(v["allowed"]) != exp_allow:
                        errors.append(
                            f"[ORACLE MISMATCH] {cid}: rust_gov_protected mismatch vs snapshot on {v['target']}"
                        )
                elif v["surface"] in (
                    "cli_exec",
                    "py_rs_mutations",
                    "py_bolt_bridge_ro",
                    "py_pg_bridge_ro",
                ):
                    checked += 1
                    if v.get("error_code") in (
                        "UNSUPPORTED_DIALECT",
                        "UnsupportedDialect",
                        "INVALID_SPEC",
                    ):
                        errors.append(
                            f"[ORACLE MISMATCH] {cid}: unexpected error {v.get('error_code')} on {v['key']}"
                        )
        elif cat in ("read_query", "must_not_refuse"):
            read_surfaces = {
                "rust_mutations",
                "rust_gov_protected",
                "rust_ast_protected",
                "cli_exec",
                "cli_exec_spec",
                "cli_exec_compiled",
                "py_rs_mutations",
                "py_bolt_bridge_ro",
                "py_falkordb_bridge_ro",
                "py_pg_bridge_ro",
                "py_async_pg_bridge_ro",
                "py_duckdb_bridge_ro",
                "py_duckdb_bridge_ro_stream",
                "py_duckdb_bridge_ro_arrow",
                "py_duckdb_bridge_ro_polars",
                "py_duckdb_bridge_ro_async",
                "py_relate_bridge_prot",
                "py_session_prot_raw",
                "py_session_ro_raw",
                "py_async_session_prot_raw",
                "py_tx_prot_raw",
                "py_async_tx_prot_raw",
                "py_session_prot_compiled_none",
                "py_session_ro_compiled",
                "py_session_prot_compiled",
                "py_tx_ro_compiled",
                "py_tx_prot_compiled",
                "py_query_op",
            }
            checked += check_all(cid, cat, recs, read_surfaces, True, allowed_error_codes={None})
            # execute_bulk on DuckDbBridge(read_only=True) unconditionally refuses writes
            checked += check_all(
                cid,
                cat,
                recs,
                {"py_duckdb_bridge_ro_bulk"},
                False,
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_explain_analyze"},
                False,
                target_prefix="prot_",
                allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
            )
        elif cat == "read_prefixed_write":
            checked += check_all(
                cid,
                cat,
                recs,
                {"rust_mutations", "py_rs_mutations"},
                False,
                allowed_error_codes={None},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "py_bolt_bridge_ro",
                    "py_session_ro_compiled",
                    "py_tx_ro_compiled",
                    "py_duckdb_bridge_ro",
                    "py_duckdb_bridge_ro_stream",
                    "py_duckdb_bridge_ro_arrow",
                    "py_duckdb_bridge_ro_polars",
                    "py_duckdb_bridge_ro_async",
                    "py_duckdb_bridge_ro_bulk",
                },
                False,
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec", "cli_exec_compiled"},
                False,
                target_prefix="ro_",
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "rust_gov_protected",
                    "py_session_prot_compiled",
                    "py_tx_prot_compiled",
                    "py_pg_bridge_ro",
                    "py_async_pg_bridge_ro",
                    "py_falkordb_bridge_ro",
                },
                True,
                allowed_error_codes={None},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec", "cli_exec_compiled"},
                True,
                target_prefix="prot_",
                allowed_error_codes={None},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_explain_analyze"},
                False,
                target_prefix="prot_",
                allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
            )
        elif cat == "compiled_write":
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "rust_ast_protected",
                    "py_query_op",
                    "py_session_prot_compiled",
                    "py_tx_prot_compiled",
                },
                True,
                allowed_error_codes={None},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec_compiled", "cli_exec_spec"},
                True,
                target_prefix="prot_",
                allowed_error_codes={None},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"py_session_ro_compiled", "py_tx_ro_compiled"},
                False,
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec_compiled", "cli_exec_spec"},
                False,
                target_prefix="ro_",
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
        elif cat == "known_refusal":
            if kind == "statement":
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"rust_gov_protected", "rust_mutations", "py_rs_mutations"},
                    False,
                    allowed_error_codes={None},
                )
                stmt_upper = str(rec.get("statement") or "").lstrip().upper()
                if stmt_upper.startswith(("DO ", "DO$", "COPY ")):
                    checked += check_all(
                        cid,
                        cat,
                        recs,
                        {"py_pg_bridge_ro", "py_async_pg_bridge_ro"},
                        False,
                        allowed_error_codes={"READ_ONLY_VIOLATION"},
                    )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {
                        "py_bolt_bridge_ro",
                        "py_duckdb_bridge_ro",
                        "py_duckdb_bridge_ro_stream",
                        "py_duckdb_bridge_ro_arrow",
                        "py_duckdb_bridge_ro_polars",
                        "py_duckdb_bridge_ro_async",
                        "py_duckdb_bridge_ro_bulk",
                    },
                    False,
                    allowed_error_codes={"READ_ONLY_VIOLATION"},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"cli_exec"},
                    False,
                    target_prefix="ro_",
                    allowed_error_codes={"READ_ONLY_VIOLATION", "UNTERMINATED_QUERY_TEXT"},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"cli_exec", "cli_explain_analyze"},
                    False,
                    target_prefix="prot_",
                    allowed_error_codes={
                        "DESTRUCTIVE_OPERATION_BLOCKED",
                        "UNTERMINATED_QUERY_TEXT",
                    },
                )
            elif kind in ("compiled", "query_op", "ast_query", "spec_doc"):
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"rust_ast_protected"},
                    False,
                    allowed_error_codes={None},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"py_query_op", "py_session_prot_compiled", "py_tx_prot_compiled"},
                    False,
                    allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"py_session_ro_compiled", "py_tx_ro_compiled"},
                    False,
                    allowed_error_codes={"READ_ONLY_VIOLATION"},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"cli_exec_compiled", "cli_exec_spec"},
                    False,
                    target_prefix="prot_",
                    allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"cli_exec_compiled", "cli_exec_spec"},
                    False,
                    target_prefix="ro_",
                    allowed_error_codes={"READ_ONLY_VIOLATION"},
                )
            elif kind in ("migration_raw", "migration_declarative"):
                # Target design requires Destructive step safety (never UnsupportedDialect!)
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"rust_migrate_protected", "rust_migrate_decl"},
                    False,
                    allowed_safeties={"destructive"},
                    allowed_error_codes={None},
                )
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"cli_migrate_plan"},
                    False,
                    allowed_safeties={"error"},
                    allowed_error_codes={
                        "MIGRATION_GUARDRAIL_BLOCKED",
                        "DESTRUCTIVE_OPERATION_BLOCKED",
                    },
                )
            else:
                errors.append(f"[ORACLE MISMATCH] {cid}: unsupported kind={kind!r} for {cat}")
        elif cat == "known_refusal_protected":
            checked += check_all(
                cid, cat, recs, {"rust_gov_protected"}, False, allowed_error_codes={None}
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec", "cli_explain_analyze"},
                False,
                target_prefix="prot_",
                allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
            )
            checked += check_all(
                cid,
                cat,
                recs,
                {"rust_mutations", "py_rs_mutations", "py_pg_bridge_ro", "py_async_pg_bridge_ro"},
                True,
                allowed_error_codes={None},
            )
            checked += check_all(
                cid, cat, recs, {"cli_exec"}, True, target_prefix="ro_", allowed_error_codes={None}
            )
            # Client-side RO surfaces must NOT be present or allowed on known_refusal_protected
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "py_bolt_bridge_ro",
                    "py_duckdb_bridge_ro",
                    "py_duckdb_bridge_ro_stream",
                    "py_duckdb_bridge_ro_arrow",
                    "py_duckdb_bridge_ro_polars",
                    "py_duckdb_bridge_ro_async",
                },
                False,
                allowed_error_codes={"READ_ONLY_VIOLATION"},
            )
        elif cat in ("valid_caution", "unchanged_caution"):
            checked += check_all(
                cid,
                cat,
                recs,
                {"rust_migrate_protected", "cli_migrate_plan"},
                True,
                allowed_safeties={"caution"},
                allowed_error_codes={None},
            )
        elif cat == "valid_declarative":
            checked += check_all(
                cid,
                cat,
                recs,
                {"rust_migrate_decl", "cli_migrate_plan"},
                True,
                allowed_safeties={"safe", "caution"},
                allowed_error_codes={None},
            )
        elif cat == "valid_identifier":
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "rust_ddl_graph_name",
                    "rust_ddl_emit",
                    "rust_ddl_emit_all",
                    "rust_ddl_compile_plan",
                    "py_validate_graph_name",
                    "py_falkordb_constraint",
                    "py_sqlalchemy_quote",
                    "py_duckdb_bulk_undeclared",
                    "py_duckdb_bulk_quote",
                },
                True,
                allowed_error_codes={None},
            )
            if rec.get("op") == "validate_graph_name":
                name = rec.get("name", "")
                for v in recs:
                    if v["surface"] in ("rust_ddl_graph_name", "py_validate_graph_name"):
                        if not _target_graph_name_valid(name, v["target"]):
                            errors.append(
                                f"[ORACLE MISMATCH] {cid}: name {name!r} invalid under target {v['target']}"
                            )
        elif cat == "known_rejection":
            checked += check_all(
                cid,
                cat,
                recs,
                {
                    "rust_ddl_graph_name",
                    "rust_ddl_emit",
                    "rust_ddl_emit_all",
                    "rust_ddl_compile_plan",
                    "py_validate_graph_name",
                    "py_falkordb_constraint",
                    "py_duckdb_bulk_undeclared",
                    "py_duckdb_bulk_quote",
                },
                False,
                allowed_error_codes={
                    "EmissionError",
                    "InvalidInput",
                    "INVALID_INPUT",
                    "SCHEMA_ERROR",
                },
            )
            if rec.get("op") == "validate_graph_name":
                name = rec.get("name", "")
                for v in recs:
                    if v["surface"] in ("rust_ddl_graph_name", "py_validate_graph_name"):
                        if _target_graph_name_valid(name, v["target"]):
                            errors.append(
                                f"[ORACLE MISMATCH] {cid}: name {name!r} is valid under target {v['target']}"
                            )
        elif cat == "known_rejection_spec":
            checked += check_all(
                cid,
                cat,
                recs,
                {"cli_exec_compiled"},
                False,
                allowed_error_codes={"INVALID_SPEC"},
            )
        elif cat == "known_base_verdict":
            if kind == "query_op" and str(rec.get("op", "")).startswith("bulk_"):
                checked += check_all(
                    cid,
                    cat,
                    recs,
                    {"py_query_op"},
                    False,
                    allowed_error_codes={"DESTRUCTIVE_OPERATION_BLOCKED"},
                )
            else:
                errors.append(
                    f"[ORACLE MISMATCH] {cid}: known_base_verdict only permitted for deferred bulk_*"
                )
        else:
            errors.append(f"[ORACLE MISMATCH] {cid}: unrecognized category {cat!r}")

        if cat in ("known_refusal", "known_refusal_protected") and kind == "statement":
            for v in recs:
                if v["surface"] == "py_relate_bridge_prot":
                    # Base-deferred diagnostic surface (see docstring): base
                    # classifies no raw string here, so it must be allowed with
                    # either an executed statement or an engine error until the
                    # protected raw-string policy lands.
                    if not v["allowed"] or v.get("class") not in (
                        "Allowed",
                        "ClientAllowedRelateErr",
                    ):
                        errors.append(
                            f"[ORACLE MISMATCH] {cid} (category={cat}): "
                            f"py_relate_bridge_prot base-deferred surface expected allowed with "
                            f"Allowed/ClientAllowedRelateErr, got allowed={v['allowed']} "
                            f"class={v.get('class')!r} err={v.get('error_code')!r}"
                        )
                    checked += 1

        if checked == 0:
            errors.append(
                f"[ORACLE MISMATCH] {cid} (category={cat}): 0 oracle-checked surface verdicts"
            )

    return errors


def print_report(report: dict[str, Any]) -> None:
    print(f"Base verdict records : {report['base_total']}")
    print(f"New  verdict records : {report['new_total']}")
    print("Per-surface base counts (allowed / refused / total):")
    for surf, counts in report["surface_counts_base"].items():
        print(
            f"  {surf:42s} allowed={counts['allowed']:4d}  refused={counts['refused']:4d}  total={counts['total']:4d}"
        )
    print(
        f"Diff summary: newly_looser={len(report['newly_looser'])} "
        f"newly_stricter={len(report['newly_stricter'])} "
        f"(unexpected={len(report['unexpected_stricter'])}) "
        f"non_verdict_diffs={len(report['non_verdict_diffs'])} "
        f"missing={len(report['missing_in_new'])} extra={len(report['extra_in_new'])}"
    )
    for item in report["newly_looser"][:20]:
        print(f"  [LOOSER] {item['key']}: {item['reasons']}")
    if report.get("expected_looser"):
        print(f"Expected looser (allowlisted): {len(report['expected_looser'])}")
        for item in report["expected_looser"][:20]:
            print(f"  [EXPECTED-LOOSER] {item['key']}: {item['reasons']}")
    if report.get("stale_looser_keys"):
        print(f"Stale looser keys (never observed): {len(report['stale_looser_keys'])}")
        for key in report["stale_looser_keys"][:20]:
            print(f"  [STALE-LOOSER] {key}")
    if report.get("stale_stricter_keys"):
        print(f"Stale stricter keys (never observed): {len(report['stale_stricter_keys'])}")
        for key in report["stale_stricter_keys"][:20]:
            print(f"  [STALE-STRICTER] {key}")
    for item in report["unexpected_stricter"][:20]:
        print(f"  [STRICTER] {item['key']}: {item['reasons']}")
    for item in report["non_verdict_diffs"][:20]:
        print(f"  [NON-VERDICT] {item['key']}: {item['reasons']}")
    for key in report["missing_in_new"][:20]:
        print(f"  [MISSING] {key}")
    for key in report["extra_in_new"][:20]:
        print(f"  [EXTRA] {key}")
    for surf, counts in report.get("info_only_counts", {}).items():
        total = sum(counts.values())
        classes = " ".join(f"{name}={count}" for name, count in counts.items())
        print(f"Info only (not compared): {surf} records={total} {classes}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    def add_common_corpus_args(p: argparse.ArgumentParser) -> None:
        p.add_argument(
            "--extra-corpus-dir",
            type=Path,
            default=Path(os.environ["VOYAGER_EXTRA_CORPUS_DIR"])
            if os.environ.get("VOYAGER_EXTRA_CORPUS_DIR")
            else None,
            help="Optional extra JSONL corpus directory (or set VOYAGER_EXTRA_CORPUS_DIR)",
        )
        p.add_argument(
            "--base-commit",
            default=DEFAULT_BASE_COMMIT,
            help=f"Base git commit/ref to compare against (default: {DEFAULT_BASE_COMMIT})",
        )

    p_cmp = sub.add_parser("compare", help="Run base and new oracles and diff verdicts")
    add_common_corpus_args(p_cmp)
    p_cmp.add_argument("--expected-deltas", type=Path, default=None)
    p_cmp.add_argument("--record-base", type=Path, default=None)
    p_cmp.add_argument("--record-new", type=Path, default=None)
    p_cmp.add_argument("--skip-layer-c", action="store_true")

    p_rec = sub.add_parser("record", help="Record verdicts for base or new to JSONL")
    add_common_corpus_args(p_rec)
    p_rec.add_argument("--which", choices=("base", "new"), required=True)
    p_rec.add_argument("--output", type=Path, required=True)

    p_diff = sub.add_parser("diff", help="Diff two recorded verdict JSONL files")
    p_diff.add_argument("base_file", type=Path)
    p_diff.add_argument("new_file", type=Path)
    p_diff.add_argument("--expected-deltas", type=Path, default=None)

    args = parser.parse_args()

    if args.command == "diff":
        base_v = load_verdicts_jsonl(args.base_file)
        new_v = load_verdicts_jsonl(args.new_file)
        ok, report = diff_verdict_sets(base_v, new_v, args.expected_deltas)
        print_report(report)
        return 0 if ok else 1

    corpus_files = collect_corpus_files(args.extra_corpus_dir)
    records = read_corpus_records(corpus_files)
    base_sha = resolve_commit(args.base_commit)

    if args.command == "record":
        verdicts = collect_verdicts(args.which, base_sha, corpus_files, records)
        write_verdicts_jsonl(args.output, verdicts)
        print(f"Recorded {len(verdicts)} {args.which} verdict records to {args.output}")
        return 0

    # compare
    base_v = collect_verdicts("base", base_sha, corpus_files, records)
    new_v = collect_verdicts("new", base_sha, corpus_files, records)
    if args.record_base:
        write_verdicts_jsonl(args.record_base, base_v)
    if args.record_new:
        write_verdicts_jsonl(args.record_new, new_v)
    if not args.skip_layer_c:
        run_layer_c(args.extra_corpus_dir)

    expected_looser_keys = load_expected_deltas(args.expected_deltas, args.extra_corpus_dir)[2]
    oracle_errors = validate_committed_corpus_oracles(records, base_v, expected_looser_keys)
    ok, report = diff_verdict_sets(base_v, new_v, args.expected_deltas, args.extra_corpus_dir)
    print_report(report)
    if oracle_errors:
        print(f"Committed-corpus oracle mismatches: {len(oracle_errors)}")
        for err in oracle_errors[:30]:
            print(f"  {err}")
        return 1
    print("Committed-corpus oracle check: 0 mismatches")
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
