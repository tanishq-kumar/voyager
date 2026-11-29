"""DuckDB bridge accepts positional (list/tuple) parameters as well as mappings.

DB-API statements written with ``?`` placeholders are a documented DuckDB
escape hatch, so the bridge adapts a sequence element by element instead of
assuming a parameter dictionary.
"""

from __future__ import annotations

from typing import Any

import pytest
from voyager_ogm.bridge import AsyncDuckDbBridge, DuckDbBridge

pytest.importorskip("duckdb")


def _stream_rows(stream: Any) -> list[dict[str, Any]]:
    rows: list[dict[str, Any]] = []
    try:
        while True:
            chunk = stream.next_batch()
            if chunk is None:
                return rows
            rows.extend(chunk.to_dicts())
    finally:
        stream.close()


def test_duckdb_sync_execute_accepts_list_and_tuple_parameters() -> None:
    """Sync execute binds ``?`` placeholders from a list and from a tuple."""
    import duckdb

    bridge = DuckDbBridge(duckdb.connect(":memory:"))
    try:
        bridge.execute("CREATE TABLE t (id INTEGER, name VARCHAR)")
        bridge.execute("INSERT INTO t VALUES (?, ?)", [1, "Alice"])
        bridge.execute("INSERT INTO t VALUES (?, ?)", (2, "Bob"))

        assert bridge.execute("SELECT id, name FROM t ORDER BY id") == [
            {"id": 1, "name": "Alice"},
            {"id": 2, "name": "Bob"},
        ]
    finally:
        bridge.close()


def test_duckdb_sync_stream_accepts_list_parameters() -> None:
    """Sync stream binds positional parameters on its child cursor."""
    import duckdb

    bridge = DuckDbBridge(duckdb.connect(":memory:"))
    try:
        bridge.execute("CREATE TABLE t AS SELECT i FROM range(1, 6) AS t(i)")
        stream = bridge.stream("SELECT i FROM t WHERE i > ? ORDER BY i", [2], fetch_size=1)
        assert _stream_rows(stream) == [{"i": 3}, {"i": 4}, {"i": 5}]
    finally:
        bridge.close()


@pytest.mark.asyncio
async def test_duckdb_async_execute_and_stream_accept_list_parameters() -> None:
    """Async execute and stream forward positional parameters to the sync bridge."""
    import duckdb

    bridge = AsyncDuckDbBridge(duckdb.connect(":memory:"))
    try:
        await bridge.execute("CREATE TABLE t (id INTEGER, name VARCHAR)")
        await bridge.execute("INSERT INTO t VALUES (?, ?)", [1, "Alice"])
        await bridge.execute("INSERT INTO t VALUES (?, ?)", (2, "Bob"))
        assert await bridge.execute("SELECT name FROM t WHERE id > ? ORDER BY id", [0]) == [
            {"name": "Alice"},
            {"name": "Bob"},
        ]

        stream = await bridge.stream(
            "SELECT name FROM t WHERE id > ? ORDER BY id", [0], fetch_size=1
        )
        rows: list[dict[str, Any]] = []
        try:
            while True:
                chunk = await stream.next_batch()
                if chunk is None:
                    break
                rows.extend(chunk.to_dicts())
        finally:
            await stream.close()
        assert rows == [{"name": "Alice"}, {"name": "Bob"}]
    finally:
        await bridge.close()


def test_duckdb_mapping_parameters_still_work() -> None:
    """Named ``$param`` placeholders keep using a mapping."""
    import duckdb

    bridge = DuckDbBridge(duckdb.connect(":memory:"))
    try:
        assert bridge.execute("SELECT $name AS name", {"name": "Alice"}) == [{"name": "Alice"}]
    finally:
        bridge.close()
