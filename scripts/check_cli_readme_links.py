#!/usr/bin/env python3
"""CI-safe check that shipped CLI README copies never keep relative docs/ links.

Rewrites the repository CLI README in memory with a fixed sample release tag and
verifies the shipped text has only absolute tag-pinned docs/ links, then checks
that the release workflow runs the same rewrite script for every packaging path
(CLI archives, the PyPI CLI wheel and the crates.io publish).
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

from pin_cli_readme_links import (
    DEFAULT_REPO,
    DOCS_PREFIX,
    check_pinned_links,
    find_relative_docs_links,
    pin_links,
    pinned_prefixes,
)

REPO_ROOT = Path(__file__).resolve().parents[1]
README = REPO_ROOT / "crates" / "voyager-cli" / "README.md"
README_PATH = "crates/voyager-cli/README.md"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
PIN_SCRIPT = "scripts/pin_cli_readme_links.py"
PIN_STEP = "Pin CLI README Links to the Release Tag"
UNIX_ARCHIVE_STEP = "Package CLI Archive (Unix)"
WINDOWS_ARCHIVE_STEP = "Package CLI Archive (Windows)"
GUARD_LOOKBACK_LINES = 40
SAMPLE_REPO = DEFAULT_REPO
SAMPLE_TAG = "v0.6.0-ci-check"


def _job_block(workflow: str, job: str) -> str:
    pattern = re.compile(
        rf"^  {re.escape(job)}:\n(.*?)(?=^  [A-Za-z0-9_-]+:\n|\Z)",
        re.DOTALL | re.MULTILINE,
    )
    match = pattern.search(workflow)
    if match is None:
        raise ValueError(f"job '{job}' not found in release.yml")
    return match.group(1)


def _step_block(job_block: str, step_name: str) -> str | None:
    pattern = re.compile(
        rf"^      - name: {re.escape(step_name)}\n(.*?)(?=^      - |\Z)",
        re.DOTALL | re.MULTILINE,
    )
    match = pattern.search(job_block)
    return match.group(1) if match is not None else None


def _active_text(block: str) -> str:
    """Drop comment-only lines so commented-out steps cannot satisfy the check."""
    return "\n".join(line for line in block.splitlines() if not line.lstrip().startswith("#"))


def check_workflow_wiring(workflow: str) -> list[str]:
    """Verify every CLI README shipping path invokes the shared rewrite script."""
    errors: list[str] = []
    try:
        build_cli = _job_block(workflow, "build-cli")
        build_cli_wheels = _job_block(workflow, "build-cli-wheels")
        publish_crates = _job_block(workflow, "publish-crates")
    except ValueError as exc:
        return [str(exc)]

    for step_name, label, legacy_copy in (
        (UNIX_ARCHIVE_STEP, "Unix CLI archive", "cp crates/voyager-cli/README.md"),
        (
            WINDOWS_ARCHIVE_STEP,
            "Windows CLI archive",
            'Copy-Item "crates\\voyager-cli\\README.md"',
        ),
    ):
        step = _step_block(build_cli, step_name)
        if step is None:
            errors.append(f"build-cli is missing the {label} step ({step_name})")
            continue
        active_step = _active_text(step)
        if PIN_SCRIPT not in active_step:
            errors.append(f"{label} step does not invoke scripts/pin_cli_readme_links.py")
        if legacy_copy in active_step:
            errors.append(f"{label} step still copies the unpinned CLI README")

    wheel_step = _step_block(build_cli_wheels, PIN_STEP)
    if wheel_step is None or PIN_SCRIPT not in _active_text(wheel_step):
        errors.append(
            "PyPI CLI wheel job (build-cli-wheels) does not invoke scripts/pin_cli_readme_links.py"
        )

    publish_step = _step_block(publish_crates, PIN_STEP)
    if publish_step is None or PIN_SCRIPT not in _active_text(publish_step):
        errors.append(
            "crates.io publish job (publish-crates) does not invoke scripts/pin_cli_readme_links.py"
        )

    active_publish_lines = _active_text(publish_crates).splitlines()
    allow_dirty_lines = [line for line in active_publish_lines if "--allow-dirty" in line]
    if len(allow_dirty_lines) != 1:
        errors.append(
            "crates.io publish must pass --allow-dirty only to cargo publish -p voyager-cli "
            f"(found {len(allow_dirty_lines)} active occurrence(s))"
        )
    else:
        allow_dirty_index = next(
            index for index, line in enumerate(active_publish_lines) if "--allow-dirty" in line
        )
        guard_text = "\n".join(
            active_publish_lines[
                max(0, allow_dirty_index - GUARD_LOOKBACK_LINES) : allow_dirty_index
            ]
        )
        if (
            "git status --porcelain" not in guard_text
            or README_PATH not in guard_text
            or "exit 1" not in guard_text
        ):
            errors.append(
                "crates.io publish is missing the dirty-tree guard before "
                "cargo publish -p voyager-cli --locked --allow-dirty: it must compare "
                f"git status --porcelain and allow only {README_PATH}, printing any other paths"
            )
    return errors


def main() -> int:
    errors: list[str] = []
    with README.open("r", encoding="utf-8", newline="") as handle:
        source = handle.read()

    try:
        shipped, images, links = pin_links(source, SAMPLE_REPO, SAMPLE_TAG)
    except ValueError as exc:
        errors.append(f"{README.relative_to(REPO_ROOT)}: {exc}")
        shipped = ""

    if shipped:
        for error in check_pinned_links(shipped, SAMPLE_REPO, SAMPLE_TAG):
            errors.append(f"shipped README: {error}")
        leftover = find_relative_docs_links(shipped)
        if leftover:
            errors.append(f"shipped README: {len(leftover)} relative docs/ link(s) remain")
        if images == 0 or links == 0:
            errors.append(
                f"expected pinned README images and links, got {images} image(s) and {links} link(s)"
            )
        raw, blob = pinned_prefixes(SAMPLE_REPO, SAMPLE_TAG)
        if raw not in shipped:
            errors.append(f"shipped README does not contain raw docs base {raw}")
        if blob not in shipped:
            errors.append(f"shipped README does not contain blob docs base {blob}")
        if f"/{SAMPLE_TAG}/{DOCS_PREFIX}" not in shipped:
            errors.append("shipped README links are not pinned to the sample tag")

    workflow = RELEASE_WORKFLOW.read_text(encoding="utf-8")
    errors.extend(check_workflow_wiring(workflow))

    if errors:
        for error in errors:
            print(f"[FAIL] {error}", file=sys.stderr)
        return 1
    print(
        f"[PASS] CLI README ships {images} pinned image(s) and {links} pinned link(s), "
        "no relative docs/ links; release workflow rewrites every CLI packaging path"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
