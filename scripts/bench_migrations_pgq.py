"""Timing script for a long table-changing migration chain on PostgreSQL SQL/PGQ.

It measures offline plan compilation and, with ``--live``, applying the same
100-revision chain to PostgreSQL 19. The live run uses a unique ``zz_pgq531_``
prefix per invocation and removes everything afterwards, including when a step
fails. It also takes the same cross-process lock file as the Rust PG19 live
migration tests, so it never drops another run's migration bookkeeping tables.

Usage:
    uv run --no-sync python scripts/bench_migrations_pgq.py
    uv run --no-sync python scripts/bench_migrations_pgq.py --live
    uv run --no-sync python scripts/bench_migrations_pgq.py --live --revisions 100

Set ``VOYAGER_TEST_HOST`` to point at the PostgreSQL 19 host (defaults to
``127.0.0.1``).
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import tempfile
import time
from pathlib import Path

from voyager_ogm import MigrationRunner, plan_migrations_offline

PREFIX_BASE = "zz_pgq531_bench"
HOST = os.environ.get("VOYAGER_TEST_HOST", "127.0.0.1")
BASE = f"postgresql://postgres:voyagerpass123@{HOST}:5456/voyager_graph"
PG19_LOCK_FILE = "voyager-live-pg19-migrate.lock"


class Pg19TestLock:
    """Cross-process lock shared with ``crates/voyager-cli/tests/live_migrate.rs``."""

    def __init__(self) -> None:
        self.path = Path(tempfile.gettempdir()) / PG19_LOCK_FILE
        self._held = False

    def __enter__(self) -> Pg19TestLock:
        for _ in range(240):
            try:
                fd = os.open(self.path, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
                os.close(fd)
                self._held = True
                return self
            except FileExistsError:
                try:
                    if time.time() - self.path.stat().st_mtime > 120:
                        self.path.unlink(missing_ok=True)
                        continue
                except FileNotFoundError:
                    continue
                time.sleep(0.25)
        self.path.unlink(missing_ok=True)
        fd = os.open(self.path, os.O_CREAT | os.O_EXCL | os.O_WRONLY)
        os.close(fd)
        self._held = True
        return self

    def __exit__(self, *_exc: object) -> None:
        if self._held:
            self.path.unlink(missing_ok=True)
            self._held = False


def run_prefix() -> str:
    return f"{PREFIX_BASE}_{os.getpid()}_{int(time.time() * 1000)}"


def table_name(prefix: str, index: int) -> str:
    return f"{prefix}_{index:03d}"


def write_chain(directory: Path, count: int, prefix: str) -> None:
    directory.mkdir(parents=True, exist_ok=True)
    parent: str | None = None
    for index in range(count):
        revision_id = f"{index:04d}_node"
        table = table_name(prefix, index)
        revision = {
            "schema_version": 1,
            "id": revision_id,
            "parent": parent,
            "description": f"create {table}",
            "upgrade": [
                {
                    "kind": "create_node",
                    "name": table,
                    "labels": [table],
                    "primary_key": "id",
                    "properties": {"id": {"type": "INTEGER", "primary_key": True}},
                }
            ],
            "downgrade": [
                {
                    "kind": "drop_node",
                    "name": table,
                    "labels": [table],
                    "primary_key": "id",
                    "properties": {"id": {"type": "INTEGER", "primary_key": True}},
                }
            ],
        }
        (directory / f"{revision_id}.json").write_text(
            json.dumps(revision, indent=2) + "\n", encoding="utf-8"
        )
        parent = revision_id


def count_graph_statements(plan: dict) -> tuple[int, int]:
    creates = 0
    alters = 0
    for revision in plan["revisions"]:
        for step in revision["steps"]:
            for statement in step["statements"]:
                upper = statement.upper()
                if "CREATE PROPERTY GRAPH" in upper:
                    creates += 1
                if upper.startswith("ALTER PROPERTY GRAPH"):
                    alters += 1
    return creates, alters


def offline(directory: Path, count: int, prefix: str) -> dict:
    graph = f"{prefix}_graph"
    start = time.perf_counter()
    plan = plan_migrations_offline(directory, "postgresql", graph_name=graph)
    elapsed = time.perf_counter() - start
    creates, alters = count_graph_statements(plan)
    return {
        "seconds": round(elapsed, 4),
        "revisions": count,
        "create_property_graph": creates,
        "alter_property_graph": alters,
        "statements": sum(
            len(step["statements"]) for revision in plan["revisions"] for step in revision["steps"]
        ),
        "plan_bytes": len(json.dumps(plan)),
    }


def cleanup(prefix: str, count: int) -> None:
    import psycopg

    graph = f"{prefix}_graph"
    conn = psycopg.connect(
        host=HOST,
        port=5456,
        user="postgres",
        password="voyagerpass123",
        dbname="voyager_graph",
        autocommit=True,
    )
    try:
        cur = conn.cursor()
        cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph} CASCADE")
        for index in range(count):
            cur.execute(f"DROP TABLE IF EXISTS {table_name(prefix, index)} CASCADE")
        # Safe because the caller holds the shared PG19 test lock.
        for table in (
            "__voyager_migrations",
            "__voyager_migration_lock",
            "__voyager_migration_progress",
        ):
            cur.execute(f'DROP TABLE IF EXISTS "{table}" CASCADE')
    finally:
        conn.close()


def live(directory: Path, count: int, prefix: str) -> dict:
    import psycopg

    graph = f"{prefix}_graph"
    uri = f"{BASE}?graph={graph}"
    with Pg19TestLock():
        cleanup(prefix, count)
        try:
            runner = MigrationRunner(uri, directory)
            start = time.perf_counter()
            result = runner.upgrade()
            elapsed = time.perf_counter() - start
            creates, alters = count_graph_statements(result["plan"])

            conn = psycopg.connect(
                host=HOST,
                port=5456,
                user="postgres",
                password="voyagerpass123",
                dbname="voyager_graph",
                autocommit=True,
            )
            try:
                cur = conn.cursor()
                for index in range(count):
                    table = table_name(prefix, index)
                    cur.execute(
                        f'SELECT * FROM GRAPH_TABLE ({graph} MATCH (a IS "{table}") COLUMNS (a.id AS "id"))'
                    )
                    assert cur.fetchall() == [], table
            finally:
                conn.close()
            return {
                "seconds": round(elapsed, 4),
                "revisions": len(result["applied_revisions"]),
                "executed_statements": result["executed_statements"],
                "create_property_graph": creates,
                "alter_property_graph": alters,
                "plan_hash": result["plan"]["plan_hash"],
            }
        finally:
            cleanup(prefix, count)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--live", action="store_true", help="also apply the chain to PG19")
    parser.add_argument("--revisions", type=int, default=100)
    args = parser.parse_args()

    prefix = run_prefix()
    directory = Path(tempfile.mkdtemp(prefix="voyager-mig-bench-531-"))
    try:
        write_chain(directory, args.revisions, prefix)
        print("offline:", json.dumps(offline(directory, args.revisions, prefix)))
        if args.live:
            print("live:", json.dumps(live(directory, args.revisions, prefix)))
    finally:
        shutil.rmtree(directory, ignore_errors=True)


if __name__ == "__main__":
    main()
