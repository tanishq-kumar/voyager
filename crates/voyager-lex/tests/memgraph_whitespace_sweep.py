#!/usr/bin/env python3
r"""Sweep live Memgraph whitespace, comment, and quote lexical rules.

Every code point in the Unicode `Cf`, `Zs`, `Zl`, `Zp`, and `Cc` general
categories is tested against a disposable Memgraph server via Bolt.

The sweep refuses to run unless `VOYAGER_MEMGRAPH_THROWAWAY=1` is set and
an explicit `--uri` is supplied. Memgraph 3.14.0 exits with status 139 on
bare carriage returns, so the sweep skips the U+000D code point and never
sends a bare CR in any probe. The expected whitespace set was pinned live
against Memgraph 3.14: it includes U+001C-U+001F and U+180E and excludes
U+0085 (NEL).

Skips cleanly with exit code 0 when the chosen Memgraph is unreachable
unless `VOYAGER_LIVE_REQUIRED=1` is set in the environment.

Run against a disposable container or an explicitly selected instance with
the project virtualenv:

    VOYAGER_MEMGRAPH_THROWAWAY=1 uv run --no-sync python \
        crates/voyager-lex/tests/memgraph_whitespace_sweep.py --uri bolt://127.0.0.1:7687
"""

from __future__ import annotations

import argparse
import os
import socket
import sys
import unicodedata
from urllib.parse import urlparse

CATEGORIES = {"Cf", "Zs", "Zl", "Zp", "Cc"}


def format_points(points: set[int]) -> str:
    """Format code points as a space-separated `U+XXXX` list."""
    if not points:
        return "(none)"
    return " ".join(f"U+{point:04X}" for point in sorted(points))


def port_reachable(uri: str, timeout: float = 1.5) -> tuple[bool, str]:
    """Return `(reachable, detail)` for the Bolt endpoint host/port."""
    parsed = urlparse(uri)
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or 7687
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True, f"{host}:{port}"
    except OSError as exc:
        return False, f"{host}:{port} ({exc})"


def memgraph_accepts_sep(driver, code_point: int) -> bool:
    """Return True when `RETURN<cp>1 AS x` executes and returns `[{'x': 1}]`."""
    ch = chr(code_point)
    try:
        with driver.session() as session:
            rows = [dict(r) for r in session.run(f"RETURN{ch}1 AS x")]
        return rows == [{"x": 1}]
    except Exception:
        return False


def probe_edge(driver, query: str) -> tuple[bool, str]:
    """Execute one probe query and return `(ok, repr_or_error)`."""
    try:
        with driver.session() as session:
            rows = [dict(r) for r in session.run(query)]
        return True, repr(rows)
    except Exception as exc:
        return False, f"{type(exc).__name__}: {exc}"


def main() -> int:
    """Run the Memgraph live lexical sweep against an explicit throwaway URI."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--uri",
        default=None,
        help="Bolt URI of a disposable Memgraph instance (required)",
    )
    args = parser.parse_args()
    if os.environ.get("VOYAGER_MEMGRAPH_THROWAWAY") != "1":
        print(
            "[REFUSED] Set VOYAGER_MEMGRAPH_THROWAWAY=1 and pass --uri for a "
            "disposable Memgraph instance; the shared instance must not be probed.",
            file=sys.stderr,
        )
        return 2
    uri = args.uri
    if not uri:
        print(
            "[REFUSED] --uri is required and has no default; pass the Bolt URI of "
            "a disposable Memgraph instance.",
            file=sys.stderr,
        )
        return 2
    required = os.environ.get("VOYAGER_LIVE_REQUIRED") == "1"

    reachable, detail = port_reachable(uri)
    if not reachable:
        msg = f"Memgraph unreachable at {detail}"
        if required:
            print(f"[FAIL] {msg} (VOYAGER_LIVE_REQUIRED=1)", file=sys.stderr)
            return 1
        print(f"[SKIP] {msg}")
        return 0

    try:
        from neo4j import GraphDatabase
    except ImportError as error:
        if required:
            print(
                f"[FAIL] neo4j driver required for Memgraph sweep: {error}",
                file=sys.stderr,
            )
            return 1
        print(f"[SKIP] neo4j driver unavailable: {error}")
        return 0

    user = os.environ.get("MEMGRAPH_USER", "")
    password = os.environ.get("MEMGRAPH_PASSWORD", "")
    auth = (user, password) if user or password else None

    candidates = {
        code_point
        for code_point in range(0x110000)
        if unicodedata.category(chr(code_point)) in CATEGORIES
        # A bare carriage return (U+000D without a following U+000A) crashes
        # Memgraph 3.14.0, so skip it and never send it in a probe.
        and code_point != 0x0D
    }
    expected_ws = {
        0x09,
        0x0A,
        0x0B,
        0x0C,
        0x1C,
        0x1D,
        0x1E,
        0x1F,
        0x20,
        0x00A0,
        0x1680,
        0x180E,
        *range(0x2000, 0x200B),
        0x2028,
        0x2029,
        0x202F,
        0x205F,
        0x3000,
    }
    expected_ws &= candidates

    driver = GraphDatabase.driver(uri, auth=auth, connection_timeout=3.0)
    try:
        driver.verify_connectivity()
        mg_ws = {cp for cp in sorted(candidates) if memgraph_accepts_sep(driver, cp)}
        sep_0x1c_0x1f = {cp for cp in range(0x1C, 0x20) if memgraph_accepts_sep(driver, cp)}
        edges = {
            "non_nested_block_comment": probe_edge(driver, "/* /* */ RETURN 1 AS x"),
            "nested_block_comment": probe_edge(driver, "/* /* */ */ RETURN 1 AS x"),
            "doubled_backtick": probe_edge(driver, "RETURN 1 AS `a``b`"),
            "single_quote_backslash": probe_edge(driver, r"RETURN 'a\'b' AS x"),
            "single_quote_doubled": probe_edge(driver, "RETURN 'a''b' AS x"),
            "unicode_ident": probe_edge(driver, "RETURN 1 AS \u00dcser"),
        }
    except Exception as exc:
        if required:
            print(f"[FAIL] Memgraph sweep error: {exc}", file=sys.stderr)
            return 1
        print(f"[SKIP] Memgraph connection failed at {uri}: {exc}")
        return 0
    finally:
        driver.close()

    missing_from_expected = expected_ws - mg_ws
    extra_in_memgraph = mg_ws - expected_ws

    print(f"Memgraph URI: {uri}")
    print("Skipped code point (bare carriage return): U+000D")
    print(f"Candidate code points (Cf/Zs/Zl/Zp/Cc): {len(candidates)}")
    print(f"Memgraph whitespace set ({len(mg_ws)}): {format_points(mg_ws)}")
    print(f"0x1C..=0x1F accepted: {format_points(sep_0x1c_0x1f)}")
    print(f"Missing from pinned set: {format_points(missing_from_expected)}")
    print(f"Extra in Memgraph set: {format_points(extra_in_memgraph)}")
    for name, (ok, info) in edges.items():
        status = "OK" if ok else "ERR"
        print(f"Edge[{name}]: {status} -> {info}")

    if missing_from_expected or extra_in_memgraph:
        print(
            "FAIL: Memgraph whitespace set diverged from the pinned engine set",
            file=sys.stderr,
        )
        return 1
    if sep_0x1c_0x1f != set(range(0x1C, 0x20)):
        print(
            f"FAIL: Memgraph 0x1C..=0x1F acceptance changed: {format_points(sep_0x1c_0x1f)}",
            file=sys.stderr,
        )
        return 1

    expected_ok_edges = {
        "non_nested_block_comment": "[{'x': 1}]",
        "doubled_backtick": "[{'a`b': 1}]",
        "single_quote_backslash": "[{'x': \"a'b\"}]",
        "unicode_ident": "[{'Üser': 1}]",
    }
    for edge_name, expected_repr in expected_ok_edges.items():
        if edges[edge_name] != (True, expected_repr):
            print(
                f"FAIL: Memgraph edge {edge_name!r} expected (True, {expected_repr!r}), got {edges[edge_name]!r}",
                file=sys.stderr,
            )
            return 1
    for edge_name in ("nested_block_comment", "single_quote_doubled"):
        if edges[edge_name][0]:
            print(
                f"FAIL: Memgraph edge {edge_name!r} expected error, got {edges[edge_name]!r}",
                file=sys.stderr,
            )
            return 1

    print("PASS: Memgraph lexical sweep completed")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
