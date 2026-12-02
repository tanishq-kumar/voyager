"""Static type-check gate for the documented Voyager OGM model API (#509).

Runs both mypy and ty over a positive module (which must produce zero errors)
and a negative module (where every ``# expect-error`` line must produce a real
error in both checkers).
"""

from __future__ import annotations

import re
import subprocess
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
TYPECHECK_DIR = REPO_ROOT / "packages" / "python" / "tests" / "typecheck"
POSITIVE = TYPECHECK_DIR / "user_ok.py"
NEGATIVE = TYPECHECK_DIR / "user_neg.py"
MARKER = "# expect-error"
MARKER_RE = re.compile(r"#\s*expect-error\s*$")

MYPY_LINE = re.compile(r"^(?P<file>.+?):(?P<line>\d+): (?:error|warning):")
TY_LINE = re.compile(
    r"^(?P<file>.+?):(?P<line>\d+):(?P<col>\d+): (?P<severity>error|warning|info)\["
)


def _run(command: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        command,
        cwd=REPO_ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def _mypy(path: Path) -> tuple[int, set[int], str]:
    proc = _run(
        [
            sys.executable,
            "-m",
            "mypy",
            str(path.relative_to(REPO_ROOT)),
            "--no-error-summary",
            "--show-error-codes",
            "--no-color-output",
            "--no-pretty",
        ]
    )
    lines: set[int] = set()
    for output_line in proc.stdout.splitlines():
        match = MYPY_LINE.match(output_line)
        if match and Path(match.group("file")).name == path.name:
            lines.add(int(match.group("line")))
    return proc.returncode, lines, proc.stdout + proc.stderr


def _ty(path: Path) -> tuple[int, set[int], str]:
    proc = _run(
        [
            sys.executable,
            "-m",
            "ty",
            "check",
            str(path.relative_to(REPO_ROOT)),
            "--output-format",
            "concise",
            "--color",
            "never",
        ]
    )
    lines: set[int] = set()
    for output_line in proc.stdout.splitlines():
        match = TY_LINE.match(output_line)
        if (
            match
            and match.group("severity") == "error"
            and Path(match.group("file")).name == path.name
        ):
            lines.add(int(match.group("line")))
    return proc.returncode, lines, proc.stdout + proc.stderr


def _expected_lines(path: Path) -> set[int]:
    expected: set[int] = set()
    for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), start=1):
        if MARKER_RE.search(line):
            expected.add(number)
    return expected


def _check_positive() -> list[str]:
    failures: list[str] = []
    for name, runner in (("mypy", _mypy), ("ty", _ty)):
        returncode, error_lines, output = runner(POSITIVE)
        if returncode != 0 or error_lines:
            failures.append(
                f"{name}: positive module {POSITIVE.name} must have zero errors "
                f"(exit={returncode}, error lines={sorted(error_lines)})\n{output}"
            )
    return failures


def _check_negative() -> list[str]:
    failures: list[str] = []
    expected = _expected_lines(NEGATIVE)
    if not expected:
        return [f"negative module {NEGATIVE.name} has no '{MARKER}' lines"]
    for name, runner in (("mypy", _mypy), ("ty", _ty)):
        returncode, error_lines, output = runner(NEGATIVE)
        if returncode == 0:
            failures.append(f"{name}: negative module {NEGATIVE.name} unexpectedly passed")
        missing = sorted(expected - error_lines)
        if missing:
            failures.append(
                f"{name}: {NEGATIVE.name} lines {missing} are marked '{MARKER}' "
                f"but produced no error\n{output}"
            )
        unexpected = sorted(error_lines - expected)
        if unexpected:
            failures.append(
                f"{name}: {NEGATIVE.name} lines {unexpected} produced errors but are "
                f"not marked '{MARKER}'; remove the error or mark the line\n{output}"
            )
    return failures


def main() -> int:
    failures = _check_positive() + _check_negative()
    if failures:
        for failure in failures:
            print(failure, file=sys.stderr)
        return 1
    print(
        f"Type-check gate passed: {POSITIVE.name} has zero errors and every "
        f"'{MARKER}' line in {NEGATIVE.name} errors under mypy and ty."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
