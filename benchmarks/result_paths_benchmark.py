#!/usr/bin/env python3
"""Result-path benchmark suite across engines, backends, shapes, and row counts.

Compares Voyager OGM's Python result paths on identical queries and datasets:
  1. ``exec_dicts``    -- ``ExecutionResult`` materialized via ``.all()`` (``list[dict]``)
  2. ``mappings``      -- ``result.mappings().all()``
  3. ``scalars``       -- ``result.scalars().all()``
  4. ``stream_dicts``  -- ``session.stream(..., as_format="dicts")`` incremental batches
  5. ``stream_polars`` -- ``session.stream(..., as_format="polars")`` incremental batches
  6. ``to_arrow``      -- ``session.execute_to_arrow(...)``
  7. ``to_polars``     -- ``session.execute_to_polars(...)``
  8. Typed model hydration with ``enable_identity_map=True`` vs ``False``:
     - ``rel_hydrate_idmap_on`` / ``rel_hydrate_idmap_off`` via ``RelationshipManager.filter()``
     - ``from_graph_node_idmap_on`` / ``from_graph_node_idmap_off`` via ``Node.from_graph_node()``
     - ``query_model_idmap_on`` / ``query_model_idmap_off`` via ``session.query(Model).all()``
       projecting declared scalar columns and hydrating model instances

Every measurement runs in an isolated worker subprocess so peak RSS deltas
(``ru_maxrss`` and ``VmRSS``) are uncontaminated by earlier paths. Memory metrics
(peak RSS delta, live RSS delta, post-GC unreleased RSS delta, ``tracemalloc`` peak)
are captured in an isolated pass, followed by warmed timing passes with
``tracemalloc`` disabled so allocation-hook overhead never skews wall/CPU time.
"""

from __future__ import annotations

import argparse
import gc
import json
import math
import os
import platform
import resource
import shutil
import statistics
import subprocess
import sys
import tempfile
import time
import tracemalloc
from dataclasses import asdict, dataclass, replace
from datetime import UTC, datetime
from pathlib import Path
from typing import LiteralString, Protocol, cast

import polars as pl
import pyarrow as pa
from voyager_ogm import (
    CompiledQuery,
    Field,
    GraphNode,
    Mapped,
    Node,
    Query,
    Relationship,
    RelationshipTo,
    Session,
    map_,
    node,
    relationship,
)
from voyager_ogm.relationships import RelationshipManager

# ---------------------------------------------------------------------------
# Constants and Engine Configuration
# ---------------------------------------------------------------------------

PREFIX = "zz_b640_"
DEFAULT_OUTPUT = Path("benchmarks/result_paths_results.json")
DEFAULT_WORKER_TIMEOUT_S = 1_800.0
WIDE_EXTRA_COUNT = 27  # 5 core columns + 27 extra = 32 columns total
DEFAULT_FETCH_SIZE = 4_000
MAX_RUN_ID_LENGTH = 24  # keeps every derived PostgreSQL identifier under 63 bytes
RUN_ID_CHARS = frozenset("abcdefghijklmnopqrstuvwxyz0123456789_")

ALL_PATHS: tuple[str, ...] = (
    "exec_dicts",
    "mappings",
    "scalars",
    "stream_dicts",
    "stream_polars",
    "to_arrow",
    "to_polars",
    "rel_hydrate_idmap_on",
    "rel_hydrate_idmap_off",
    "from_graph_node_idmap_on",
    "from_graph_node_idmap_off",
    "query_model_idmap_on",
    "query_model_idmap_off",
)

CORE_ENGINES: tuple[str, ...] = ("neo4j", "pg19", "duckpgq")
ALL_ENGINES: tuple[str, ...] = ("neo4j", "pg19", "duckpgq", "memgraph", "falkordb", "age")
ALL_SHAPES: tuple[str, ...] = ("narrow", "wide", "nested")


@dataclass(frozen=True)
class RunContext:
    """Per-run fixture namespace recorded in the raw JSON."""

    run_id: str
    prefix: str
    graph_name: str

    def label(self, handle: str) -> str:
        """Returns a run-scoped Cypher label."""
        return f"{self.prefix}{handle}"

    def object_name(self, handle: str) -> str:
        """Returns a run-scoped SQL table/index name."""
        return f"{self.prefix}{handle}"


def make_run_context(run_id: str | None) -> RunContext:
    """Builds the per-run fixture suffix; a fresh one is generated when omitted."""
    generated = f"{datetime.now(UTC):%Y%m%d_%H%M%S}_{os.urandom(2).hex()}"
    resolved = (run_id or generated).lower()
    if any(char not in RUN_ID_CHARS for char in resolved):
        raise SystemExit("--run-id must contain only ASCII letters, digits, and underscores")
    if len(resolved) > MAX_RUN_ID_LENGTH:
        raise SystemExit(f"--run-id must be at most {MAX_RUN_ID_LENGTH} characters")
    prefix = f"{PREFIX}{resolved}_"
    return RunContext(run_id=resolved, prefix=prefix, graph_name=f"{prefix}graph")


DEFAULT_RUN = make_run_context("default")


@dataclass(frozen=True)
class EngineConfig:
    """Connection and dialect configuration for one benchmark engine."""

    name: str
    uri: str
    dialect: str
    graph_name: str | None
    lanes: tuple[str, ...]
    ping_statement: str
    supports_graph_entities: bool


ENGINE_CONFIGS: dict[str, EngineConfig] = {
    "neo4j": EngineConfig(
        name="neo4j",
        uri="bolt://neo4j:voyagerpass123@127.0.0.1:7687",
        dialect="cypher",
        graph_name=None,
        lanes=("native", "bridge"),
        ping_statement="RETURN 1 AS ok",
        supports_graph_entities=True,
    ),
    "pg19": EngineConfig(
        name="pg19",
        uri="postgresql://postgres:voyagerpass123@127.0.0.1:5456/voyager_graph",
        dialect="sql_pgq",
        graph_name=None,
        lanes=("native", "bridge"),
        ping_statement="SELECT 1 AS ok",
        supports_graph_entities=False,
    ),
    "duckpgq": EngineConfig(
        name="duckpgq",
        uri="duckdb://:memory:",
        dialect="duckpgq",
        graph_name=None,
        lanes=("bridge",),
        ping_statement="SELECT 1 AS ok",
        supports_graph_entities=False,
    ),
    "memgraph": EngineConfig(
        name="memgraph",
        uri="memgraph://127.0.0.1:7688",
        dialect="memgraph",
        graph_name=None,
        lanes=("native", "bridge"),
        ping_statement="RETURN 1 AS ok",
        supports_graph_entities=True,
    ),
    "falkordb": EngineConfig(
        name="falkordb",
        uri="falkordb://127.0.0.1:6379",
        dialect="falkordb",
        graph_name=None,
        lanes=("native", "bridge"),
        ping_statement="RETURN 1 AS ok",
        supports_graph_entities=True,
    ),
    "age": EngineConfig(
        name="age",
        uri="age://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph",
        dialect="age",
        graph_name=None,
        lanes=("native", "bridge"),
        ping_statement="SELECT 1 AS ok",
        supports_graph_entities=True,
    ),
}


def engine_config(engine: str, ctx: RunContext) -> EngineConfig:
    """Returns the engine config with this run's graph/table namespace applied."""
    cfg = ENGINE_CONFIGS[engine]
    if cfg.name == "falkordb":
        # FalkorDB selects its graph from the URI path on both the native driver and
        # the Python bridge; Session.graph_name alone is not enough for the native side.
        return replace(
            cfg,
            uri=f"falkordb://127.0.0.1:6379/{ctx.graph_name}",
            graph_name=ctx.graph_name,
        )
    if cfg.name in ("pg19", "duckpgq", "age"):
        return replace(cfg, graph_name=ctx.graph_name)
    return cfg


# ---------------------------------------------------------------------------
# OGM Models (prefixed with zz_b640_)
# ---------------------------------------------------------------------------


@node(label="zz_b640_Item")
class ZzB640Item(Node):
    """Benchmark node with 32 scalar properties and a tag list."""

    item_id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    score: Mapped[float] = Field()
    active: Mapped[bool] = Field()
    tags: Mapped[list[str]] = Field()
    c01: Mapped[int] = Field()
    c02: Mapped[float] = Field()
    c03: Mapped[str] = Field()
    c04: Mapped[bool] = Field()
    c05: Mapped[int] = Field()
    c06: Mapped[float] = Field()
    c07: Mapped[str] = Field()
    c08: Mapped[bool] = Field()
    c09: Mapped[int] = Field()
    c10: Mapped[float] = Field()
    c11: Mapped[str] = Field()
    c12: Mapped[bool] = Field()
    c13: Mapped[int] = Field()
    c14: Mapped[float] = Field()
    c15: Mapped[str] = Field()
    c16: Mapped[bool] = Field()
    c17: Mapped[int] = Field()
    c18: Mapped[float] = Field()
    c19: Mapped[str] = Field()
    c20: Mapped[bool] = Field()
    c21: Mapped[int] = Field()
    c22: Mapped[float] = Field()
    c23: Mapped[str] = Field()
    c24: Mapped[bool] = Field()
    c25: Mapped[int] = Field()
    c26: Mapped[float] = Field()
    c27: Mapped[str] = Field()


@relationship(type_name="ZZ_B640_LINKS")
class ZzB640Links(Relationship):
    """Benchmark relationship between items."""

    weight: Mapped[float] = Field()
    note: Mapped[str] = Field()


@node(label="zz_b640_Target")
class ZzB640Target(Node):
    """Lightweight target model for RelationshipManager hydration benchmarks."""

    item_id: Mapped[int] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    score: Mapped[float] = Field()
    active: Mapped[bool] = Field()


@node(label="zz_b640_Source")
class ZzB640Source(Node):
    """Root source model linking to benchmark target nodes."""

    source_id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    targets: RelationshipTo[ZzB640Target] = RelationshipTo(
        target="ZzB640Target", rel_type="ZZ_B640_NAV"
    )


def apply_run_labels(ctx: RunContext) -> None:
    """Re-labels the benchmark models so every run owns a disjoint label set."""
    for model, handle in (
        (ZzB640Item, "Item"),
        (ZzB640Target, "Target"),
        (ZzB640Source, "Source"),
    ):
        label = ctx.label(handle)
        model.__labels__ = [label]
        model._cached_labels = [label]
        model._cached_label = label
        model.register_schema()


# ---------------------------------------------------------------------------
# System / Noise / Memory Helpers
# ---------------------------------------------------------------------------


class _Closable(Protocol):
    """Minimal protocol for closeable database connection handles."""

    def close(self) -> None: ...


def _read_vm_rss_bytes() -> int:
    """Reads current process resident set size (VmRSS) from /proc/self/status."""
    status_path = Path("/proc/self/status")
    if status_path.exists():
        for line in status_path.read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                parts = line.split()
                if len(parts) >= 2:
                    return int(parts[1]) * 1024
    return _read_ru_maxrss_bytes()


def _read_ru_maxrss_bytes() -> int:
    """Reads process peak resident set size via resource.getrusage."""
    usage = resource.getrusage(resource.RUSAGE_SELF)
    # On Linux ru_maxrss is in KiB; on macOS it is in bytes.
    if sys.platform == "darwin":
        return int(usage.ru_maxrss)
    return int(usage.ru_maxrss) * 1024


def wait_for_rust_builds(
    poll_interval_s: float = 2.0, timeout_s: float = 600.0
) -> dict[str, object]:
    """Polls pgrep until no cargo, rustc, or maturin process is running."""
    pattern = "cargo|rustc|maturin"
    start = time.monotonic()
    seen_procs: set[str] = set()
    polls = 0
    while True:
        polls += 1
        proc = subprocess.run(
            ["pgrep", "-xa", pattern],
            capture_output=True,
            text=True,
            check=False,
        )
        lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
        if not lines:
            return {
                "waited_seconds": round(time.monotonic() - start, 3),
                "polls": polls,
                "seen_processes": sorted(seen_procs),
                "timed_out": False,
            }
        for line in lines:
            parts = line.split(maxsplit=1)
            cmd_name = parts[1].split()[0] if len(parts) > 1 else parts[0]
            seen_procs.add(Path(cmd_name).name)
        if time.monotonic() - start >= timeout_s:
            return {
                "waited_seconds": round(time.monotonic() - start, 3),
                "polls": polls,
                "seen_processes": sorted(seen_procs),
                "timed_out": True,
            }
        time.sleep(poll_interval_s)


def _summarize(values: list[float]) -> dict[str, float]:
    """Computes median, spread (IQR, min, max, stdev), mean, and p95."""
    ordered = sorted(values)
    n = len(ordered)
    median = statistics.median(ordered)
    if n >= 4:
        qs = statistics.quantiles(ordered, n=4, method="inclusive")
        iqr = qs[2] - qs[0]
    else:
        iqr = ordered[-1] - ordered[0]
    p95_idx = max(0, math.ceil(0.95 * n) - 1)
    stdev = statistics.stdev(ordered) if n >= 2 else 0.0
    return {
        "median": round(median, 4),
        "iqr": round(iqr, 4),
        "min": round(ordered[0], 4),
        "max": round(ordered[-1], 4),
        "p95": round(ordered[p95_idx], 4),
        "mean": round(statistics.mean(ordered), 4),
        "stdev": round(stdev, 4),
    }


def _detect_extension_profile() -> str:
    """Best-effort detection of whether the native Rust extension is debug or release."""
    try:
        import voyager_ogm._voyager_rs as rs_mod

        so_path = getattr(rs_mod, "__file__", None)
        if not so_path:
            return "unknown"
        file_proc = subprocess.run(
            ["file", str(so_path)],
            capture_output=True,
            text=True,
            check=False,
        )
        info = file_proc.stdout.strip()
        if "with debug_info" in info:
            return "dev"
        if "stripped" in info or "not stripped" in info:
            return "release"
        return "unknown"
    except Exception:
        return "unknown"


# ---------------------------------------------------------------------------
# Query Construction (Always via Voyager Fluent / OGM API)
# ---------------------------------------------------------------------------


def build_compiled_query(
    cfg: EngineConfig,
    shape: str,
    row_count: int,
    *,
    entity_only: bool = False,
) -> CompiledQuery:
    """Builds and compiles the benchmark query for the target shape and engine."""
    n = ZzB640Item.alias("n")
    if entity_only:
        q = Query.match(n).return_(n=n).limit(row_count)
        return q.compile(cfg.dialect, graph_name=cfg.graph_name)

    if shape == "narrow":
        q = Query.match(n).return_(item_id=n.item_id, score=n.score).limit(row_count)
        return q.compile(cfg.dialect, graph_name=cfg.graph_name)

    if shape == "wide":
        extra_kwargs = {
            f"c{idx:02d}": getattr(n, f"c{idx:02d}") for idx in range(1, WIDE_EXTRA_COUNT + 1)
        }
        q = (
            Query.match(n)
            .return_(
                item_id=n.item_id,
                name=n.name,
                age=n.age,
                score=n.score,
                active=n.active,
                **extra_kwargs,
            )
            .limit(row_count)
        )
        return q.compile(cfg.dialect, graph_name=cfg.graph_name)

    if shape == "nested":
        m = ZzB640Item.alias("m")
        r = ZzB640Links.alias("r")
        meta_expr = map_(
            {
                "item_id": n.item_id,
                "tags": n.tags,
                "nums": [1, 2, 3],
                "detail": map_({"name": n.name, "active": n.active}),
            }
        )
        if cfg.supports_graph_entities:
            q = (
                Query.match(n)
                .to(r)
                .node(m)
                .return_(n=n, r=r, m=m, tags=n.tags, meta=meta_expr)
                .limit(row_count)
            )
        else:
            q = (
                Query.match(n)
                .to(r)
                .node(m)
                .return_(
                    src_id=n.item_id,
                    dst_id=m.item_id,
                    weight=r.weight,
                    tags=n.tags,
                    meta=meta_expr,
                )
                .limit(row_count)
            )
        return q.compile(cfg.dialect, graph_name=cfg.graph_name)

    raise ValueError(f"Unknown shape: {shape!r}")


# ---------------------------------------------------------------------------
# Seeding & Cleanup per Engine (Always prefixed with zz_b640_)
# ---------------------------------------------------------------------------


def _wide_cypher_props_expr() -> str:
    """Returns Cypher property entries for c01..c27 generated from UNWIND index `i`."""
    parts: list[str] = []
    for idx in range(1, WIDE_EXTRA_COUNT + 1):
        mod = idx % 4
        if mod == 1:
            parts.append(f"c{idx:02d}: (i + {idx}) % 1000")
        elif mod == 2:
            parts.append(f"c{idx:02d}: toFloat((i + {idx}) % 500) * 0.5")
        elif mod == 3:
            parts.append(f"c{idx:02d}: 'val_' + toString((i + {idx}) % 100)")
        else:
            parts.append(f"c{idx:02d}: ((i + {idx}) % 2 = 0)")
    return ", ".join(parts)


def _seed_cypher_server(
    cfg: EngineConfig,
    ctx: RunContext,
    max_rows: int,
    *,
    need_nested: bool,
    need_nav: bool,
    nav_rows: int,
) -> None:
    """Seeds this run's nodes and relationships on Neo4j, Memgraph, or FalkorDB."""
    cleanup_engine(cfg, ctx)
    item_label = ctx.label("Item")
    target_label = ctx.label("Target")
    source_label = ctx.label("Source")
    wide_props = _wide_cypher_props_expr()
    with Session(
        bridge=cfg.uri,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend="native",
    ) as session:
        if cfg.name == "neo4j":
            session.execute(
                f"CREATE INDEX {ctx.object_name('item_id')} IF NOT EXISTS "
                f"FOR (n:{item_label}) ON (n.item_id)"
            )
            session.execute(
                f"CREATE INDEX {ctx.object_name('target_id')} IF NOT EXISTS "
                f"FOR (n:{target_label}) ON (n.item_id)"
            )
            session.execute(
                f"CREATE INDEX {ctx.object_name('source_id')} IF NOT EXISTS "
                f"FOR (n:{source_label}) ON (n.source_id)"
            )
        elif cfg.name == "memgraph":
            session.execute(f"CREATE INDEX ON :{item_label}(item_id)")
            session.execute(f"CREATE INDEX ON :{target_label}(item_id)")
            session.execute(f"CREATE INDEX ON :{source_label}(source_id)")
        elif cfg.name == "falkordb":
            session.execute(f"CREATE INDEX ON :{item_label}(item_id)")
            session.execute(f"CREATE INDEX ON :{target_label}(item_id)")

        batch_size = 20_000 if cfg.name == "neo4j" else 5_000
        for start in range(0, max_rows, batch_size):
            end = min(max_rows - 1, start + batch_size - 1)
            session.execute(
                f"""
                UNWIND range($s, $e) AS i
                CREATE (:{item_label} {{
                    item_id: i,
                    name: 'item_' + toString(i),
                    age: 20 + (i % 60),
                    score: toFloat(i % 1000) * 0.25,
                    active: (i % 2 = 0),
                    tags: ['t' + toString(i % 5), 't' + toString((i + 1) % 5)],
                    {wide_props}
                }})
                """,
                {"s": start, "e": end},
            )

        if need_nested and max_rows >= 2:
            for start in range(0, max_rows, batch_size):
                end = min(max_rows - 1, start + batch_size - 1)
                session.execute(
                    f"""
                    UNWIND range($s, $e) AS i
                    MATCH (a:{item_label} {{item_id: i}}),
                          (b:{item_label} {{item_id: (i + 1) % $total}})
                    CREATE (a)-[:ZZ_B640_LINKS {{weight: toFloat(i % 100) * 0.1, note: 'link_' + toString(i)}}]->(b)
                    """,
                    {"s": start, "e": end, "total": max_rows},
                )

        if need_nav and nav_rows > 0:
            session.execute(f"CREATE (:{source_label} {{source_id: 's0', name: 'root'}})")
            for start in range(0, nav_rows, batch_size):
                end = min(nav_rows - 1, start + batch_size - 1)
                session.execute(
                    f"""
                    UNWIND range($s, $e) AS i
                    CREATE (:{target_label} {{
                        item_id: i,
                        name: 'target_' + toString(i),
                        age: 20 + (i % 60),
                        score: toFloat(i % 1000) * 0.25,
                        active: (i % 2 = 0)
                    }})
                    """,
                    {"s": start, "e": end},
                )
            for start in range(0, nav_rows, batch_size):
                end = min(nav_rows - 1, start + batch_size - 1)
                session.execute(
                    f"""
                    MATCH (src:{source_label} {{source_id: 's0'}})
                    UNWIND range($s, $e) AS i
                    MATCH (tgt:{target_label} {{item_id: i}})
                    CREATE (src)-[:ZZ_B640_NAV]->(tgt)
                    """,
                    {"s": start, "e": end},
                )


def _seed_pg19(
    cfg: EngineConfig,
    ctx: RunContext,
    max_rows: int,
    *,
    need_nested: bool,
    need_nav: bool,
    nav_rows: int,
) -> None:
    """Seeds this run's tables and SQL/PGQ property graph on PostgreSQL 19."""
    import psycopg

    cleanup_engine(cfg, ctx)
    raw_uri = cfg.uri
    item_table = ctx.object_name("item")
    links_table = ctx.object_name("links")
    source_table = ctx.object_name("source")
    target_table = ctx.object_name("target")
    nav_table = ctx.object_name("nav")
    item_label = ctx.label("Item")
    source_label = ctx.label("Source")
    target_label = ctx.label("Target")
    extra_cols_ddl: list[str] = []
    extra_cols_sel: list[str] = []
    for idx in range(1, WIDE_EXTRA_COUNT + 1):
        mod = idx % 4
        if mod == 1:
            extra_cols_ddl.append(f"c{idx:02d} INT NOT NULL")
            extra_cols_sel.append(f"MOD(i + {idx}, 1000)::INT")
        elif mod == 2:
            extra_cols_ddl.append(f"c{idx:02d} DOUBLE PRECISION NOT NULL")
            extra_cols_sel.append(f"(MOD(i + {idx}, 500) * 0.5)::DOUBLE PRECISION")
        elif mod == 3:
            extra_cols_ddl.append(f"c{idx:02d} TEXT NOT NULL")
            extra_cols_sel.append(f"'val_' || MOD(i + {idx}, 100)::TEXT")
        else:
            extra_cols_ddl.append(f"c{idx:02d} BOOLEAN NOT NULL")
            extra_cols_sel.append(f"(MOD(i + {idx}, 2) = 0)")

    with psycopg.connect(raw_uri, autocommit=True) as conn, conn.cursor() as cur:
        create_item_sql = cast(
            LiteralString,
            f"""
            CREATE TABLE {item_table} (
                item_id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                age INT NOT NULL,
                score DOUBLE PRECISION NOT NULL,
                active BOOLEAN NOT NULL,
                tags TEXT[] NOT NULL,
                {", ".join(extra_cols_ddl)}
            );
            """,
        )
        cur.execute(create_item_sql)
        insert_item_sql = cast(
            LiteralString,
            f"""
            INSERT INTO {item_table}
            SELECT
                i,
                'item_' || i::TEXT,
                20 + MOD(i, 60),
                MOD(i, 1000) * 0.25,
                (MOD(i, 2) = 0),
                ARRAY['t' || MOD(i, 5)::TEXT, 't' || MOD(i + 1, 5)::TEXT],
                {", ".join(extra_cols_sel)}
            FROM generate_series(0, %s) AS i;
            """,
        )
        cur.execute(insert_item_sql, (max_rows - 1,))
        cur.execute(
            f"""
            CREATE TABLE {links_table} (
                src_id BIGINT REFERENCES {item_table}(item_id),
                dst_id BIGINT REFERENCES {item_table}(item_id),
                weight DOUBLE PRECISION NOT NULL,
                note TEXT NOT NULL,
                PRIMARY KEY (src_id, dst_id)
            );
            """
        )
        if need_nested and max_rows >= 2:
            cur.execute(
                f"""
                INSERT INTO {links_table}
                SELECT
                    i,
                    MOD(i + 1, %s),
                    MOD(i, 100) * 0.1,
                    'link_' || i::TEXT
                FROM generate_series(0, %s) AS i;
                """,
                (max_rows, max_rows - 1),
            )

        cur.execute(
            f"CREATE TABLE {source_table} (source_id TEXT PRIMARY KEY, name TEXT NOT NULL);"
        )
        cur.execute(
            f"""
            CREATE TABLE {target_table} (
                item_id BIGINT PRIMARY KEY,
                name TEXT NOT NULL,
                age INT NOT NULL,
                score DOUBLE PRECISION NOT NULL,
                active BOOLEAN NOT NULL
            );
            """
        )
        cur.execute(
            f"""
            CREATE TABLE {nav_table} (
                nav_src_id TEXT REFERENCES {source_table}(source_id),
                nav_dst_id BIGINT REFERENCES {target_table}(item_id),
                PRIMARY KEY (nav_src_id, nav_dst_id)
            );
            """
        )
        if need_nav and nav_rows > 0:
            cur.execute(f"INSERT INTO {source_table} VALUES ('s0', 'root');")
            cur.execute(
                f"""
                INSERT INTO {target_table}
                SELECT i, 'target_' || i::TEXT, 20 + MOD(i, 60), MOD(i, 1000) * 0.25, (MOD(i, 2) = 0)
                FROM generate_series(0, %s) AS i;
                """,
                (nav_rows - 1,),
            )
            cur.execute(
                f"""
                INSERT INTO {nav_table}
                SELECT 's0', i FROM generate_series(0, %s) AS i;
                """,
                (nav_rows - 1,),
            )

        cur.execute(
            f"""
            CREATE PROPERTY GRAPH {ctx.graph_name}
                VERTEX TABLES (
                    {item_table} LABEL "{item_label}",
                    {source_table} LABEL "{source_label}",
                    {target_table} LABEL "{target_label}"
                )
                EDGE TABLES (
                    {links_table}
                        SOURCE KEY (src_id) REFERENCES {item_table} (item_id)
                        DESTINATION KEY (dst_id) REFERENCES {item_table} (item_id)
                        LABEL "ZZ_B640_LINKS"
                        PROPERTIES (weight, note),
                    {nav_table}
                        SOURCE KEY (nav_src_id) REFERENCES {source_table} (source_id)
                        DESTINATION KEY (nav_dst_id) REFERENCES {target_table} (item_id)
                        LABEL "ZZ_B640_NAV"
                        NO PROPERTIES
                );
            """
        )
        cur.execute(f"ANALYZE {item_table}; ANALYZE {links_table}; ANALYZE {target_table};")


def _seed_duckpgq(
    db_path: Path,
    ctx: RunContext,
    max_rows: int,
    *,
    need_nested: bool,
    need_nav: bool,
    nav_rows: int,
) -> None:
    """Seeds this run's tables and DuckPGQ property graph."""
    import duckdb

    if db_path.exists():
        db_path.unlink()

    item_table = ctx.object_name("item")
    links_table = ctx.object_name("links")
    source_table = ctx.object_name("source")
    target_table = ctx.object_name("target")
    nav_table = ctx.object_name("nav")
    item_label = ctx.label("Item")
    source_label = ctx.label("Source")
    target_label = ctx.label("Target")

    extra_cols_ddl: list[str] = []
    extra_cols_sel: list[str] = []
    for idx in range(1, WIDE_EXTRA_COUNT + 1):
        mod = idx % 4
        if mod == 1:
            extra_cols_ddl.append(f"c{idx:02d} INTEGER")
            extra_cols_sel.append(f"CAST((i + {idx}) % 1000 AS INTEGER)")
        elif mod == 2:
            extra_cols_ddl.append(f"c{idx:02d} DOUBLE")
            extra_cols_sel.append(f"CAST(((i + {idx}) % 500) * 0.5 AS DOUBLE)")
        elif mod == 3:
            extra_cols_ddl.append(f"c{idx:02d} VARCHAR")
            extra_cols_sel.append(f"'val_' || CAST((i + {idx}) % 100 AS VARCHAR)")
        else:
            extra_cols_ddl.append(f"c{idx:02d} BOOLEAN")
            extra_cols_sel.append(f"((i + {idx}) % 2 = 0)")

    con = duckdb.connect(str(db_path))
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
        con.execute(
            f"""
            CREATE TABLE {item_table} (
                item_id BIGINT PRIMARY KEY,
                name VARCHAR,
                age INTEGER,
                score DOUBLE,
                active BOOLEAN,
                tags VARCHAR[],
                {", ".join(extra_cols_ddl)}
            );
            """
        )
        con.execute(
            f"""
            INSERT INTO {item_table}
            SELECT
                i,
                'item_' || CAST(i AS VARCHAR),
                CAST(20 + (i % 60) AS INTEGER),
                CAST((i % 1000) * 0.25 AS DOUBLE),
                (i % 2 = 0),
                ['t' || CAST(i % 5 AS VARCHAR), 't' || CAST((i + 1) % 5 AS VARCHAR)],
                {", ".join(extra_cols_sel)}
            FROM range(0, {max_rows}) AS t(i);
            """
        )
        con.execute(
            f"""
            CREATE TABLE {links_table} (
                src_id BIGINT,
                dst_id BIGINT,
                weight DOUBLE,
                note VARCHAR
            );
            """
        )
        if need_nested and max_rows >= 2:
            con.execute(
                f"""
                INSERT INTO {links_table}
                SELECT
                    i,
                    (i + 1) % {max_rows},
                    CAST((i % 100) * 0.1 AS DOUBLE),
                    'link_' || CAST(i AS VARCHAR)
                FROM range(0, {max_rows}) AS t(i);
                """
            )
        con.execute(f"CREATE TABLE {source_table} (source_id VARCHAR PRIMARY KEY, name VARCHAR);")
        con.execute(
            f"""
            CREATE TABLE {target_table} (
                item_id BIGINT PRIMARY KEY,
                name VARCHAR,
                age INTEGER,
                score DOUBLE,
                active BOOLEAN
            );
            """
        )
        con.execute(f"CREATE TABLE {nav_table} (nav_src_id VARCHAR, nav_dst_id BIGINT);")
        if need_nav and nav_rows > 0:
            con.execute(f"INSERT INTO {source_table} VALUES ('s0', 'root');")
            con.execute(
                f"""
                INSERT INTO {target_table}
                SELECT
                    i,
                    'target_' || CAST(i AS VARCHAR),
                    CAST(20 + (i % 60) AS INTEGER),
                    CAST((i % 1000) * 0.25 AS DOUBLE),
                    (i % 2 = 0)
                FROM range(0, {nav_rows}) AS t(i);
                """
            )
            con.execute(
                f"""
                INSERT INTO {nav_table}
                SELECT 's0', i FROM range(0, {nav_rows}) AS t(i);
                """
            )
        con.execute(
            f"""
            CREATE PROPERTY GRAPH {ctx.graph_name}
                VERTEX TABLES (
                    {item_table} LABEL "{item_label}",
                    {source_table} LABEL "{source_label}",
                    {target_table} LABEL "{target_label}"
                )
                EDGE TABLES (
                    {links_table}
                        SOURCE KEY (src_id) REFERENCES {item_table} (item_id)
                        DESTINATION KEY (dst_id) REFERENCES {item_table} (item_id)
                        LABEL "ZZ_B640_LINKS",
                    {nav_table}
                        SOURCE KEY (nav_src_id) REFERENCES {source_table} (source_id)
                        DESTINATION KEY (nav_dst_id) REFERENCES {target_table} (item_id)
                        LABEL "ZZ_B640_NAV"
                );
            """
        )
    finally:
        con.close()


def _seed_age(
    cfg: EngineConfig,
    ctx: RunContext,
    max_rows: int,
    *,
    need_nested: bool,
    need_nav: bool,
    nav_rows: int,
) -> None:
    """Seeds this run's graph on Apache AGE through explicit ``cypher()`` wrappers."""
    import psycopg

    cleanup_engine(cfg, ctx)
    raw_uri = cfg.uri.replace("age://", "postgresql://", 1)
    item_label = ctx.label("Item")
    target_label = ctx.label("Target")
    source_label = ctx.label("Source")
    wide_props = _wide_cypher_props_expr()
    batch_size = 5_000

    with psycopg.connect(raw_uri, autocommit=True) as conn, conn.cursor() as cur:
        cur.execute("CREATE EXTENSION IF NOT EXISTS age;")
        cur.execute("LOAD 'age';")
        cur.execute("SET search_path = ag_catalog, '$user', public;")
        cur.execute("SELECT ag_catalog.create_graph(%s);", (ctx.graph_name,))

        def run_cypher(body: str, params: dict[str, object] | None = None) -> None:
            payload = json.dumps(params or {})
            # The body is SQL text, so psycopg's `%s` placeholder parser must not see
            # Cypher's modulo operator; only the trailing parameter is a real placeholder.
            escaped_body = body.replace("%", "%%")
            cur.execute(
                f"SELECT * FROM cypher('{ctx.graph_name}', $body$ {escaped_body} $body$, %s)"
                " AS (v agtype)",
                (payload,),
            )

        for start in range(0, max_rows, batch_size):
            end = min(max_rows - 1, start + batch_size - 1)
            run_cypher(
                f"""
                UNWIND range($s, $e) AS i
                CREATE (:{item_label} {{
                    item_id: i,
                    name: 'item_' + toString(i),
                    age: 20 + (i % 60),
                    score: toFloat(i % 1000) * 0.25,
                    active: (i % 2 = 0),
                    tags: ['t' + toString(i % 5), 't' + toString((i + 1) % 5)],
                    {wide_props}
                }})
                """,
                {"s": start, "e": end},
            )
        if need_nested and max_rows >= 2:
            for start in range(0, max_rows, batch_size):
                end = min(max_rows - 1, start + batch_size - 1)
                run_cypher(
                    f"""
                    UNWIND range($s, $e) AS i
                    MATCH (a:{item_label} {{item_id: i}}),
                          (b:{item_label} {{item_id: (i + 1) % $total}})
                    CREATE (a)-[:ZZ_B640_LINKS {{weight: toFloat(i % 100) * 0.1, note: 'link_' + toString(i)}}]->(b)
                    """,
                    {"s": start, "e": end, "total": max_rows},
                )
        if need_nav and nav_rows > 0:
            run_cypher(f"CREATE (:{source_label} {{source_id: 's0', name: 'root'}})")
            for start in range(0, nav_rows, batch_size):
                end = min(nav_rows - 1, start + batch_size - 1)
                run_cypher(
                    f"""
                    UNWIND range($s, $e) AS i
                    CREATE (:{target_label} {{
                        item_id: i,
                        name: 'target_' + toString(i),
                        age: 20 + (i % 60),
                        score: toFloat(i % 1000) * 0.25,
                        active: (i % 2 = 0)
                    }})
                    """,
                    {"s": start, "e": end},
                )
            for start in range(0, nav_rows, batch_size):
                end = min(nav_rows - 1, start + batch_size - 1)
                run_cypher(
                    f"""
                    MATCH (src:{source_label} {{source_id: 's0'}})
                    UNWIND range($s, $e) AS i
                    MATCH (tgt:{target_label} {{item_id: i}})
                    CREATE (src)-[:ZZ_B640_NAV]->(tgt)
                    """,
                    {"s": start, "e": end},
                )


def _drop_postgres_leftovers(raw_uri: str, *, age: bool) -> list[str]:
    """Drops every zz_b640_ graph/table left behind by older runs."""
    import psycopg

    dropped: list[str] = []
    with psycopg.connect(raw_uri, autocommit=True) as conn, conn.cursor() as cur:
        if age:
            cur.execute("LOAD 'age';")
            cur.execute("SET search_path = ag_catalog, '$user', public;")
            cur.execute("SELECT name FROM ag_catalog.ag_graph WHERE name LIKE %s;", (f"{PREFIX}%",))
            for (name,) in cur.fetchall():
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (name,))
                dropped.append(str(name))
            return dropped

        cur.execute(
            "SELECT relname FROM pg_catalog.pg_class WHERE relkind = 'g' AND relname LIKE %s;",
            (f"{PREFIX}%",),
        )
        graphs = [str(r[0]) for r in cur.fetchall()]
        for name in graphs:
            cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{name}";')
            dropped.append(name)
        cur.execute(
            "SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename LIKE %s;",
            (f"{PREFIX}%",),
        )
        tables = [str(r[0]) for r in cur.fetchall()]
        for name in tables:
            cur.execute(f'DROP TABLE IF EXISTS "{name}" CASCADE;')
            dropped.append(name)
    return dropped


def _cleanup_stale(cfg: EngineConfig) -> dict[str, object]:
    """Drops every zz_b640_ fixture on one engine, including older runs."""
    info: dict[str, object] = {"engine": cfg.name, "stale": True, "removed": []}
    removed: list[str] = []

    if cfg.name == "duckpgq":
        info["removed"] = removed
        return info

    if cfg.name == "falkordb":
        import redis

        rc = redis.Redis(host="127.0.0.1", port=6379)
        try:
            graphs = rc.execute_command("GRAPH.LIST")
            for raw in graphs:
                name = raw.decode() if isinstance(raw, bytes) else str(raw)
                if name.startswith(PREFIX):
                    rc.execute_command("GRAPH.DELETE", name)
                    removed.append(name)
        finally:
            rc.close()
        info["removed"] = removed
        return info

    if cfg.name == "pg19":
        removed.extend(_drop_postgres_leftovers(cfg.uri, age=False))
        info["removed"] = removed
        return info

    if cfg.name == "age":
        removed.extend(
            _drop_postgres_leftovers(cfg.uri.replace("age://", "postgresql://", 1), age=True)
        )
        info["removed"] = removed
        return info

    with Session(
        bridge=cfg.uri,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend="native",
    ) as session:
        while True:
            rows = session.execute(
                "MATCH (n) WHERE any(l IN labels(n) WHERE l STARTS WITH $p) "
                "WITH n LIMIT 25000 DETACH DELETE n RETURN count(*) AS deleted",
                {"p": PREFIX},
            ).all()
            deleted = int(rows[0]["deleted"]) if rows else 0
            if deleted == 0:
                break
            removed.append(f"{deleted} nodes")
        if cfg.name == "neo4j":
            index_rows = session.execute("SHOW INDEXES YIELD name").all()
            for row in index_rows:
                name = str(row["name"])
                if name.startswith(PREFIX):
                    session.execute(f"DROP INDEX `{name}` IF EXISTS")
                    removed.append(name)
        else:
            index_rows = session.execute("SHOW INDEX INFO").all()
            for row in index_rows:
                label = str(row.get("label", ""))
                if not label.startswith(PREFIX):
                    continue
                for prop in row.get("property", []) or []:
                    session.execute(f"DROP INDEX ON :{label}({prop})")
                    removed.append(f"{label}.{prop}")
    info["removed"] = removed
    return info


def cleanup_engine(
    cfg: EngineConfig,
    ctx: RunContext,
    duckdb_path: Path | None = None,
    *,
    stale: bool = False,
) -> dict[str, object]:
    """Removes this run's fixtures, or every zz_b640_ fixture when ``stale`` is true."""
    if stale:
        return _cleanup_stale(cfg)

    info: dict[str, object] = {"engine": cfg.name, "run_id": ctx.run_id, "removed": []}
    removed: list[str] = []

    if cfg.name == "duckpgq":
        if duckdb_path is not None and duckdb_path.exists():
            duckdb_path.unlink()
            removed.append(str(duckdb_path))
        info["removed"] = removed
        return info

    if cfg.name == "falkordb":
        import redis

        rc = redis.Redis(host="127.0.0.1", port=6379)
        try:
            try:
                rc.execute_command("GRAPH.DELETE", ctx.graph_name)
                removed.append(ctx.graph_name)
            except redis.ResponseError:
                # Deleting an absent graph is a no-op for a fresh run.
                pass
        finally:
            rc.close()
        info["removed"] = removed
        return info

    if cfg.name == "pg19":
        import psycopg

        with psycopg.connect(cfg.uri, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{ctx.graph_name}";')
            cur.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename LIKE %s;",
                (f"{ctx.prefix}%",),
            )
            for (name,) in cur.fetchall():
                cur.execute(f'DROP TABLE IF EXISTS "{name}" CASCADE;')
                removed.append(str(name))
        info["removed"] = removed
        return info

    if cfg.name == "age":
        import psycopg

        raw_uri = cfg.uri.replace("age://", "postgresql://", 1)
        with psycopg.connect(raw_uri, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute("SET search_path = ag_catalog, '$user', public;")
            cur.execute(
                "SELECT ag_catalog.drop_graph(%s, true) "
                "WHERE EXISTS (SELECT 1 FROM ag_catalog.ag_graph WHERE name = %s);",
                (ctx.graph_name, ctx.graph_name),
            )
            if cur.fetchone() is not None:
                removed.append(ctx.graph_name)
        info["removed"] = removed
        return info

    labels = (ctx.label("Item"), ctx.label("Target"), ctx.label("Source"))
    index_specs = (
        (ctx.object_name("item_id"), ctx.label("Item"), "item_id"),
        (ctx.object_name("target_id"), ctx.label("Target"), "item_id"),
        (ctx.object_name("source_id"), ctx.label("Source"), "source_id"),
    )
    with Session(
        bridge=cfg.uri,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend="native",
    ) as session:
        for label in labels:
            while True:
                rows = session.execute(
                    f"MATCH (n:{label}) WITH n LIMIT 25000 DETACH DELETE n RETURN count(*) AS deleted"
                ).all()
                deleted = int(rows[0]["deleted"]) if rows else 0
                if deleted == 0:
                    break
                removed.append(f"{label}:{deleted}")
        if cfg.name == "neo4j":
            for index_name, _, _ in index_specs:
                session.execute(f"DROP INDEX `{index_name}` IF EXISTS")
                removed.append(index_name)
        else:
            for _, label, prop in index_specs:
                try:
                    session.execute(f"DROP INDEX ON :{label}({prop})")
                    removed.append(f"{label}.{prop}")
                except Exception:
                    continue
    info["removed"] = removed
    return info


def verify_cleanup(
    cfg: EngineConfig, ctx: RunContext, duckdb_path: Path | None = None
) -> dict[str, object]:
    """Verifies that none of this run's nodes, tables, graphs, or indexes remain."""
    if cfg.name == "duckpgq":
        leftovers = [str(duckdb_path)] if duckdb_path is not None and duckdb_path.exists() else []
        return {"engine": cfg.name, "clean": not leftovers, "remaining": leftovers}

    if cfg.name == "falkordb":
        import redis

        rc = redis.Redis(host="127.0.0.1", port=6379)
        try:
            graphs = rc.execute_command("GRAPH.LIST")
            names = [g.decode() if isinstance(g, bytes) else str(g) for g in graphs]
            leftovers = [name for name in names if name.startswith(ctx.prefix)]
            return {"engine": cfg.name, "clean": len(leftovers) == 0, "remaining": leftovers}
        finally:
            rc.close()

    if cfg.name == "pg19":
        import psycopg

        with psycopg.connect(cfg.uri, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute(
                "SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename LIKE %s;",
                (f"{ctx.prefix}%",),
            )
            tbls = [str(r[0]) for r in cur.fetchall()]
            cur.execute(
                "SELECT relname FROM pg_catalog.pg_class WHERE relkind = 'g' AND relname LIKE %s;",
                (f"{ctx.prefix}%",),
            )
            graphs = [str(r[0]) for r in cur.fetchall()]
            return {
                "engine": cfg.name,
                "clean": len(tbls) == 0 and len(graphs) == 0,
                "remaining_tables": tbls,
                "remaining_graphs": graphs,
            }

    if cfg.name == "age":
        import psycopg

        raw_uri = cfg.uri.replace("age://", "postgresql://", 1)
        with psycopg.connect(raw_uri, autocommit=True) as conn, conn.cursor() as cur:
            cur.execute(
                "SELECT name FROM ag_catalog.ag_graph WHERE name LIKE %s;", (f"{ctx.prefix}%",)
            )
            graphs = [str(r[0]) for r in cur.fetchall()]
            return {"engine": cfg.name, "clean": len(graphs) == 0, "remaining_graphs": graphs}

    labels = (ctx.label("Item"), ctx.label("Target"), ctx.label("Source"))
    index_names = (
        ctx.object_name("item_id"),
        ctx.object_name("target_id"),
        ctx.object_name("source_id"),
    )
    with Session(
        bridge=cfg.uri,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend="native",
    ) as session:
        rows = session.execute(
            "MATCH (n) WHERE any(l IN labels(n) WHERE l IN $labels) RETURN count(n) AS cnt",
            {"labels": list(labels)},
        ).all()
        cnt = int(rows[0]["cnt"]) if rows else 0
        if cfg.name == "neo4j":
            index_rows = session.execute("SHOW INDEXES YIELD name").all()
            leftover_indexes = [
                str(row["name"]) for row in index_rows if str(row["name"]) in index_names
            ]
        else:
            index_rows = session.execute("SHOW INDEX INFO").all()
            leftover_indexes = [
                f"{row.get('label')}.{row.get('property')}"
                for row in index_rows
                if str(row.get("label", "")) in labels
            ]
        return {
            "engine": cfg.name,
            "clean": cnt == 0 and not leftover_indexes,
            "remaining_nodes": cnt,
            "remaining_indexes": leftover_indexes,
        }


# ---------------------------------------------------------------------------
# Ping Baseline & Worker Execution
# ---------------------------------------------------------------------------


def measure_ping_baseline(cfg: EngineConfig, lane: str, rounds: int = 20) -> dict[str, object]:
    """Measures round-trip baseline latency for RETURN 1 / SELECT 1."""
    bridge_arg: object = cfg.uri
    con: _Closable | None = None
    if cfg.name == "duckpgq":
        import duckdb

        duck_con = duckdb.connect(":memory:")
        bridge_arg = duck_con
        con = duck_con
    session = Session(
        bridge=bridge_arg,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend=lane,
    )
    try:
        for _ in range(3):
            session.execute(cfg.ping_statement).all()
        samples_ms: list[float] = []
        for _ in range(rounds):
            t0 = time.perf_counter()
            session.execute(cfg.ping_statement).all()
            samples_ms.append((time.perf_counter() - t0) * 1000.0)
        stats = _summarize(samples_ms)
        return {
            "engine": cfg.name,
            "lane": lane,
            "statement": cfg.ping_statement,
            "rounds": rounds,
            "latency_ms": stats,
        }
    finally:
        session.close()
        if con is not None:
            con.close()


def _open_worker_session(
    cfg: EngineConfig,
    lane: str,
    duckdb_path: Path | None,
    *,
    enable_identity_map: bool = False,
) -> tuple[Session, _Closable | None]:
    """Creates a Session for a worker subprocess."""
    if cfg.name == "duckpgq":
        import duckdb

        if duckdb_path is None:
            raise RuntimeError("duckpgq worker requires a DuckDB file path")
        con = duckdb.connect(str(duckdb_path))
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
        session = Session(
            bridge=con,
            dialect=cfg.dialect,
            graph_name=cfg.graph_name,
            backend=lane,
            enable_identity_map=enable_identity_map,
        )
        return session, con

    session = Session(
        bridge=cfg.uri,
        dialect=cfg.dialect,
        graph_name=cfg.graph_name,
        backend=lane,
        enable_identity_map=enable_identity_map,
    )
    return session, None


def _execute_path_once(
    session: Session,
    cfg: EngineConfig,
    lane: str,
    path: str,
    compiled: CompiledQuery,
    node_compiled: CompiledQuery | None,
    row_count: int,
    fetch_size: int,
) -> dict[str, object]:
    """Executes one result path and returns timing split + result handle."""
    decode_wall_s: float | None = None
    decode_cpu_s: float | None = None
    construct_wall_s: float | None = None
    construct_cpu_s: float | None = None
    get_lookup_ns_per_call: float | None = None

    if path in ("exec_dicts", "mappings"):
        t0 = time.perf_counter()
        c0 = time.process_time()
        res = session.execute(compiled)
        t1 = time.perf_counter()
        c1 = time.process_time()
        if lane == "native" and res._records is None:
            decode_wall_s = t1 - t0
            decode_cpu_s = c1 - c0
            t2 = time.perf_counter()
            c2 = time.process_time()
            rows = res.all() if path == "exec_dicts" else res.mappings().all()
            t3 = time.perf_counter()
            c3 = time.process_time()
            construct_wall_s = t3 - t2
            construct_cpu_s = c3 - c2
        else:
            rows = res.all() if path == "exec_dicts" else res.mappings().all()
            t3 = time.perf_counter()
            c3 = time.process_time()
        if len(rows) != row_count:
            raise RuntimeError(f"Expected {row_count} rows, got {len(rows)}")
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": decode_wall_s,
            "decode_cpu_s": decode_cpu_s,
            "construct_wall_s": construct_wall_s,
            "construct_cpu_s": construct_cpu_s,
            "result": rows,
            "split_mode": (
                "native_execute_then_construct"
                if decode_wall_s is not None
                else "bridge_eager_list_dicts"
            ),
        }

    if path == "scalars":
        t0 = time.perf_counter()
        c0 = time.process_time()
        res = session.execute(compiled)
        t1 = time.perf_counter()
        c1 = time.process_time()
        if lane == "native" and res._records is None:
            decode_wall_s = t1 - t0
            decode_cpu_s = c1 - c0
        t2 = time.perf_counter()
        c2 = time.process_time()
        vals = res.scalars().all()
        t3 = time.perf_counter()
        c3 = time.process_time()
        if lane == "native" and decode_wall_s is not None:
            construct_wall_s = t3 - t2
            construct_cpu_s = c3 - c2
        if len(vals) != row_count:
            raise RuntimeError(f"Expected {row_count} scalars, got {len(vals)}")
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": decode_wall_s,
            "decode_cpu_s": decode_cpu_s,
            "construct_wall_s": construct_wall_s,
            "construct_cpu_s": construct_cpu_s,
            "result": vals,
            "split_mode": (
                "native_execute_then_construct"
                if decode_wall_s is not None
                else "bridge_eager_list_dicts"
            ),
        }

    if path in ("stream_dicts", "stream_polars"):
        as_format = "dicts" if path == "stream_dicts" else "polars"
        t0 = time.perf_counter()
        c0 = time.process_time()
        total_rows = 0
        last_batch: object = None
        with session.stream(compiled, fetch_size=fetch_size, as_format=as_format) as st:
            for batch in st:
                if isinstance(batch, pl.DataFrame):
                    total_rows += batch.height
                elif isinstance(batch, list):
                    total_rows += len(batch)
                else:
                    total_rows += int(getattr(batch, "num_rows", 0))
                last_batch = batch
        t3 = time.perf_counter()
        c3 = time.process_time()
        if total_rows != row_count:
            raise RuntimeError(f"Expected {row_count} streamed rows, got {total_rows}")
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": None,
            "decode_cpu_s": None,
            "construct_wall_s": None,
            "construct_cpu_s": None,
            "result": last_batch,
            "split_mode": "incremental_stream",
        }

    if path == "to_arrow":
        t0 = time.perf_counter()
        c0 = time.process_time()
        tbl = session.execute_to_arrow(compiled)
        t3 = time.perf_counter()
        c3 = time.process_time()
        if not isinstance(tbl, pa.Table):
            raise TypeError(
                f"execute_to_arrow returned {type(tbl).__name__}, expected pyarrow.Table"
            )
        if tbl.num_rows != row_count:
            raise RuntimeError(f"Expected {row_count} Arrow rows, got {tbl.num_rows}")
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": None,
            "decode_cpu_s": None,
            "construct_wall_s": None,
            "construct_cpu_s": None,
            "result": tbl,
            "split_mode": "native_arrow_c_stream"
            if lane == "native"
            else "bridge_list_dicts_then_columnar",
        }

    if path == "to_polars":
        t0 = time.perf_counter()
        c0 = time.process_time()
        df = session.execute_to_polars(compiled)
        t3 = time.perf_counter()
        c3 = time.process_time()
        if not isinstance(df, pl.DataFrame):
            raise TypeError(
                f"execute_to_polars returned {type(df).__name__}, expected polars.DataFrame"
            )
        if df.height != row_count:
            raise RuntimeError(f"Expected {row_count} Polars rows, got {df.height}")
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": None,
            "decode_cpu_s": None,
            "construct_wall_s": None,
            "construct_cpu_s": None,
            "result": df,
            "split_mode": "native_arrow_c_stream"
            if lane == "native"
            else "bridge_list_dicts_then_columnar",
        }

    if path in ("rel_hydrate_idmap_on", "rel_hydrate_idmap_off"):
        src = ZzB640Source(source_id="s0", name="root")
        src._attach_session(session)
        mgr = src.targets
        if not isinstance(mgr, RelationshipManager):
            raise TypeError(f"targets returned {type(mgr).__name__}, expected RelationshipManager")
        t0 = time.perf_counter()
        c0 = time.process_time()
        rel_models = mgr.filter(ZzB640Target.item_id < row_count)
        t3 = time.perf_counter()
        c3 = time.process_time()
        if len(rel_models) != row_count:
            raise RuntimeError(f"Expected {row_count} hydrated models, got {len(rel_models)}")
        # Probe session.get() cost over first min(200, row_count) keys outside timed window.
        probe_count = min(200, row_count)
        g0 = time.perf_counter_ns()
        for k in range(probe_count):
            _ = session.get(ZzB640Target, k)
        g1 = time.perf_counter_ns()
        get_lookup_ns_per_call = (g1 - g0) / max(1, probe_count)
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": None,
            "decode_cpu_s": None,
            "construct_wall_s": None,
            "construct_cpu_s": None,
            "result": rel_models,
            "split_mode": "relationship_manager_filter",
            "get_lookup_ns": get_lookup_ns_per_call,
        }

    if path in ("from_graph_node_idmap_on", "from_graph_node_idmap_off"):
        if node_compiled is None:
            raise RuntimeError("from_graph_node requires an entity-only compiled query")
        t0 = time.perf_counter()
        c0 = time.process_time()
        res = session.execute(node_compiled)
        t1 = time.perf_counter()
        c1 = time.process_time()
        if lane == "native" and res._records is None:
            decode_wall_s = t1 - t0
            decode_cpu_s = c1 - c0
        t2 = time.perf_counter()
        c2 = time.process_time()
        rows = res.all()
        hydrated_items: list[ZzB640Item] = []
        for row in rows:
            raw_node = row["n"]
            if not isinstance(raw_node, GraphNode):
                raise TypeError(f"Expected GraphNode for n, got {type(raw_node).__name__}")
            inst = ZzB640Item.from_graph_node(raw_node)
            hydrated_items.append(session.register(inst, is_clean=True))
        t3 = time.perf_counter()
        c3 = time.process_time()
        if decode_wall_s is not None:
            construct_wall_s = t3 - t2
            construct_cpu_s = c3 - c2
        if len(hydrated_items) != row_count:
            raise RuntimeError(f"Expected {row_count} models, got {len(hydrated_items)}")
        probe_count = min(200, row_count)
        g0 = time.perf_counter_ns()
        for k in range(probe_count):
            _ = session.get(ZzB640Item, k)
        g1 = time.perf_counter_ns()
        get_lookup_ns_per_call = (g1 - g0) / max(1, probe_count)
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": decode_wall_s,
            "decode_cpu_s": decode_cpu_s,
            "construct_wall_s": construct_wall_s,
            "construct_cpu_s": construct_cpu_s,
            "result": hydrated_items,
            "split_mode": (
                "native_execute_then_hydrate"
                if decode_wall_s is not None
                else "bridge_eager_then_hydrate"
            ),
            "get_lookup_ns": get_lookup_ns_per_call,
        }

    if path in ("query_model_idmap_on", "query_model_idmap_off"):
        t0 = time.perf_counter()
        c0 = time.process_time()
        models = session.query(ZzB640Item).where(ZzB640Item.item_id < row_count).all()
        t3 = time.perf_counter()
        c3 = time.process_time()
        if len(models) != row_count:
            raise RuntimeError(f"Expected {row_count} hydrated models, got {len(models)}")
        if models and not isinstance(models[0], ZzB640Item):
            raise TypeError(
                f"session.query(Model) returned {type(models[0]).__name__}, expected ZzB640Item"
            )
        probe_count = min(200, row_count)
        g0 = time.perf_counter_ns()
        for k in range(probe_count):
            _ = session.get(ZzB640Item, k)
        g1 = time.perf_counter_ns()
        return {
            "wall_s": t3 - t0,
            "cpu_s": c3 - c0,
            "decode_wall_s": None,
            "decode_cpu_s": None,
            "construct_wall_s": None,
            "construct_cpu_s": None,
            "result": models,
            "split_mode": "session_query_model",
            "get_lookup_ns": (g1 - g0) / max(1, probe_count),
        }

    raise ValueError(f"Unsupported path: {path!r}")


def run_worker(spec: dict[str, object]) -> dict[str, object]:
    """Runs one isolated benchmark cell in a fresh Python process."""
    engine = str(spec["engine"])
    lane = str(spec["lane"])
    shape = str(spec["shape"])
    row_count = int(str(spec["row_count"]))
    path = str(spec["path"])
    rounds = int(str(spec["rounds"]))
    warmup = int(str(spec["warmup"]))
    fetch_size = int(str(spec["fetch_size"]))
    raw_duck_path = spec.get("duckdb_path")
    duckdb_path = Path(str(raw_duck_path)) if raw_duck_path else None
    ctx = RunContext(
        run_id=str(spec.get("run_id", DEFAULT_RUN.run_id)),
        prefix=str(spec.get("prefix", DEFAULT_RUN.prefix)),
        graph_name=str(spec.get("graph_name", DEFAULT_RUN.graph_name)),
    )
    apply_run_labels(ctx)

    cfg = engine_config(engine, ctx)
    if lane not in cfg.lanes:
        return {
            "engine": engine,
            "lane": lane,
            "shape": shape,
            "row_count": row_count,
            "path": path,
            "status": "unsupported",
            "reason": f"{engine} has no {lane} backend",
        }
    if (
        path in ("from_graph_node_idmap_on", "from_graph_node_idmap_off")
        and not cfg.supports_graph_entities
    ):
        return {
            "engine": engine,
            "lane": lane,
            "shape": shape,
            "row_count": row_count,
            "path": path,
            "status": "unsupported",
            "reason": f"{cfg.dialect} GRAPH_TABLE projects tabular columns, not GraphNode entities",
        }

    enable_identity_map = path.endswith("_idmap_on")
    load_avg_1m = round(os.getloadavg()[0], 2)

    session, duck_con = _open_worker_session(
        cfg, lane, duckdb_path, enable_identity_map=enable_identity_map
    )
    try:
        compiled = build_compiled_query(cfg, shape, row_count)
        compiled_warm = build_compiled_query(cfg, shape, min(1, row_count))
        node_compiled: CompiledQuery | None = None
        node_warm: CompiledQuery | None = None
        if path in ("from_graph_node_idmap_on", "from_graph_node_idmap_off"):
            node_compiled = build_compiled_query(cfg, shape, row_count, entity_only=True)
            node_warm = build_compiled_query(cfg, shape, min(1, row_count), entity_only=True)

        # Tiny 1-row warmup to initialize pools, Polars/Arrow, and DB query caches
        # before taking the baseline RSS snapshot.
        warm_out = _execute_path_once(
            session, cfg, lane, path, compiled_warm, node_warm, min(1, row_count), fetch_size
        )
        del warm_out
        session.clear()
        gc.collect()

        baseline_rss = _read_vm_rss_bytes()
        baseline_hwm = max(_read_ru_maxrss_bytes(), baseline_rss)

        # Memory pass: single execution with tracemalloc active and result kept alive.
        tracemalloc.start()
        mem_run = _execute_path_once(
            session, cfg, lane, path, compiled, node_compiled, row_count, fetch_size
        )
        _, tm_peak = tracemalloc.get_traced_memory()
        tracemalloc.stop()

        hwm_after = max(_read_ru_maxrss_bytes(), _read_vm_rss_bytes())
        rss_after = _read_vm_rss_bytes()
        live_rss_delta = max(0, rss_after - baseline_rss)
        peak_rss_delta = max(0, hwm_after - baseline_hwm, live_rss_delta)

        del mem_run
        gc.collect()
        idmap_entries = len(session._identity_map)
        flush_reg_entries = len(session._flush_registrations)
        post_gc_rss = _read_vm_rss_bytes()
        unreleased_rss_delta = max(0, post_gc_rss - baseline_rss)
        session.clear()
        gc.collect()

        # Additional full-size warmup rounds (tracemalloc stopped).
        for _ in range(max(0, warmup)):
            w_run = _execute_path_once(
                session, cfg, lane, path, compiled, node_compiled, row_count, fetch_size
            )
            del w_run
            session.clear()
            gc.collect()

        wall_ms_samples: list[float] = []
        cpu_ms_samples: list[float] = []
        decode_wall_ms_samples: list[float] = []
        construct_wall_ms_samples: list[float] = []
        get_ns_samples: list[float] = []
        split_mode = ""

        for _ in range(rounds):
            gc.collect()
            run_out = _execute_path_once(
                session, cfg, lane, path, compiled, node_compiled, row_count, fetch_size
            )
            wall_ms_samples.append(float(str(run_out["wall_s"])) * 1000.0)
            cpu_ms_samples.append(float(str(run_out["cpu_s"])) * 1000.0)
            if run_out["decode_wall_s"] is not None:
                decode_wall_ms_samples.append(float(str(run_out["decode_wall_s"])) * 1000.0)
            if run_out["construct_wall_s"] is not None:
                construct_wall_ms_samples.append(float(str(run_out["construct_wall_s"])) * 1000.0)
            if run_out.get("get_lookup_ns") is not None:
                get_ns_samples.append(float(str(run_out["get_lookup_ns"])))
            split_mode = str(run_out["split_mode"])
            del run_out
            session.clear()

        wall_stats = _summarize(wall_ms_samples)
        cpu_stats = _summarize(cpu_ms_samples)
        median_wall_s = wall_stats["median"] / 1000.0
        rows_per_sec = round(row_count / median_wall_s, 1) if median_wall_s > 0 else 0.0

        return {
            "engine": engine,
            "lane": lane,
            "shape": shape,
            "row_count": row_count,
            "path": path,
            "status": "ok",
            "rounds": rounds,
            "warmup": warmup + 1,  # includes memory pass
            "load_avg_1m": load_avg_1m,
            "split_mode": split_mode,
            "wall_ms": wall_stats,
            "cpu_ms": cpu_stats,
            "decode_wall_ms": _summarize(decode_wall_ms_samples)
            if decode_wall_ms_samples
            else None,
            "construct_wall_ms": (
                _summarize(construct_wall_ms_samples) if construct_wall_ms_samples else None
            ),
            "rows_per_sec": rows_per_sec,
            "peak_rss_delta_mb": round(peak_rss_delta / (1024 * 1024), 3),
            "live_rss_delta_mb": round(live_rss_delta / (1024 * 1024), 3),
            "unreleased_rss_delta_mb": round(unreleased_rss_delta / (1024 * 1024), 3),
            "tracemalloc_peak_mb": round(tm_peak / (1024 * 1024), 3),
            "bytes_per_row_tracemalloc": round(tm_peak / max(1, row_count), 1),
            "bytes_per_row_rss": round(peak_rss_delta / max(1, row_count), 1),
            "post_del_identity_map_len": idmap_entries,
            "post_del_flush_registrations_len": flush_reg_entries,
            "session_get_ns": _summarize(get_ns_samples) if get_ns_samples else None,
        }
    except Exception as exc:
        return {
            "engine": engine,
            "lane": lane,
            "shape": shape,
            "row_count": row_count,
            "path": path,
            "status": "error",
            "load_avg_1m": load_avg_1m,
            "error": f"{type(exc).__name__}: {exc}",
        }
    finally:
        if tracemalloc.is_tracing():
            tracemalloc.stop()
        session.close()
        if duck_con is not None:
            duck_con.close()


# ---------------------------------------------------------------------------
# Orchestrator
# ---------------------------------------------------------------------------


def _invoke_worker_subprocess(spec: dict[str, object], timeout_s: float) -> dict[str, object]:
    """Spawns an isolated subprocess for one worker measurement."""
    try:
        proc = subprocess.run(
            [sys.executable, __file__, "--worker", json.dumps(spec)],
            capture_output=True,
            text=True,
            check=False,
            timeout=timeout_s,
        )
    except subprocess.TimeoutExpired:
        return {
            "engine": spec["engine"],
            "lane": spec["lane"],
            "shape": spec["shape"],
            "row_count": spec["row_count"],
            "path": spec["path"],
            "status": "timeout",
            "error": f"Worker exceeded the {timeout_s:g}s timeout",
        }
    stdout_lines = [line.strip() for line in proc.stdout.splitlines() if line.strip()]
    parsed: dict[str, object] | None = None
    if stdout_lines:
        try:
            candidate = json.loads(stdout_lines[-1])
        except json.JSONDecodeError:
            candidate = None
        if isinstance(candidate, dict):
            parsed = candidate
    if parsed is not None:
        return parsed
    return {
        "engine": spec["engine"],
        "lane": spec["lane"],
        "shape": spec["shape"],
        "row_count": spec["row_count"],
        "path": spec["path"],
        "status": "error",
        "error": (
            f"Worker exited with code {proc.returncode} without JSON: "
            f"{proc.stderr.strip() or proc.stdout.strip()}"
        ),
    }


def _seed_engine(
    cfg: EngineConfig,
    ctx: RunContext,
    max_rows: int,
    duckdb_path: Path | None,
    *,
    need_nested: bool,
    need_nav: bool,
    nav_rows: int,
) -> None:
    """Seeds benchmark tables/graphs for one engine."""
    if cfg.name == "duckpgq":
        if duckdb_path is None:
            raise RuntimeError("duckpgq seeding requires a DuckDB file path")
        _seed_duckpgq(
            duckdb_path,
            ctx,
            max_rows,
            need_nested=need_nested,
            need_nav=need_nav,
            nav_rows=nav_rows,
        )
    elif cfg.name == "pg19":
        _seed_pg19(
            cfg,
            ctx,
            max_rows,
            need_nested=need_nested,
            need_nav=need_nav,
            nav_rows=nav_rows,
        )
    elif cfg.name == "age":
        _seed_age(
            cfg,
            ctx,
            max_rows,
            need_nested=need_nested,
            need_nav=need_nav,
            nav_rows=nav_rows,
        )
    else:
        _seed_cypher_server(
            cfg,
            ctx,
            max_rows,
            need_nested=need_nested,
            need_nav=need_nav,
            nav_rows=nav_rows,
        )


def _cell_skip_reason(
    cfg: EngineConfig,
    lane: str,
    shape: str,
    row_count: int,
    path: str,
    max_hydrated_rows: int,
    max_nested_rows: int,
    max_wide_rows: int,
) -> str | None:
    """Returns why a (engine, lane, shape, rows, path) cell cannot be measured."""
    if lane not in cfg.lanes:
        return f"{cfg.name} has no {lane} backend"
    if path in ("rel_hydrate_idmap_on", "rel_hydrate_idmap_off"):
        if shape != "narrow":
            return "relationship hydration is measured on the narrow shape only"
        if row_count > max_hydrated_rows:
            return f"row count {row_count} exceeds --max-hydrated-rows {max_hydrated_rows}"
    if path in ("from_graph_node_idmap_on", "from_graph_node_idmap_off"):
        if not cfg.supports_graph_entities:
            return f"{cfg.dialect} GRAPH_TABLE projects tabular columns, not GraphNode entities"
        if shape != "nested":
            return "from_graph_node is measured on the nested shape only"
        if row_count > max_hydrated_rows:
            return f"row count {row_count} exceeds --max-hydrated-rows {max_hydrated_rows}"
    if path in ("query_model_idmap_on", "query_model_idmap_off"):
        if shape != "narrow":
            return "session.query(Model) hydration is measured on the narrow shape only"
        if row_count > max_hydrated_rows:
            return f"row count {row_count} exceeds --max-hydrated-rows {max_hydrated_rows}"
    if path == "scalars" and shape == "nested":
        return "nested's first column is a graph entity or traversal id, not a scalar"
    if shape == "nested" and row_count > max_nested_rows:
        return f"row count {row_count} exceeds --max-nested-rows {max_nested_rows}"
    if shape == "wide" and row_count > max_wide_rows:
        return f"row count {row_count} exceeds --max-wide-rows {max_wide_rows}"
    return None


def _parse_csv(raw: str) -> list[str]:
    return [part.strip() for part in raw.split(",") if part.strip()]


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    """Parses CLI options for the result-path benchmark harness."""
    parser = argparse.ArgumentParser(
        description="Benchmark Voyager OGM Python result paths across engines and shapes.",
        epilog=(
            "Exit codes: 0 when every cell is 'ok' or 'unsupported' and every cleanup check "
            "is clean; 1 when any cell errors, times out, or any cleanup check is unclean "
            "(a partial JSON is still written)."
        ),
    )
    parser.add_argument(
        "--engines",
        default=None,
        help=(
            f"Comma-separated engines ({', '.join(ALL_ENGINES)}). "
            "Default: neo4j,pg19,duckpgq (all engines with --cleanup-stale)"
        ),
    )
    parser.add_argument(
        "--lanes",
        default="native,bridge",
        help="Comma-separated execution lanes (native,bridge). Default: native,bridge",
    )
    parser.add_argument(
        "--rows",
        default="1000,100000,1000000",
        help="Comma-separated row counts. Default: 1000,100000,1000000",
    )
    parser.add_argument(
        "--shapes",
        default=",".join(ALL_SHAPES),
        help="Comma-separated result shapes (narrow,wide,nested). Default: narrow,wide,nested",
    )
    parser.add_argument(
        "--paths",
        default=",".join(ALL_PATHS),
        help=f"Comma-separated paths ({', '.join(ALL_PATHS)}).",
    )
    parser.add_argument(
        "--rounds",
        type=int,
        default=5,
        help="Timed repetitions per measurement (default: 5).",
    )
    parser.add_argument(
        "--warmup",
        type=int,
        default=1,
        help="Extra full-size warmup rounds after memory pass (default: 1).",
    )
    parser.add_argument(
        "--fetch-size",
        type=int,
        default=DEFAULT_FETCH_SIZE,
        help=f"Batch size for session.stream() (default: {DEFAULT_FETCH_SIZE}).",
    )
    parser.add_argument(
        "--max-hydrated-rows",
        type=int,
        default=100_000,
        help="Maximum row count for typed Node hydration paths (default: 100000).",
    )
    parser.add_argument(
        "--max-nested-rows",
        type=int,
        default=100_000,
        help="Cap row count for nested shape (default: 100000).",
    )
    parser.add_argument(
        "--max-wide-rows",
        type=int,
        default=100_000,
        help="Cap row count for 32-column wide shape (default: 100000).",
    )
    parser.add_argument(
        "--quick",
        action="store_true",
        help=(
            "Quick smoke run: 500 and 2,000 rows, narrow + nested shapes, hydration caps at "
            "2,000; honours --rounds/--warmup/--fetch-size and ignores "
            "--rows/--shapes/--max-*."
        ),
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=DEFAULT_OUTPUT,
        help=f"Path to write raw JSON results (default: {DEFAULT_OUTPUT}).",
    )
    parser.add_argument(
        "--no-wait-builds",
        action="store_true",
        help="Skip waiting for background cargo/rustc/maturin processes.",
    )
    parser.add_argument(
        "--worker-timeout",
        type=float,
        default=DEFAULT_WORKER_TIMEOUT_S,
        help=(
            f"Seconds before a worker cell is killed (default: {DEFAULT_WORKER_TIMEOUT_S:.0f}). "
            "Ping and seed phases are not covered by this timeout."
        ),
    )
    parser.add_argument(
        "--run-id",
        default=None,
        help=(
            "Fixture suffix for this run, lower-cased and limited to "
            f"{MAX_RUN_ID_LENGTH} characters of [a-z0-9_] "
            "(default: generated from UTC time and two random bytes)."
        ),
    )
    parser.add_argument(
        "--cleanup-stale",
        action="store_true",
        help=(
            "Delete every zz_b640_ fixture on the selected engines and exit, not just this "
            "run's suffix; do not run while another benchmark run is active (it removes that "
            "run's fixtures too). Normal runs only delete their own run suffix."
        ),
    )
    parser.add_argument(
        "--worker",
        default=None,
        help=argparse.SUPPRESS,
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    """Entry point for orchestrator and isolated worker subprocess."""
    args = parse_args(argv)
    if args.worker is not None:
        spec = json.loads(args.worker)
        out = run_worker(spec)
        print(json.dumps(out), flush=True)
        return 0 if out.get("status") in ("ok", "unsupported") else 1

    engines_raw = args.engines
    if engines_raw is None:
        engines_raw = ",".join(ALL_ENGINES if args.cleanup_stale else CORE_ENGINES)
    engines = _parse_csv(engines_raw)
    for eng in engines:
        if eng not in ENGINE_CONFIGS:
            raise SystemExit(f"Unknown engine: {eng!r}. Choose from {', '.join(ALL_ENGINES)}")

    ctx = make_run_context(args.run_id)
    apply_run_labels(ctx)

    if args.cleanup_stale:
        had_stale_error = False
        for eng in engines:
            cfg = engine_config(eng, ctx)
            print(f"[Cleanup stale] Removing every {PREFIX} fixture on {eng}...")
            try:
                info = cleanup_engine(cfg, ctx, stale=True)
                print(f"[Cleanup stale] {eng}: {info}")
            except Exception as exc:
                had_stale_error = True
                print(f"[Cleanup stale] {eng} failed: {type(exc).__name__}: {exc}")
        return 1 if had_stale_error else 0

    lanes = _parse_csv(args.lanes)
    for lane in lanes:
        if lane not in ("native", "bridge"):
            raise SystemExit(f"Unknown lane: {lane!r}. Choose from native, bridge")

    if args.quick:
        row_counts = [500, 2_000]
        shapes = ["narrow", "nested"]
        max_hydrated = 2_000
        max_nested = 2_000
        max_wide = 2_000
    else:
        row_counts = sorted({int(x) for x in _parse_csv(args.rows)})
        shapes = _parse_csv(args.shapes)
        max_hydrated = int(args.max_hydrated_rows)
        max_nested = int(args.max_nested_rows)
        max_wide = int(args.max_wide_rows)

    for shape in shapes:
        if shape not in ALL_SHAPES:
            raise SystemExit(f"Unknown shape: {shape!r}. Choose from {', '.join(ALL_SHAPES)}")

    requested_paths = _parse_csv(args.paths)
    for path in requested_paths:
        if path not in ALL_PATHS:
            raise SystemExit(f"Unknown path: {path!r}. Choose from {', '.join(ALL_PATHS)}")

    rounds = max(1, int(args.rounds))
    warmup = max(0, int(args.warmup))
    fetch_size = max(1, int(args.fetch_size))
    worker_timeout = max(0.001, float(args.worker_timeout))

    build_wait_info: dict[str, object]
    if args.no_wait_builds:
        build_wait_info = {"skipped": True, "waited_seconds": 0.0, "seen_processes": []}
    else:
        print("[Noise Control] Checking for active cargo/rustc/maturin builds...")
        build_wait_info = wait_for_rust_builds()
        print(
            f"[Noise Control] Clear after {build_wait_info['waited_seconds']}s "
            f"(load_avg_1m={os.getloadavg()[0]:.2f})"
        )

    ext_profile = _detect_extension_profile()
    env_meta = {
        "timestamp_utc": datetime.now(UTC).isoformat(),
        "argv": list(sys.argv),
        "python_version": platform.python_version(),
        "platform": platform.platform(),
        "cpu_count": os.cpu_count(),
        "polars_version": pl.__version__,
        "pyarrow_version": pa.__version__,
        "extension_build_profile": ext_profile,
        "load_avg_1m_start": round(os.getloadavg()[0], 2),
        "build_wait": build_wait_info,
        "quick_mode": bool(args.quick),
        "rounds": rounds,
        "warmup": warmup,
        "fetch_size": fetch_size,
        "worker_timeout_s": worker_timeout,
        "row_counts": row_counts,
        "shapes": shapes,
        "engines": engines,
        "lanes": lanes,
        "run_id": ctx.run_id,
        "fixture_prefix": ctx.prefix,
        "graph_name": ctx.graph_name,
    }

    pings: list[dict[str, object]] = []
    results: list[dict[str, object]] = []
    cleanup_checks: list[dict[str, object]] = []

    duck_tmp_dir = Path(tempfile.mkdtemp(prefix="zz_b640_duck_"))
    payload = {
        "metadata": env_meta,
        "engine_configs": {
            k: asdict(engine_config(k, ctx)) for k in engines if k in ENGINE_CONFIGS
        },
        "ping_baselines": pings,
        "results": results,
        "cleanup_checks": cleanup_checks,
    }

    try:
        for eng in engines:
            cfg = engine_config(eng, ctx)
            duck_db_path = duck_tmp_dir / f"{ctx.prefix}bench.duckdb" if eng == "duckpgq" else None
            max_rows = max(row_counts)
            need_nested = "nested" in shapes
            need_nav = any(
                p in requested_paths for p in ("rel_hydrate_idmap_on", "rel_hydrate_idmap_off")
            )
            nav_rows = min(max_rows, max_hydrated) if need_nav else 0

            print(f"\n=== Engine: {eng} ({cfg.dialect}) ===")
            try:
                for lane in lanes:
                    if lane in cfg.lanes:
                        ping = measure_ping_baseline(cfg, lane)
                        pings.append(ping)
                        lat = ping["latency_ms"]
                        if not isinstance(lat, dict):
                            raise RuntimeError("ping latency summary is not a dict")
                        print(
                            f"  [Ping {lane}] median={lat['median']} ms "
                            f"(min={lat['min']}, p95={lat['p95']})"
                        )
                    else:
                        print(f"  [Ping {lane}] unsupported ({eng} has no {lane} backend)")

                print(
                    f"  [Seed] max_rows={max_rows:,}, need_nested={need_nested}, "
                    f"nav_rows={nav_rows:,}..."
                )
                t_seed0 = time.perf_counter()
                _seed_engine(
                    cfg,
                    ctx,
                    max_rows,
                    duck_db_path,
                    need_nested=need_nested,
                    need_nav=need_nav,
                    nav_rows=nav_rows,
                )
                print(f"  [Seed] Done in {time.perf_counter() - t_seed0:.2f}s")

                for lane in lanes:
                    if lane not in cfg.lanes:
                        reason = f"{eng} has no {lane} backend"
                        results.append(
                            {
                                "engine": eng,
                                "lane": lane,
                                "status": "unsupported",
                                "reason": reason,
                            }
                        )
                        print(f"  [{eng}/{lane}] unsupported: {reason}")
                        continue
                    for shape in shapes:
                        for rc in row_counts:
                            for path in requested_paths:
                                skip_reason = _cell_skip_reason(
                                    cfg,
                                    lane,
                                    shape,
                                    rc,
                                    path,
                                    max_hydrated,
                                    max_nested,
                                    max_wide,
                                )
                                if skip_reason is not None:
                                    results.append(
                                        {
                                            "engine": eng,
                                            "lane": lane,
                                            "shape": shape,
                                            "row_count": rc,
                                            "path": path,
                                            "status": "unsupported",
                                            "reason": skip_reason,
                                        }
                                    )
                                    print(
                                        f"    {eng}/{lane} {shape} n={rc:,} {path:<26} "
                                        f"[unsupported] {skip_reason}"
                                    )
                                    continue

                                load_now = os.getloadavg()[0]
                                cpu_count = os.cpu_count() or 1
                                if load_now > cpu_count / 2:
                                    print(
                                        f"    [load] warning: 1m load {load_now:.2f} exceeds "
                                        f"half of {cpu_count} CPUs before {path} n={rc:,}"
                                    )
                                cell_spec: dict[str, object] = {
                                    "engine": eng,
                                    "lane": lane,
                                    "shape": shape,
                                    "row_count": rc,
                                    "path": path,
                                    "rounds": rounds,
                                    "warmup": warmup,
                                    "fetch_size": fetch_size,
                                    "duckdb_path": str(duck_db_path) if duck_db_path else None,
                                    "run_id": ctx.run_id,
                                    "prefix": ctx.prefix,
                                    "graph_name": ctx.graph_name,
                                }
                                rec = _invoke_worker_subprocess(cell_spec, worker_timeout)
                                results.append(rec)
                                if rec.get("status") == "ok":
                                    w = rec["wall_ms"]
                                    if not isinstance(w, dict):
                                        raise RuntimeError("worker wall_ms summary is not a dict")
                                    print(
                                        f"    {eng}/{lane} {shape} n={rc:,} {path:<26} "
                                        f"med={w['median']:>8.2f} ms (iqr={w['iqr']:>6.2f}) "
                                        f"{rec['rows_per_sec']:>10,.1f} rows/s "
                                        f"rss+={rec['peak_rss_delta_mb']:>6.2f} MB "
                                        f"tm={rec['tracemalloc_peak_mb']:>6.2f} MB "
                                        f"load={rec.get('load_avg_1m')}"
                                    )
                                else:
                                    print(
                                        f"    {eng}/{lane} {shape} n={rc:,} {path:<26} "
                                        f"[{rec.get('status')}] "
                                        f"{rec.get('error') or rec.get('reason')}"
                                    )
            except Exception as exc:
                results.append(
                    {
                        "engine": eng,
                        "status": "error",
                        "error": f"{type(exc).__name__}: {exc}",
                    }
                )
                print(f"  [Engine error] {eng}: {type(exc).__name__}: {exc}")
            finally:
                print(f"  [Cleanup] Removing this run's {ctx.prefix} fixtures on {eng}...")
                try:
                    cleanup_info = cleanup_engine(cfg, ctx, duck_db_path)
                    print(f"  [Cleanup] {eng}: {cleanup_info}")
                except Exception as exc:
                    print(f"  [Cleanup] {eng} failed: {type(exc).__name__}: {exc}")
                try:
                    check = verify_cleanup(cfg, ctx, duck_db_path)
                except Exception as exc:
                    check = {
                        "engine": eng,
                        "clean": False,
                        "error": f"{type(exc).__name__}: {exc}",
                    }
                cleanup_checks.append(check)
                print(f"  [Cleanup] Verified {eng}: {check}")
    finally:
        shutil.rmtree(duck_tmp_dir, ignore_errors=True)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
        print(f"\n[Saved] Raw JSON written to {args.output}")

    had_error = any(r.get("status") not in ("ok", "unsupported") for r in results)
    unclean = any(not check.get("clean") for check in cleanup_checks)
    if had_error or unclean:
        print(
            f"\n[Failed] had_error={had_error}, unclean_cleanup={unclean}; "
            "see the partial JSON above"
        )
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
