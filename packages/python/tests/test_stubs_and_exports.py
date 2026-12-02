"""Tests for native stub parity, top-level __all__ exports, sync/async naming, and coded input errors."""

from __future__ import annotations

import ast
import contextlib
import keyword
import warnings
from pathlib import Path
from typing import Any

import pyarrow as pa
import pytest
import voyager_ogm
import voyager_ogm._voyager_rs as _voyager_rs
from voyager_ogm import (
    AliasProxy,
    AsyncMockBridge,
    AsyncRelationshipManager,
    AsyncResultStream,
    AsyncSession,
    AsyncTransaction,
    Field,
    Mapped,
    Node,
    Query,
    RelationshipDescriptor,
    RelationshipManager,
    ResultStream,
    Session,
    Transaction,
    VoyagerError,
    VoyagerInputValueError,
    VoyagerRuntimeError,
    VoyagerTransactionError,
    alias,
    reset_alias_counters,
)

STUB_PATH = Path(__file__).resolve().parents[1] / "voyager_ogm" / "_voyager_rs.pyi"

TRACKED_DUNDERS = frozenset(
    {
        "__iter__",
        "__next__",
        "__aiter__",
        "__anext__",
        "__enter__",
        "__exit__",
        "__aenter__",
        "__aexit__",
        "__len__",
        "__copy__",
        "__deepcopy__",
        "__arrow_c_stream__",
        "__eq__",
        "__ne__",
        "__lt__",
        "__le__",
        "__gt__",
        "__ge__",
        "__add__",
        "__radd__",
        "__sub__",
        "__rsub__",
        "__mul__",
        "__rmul__",
        "__truediv__",
        "__rtruediv__",
        "__mod__",
        "__rmod__",
        "__neg__",
        "__and__",
        "__rand__",
        "__or__",
        "__ror__",
        "__xor__",
        "__rxor__",
        "__invert__",
    }
)


def _parse_stub_definitions() -> tuple[dict[str, ast.AST], dict[str, set[str]]]:
    tree = ast.parse(STUB_PATH.read_text(encoding="utf-8"), filename=str(STUB_PATH))
    top_defs: dict[str, ast.AST] = {}
    class_members: dict[str, set[str]] = {}
    for node in tree.body:
        if isinstance(node, ast.ClassDef):
            top_defs[node.name] = node
            members: set[str] = set()
            for item in node.body:
                if isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    members.add(item.name)
                elif isinstance(item, ast.AnnAssign) and isinstance(item.target, ast.Name):
                    members.add(item.target.id)
            class_members[node.name] = members
        elif isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            top_defs[node.name] = node
        elif isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name):
            top_defs[node.target.id] = node
    return top_defs, class_members


def test_voyager_rs_stub_matches_compiled_module() -> None:
    """Every public symbol and class member in _voyager_rs must be declared in _voyager_rs.pyi."""
    top_defs, class_members = _parse_stub_definitions()

    module_public = {name for name in dir(_voyager_rs) if not name.startswith("_")}
    stub_public = {name for name in top_defs if not name.startswith("_")}
    assert module_public == stub_public, (
        f"Top-level stub drift: missing={sorted(module_public - stub_public)}, "
        f"extra={sorted(stub_public - module_public)}"
    )

    for cls_name in sorted(module_public):
        obj = getattr(_voyager_rs, cls_name)
        if not isinstance(obj, type):
            continue
        assert cls_name in class_members, f"Missing class {cls_name} in _voyager_rs.pyi"
        stub_set = set(class_members[cls_name])

        runtime_members: set[str] = set()
        for member in obj.__dict__:
            if member == "__new__":
                continue
            if keyword.iskeyword(member) and f"{member}_" in stub_set:
                # PyO3 r#return / r#with expose Python keywords alongside return_ / with_.
                continue
            if not member.startswith("_") or member in TRACKED_DUNDERS or member in stub_set:
                runtime_members.add(member)

        if "__init__" in stub_set and "__new__" in obj.__dict__:
            runtime_members.add("__init__")

        assert runtime_members == stub_set, (
            f"Class {cls_name} stub drift: "
            f"missing_from_stub={sorted(runtime_members - stub_set)}, "
            f"extra_in_stub={sorted(stub_set - runtime_members)}"
        )


def test_voyager_transaction_error_exposes_diagnostic_attributes() -> None:
    """VoyagerTransactionError inherits and exposes all VoyagerError diagnostic attributes."""
    err = VoyagerTransactionError(
        "tx failed",
        code="TRANSACTION_ERROR",
        context={"engine": "postgres"},
        docs_url="https://example.invalid",
        path="/tx",
        skipped=["CREATE INDEX"],
    )
    assert isinstance(err, VoyagerError)
    assert isinstance(err, RuntimeError)
    assert isinstance(err, ValueError)
    assert err.code == "TRANSACTION_ERROR"
    assert err.severity == "error"
    assert err.context == {"engine": "postgres"}
    assert err.docs_url == "https://example.invalid"
    assert err.path == "/tx"
    assert err.skipped == ["CREATE INDEX"]
    assert err.cause_kind == "user"


def test_top_level_all_exports_and_parity() -> None:
    """Top-level __all__ includes every documented public export without missing attributes."""
    expected_new_exports = {
        "AliasProxy",
        "AsyncRelationshipManager",
        "Mapped",
        "RelationshipDescriptor",
        "RelationshipManager",
        "VoyagerInputValueError",
        "VoyagerRuntimeError",
        "alias",
    }
    all_set = set(voyager_ogm.__all__)
    assert expected_new_exports.issubset(all_set)
    for name in all_set:
        assert hasattr(voyager_ogm, name), f"{name!r} in __all__ is missing on voyager_ogm"

    import types as _types

    ignored = {"Any", "TYPE_CHECKING"}
    non_module_public = {
        name
        for name in dir(voyager_ogm)
        if not name.startswith("_")
        and name not in ignored
        and not isinstance(getattr(voyager_ogm, name), _types.ModuleType)
    }
    assert non_module_public.issubset(all_set), (
        f"Public non-module symbols missing from __all__: {sorted(non_module_public - all_set)}"
    )
    assert AliasProxy is voyager_ogm.AliasProxy
    assert Mapped is voyager_ogm.Mapped
    assert alias is voyager_ogm.alias
    assert RelationshipDescriptor is voyager_ogm.RelationshipDescriptor
    assert RelationshipManager is voyager_ogm.RelationshipManager
    assert AsyncRelationshipManager is voyager_ogm.AsyncRelationshipManager
    assert VoyagerRuntimeError is voyager_ogm.VoyagerRuntimeError
    assert VoyagerInputValueError is voyager_ogm.VoyagerInputValueError


def test_sync_async_method_name_parity() -> None:
    """AsyncSession, AsyncTransaction, and AsyncResultStream expose matching sync method names."""
    for sync_cls, async_cls, allowed_async_only in [
        (Session, AsyncSession, set()),
        (Transaction, AsyncTransaction, set()),
        (ResultStream, AsyncResultStream, {"aclose", "open"}),
    ]:
        sync_public = {m for m in dir(sync_cls) if not m.startswith("_")}
        async_public = {m for m in dir(async_cls) if not m.startswith("_")}
        assert sync_public - async_public == set(), (
            f"{async_cls.__name__} missing sync methods: {sorted(sync_public - async_public)}"
        )
        assert async_public - sync_public == allowed_async_only, (
            f"{async_cls.__name__} unexpected extra methods: "
            f"{sorted((async_public - sync_public) - allowed_async_only)}"
        )


@pytest.mark.asyncio
async def test_async_session_explore_and_stream_arrow_reader_and_aclose_alias() -> None:
    """Covers AsyncSession.explore(), AsyncResultStream.to_arrow_reader(), and aclose() alias."""
    bridge = AsyncMockBridge()
    bridge.queue_result([{"source": "A", "target": "B", "rel": "KNOWS"}])
    session = AsyncSession(bridge=bridge, dialect="cypher")
    viewer = await session.explore("MATCH (a)-[r]->(b) RETURN a, r, b")
    assert len(viewer.nodes) == 2
    assert len(viewer.edges) == 1

    bridge2 = AsyncMockBridge()
    bridge2.queue_result([{"i": idx, "s": f"r{idx}"} for idx in range(1, 16)])
    session2 = AsyncSession(bridge=bridge2, dialect="cypher")
    async with session2.stream("MATCH (n) RETURN n", fetch_size=5) as stream:
        reader = await stream.to_arrow_reader()
        assert isinstance(reader, pa.RecordBatchReader)
        table = reader.read_all()
        assert table.num_rows == 15
        assert table.column_names == ["i", "s"]
        with pytest.raises(RuntimeError, match="only be called once"):
            await stream.to_arrow_reader()

    bridge3 = AsyncMockBridge()
    bridge3.queue_result([{"i": 1}])
    session3 = AsyncSession(bridge=bridge3, dialect="cypher")
    stream3: Any = await session3.stream("MATCH (n) RETURN n", fetch_size=5)
    # ``aclose`` is a supported alias (contextlib.aclosing calls it), so it must
    # not warn even when warnings are treated as errors.
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        await stream3.aclose()
    assert stream3.is_closed is True
    assert session3.active_stream_count == 0

    bridge4 = AsyncMockBridge()
    bridge4.queue_result([{"i": 2}])
    session4 = AsyncSession(bridge=bridge4, dialect="cypher")
    async with contextlib.aclosing(
        await session4.stream("MATCH (n) RETURN n", fetch_size=5)
    ) as stream4:
        assert stream4.is_closed is False
    assert stream4.is_closed is True
    assert session4.active_stream_count == 0


def test_legacy_model_alias_shim_warns_and_still_builds_queries() -> None:
    """``Model("p")`` and ``Model(alias="p")`` warn but keep the 0.5.x query-alias behaviour."""

    class ShimPerson(Node):
        name: Mapped[str] = Field(primary_key=True)
        age: Mapped[int] = Field(default=0)

    reset_alias_counters()
    with pytest.warns(DeprecationWarning, match="is deprecated for query aliasing"):
        positional = ShimPerson("p")
    assert positional.alias == "p"
    assert (
        Query.match(positional)
        .where(positional.age > 1)
        .compile("cypher")
        .statement.startswith("MATCH (p:ShimPerson)")
    )

    with pytest.warns(DeprecationWarning, match="is deprecated for query aliasing"):
        keyword = ShimPerson(alias="q")
    assert keyword.alias == "q"

    proxy = ShimPerson.alias("r")
    assert proxy.alias == "r"
    assert isinstance(proxy, AliasProxy)
