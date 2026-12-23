#!/usr/bin/env python3
r"""Sweep live Memgraph whitespace, comment, and quote lexical rules.

Every code point in the Unicode `Cf`, `Zs`, `Zl`, `Zp`, and `Cc` general
categories is tested against a disposable Memgraph server via Bolt.

The sweep refuses to run unless `VOYAGER_MEMGRAPH_THROWAWAY=1` is set and
an explicit `--uri` is supplied. Memgraph 3.14.0 exits with status 139 on
the bare-CR comment probes (`// comment\rRETURN 1 AS x`), so only run this
against a throwaway container, never against the shared `127.0.0.1:7688`
instance.

Skips cleanly with exit code 0 when the disposable Memgraph is unreachable
unless `VOYAGER_LIVE_REQUIRED=1` is set in the environment.

Run against a disposable container with the project virtualenv:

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


def memgraph_accepts_sep(session, code_point: int, neo4j_err_cls: type[BaseException]) -> bool:
    """Return True when `RETURN<cp>1 AS x` executes and returns `[{'x': 1}]`."""
    ch = chr(code_point)
    try:
        rows = [dict(r) for r in session.run(f"RETURN{ch}1 AS x")]
        return rows == [{"x": 1}]
    except neo4j_err_cls:
        return False


def probe_edge(session, query: str, neo4j_err_cls: type[BaseException]) -> tuple[bool, str]:
    """Execute one probe query and return `(ok, repr_or_error)`."""
    try:
        rows = [dict(r) for r in session.run(query)]
        return True, repr(rows)
    except neo4j_err_cls as exc:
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
        from neo4j.exceptions import Neo4jError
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
    }
    unicode_ws_baseline = {
        cp
        for cp in candidates
        if (chr(cp).isspace() and cp not in range(0x1C, 0x20)) or cp in {0x0B, 0x0C}
    }

    driver = GraphDatabase.driver(uri, auth=auth, connection_timeout=3.0)
    try:
        driver.verify_connectivity()
        with driver.session() as session:
            mg_ws = {
                cp for cp in sorted(candidates) if memgraph_accepts_sep(session, cp, Neo4jError)
            }
            sep_0x1c_0x1f = {
                cp for cp in range(0x1C, 0x20) if memgraph_accepts_sep(session, cp, Neo4jError)
            }
            edges = {
                "cr_line_comment_eof": probe_edge(session, "// comment\rRETURN 1 AS x", Neo4jError),
                "cr_line_comment_then_nl": probe_edge(
                    session, "// comment\rRETURN 1 AS x\nRETURN 2 AS y", Neo4jError
                ),
                "non_nested_block_comment": probe_edge(
                    session, "/* /* */ RETURN 1 AS x", Neo4jError
                ),
                "nested_block_comment": probe_edge(
                    session, "/* /* */ */ RETURN 1 AS x", Neo4jError
                ),
                "doubled_backtick": probe_edge(session, "RETURN 1 AS `a``b`", Neo4jError),
                "single_quote_backslash": probe_edge(session, r"RETURN 'a\'b' AS x", Neo4jError),
                "single_quote_doubled": probe_edge(session, "RETURN 'a''b' AS x", Neo4jError),
                "unicode_ident": probe_edge(session, "RETURN 1 AS \u00dcser", Neo4jError),
            }
    except Exception as exc:
        if required:
            print(f"[FAIL] Memgraph sweep error: {exc}", file=sys.stderr)
            return 1
        print(f"[SKIP] Memgraph connection failed at {uri}: {exc}")
        return 0
    finally:
        driver.close()

    missing_from_baseline = mg_ws - unicode_ws_baseline
    extra_in_baseline = unicode_ws_baseline - mg_ws

    print(f"Memgraph URI: {uri}")
    print(f"Candidate code points (Cf/Zs/Zl/Zp/Cc): {len(candidates)}")
    print(f"Memgraph whitespace set ({len(mg_ws)}): {format_points(mg_ws)}")
    print(f"0x1C..=0x1F accepted: {format_points(sep_0x1c_0x1f)}")
    print(f"Missing from Unicode baseline: {format_points(missing_from_baseline)}")
    print(f"Extra in Unicode baseline: {format_points(extra_in_baseline)}")
    for name, (ok, info) in edges.items():
        status = "OK" if ok else "ERR"
        print(f"Edge[{name}]: {status} -> {info}")

    if missing_from_baseline or extra_in_baseline:
        print(
            "FAIL: Memgraph whitespace set diverged from expected Unicode baseline",
            file=sys.stderr,
        )
        return 1
    if sep_0x1c_0x1f:
        print(
            f"FAIL: Memgraph unexpectedly accepted 0x1C..=0x1F: {format_points(sep_0x1c_0x1f)}",
            file=sys.stderr,
        )
        return 1

    expected_ok_edges = {
        "cr_line_comment_eof": "[{'x': 1}]",
        "cr_line_comment_then_nl": "[{'x': 1}]",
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
