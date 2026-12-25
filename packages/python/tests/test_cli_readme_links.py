"""Tests for scripts/pin_cli_readme_links.py and scripts/check_cli_readme_links.py."""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[3]
SCRIPTS_DIR = REPO_ROOT / "scripts"
PIN_SCRIPT = SCRIPTS_DIR / "pin_cli_readme_links.py"
CHECK_SCRIPT = SCRIPTS_DIR / "check_cli_readme_links.py"
RELEASE_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
sys.path.insert(0, str(SCRIPTS_DIR))

import check_cli_readme_links  # noqa: E402
import pin_cli_readme_links  # noqa: E402

SAMPLE_README = """# CLI

![Shell table](docs/gifs/shell-datatypes.gif)

See the [install reference](./docs/REFERENCE.md#install) and [gallery](docs/GALLERY.md).
External link: [repository](https://github.com/example/project).
"""


def test_pin_links_rewrites_images_and_links_with_tag_pinned_urls() -> None:
    rewritten, images, links = pin_cli_readme_links.pin_links(
        SAMPLE_README, "example/project", "v1.2.3"
    )

    raw = "https://raw.githubusercontent.com/example/project/v1.2.3/crates/voyager-cli/docs/"
    blob = "https://github.com/example/project/blob/v1.2.3/crates/voyager-cli/docs/"
    assert images == 1
    assert links == 2
    assert f"![Shell table]({raw}gifs/shell-datatypes.gif)" in rewritten
    assert f"[install reference]({blob}REFERENCE.md#install)" in rewritten
    assert f"[gallery]({blob}GALLERY.md)" in rewritten
    assert "https://github.com/example/project)" in rewritten
    assert not pin_cli_readme_links.find_relative_docs_links(rewritten)


def test_pin_links_rejects_unrewritten_reference_docs_link() -> None:
    text = "[reference]: docs/REFERENCE.md\n"

    with pytest.raises(pin_cli_readme_links.ReadmeLinkError, match="relative docs/ link"):
        pin_cli_readme_links.pin_links(text, "example/project", "v1.2.3")


def test_check_mode_fails_for_relative_docs_link_and_passes_after_pinning(
    tmp_path: Path,
) -> None:
    readme = tmp_path / "README.md"
    readme.write_text(SAMPLE_README, encoding="utf-8")

    relative = subprocess.run(
        [
            sys.executable,
            str(PIN_SCRIPT),
            "--repo",
            "example/project",
            "--tag",
            "v1.2.3",
            "--readme",
            str(readme),
            "--check",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert relative.returncode != 0
    assert "relative docs/ link" in relative.stderr

    pinned = subprocess.run(
        [
            sys.executable,
            str(PIN_SCRIPT),
            "--repo",
            "example/project",
            "--tag",
            "v1.2.3",
            "--readme",
            str(readme),
            "--output",
            str(tmp_path / "shipped.md"),
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert pinned.returncode == 0, pinned.stderr
    assert "Pinned 1 image(s) and 2 link(s)" in pinned.stdout

    checked = subprocess.run(
        [
            sys.executable,
            str(PIN_SCRIPT),
            "--repo",
            "example/project",
            "--tag",
            "v1.2.3",
            "--readme",
            str(tmp_path / "shipped.md"),
            "--check",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert checked.returncode == 0, checked.stderr
    assert "[PASS]" in checked.stdout


def test_check_mode_rejects_docs_link_pinned_to_another_tag(tmp_path: Path) -> None:
    readme = tmp_path / "README.md"
    readme.write_text(
        "[reference](https://github.com/example/project/blob/v0.1.0/"
        "crates/voyager-cli/docs/REFERENCE.md)\n",
        encoding="utf-8",
    )

    result = subprocess.run(
        [
            sys.executable,
            str(PIN_SCRIPT),
            "--repo",
            "example/project",
            "--tag",
            "v1.2.3",
            "--readme",
            str(readme),
            "--check",
        ],
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode != 0
    assert "not pinned to example/project@v1.2.3" in result.stderr


def _release_workflow() -> str:
    return RELEASE_WORKFLOW.read_text(encoding="utf-8")


def _remove_step(workflow: str, job: str, step_name: str) -> str:
    job_block = check_cli_readme_links._job_block(workflow, job)
    pattern = re.compile(
        rf"^      - name: {re.escape(step_name)}\n.*?(?=^      - |\Z)",
        re.DOTALL | re.MULTILINE,
    )
    new_job, count = pattern.subn("", job_block, count=1)
    assert count == 1, f"step {step_name!r} not found in job {job!r}"
    return workflow.replace(job_block, new_job, 1)


def test_workflow_wiring_accepts_current_release_workflow() -> None:
    assert check_cli_readme_links.check_workflow_wiring(_release_workflow()) == []


@pytest.mark.parametrize(
    ("job", "step_name", "expected_error"),
    [
        (
            "publish-crates",
            check_cli_readme_links.PIN_STEP,
            "crates.io publish",
        ),
        (
            "build-cli",
            check_cli_readme_links.UNIX_ARCHIVE_STEP,
            "Unix CLI archive",
        ),
        (
            "build-cli",
            check_cli_readme_links.WINDOWS_ARCHIVE_STEP,
            "Windows CLI archive",
        ),
        (
            "build-cli-wheels",
            check_cli_readme_links.PIN_STEP,
            "PyPI CLI wheel",
        ),
    ],
)
def test_workflow_wiring_fails_when_shipping_path_rewrite_is_removed(
    job: str, step_name: str, expected_error: str
) -> None:
    workflow = _release_workflow()
    mutated = _remove_step(workflow, job, step_name)
    assert mutated != workflow

    errors = check_cli_readme_links.check_workflow_wiring(mutated)
    assert any(expected_error in error for error in errors), errors


def test_workflow_wiring_fails_when_publish_dirty_tree_guard_is_removed() -> None:
    workflow = _release_workflow()
    start_marker = '              expected_status=" M crates/voyager-cli/README.md"\n'
    end_marker = '              cargo publish -p "${crate}" --locked --allow-dirty\n'
    start = workflow.index(start_marker)
    end = workflow.index(end_marker, start)
    mutated = workflow[:start] + workflow[end:]
    assert mutated != workflow

    errors = check_cli_readme_links.check_workflow_wiring(mutated)
    assert any("dirty-tree guard" in error for error in errors), errors


def test_workflow_wiring_rejects_commented_out_wheel_rewrite() -> None:
    workflow = _release_workflow()
    invocation = '                      "scripts/pin_cli_readme_links.py",'
    mutated = workflow.replace(invocation, f"                      # {invocation.lstrip()}", 1)
    assert mutated != workflow

    errors = check_cli_readme_links.check_workflow_wiring(mutated)
    assert any("PyPI CLI wheel" in error for error in errors), errors


def test_ci_readme_link_check_passes_on_repository_tree() -> None:
    result = subprocess.run(
        [sys.executable, str(CHECK_SCRIPT)],
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "[PASS]" in result.stdout
