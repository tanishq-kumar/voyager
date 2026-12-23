"""Regression checks for release-readiness metadata and CI wiring."""

from __future__ import annotations

import re
import tomllib
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
CHANGELOG = REPO_ROOT / "CHANGELOG.md"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
JUSTFILE = REPO_ROOT / "justfile"
CARGO_TOML = REPO_ROOT / "Cargo.toml"


def _job_block(workflow: str, job: str) -> str:
    pattern = re.compile(
        rf"^  {re.escape(job)}:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)",
        re.DOTALL | re.MULTILINE,
    )
    match = pattern.search(workflow)
    assert match is not None, f"job '{job}' not found in ci.yml"
    return match.group(1)


def _cargo_commands(block: str) -> list[str]:
    commands: list[str] = []
    for line in block.splitlines():
        match = re.match(r"^\s*(?:run:\s*)?(cargo .+?)\s*$", line)
        if match:
            commands.append(match.group(1))
    return commands


def test_changelog_compare_links_use_main_line_base() -> None:
    changelog = CHANGELOG.read_text(encoding="utf-8")
    links = dict(re.findall(r"^\[([^\]]+)\]:\s+(\S+)$", changelog, re.MULTILINE))
    assert links["0.6.0-alpha.1"].endswith("/compare/v0.5.0...v0.6.0-alpha.1")
    assert links["0.5.1"].endswith("/compare/v0.5.0...v0.5.1")


def test_changelog_split_postgres_statements_note_matches_unchecked_behaviour() -> None:
    changelog = CHANGELOG.read_text(encoding="utf-8")
    bullet = next(
        line for line in changelog.splitlines() if "split_postgres_statements` was removed" in line
    )
    assert "empty vector" in bullet
    assert "unterminated" in bullet
    assert "fail-open" not in bullet


def test_license_copy_check_runs_unconditionally_in_lint() -> None:
    workflow = CI_WORKFLOW.read_text(encoding="utf-8")
    lint_job = _job_block(workflow, "lint")
    assert "python3 scripts/check_license_copies.py" in lint_job
    assert not re.search(r"^    (?:if|needs):", lint_job, re.MULTILINE)


def test_ci_msrv_job_checks_workspace_with_declared_rust_version() -> None:
    cargo = tomllib.loads(CARGO_TOML.read_text(encoding="utf-8"))
    msrv = cargo["workspace"]["package"]["rust-version"]
    workflow = CI_WORKFLOW.read_text(encoding="utf-8")
    msrv_job = _job_block(workflow, "msrv")
    assert f"cargo +{msrv} check --workspace --all-targets --locked" in msrv_job


def test_justfile_check_features_matches_ci_feature_combinations() -> None:
    workflow = CI_WORKFLOW.read_text(encoding="utf-8")
    ci_commands = _cargo_commands(_job_block(workflow, "feature-combinations"))

    justfile_lines = JUSTFILE.read_text(encoding="utf-8").splitlines()
    start = justfile_lines.index("check-features:")
    recipe_lines: list[str] = []
    for line in justfile_lines[start + 1 :]:
        if line and not line.startswith((" ", "\t")):
            break
        recipe_lines.append(line)
    just_commands = _cargo_commands("\n".join(recipe_lines))

    assert just_commands == ci_commands
