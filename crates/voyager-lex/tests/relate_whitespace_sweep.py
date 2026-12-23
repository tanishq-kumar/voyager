#!/usr/bin/env python3
"""Sweep embedded Relate whitespace, comment, and quote lexical rules.

Every code point in the Unicode `Cf`, `Zs`, `Zl`, `Zp`, and `Cc` general
categories is tested against an in-memory Relate database (`relate-db`),
alongside bare-CR line comment termination, block comment nesting, backtick
escaping, and single/double-quote escaping.

Run with the project virtualenv:

    uv run --no-sync python crates/voyager-lex/tests/relate_whitespace_sweep.py
"""

from __future__ import annotations

import sys
import unicodedata

CATEGORIES = {"Cf", "Zs", "Zl", "Zp", "Cc"}


def format_points(points: set[int]) -> str:
    """Format code points as a space-separated `U+XXXX` list."""
    if not points:
        return "(none)"
    return " ".join(f"U+{point:04X}" for point in sorted(points))


def relate_accepts_sep(con, code_point: int) -> bool:
    """Return True when `RETURN<cp>1 AS x` executes and returns `[{'x': 1}]`."""
    ch = chr(code_point)
    try:
        rows = con.execute(f"RETURN{ch}1 AS x").fetchall()
        return rows == [{"x": 1}]
    except Exception:
        return False


def probe_edge(con, query: str) -> tuple[bool, str]:
    """Execute one probe query and return `(ok, repr_or_error)`."""
    try:
        rows = con.execute(query).fetchall()
        return True, repr(rows)
    except Exception as exc:
        return False, f"{type(exc).__name__}: {exc}"


def main() -> int:
    """Run the Relate lexical sweep and print a summary."""
    try:
        import relate
    except ImportError as error:
        print(f"[SKIP] relate-db Python package not installed: {error}")
        return 0

    candidates = {
        code_point
        for code_point in range(0x110000)
        if unicodedata.category(chr(code_point)) in CATEGORIES
    }
    # Current voyager-lex WhitespaceMode::Unicode baseline (excluding \n/\r):
    # Unicode White_Space (25 chars, which excludes ASCII 0x1C..=0x1F).
    unicode_ws_baseline = {
        cp
        for cp in candidates
        if (chr(cp).isspace() and cp not in range(0x1C, 0x20)) or cp in {0x0B, 0x0C}
    }

    con = relate.connect(":memory:")
    try:
        relate_ws = {cp for cp in sorted(candidates) if relate_accepts_sep(con, cp)}
        # Specifically test 0x1C..=0x1F between keyword and literal/alias.
        sep_0x1c_0x1f = {cp for cp in range(0x1C, 0x20) if relate_accepts_sep(con, cp)}
        edges = {
            "cr_line_comment_eof": probe_edge(con, "// comment\rRETURN 1 AS x"),
            "cr_line_comment_then_nl": probe_edge(con, "// comment\rRETURN 1 AS x\nRETURN 2 AS y"),
            "non_nested_block_comment": probe_edge(con, "/* /* */ RETURN 1 AS x"),
            "nested_block_comment": probe_edge(con, "/* /* */ */ RETURN 1 AS x"),
            "doubled_backtick": probe_edge(con, "RETURN 1 AS `a``b`"),
            "single_quote_backslash": probe_edge(con, r"RETURN 'a\'b' AS x"),
            "single_quote_doubled": probe_edge(con, "RETURN 'a''b' AS x"),
            "double_quote_backslash": probe_edge(con, r'RETURN "a\"b" AS x'),
            "double_quote_doubled": probe_edge(con, 'RETURN "a""b" AS x'),
            "unicode_ident": probe_edge(con, "RETURN 1 AS \u00dcser"),
        }
    finally:
        con.close()

    missing_from_baseline = relate_ws - unicode_ws_baseline
    extra_in_baseline = unicode_ws_baseline - relate_ws

    print(f"Relate module: {getattr(relate, '__file__', 'unknown')}")
    print(f"Candidate code points (Cf/Zs/Zl/Zp/Cc): {len(candidates)}")
    print(f"Relate whitespace set ({len(relate_ws)}): {format_points(relate_ws)}")
    print(f"0x1C..=0x1F accepted: {format_points(sep_0x1c_0x1f)}")
    print(f"Missing from Unicode baseline: {format_points(missing_from_baseline)}")
    print(f"Extra in Unicode baseline: {format_points(extra_in_baseline)}")
    for name, (ok, detail) in edges.items():
        status = "OK" if ok else "ERR"
        print(f"Edge[{name}]: {status} -> {detail}")

    if missing_from_baseline or extra_in_baseline:
        print(
            "FAIL: Relate whitespace set diverged from expected Unicode baseline",
            file=sys.stderr,
        )
        return 1
    if sep_0x1c_0x1f:
        print(
            f"FAIL: Relate unexpectedly accepted 0x1C..=0x1F: {format_points(sep_0x1c_0x1f)}",
            file=sys.stderr,
        )
        return 1
    if edges["cr_line_comment_eof"][0] or edges["cr_line_comment_then_nl"] != (True, "[{'y': 2}]"):
        print("FAIL: Relate bare-CR line-comment behavior changed", file=sys.stderr)
        return 1

    expected_ok_edges = {
        "non_nested_block_comment": "[{'x': 1}]",
        "doubled_backtick": "[{'a`b': 1}]",
        "single_quote_backslash": "[{'x': \"a'b\"}]",
        "double_quote_backslash": "[{'x': 'a\"b'}]",
        "unicode_ident": "[{'Üser': 1}]",
    }
    for edge_name, expected_repr in expected_ok_edges.items():
        if edges[edge_name] != (True, expected_repr):
            print(
                f"FAIL: Relate edge {edge_name!r} expected (True, {expected_repr!r}), got {edges[edge_name]!r}",
                file=sys.stderr,
            )
            return 1

    expected_err_edges = (
        "nested_block_comment",
        "single_quote_doubled",
        "double_quote_doubled",
    )
    for edge_name in expected_err_edges:
        if edges[edge_name][0]:
            print(
                f"FAIL: Relate edge {edge_name!r} expected error, got {edges[edge_name]!r}",
                file=sys.stderr,
            )
            return 1

    print("PASS: Relate lexical sweep completed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
