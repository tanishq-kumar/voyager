#!/usr/bin/env python3
"""Verify every publishable crate ships real copies of the root license files."""

from __future__ import annotations

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CRATES = ("voyager-lex", "voyager-ogm", "voyager-drivers", "voyager-cli")
LICENSES = ("LICENSE-MIT", "LICENSE-APACHE")


def main() -> int:
    """Checks that each crate's license files are regular, identical copies of the root files."""
    errors: list[str] = []
    for name in LICENSES:
        root_file = ROOT / name
        if not root_file.is_file() or root_file.is_symlink():
            errors.append(f"{name}: root license must be a regular file")
            continue
        root_bytes = root_file.read_bytes()
        for crate in CRATES:
            target = ROOT / "crates" / crate / name
            relative = target.relative_to(ROOT)
            if target.is_symlink():
                errors.append(f"{relative}: is a symlink; package a real copy")
            elif not target.is_file():
                errors.append(f"{relative}: missing")
            elif target.read_bytes() != root_bytes:
                errors.append(f"{relative}: differs from {name}")

    if errors:
        for error in errors:
            print(f"[FAIL] {error}", file=sys.stderr)
        return 1
    print(f"[PASS] {len(CRATES) * len(LICENSES)} crate license files match the root copies")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
