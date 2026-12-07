#!/usr/bin/env python3
"""Sweep DuckDB whitespace against the crate's `is_duckdb_whitespace` set.

Every code point in the Unicode `Cf`, `Zs`, `Zl`, `Zp`, and `Cc` general
categories is tested against an in-memory DuckDB database. The crate's set is
dumped by the ignored `duckdb_whitespace_dump` test in `src/lexer.rs`, so this
script compares the engine with the real lexer rather than a second hand-written
list.

Run with the project virtualenv, from any directory:

    .venv/bin/python crates/voyager-lex/tests/duckdb_whitespace_sweep.py
"""

from __future__ import annotations

import os
import re
import shutil
import subprocess
import sys
import unicodedata
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
CATEGORIES = {"Cf", "Zs", "Zl", "Zp", "Cc"}
DUMP_LINE = re.compile(r"^DUCKDB_WS U\+([0-9A-F]{4,6})$", re.MULTILINE)
TABLE_PREFIX = "zz_fix570b_ws_"


def crate_whitespace_set() -> set[int]:
    """Return code points the crate lexes as separators between `DROP` and `TABLE`."""
    cargo = os.environ.get("CARGO") or shutil.which("cargo") or "cargo"
    command = [
        cargo,
        "test",
        "-p",
        "voyager-lex",
        "--lib",
        "duckdb_whitespace_dump",
        "--",
        "--ignored",
        "--nocapture",
    ]
    result = subprocess.run(
        command,
        cwd=REPO_ROOT,
        check=False,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        sys.stderr.write(result.stdout)
        sys.stderr.write(result.stderr)
        raise SystemExit(f"crate whitespace dump failed ({result.returncode})")
    return {int(match, 16) for match in DUMP_LINE.findall(result.stdout)}


def table_count(con, name: str) -> int:
    """Return the number of DuckDB tables named `name`."""
    row = con.execute(
        f"SELECT count(*) FROM duckdb_tables() WHERE table_name = '{name}'"
    ).fetchone()
    return int(row[0])


def duckdb_accepts(con, code_point: int) -> bool:
    """Return True when `DROP<cp>TABLE name` executes and drops the table."""
    ch = chr(code_point)
    name = f"{TABLE_PREFIX}{code_point:04x}"
    con.execute(f"CREATE TABLE {name}(i INTEGER)")
    try:
        con.execute(f"DROP{ch}TABLE {name}")
    except Exception:
        con.execute(f"DROP TABLE IF EXISTS {name}")
        return False
    if table_count(con, name) != 0:
        con.execute(f"DROP TABLE IF EXISTS {name}")
        return False
    return True


def select_alias_uses_cp(con, code_point: int) -> bool:
    """Return True when `SELECT 1<cp>AS x` names its result column `x`."""
    ch = chr(code_point)
    cursor = con.execute(f"SELECT 1{ch}AS x")
    return cursor.fetchall() == [(1,)] and cursor.description[0][0] == "x"


def format_points(points: set[int]) -> str:
    """Format code points as a space-separated `U+XXXX` list."""
    if not points:
        return "(none)"
    return " ".join(f"U+{point:04X}" for point in sorted(points))


def main() -> int:
    """Run the sweep and return a process exit code."""
    try:
        import duckdb
    except ImportError as error:
        raise SystemExit(f"duckdb Python package is required: {error}") from error

    candidates = {
        code_point
        for code_point in range(0x110000)
        if unicodedata.category(chr(code_point)) in CATEGORIES
    }
    crate_set = crate_whitespace_set()

    con = duckdb.connect(":memory:")
    try:
        duckdb_set = {
            code_point for code_point in sorted(candidates) if duckdb_accepts(con, code_point)
        }
        alias_2060 = select_alias_uses_cp(con, 0x2060)
    finally:
        con.close()

    missing = duckdb_set - crate_set
    extra = crate_set - duckdb_set

    print(f"DuckDB version: {duckdb.__version__}")
    print(f"Candidate code points (Cf/Zs/Zl/Zp/Cc): {len(candidates)}")
    print(f"Crate whitespace set (dump, candidates only): {len(crate_set & candidates)}")
    print(f"DuckDB whitespace set (sweep): {len(duckdb_set)}")
    print(f"DuckDB accepts: {format_points(duckdb_set)}")
    print(f"Missing from crate: {format_points(missing)}")
    print(f"Extra in crate: {format_points(extra)}")
    print(f"U+2060 SELECT 1<cp>AS x column is x: {alias_2060}")

    if missing or extra or not alias_2060:
        print("FAIL")
        return 1
    print("PASS: crate set matches embedded DuckDB")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
