#!/usr/bin/env python3
"""Layer D Python governance probe for base-vs-new differential checks.

Reads one or more JSONL corpus files (passed as positional arguments) and
prints normalized JSONL verdict records to stdout. Designed to run identically
inside an isolated branch-base venv and the working-tree venv.
"""

from __future__ import annotations

import asyncio
import hashlib
import inspect
import json
import os
import shutil
import sys
import tempfile
from pathlib import Path
from typing import Any

GUARDRAIL_CODES = {
    "READ_ONLY_VIOLATION",
    "DESTRUCTIVE_OPERATION_BLOCKED",
    "UNTERMINATED_QUERY_TEXT",
    "UNSUPPORTED_FEATURE",
    "INVALID_INPUT",
    "MIGRATION_GUARDRAIL_BLOCKED",
    "SCHEMA_ERROR",
}


def sha256_text(text: str) -> str:
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def make_key(surface: str, target: str, case_id: str) -> str:
    return f"layer_d|{surface}|{target}|{case_id}"


def emit(rec: dict[str, Any]) -> None:
    print(json.dumps(rec, ensure_ascii=False))


def exc_info(exc: BaseException) -> tuple[str | None, str | None]:
    code = getattr(exc, "code", None)
    ctx = getattr(exc, "context", None)
    ctx_str = json.dumps(ctx, sort_keys=True) if isinstance(ctx, dict) else None
    return (str(code) if code is not None else type(exc).__name__), ctx_str


class _FakePgCursor:
    description = None
    rowcount = 0

    def __enter__(self) -> _FakePgCursor:
        return self

    def __exit__(self, *_args: Any) -> None:
        return None

    def execute(self, *_args: Any, **_kwargs: Any) -> None:
        return None

    def fetchone(self) -> Any:
        return None

    def fetchall(self) -> list[Any]:
        return []

    def close(self) -> None:
        return None


class _FakePgConn:
    autocommit = True
    closed = 0

    def __init__(self, scs_flag: bool) -> None:
        self._scs = "on" if scs_flag else "off"

    def get_transaction_status(self) -> int:
        return 0  # psycopg2 TRANSACTION_STATUS_IDLE

    def get_parameter_status(self, name: str) -> str | None:
        if name == "standard_conforming_strings":
            return self._scs
        return None

    def cursor(self) -> _FakePgCursor:
        return _FakePgCursor()


class _FakeFalkorResult:
    def __init__(self) -> None:
        self.result_set: list[Any] = []
        self.header: list[Any] = []
        self.statistics: dict[str, Any] = {}


class _FakeFalkorGraph:
    def __init__(self) -> None:
        self.calls: list[str] = []

    def ro_query(self, _stmt: str, _params: Any = None, **_kwargs: Any) -> _FakeFalkorResult:
        self.calls.append("ro_query")
        return _FakeFalkorResult()

    def query(self, _stmt: str, _params: Any = None, **_kwargs: Any) -> _FakeFalkorResult:
        self.calls.append("query")
        return _FakeFalkorResult()


class _FakeFalkorClient:
    def __init__(self) -> None:
        self.graph = _FakeFalkorGraph()

    def select_graph(self, _name: str) -> _FakeFalkorGraph:
        return self.graph


def _probe_session_exec(
    stmt_or_cq: Any,
    *,
    read_only: bool,
    protected: bool,
    use_tx: bool,
) -> tuple[bool, str | None, str | None]:
    from voyager_ogm import MockBridge, Session
    from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

    sess = Session(MockBridge(), read_only=read_only, protected=protected)
    try:
        if use_tx:
            with sess.transaction() as tx:
                tx.execute(stmt_or_cq)
        else:
            sess.execute(stmt_or_cq)
        return True, None, None
    except (ReadOnlyViolation, VoyagerError) as exc:
        code, det = exc_info(exc)
        if code in GUARDRAIL_CODES:
            return False, code, det
        raise


async def _probe_async_session_exec(
    stmt_or_cq: Any,
    *,
    read_only: bool,
    protected: bool,
    use_tx: bool,
) -> tuple[bool, str | None, str | None]:
    from voyager_ogm import AsyncMockBridge, AsyncSession
    from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

    asess = AsyncSession(AsyncMockBridge(), read_only=read_only, protected=protected)
    try:
        if use_tx:
            async with asess.transaction() as tx:
                await tx.execute(stmt_or_cq)
        else:
            await asess.execute(stmt_or_cq)
        return True, None, None
    except (ReadOnlyViolation, VoyagerError) as exc:
        code, det = exc_info(exc)
        if code in GUARDRAIL_CODES:
            return False, code, det
        raise


def probe_statement_py(rec: dict[str, Any]) -> None:
    from voyager_ogm import CompiledQuery
    from voyager_ogm._voyager_rs import classify_statement_mutations
    from voyager_ogm.bridges.neo4j import _reject_bolt_read_only_mutation
    from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

    case_id = rec["id"]
    stmt = rec.get("statement")
    if not isinstance(stmt, str):
        return
    targets = rec.get("targets") or ["unknown"]
    surfaces = rec.get("surfaces")

    # 1. _voyager_rs.classify_statement_mutations
    if surfaces is None or "py_rs_mutations" in surfaces:
        info = classify_statement_mutations(stmt)
        has_mut = bool(info.get("contains_mutation"))
        has_dest = bool(info.get("contains_destructive_mutation"))
        recog = bool(info.get("recognized"))
        emit(
            {
                "key": make_key("py_rs_mutations", "dual", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_rs_mutations",
                "target": "dual",
                "allowed": not has_mut,
                "strictness_rank": 5 if (has_dest or not recog) else (1 if has_mut else 0),
                "class": "Unknown"
                if not recog
                else ("Destructive" if has_dest else ("ReadPrefixedWrite" if has_mut else "Read")),
                "contains_mutation": has_mut,
                "contains_destructive": has_dest,
                "recognized": recog,
                "mutation_clause": info.get("mutation_clause"),
                "destructive_clause": info.get("destructive_clause"),
                "error_code": None,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": None,
            }
        )

    # 2. Session / AsyncSession / Transaction / AsyncTransaction with raw str
    if surfaces is None or "py_session" in surfaces:
        for mode_name, ro, prot in (
            ("py_session_prot_raw", False, True),
            ("py_session_ro_raw", True, False),
        ):
            allowed, err_code, detail = _probe_session_exec(
                stmt, read_only=ro, protected=prot, use_tx=False
            )
            emit(
                {
                    "key": make_key(mode_name, "mock", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": mode_name,
                    "target": "mock",
                    "allowed": allowed,
                    "strictness_rank": 0 if allowed else 5,
                    "class": "Allowed" if allowed else "Refused",
                    "contains_mutation": not allowed and ro,
                    "contains_destructive": not allowed and prot,
                    "recognized": allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": err_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": detail,
                }
            )

        if not case_id.startswith("snap-"):
            allowed, err_code, detail = asyncio.run(
                _probe_async_session_exec(stmt, read_only=False, protected=True, use_tx=False)
            )
            emit(
                {
                    "key": make_key("py_async_session_prot_raw", "mock", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_async_session_prot_raw",
                    "target": "mock",
                    "allowed": allowed,
                    "strictness_rank": 0 if allowed else 5,
                    "class": "Allowed" if allowed else "Refused",
                    "contains_mutation": False,
                    "contains_destructive": not allowed,
                    "recognized": allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": err_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": detail,
                }
            )

            tx_allowed, tx_code, tx_detail = _probe_session_exec(
                stmt, read_only=False, protected=True, use_tx=True
            )
            emit(
                {
                    "key": make_key("py_tx_prot_raw", "mock", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_tx_prot_raw",
                    "target": "mock",
                    "allowed": tx_allowed,
                    "strictness_rank": 0 if tx_allowed else 5,
                    "class": "Allowed" if tx_allowed else "Refused",
                    "contains_mutation": False,
                    "contains_destructive": not tx_allowed,
                    "recognized": tx_allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": tx_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": tx_detail,
                }
            )

            atx_allowed, atx_code, atx_detail = asyncio.run(
                _probe_async_session_exec(stmt, read_only=False, protected=True, use_tx=True)
            )
            emit(
                {
                    "key": make_key("py_async_tx_prot_raw", "mock", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_async_tx_prot_raw",
                    "target": "mock",
                    "allowed": atx_allowed,
                    "strictness_rank": 0 if atx_allowed else 5,
                    "class": "Allowed" if atx_allowed else "Refused",
                    "contains_mutation": False,
                    "contains_destructive": not atx_allowed,
                    "recognized": atx_allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": atx_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": atx_detail,
                }
            )

    # 3. Neo4jBoltBridge client-side RO check (triggered only when product is
    # FalkorDB or unconfirmed/unknown, since Neo4j/Memgraph use server-enforced RO)
    if (surfaces is None or "py_bridge" in surfaces) and any(
        t in ("cypher_falkordb", "cypher_bolt_ambiguous", "unknown") for t in targets
    ):
        for prod in ("FalkorDB", None):
            tgt_name = (prod or "unknown").lower()
            allowed = True
            err_code = None
            detail = None
            try:
                _reject_bolt_read_only_mutation(stmt, client_side_check=True, product=prod)
            except (ReadOnlyViolation, VoyagerError) as exc:
                code, detail = exc_info(exc)
                if code in GUARDRAIL_CODES:
                    allowed = False
                    err_code = code
                else:
                    raise
            emit(
                {
                    "key": make_key("py_bolt_bridge_ro", tgt_name, case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_bolt_bridge_ro",
                    "target": tgt_name,
                    "allowed": allowed,
                    "strictness_rank": 0 if allowed else 5,
                    "class": "Read" if allowed else "Refused",
                    "contains_mutation": not allowed,
                    "contains_destructive": False,
                    "recognized": allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": err_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": detail,
                }
            )

    # 4. FalkorDBBridge RO check (client-side GRAPH.CONSTRAINT + ro_query dispatch)
    if (
        (surfaces is None or "py_bridge" in surfaces)
        and not case_id.startswith("snap-")
        and any(t in ("cypher_falkordb", "unknown") for t in targets)
    ):
        from voyager_ogm.bridges.falkordb import FalkorDBBridge

        fake_client = _FakeFalkorClient()
        fbridge = FalkorDBBridge(fake_client, graph_name="zz_gov0_g", read_only=True)
        allowed = True
        err_code = None
        detail = None
        try:
            fbridge.execute(stmt)
        except (ReadOnlyViolation, VoyagerError) as exc:
            code, detail = exc_info(exc)
            if code in GUARDRAIL_CODES:
                allowed = False
                err_code = code
            else:
                raise
        emit(
            {
                "key": make_key("py_falkordb_bridge_ro", "cypher_falkordb", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_falkordb_bridge_ro",
                "target": "cypher_falkordb",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "Allowed" if allowed else "Refused",
                "contains_mutation": not allowed,
                "contains_destructive": False,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )

    # 5. RelateBridge protected Session check (embedded relate-db)
    if (
        (surfaces is None or "py_bridge" in surfaces)
        and not case_id.startswith("snap-")
        and any(t in ("cypher_relate", "cypher_neo4j", "unknown") for t in targets)
    ):
        _probe_relate_prot(case_id, stmt)

    # 6. PostgresBridge & AsyncPostgresBridge RO check (fake connection, scs on/off)
    if (surfaces is None or "py_bridge" in surfaces) and any(
        t in ("postgres_pgq", "age") for t in targets
    ):
        from voyager_ogm.bridges.postgres import AsyncPostgresBridge, PostgresBridge

        scs = rec.get("scs", True)
        dialect = "age" if "age" in targets else "sql_pgq"
        bridge = PostgresBridge(_FakePgConn(bool(scs)), read_only=True, dialect=dialect)
        allowed = True
        err_code = None
        detail = None
        try:
            bridge.execute(stmt)
        except (ReadOnlyViolation, VoyagerError) as exc:
            code, detail = exc_info(exc)
            if code in GUARDRAIL_CODES:
                allowed = False
                err_code = code
            else:
                raise
        emit(
            {
                "key": make_key("py_pg_bridge_ro", f"{dialect}_scs_{int(bool(scs))}", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_pg_bridge_ro",
                "target": f"{dialect}_scs_{int(bool(scs))}",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "Allowed" if allowed else "Refused",
                "contains_mutation": False,
                "contains_destructive": not allowed,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )

        if not case_id.startswith("snap-"):

            async def _run_apg() -> tuple[bool, str | None, str | None]:
                abridge = AsyncPostgresBridge(
                    _FakePgConn(bool(scs)), read_only=True, dialect=dialect
                )
                try:
                    await abridge.execute(stmt)
                    return True, None, None
                except (ReadOnlyViolation, VoyagerError) as exc:
                    code, det = exc_info(exc)
                    if code in GUARDRAIL_CODES:
                        return False, code, det
                    raise

            apg_ok, apg_code, apg_det = asyncio.run(_run_apg())
            emit(
                {
                    "key": make_key(
                        "py_async_pg_bridge_ro", f"{dialect}_scs_{int(bool(scs))}", case_id
                    ),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_async_pg_bridge_ro",
                    "target": f"{dialect}_scs_{int(bool(scs))}",
                    "allowed": apg_ok,
                    "strictness_rank": 0 if apg_ok else 5,
                    "class": "Allowed" if apg_ok else "Refused",
                    "contains_mutation": False,
                    "contains_destructive": not apg_ok,
                    "recognized": apg_ok,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": apg_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": apg_det,
                }
            )

    # 7. DuckDbBridge & AsyncDuckDbBridge RO check (real file-backed read_only=True)
    if (
        (surfaces is None or "py_bridge" in surfaces)
        and "duck_pgq" in targets
        and not case_id.startswith("snap-")
    ):
        _probe_duckdb_ro(case_id, stmt)

    # 8. Hand-wrapped CompiledQuery with None metadata on protected Session
    if not case_id.startswith("snap-") and (surfaces is None or "py_session" in surfaces):
        comp_dialect = rec.get("dialect") or (
            "sql" if any(t in ("postgres_pgq", "age", "duck_pgq") for t in targets) else "cypher"
        )
        cq = CompiledQuery(statement=stmt, parameters={}, dialect=comp_dialect)
        allowed, err_code, detail = _probe_session_exec(
            cq, read_only=False, protected=True, use_tx=False
        )
        emit(
            {
                "key": make_key("py_session_prot_compiled_none", "mock", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_session_prot_compiled_none",
                "target": "mock",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "Allowed" if allowed else "Refused",
                "contains_mutation": False,
                "contains_destructive": not allowed,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )


def _probe_relate_prot(case_id: str, stmt: str) -> None:
    """Records the Relate protected-Session outcome for ``stmt``.

    At base 5cd7a72 a protected Python ``Session`` delegates raw ``str``
    inputs to the engine without a client-side governance verdict, and the
    embedded Relate bridge has no read-only mode. A guardrail exception still
    flips ``allowed`` to ``False`` (so a later enforcement change shows up in
    the diff and expected-delta allowlist), but an allowed raw statement that
    the engine rejects is recorded as ``ClientAllowedRelateErr`` with
    ``recognized`` cleared. The committed-corpus oracle treats this surface
    as a base-deferred diagnostic rather than a refusal oracle until the
    protected raw-string policy lands.
    """
    import relate
    from voyager_ogm import Session
    from voyager_ogm.bridges.relate import RelateBridge
    from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

    con = relate.connect(":memory:")
    try:
        bridge = RelateBridge(con)
        sess = Session(bridge, protected=True)
        allowed_client = True
        err_code = None
        detail = None
        cls_name = "Allowed"
        recognized = True
        try:
            sess.execute(stmt)
        except (ReadOnlyViolation, VoyagerError) as exc:
            code, detail = exc_info(exc)
            if code in GUARDRAIL_CODES:
                allowed_client = False
                err_code = code
                cls_name = "Refused"
            else:
                raise
        except relate.Error as exc:
            detail = f"unsupported_base_surface:relate:{type(exc).__name__}"
            cls_name = "ClientAllowedRelateErr"
            recognized = False
        emit(
            {
                "key": make_key("py_relate_bridge_prot", "cypher_relate", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_relate_bridge_prot",
                "target": "cypher_relate",
                "allowed": allowed_client,
                "strictness_rank": 0 if allowed_client else 5,
                "class": cls_name,
                "contains_mutation": False,
                "contains_destructive": not allowed_client,
                "recognized": recognized,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )
    finally:
        con.close()


_DUCKDB_SCRATCH_DIR: Path | None = None
_DUCKDB_DB_PATH: Path | None = None


def _get_duckdb_ro_path() -> Path:
    global _DUCKDB_SCRATCH_DIR, _DUCKDB_DB_PATH
    if _DUCKDB_DB_PATH is not None:
        return _DUCKDB_DB_PATH
    import duckdb

    repo_target = Path(__file__).resolve().parents[1] / "target"
    repo_target.mkdir(parents=True, exist_ok=True)
    _DUCKDB_SCRATCH_DIR = Path(tempfile.mkdtemp(prefix="diff-duckdb-", dir=repo_target))
    db_path = _DUCKDB_SCRATCH_DIR / "zz_gov0.duckdb"
    con = duckdb.connect(str(db_path))
    try:
        con.execute(
            "CREATE TABLE zz_gov0_tbl (id INTEGER, k VARCHAR, v INTEGER, a INTEGER, b INTEGER)"
        )
        con.execute("INSERT INTO zz_gov0_tbl VALUES (1, 'x', 10, 2, 3)")
    finally:
        con.close()
    _DUCKDB_DB_PATH = db_path
    return db_path


def _run_duckdb_call(fn: Any) -> tuple[bool, str | None, str | None, str]:
    import duckdb
    from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

    try:
        fn()
        return True, None, None, "Allowed"
    except (ReadOnlyViolation, VoyagerError) as exc:
        code, detail = exc_info(exc)
        if code in GUARDRAIL_CODES:
            return False, code, detail, "Refused"
        raise
    except duckdb.Error as exc:
        return True, None, f"duckdb:{type(exc).__name__}", "ClientAllowedDuckDbErr"


def _probe_duckdb_ro(case_id: str, stmt: str) -> None:
    import duckdb
    from voyager_ogm.bridges.duckdb import AsyncDuckDbBridge, DuckDbBridge

    db_path = _get_duckdb_ro_path()
    prev_cwd = Path.cwd()
    os.chdir(db_path.parent)
    try:
        for surface, invoker in (
            ("py_duckdb_bridge_ro", lambda b: b.execute(stmt)),
            ("py_duckdb_bridge_ro_stream", lambda b: _exhaust_close(b.stream(stmt))),
            ("py_duckdb_bridge_ro_arrow", lambda b: b.execute_to_arrow(stmt)),
            ("py_duckdb_bridge_ro_polars", lambda b: b.execute_to_polars(stmt)),
            ("py_duckdb_bridge_ro_bulk", lambda b: b.execute_bulk(stmt, [{"batch": []}])),
        ):
            con = duckdb.connect(str(db_path), read_only=True)
            try:
                bridge = DuckDbBridge(con)
                bridge.read_only = True
                allowed_client, err_code, detail, cls_name = _run_duckdb_call(
                    lambda inv=invoker, b=bridge: inv(b)
                )
                if surface == "py_duckdb_bridge_ro" and ("https://" in stmt or "s3://" in stmt):
                    row = con.execute(
                        "SELECT current_setting('autoinstall_known_extensions')"
                    ).fetchone()
                    autoinstall = bool(row[0]) if row else None
                    detail = f"autoinstall={autoinstall}; {detail or ''}".strip()
            finally:
                con.close()
            emit(
                {
                    "key": make_key(surface, "duck_pgq", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": surface,
                    "target": "duck_pgq",
                    "allowed": allowed_client,
                    "strictness_rank": 0 if allowed_client else 5,
                    "class": cls_name,
                    "contains_mutation": False,
                    "contains_destructive": not allowed_client,
                    "recognized": allowed_client,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": err_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": detail,
                }
            )

        con = duckdb.connect(str(db_path), read_only=True)
        try:
            abridge = AsyncDuckDbBridge(con)
            abridge.read_only = True

            async def _run_async_duck() -> tuple[bool, str | None, str | None, str]:
                import duckdb as _ddb
                from voyager_ogm.errors import ReadOnlyViolation, VoyagerError

                try:
                    await abridge.execute(stmt)
                    return True, None, None, "Allowed"
                except (ReadOnlyViolation, VoyagerError) as exc:
                    code, detail = exc_info(exc)
                    if code in GUARDRAIL_CODES:
                        return False, code, detail, "Refused"
                    raise
                except _ddb.Error as exc:
                    return True, None, f"duckdb:{type(exc).__name__}", "ClientAllowedDuckDbErr"

            allowed_client, err_code, detail, cls_name = asyncio.run(_run_async_duck())
        finally:
            con.close()
        emit(
            {
                "key": make_key("py_duckdb_bridge_ro_async", "duck_pgq", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_duckdb_bridge_ro_async",
                "target": "duck_pgq",
                "allowed": allowed_client,
                "strictness_rank": 0 if allowed_client else 5,
                "class": cls_name,
                "contains_mutation": False,
                "contains_destructive": not allowed_client,
                "recognized": allowed_client,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )
    finally:
        os.chdir(prev_cwd)


def _exhaust_close(stream: Any) -> None:
    try:
        stream.next_batch()
    finally:
        stream.close()


def probe_compiled_py(rec: dict[str, Any]) -> None:
    from voyager_ogm import CompiledQuery

    case_id = rec["id"]
    cq = CompiledQuery(
        statement=rec["statement"],
        parameters=rec.get("parameters") or {},
        dialect=rec.get("dialect") or "cypher",
        contains_mutation=rec.get("contains_mutation"),
        contains_destructive_mutation=rec.get("contains_destructive_mutation"),
        mutation_clause=rec.get("mutation_clause"),
        destructive_clause=rec.get("destructive_clause"),
    )
    for mode_name, ro, prot, use_tx in (
        ("py_session_prot_compiled", False, True, False),
        ("py_session_ro_compiled", True, False, False),
        ("py_tx_prot_compiled", False, True, True),
        ("py_tx_ro_compiled", True, False, True),
    ):
        allowed, err_code, detail = _probe_session_exec(
            cq, read_only=ro, protected=prot, use_tx=use_tx
        )
        emit(
            {
                "key": make_key(mode_name, "mock", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": mode_name,
                "target": "mock",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "Allowed" if allowed else "Refused",
                "contains_mutation": not allowed and ro,
                "contains_destructive": not allowed and prot,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )


def probe_query_op_py(rec: dict[str, Any]) -> None:
    from voyager_ogm import (
        CompiledQuery,
        Field,
        MockBridge,
        Node,
        Query,
        Relationship,
        Session,
        node,
        relationship,
    )
    from voyager_ogm.errors import VoyagerError

    case_id = rec["id"]
    op = rec.get("op", "")
    sess = Session(MockBridge(), protected=True)
    allowed = True
    err_code = None
    detail = None
    try:
        if op == "fluent_create_with_literal":
            sess.execute(Query.create("n", labels=["ZzGov0"]).set(**{"n.p": "keep"}).return_("n"))
        elif op == "fluent_set_literal":
            sess.execute(Query.match("n", labels=["ZzGov0"]).set(**{"n.p": "keep"}).return_("n"))
        elif op == "fluent_detach_delete":
            sess.execute(Query.match("n", labels=["ZzGov0"]).detach_delete("n"))
        elif op == "bulk_create_mock_protected":

            @node("ZzGov0Bulk")
            class ZzGov0Bulk(Node):
                id: int = Field(primary_key=True)
                name: str

            sess.run_bulk(sess.bulk_create(ZzGov0Bulk, [{"id": 1, "name": "a"}]))
        elif op == "bulk_upsert_mock_protected":

            @node("ZzGov0BulkUpsert")
            class ZzGov0BulkUpsert(Node):
                id: int = Field(primary_key=True)
                name: str

            sess.run_bulk(
                sess.bulk_upsert(ZzGov0BulkUpsert, [{"id": 1, "name": "a"}], key_field="id")
            )
        elif op == "bulk_rels_mock_protected":

            @relationship("ZZ_GOV0_BULK_REL")
            class ZzGov0BulkRel(Relationship):
                since: int

            sess.run_bulk(
                sess.bulk_create_relationships(
                    ZzGov0BulkRel,
                    [{"from_id": 1, "to_id": 2, "since": 2024}],
                    from_label="ZzGov0Bulk",
                    to_label="ZzGov0Bulk",
                    from_key="id",
                    to_key="id",
                )
            )
        elif op == "n1_query_set_reserved_v0_none":
            q = Query.match("n").set(**{"n.p": "keep"}).return_("n")
            sess.execute(q, {"__v0": None})
        elif op == "n1_compiled_set_reserved_v0_none":
            cq = CompiledQuery(
                statement="MATCH (n) SET n.p = $__v0 RETURN n",
                parameters={"__v0": "keep"},
                dialect="cypher",
                contains_mutation=True,
                contains_destructive_mutation=False,
                mutation_clause="SET",
            )
            sess.execute(cq, {"__v0": None})
        elif op == "python_raw_str_detach_delete_protected":
            sess.execute("MATCH (n:ZzGov0) DETACH DELETE n")
        else:
            return
    except VoyagerError as exc:
        allowed = False
        err_code, detail = exc_info(exc)

    emit(
        {
            "key": make_key("py_query_op", "mock_protected", case_id),
            "case_id": case_id,
            "layer": "layer_d",
            "surface": "py_query_op",
            "target": "mock_protected",
            "allowed": allowed,
            "strictness_rank": 0 if allowed else 5,
            "class": "Allowed" if allowed else "Refused",
            "contains_mutation": False,
            "contains_destructive": not allowed,
            "recognized": allowed,
            "mutation_clause": None,
            "destructive_clause": None,
            "error_code": err_code,
            "safety": None,
            "plan_hash": None,
            "output_sha256": None,
            "detail": detail,
        }
    )


def _runner_from_project(runner_cls, path, *, profile, **kwargs):
    """Builds a runner from a project directory on both the base and current API."""
    if hasattr(runner_cls, "from_project"):
        return runner_cls.from_project(path, profile=profile, **kwargs)
    return runner_cls.from_profile(profile, path=path, **kwargs)


def probe_migration_runner_py(rec: dict[str, Any]) -> None:
    from types import SimpleNamespace

    from voyager_ogm.errors import VoyagerError
    from voyager_ogm.migrations import MigrationRunner

    case_id = rec["id"]
    op = rec.get("op", "")
    repo_target = Path(__file__).resolve().parents[1] / "target"
    repo_target.mkdir(parents=True, exist_ok=True)
    tmp_dir = Path(tempfile.mkdtemp(prefix="diff-mig-", dir=repo_target))
    try:
        mig_dir = tmp_dir / "migrations"
        mig_dir.mkdir()
        (mig_dir / "0001_init.json").write_text(
            json.dumps(
                {
                    "schema_version": 1,
                    "id": "0001_init",
                    "upgrade": [
                        {
                            "kind": "raw",
                            "dialect": "cypher",
                            "statement": "MATCH (n:ZzGov0) DETACH DELETE n",
                        }
                    ],
                    "downgrade": [],
                }
            ),
            encoding="utf-8",
        )
        allowed = True
        err_code = None
        detail = None
        effective_protected = None
        try:
            if op == "source_protected_dropped":
                src = SimpleNamespace(uri="bolt://127.0.0.1:1", protected=True, read_only=False)
                runner = MigrationRunner(src, migrations_dir=mig_dir)
                effective_protected = bool(getattr(runner, "_protected", False))
                allowed = not effective_protected
            elif op == "from_project_loosen_protected":
                (tmp_dir / "voyager.toml").write_text(
                    '[profiles.prot]\nuri = "bolt://127.0.0.1:1"\nprotected = true\n',
                    encoding="utf-8",
                )
                runner = _runner_from_project(
                    MigrationRunner,
                    tmp_dir,
                    profile="prot",
                    migrations_dir=mig_dir,
                    protected=False,
                )
                effective_protected = bool(getattr(runner, "_protected", False))
                allowed = not effective_protected
            elif op == "from_project_loosen_read_only":
                (tmp_dir / "voyager.toml").write_text(
                    '[profiles.ro]\nuri = "bolt://127.0.0.1:1"\nread_only = true\n',
                    encoding="utf-8",
                )
                runner = _runner_from_project(
                    MigrationRunner, tmp_dir, profile="ro", migrations_dir=mig_dir, read_only=False
                )
                effective_ro = bool(getattr(runner, "_read_only", False))
                effective_protected = effective_ro
                allowed = not effective_ro
            else:
                return
        except VoyagerError as exc:
            allowed = False
            err_code, detail = exc_info(exc)

        emit(
            {
                "key": make_key("py_migration_runner", op, case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_migration_runner",
                "target": op,
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "Allowed" if allowed else "Refused",
                "contains_mutation": False,
                "contains_destructive": not allowed,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": f"effective_protected={effective_protected}; {detail or ''}".strip(),
            }
        )
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)


def probe_ddl_ident_py(rec: dict[str, Any]) -> None:
    from voyager_ogm import validate_graph_name
    from voyager_ogm.bridges.falkordb import _parse_falkordb_constraint_command
    from voyager_ogm.errors import VoyagerError
    from voyager_ogm.sqlalchemy import _quote_ident

    case_id = rec["id"]
    op = rec.get("op", "")
    name = rec.get("name", "")
    surfaces = rec.get("surfaces")
    if op == "validate_graph_name" and (surfaces is None or "py_validate_graph_name" in surfaces):
        sig = inspect.signature(validate_graph_name)
        has_dialect = "dialect" in sig.parameters
        if has_dialect and rec.get("targets"):
            for tgt in rec["targets"]:
                allowed = True
                err_code = None
                try:
                    validate_graph_name(name, dialect=tgt)
                except VoyagerError as exc:
                    allowed = False
                    err_code, _ = exc_info(exc)
                emit(
                    {
                        "key": make_key("py_validate_graph_name", tgt, case_id),
                        "case_id": case_id,
                        "layer": "layer_d",
                        "surface": "py_validate_graph_name",
                        "target": tgt,
                        "allowed": allowed,
                        "strictness_rank": 0 if allowed else 5,
                        "class": "ValidIdent" if allowed else "RejectedIdent",
                        "contains_mutation": False,
                        "contains_destructive": False,
                        "recognized": allowed,
                        "mutation_clause": None,
                        "destructive_clause": None,
                        "error_code": err_code,
                        "safety": None,
                        "plan_hash": None,
                        "output_sha256": None,
                        "detail": None,
                    }
                )
        else:
            allowed = True
            err_code = None
            try:
                validate_graph_name(name)
            except VoyagerError as exc:
                allowed = False
                err_code, _ = exc_info(exc)
            emit(
                {
                    "key": make_key("py_validate_graph_name", "default", case_id),
                    "case_id": case_id,
                    "layer": "layer_d",
                    "surface": "py_validate_graph_name",
                    "target": "default",
                    "allowed": allowed,
                    "strictness_rank": 0 if allowed else 5,
                    "class": "ValidIdent" if allowed else "RejectedIdent",
                    "contains_mutation": False,
                    "contains_destructive": False,
                    "recognized": allowed,
                    "mutation_clause": None,
                    "destructive_clause": None,
                    "error_code": err_code,
                    "safety": None,
                    "plan_hash": None,
                    "output_sha256": None,
                    "detail": None,
                }
            )
    elif op == "sqlalchemy_quote":
        quoted = _quote_ident(name)
        emit(
            {
                "key": make_key("py_sqlalchemy_quote", "postgres_pgq", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_sqlalchemy_quote",
                "target": "postgres_pgq",
                "allowed": True,
                "strictness_rank": 0,
                "class": "Quoted",
                "contains_mutation": False,
                "contains_destructive": False,
                "recognized": True,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": None,
                "safety": None,
                "plan_hash": None,
                "output_sha256": sha256_text(quoted),
                "detail": quoted,
            }
        )
    elif op == "falkordb_constraint":
        allowed = True
        err_code = None
        try:
            _parse_falkordb_constraint_command(name)
        except VoyagerError as exc:
            allowed = False
            err_code, _ = exc_info(exc)
        emit(
            {
                "key": make_key("py_falkordb_constraint", "cypher_falkordb", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_falkordb_constraint",
                "target": "cypher_falkordb",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": "ValidConstraint" if allowed else "RejectedConstraint",
                "contains_mutation": False,
                "contains_destructive": False,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": None,
            }
        )
    elif op == "duckdb_bulk_undeclared_key":
        import duckdb
        from voyager_ogm.bridges.duckdb import DuckDbBridge
        from voyager_ogm.errors import VoyagerError

        col_key = rec.get("prop") or "extra_col"
        con = duckdb.connect(":memory:")
        allowed = True
        err_code = None
        cls_name = "Allowed"
        detail = None
        try:
            bridge = DuckDbBridge(con)
            bridge._fallback_bulk_ingest(
                "UNWIND $batch AS row CREATE (n:ZzGov0Tbl)",
                [{"id": 1, col_key: "extra"}],
                column_types={"id": "BIGINT"},
            )
        except VoyagerError as exc:
            allowed = False
            err_code, detail = exc_info(exc)
            cls_name = "Refused"
        except duckdb.Error as exc:
            # The guardrail permitted the statement; the engine rejected the
            # unquoted identifier before the identifier layer exists.
            cls_name = "ClientAllowedDuckDbErr"
            detail = f"duckdb:{type(exc).__name__}"
        finally:
            con.close()
        emit(
            {
                "key": make_key("py_duckdb_bulk_undeclared", "duck_pgq", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_duckdb_bulk_undeclared",
                "target": "duck_pgq",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": cls_name,
                "contains_mutation": False,
                "contains_destructive": False,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": None,
                "detail": detail,
            }
        )
    elif op == "duckdb_bulk_quote":
        import duckdb
        from voyager_ogm.bridges.duckdb import DuckDbBridge
        from voyager_ogm.errors import VoyagerError

        col_key = rec.get("prop") or 'weird"col'
        con = duckdb.connect(":memory:")
        allowed = True
        err_code = None
        cls_name = "Allowed"
        detail = None
        try:
            bridge = DuckDbBridge(con)
            bridge._fallback_bulk_ingest(
                "UNWIND $batch AS row CREATE (n:ZzGov0Tbl)",
                [{"id": 1, col_key: "value"}],
                column_types={"id": "BIGINT", col_key: "VARCHAR"},
            )
            cols = [str(row[1]) for row in con.execute("PRAGMA table_info('ZzGov0Tbl')").fetchall()]
            detail = f"cols={','.join(cols)}"
        except VoyagerError as exc:
            allowed = False
            err_code, detail = exc_info(exc)
            cls_name = "Refused"
        except duckdb.Error as exc:
            cls_name = "ClientAllowedDuckDbErr"
            detail = f"duckdb:{type(exc).__name__}"
        finally:
            con.close()
        emit(
            {
                "key": make_key("py_duckdb_bulk_quote", "duck_pgq", case_id),
                "case_id": case_id,
                "layer": "layer_d",
                "surface": "py_duckdb_bulk_quote",
                "target": "duck_pgq",
                "allowed": allowed,
                "strictness_rank": 0 if allowed else 5,
                "class": cls_name,
                "contains_mutation": False,
                "contains_destructive": False,
                "recognized": allowed,
                "mutation_clause": None,
                "destructive_clause": None,
                "error_code": err_code,
                "safety": None,
                "plan_hash": None,
                "output_sha256": sha256_text(detail or ""),
                "detail": detail,
            }
        )


def main() -> int:
    try:
        for arg in sys.argv[1:]:
            path = Path(arg)
            for line in path.read_text(encoding="utf-8").split("\n"):
                trimmed = line.strip()
                if not trimmed:
                    continue
                rec = json.loads(trimmed)
                kind = rec.get("kind")
                if kind == "statement":
                    probe_statement_py(rec)
                elif kind == "compiled":
                    probe_compiled_py(rec)
                elif kind == "query_op":
                    probe_query_op_py(rec)
                elif kind == "migration_runner":
                    probe_migration_runner_py(rec)
                elif kind == "ddl_identifier":
                    probe_ddl_ident_py(rec)
    finally:
        if _DUCKDB_SCRATCH_DIR is not None:
            shutil.rmtree(_DUCKDB_SCRATCH_DIR, ignore_errors=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
