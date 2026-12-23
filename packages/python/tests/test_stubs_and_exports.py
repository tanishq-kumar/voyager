"""Tests for native stub parity, top-level __all__ exports, sync/async naming, and coded input errors."""

from __future__ import annotations

import ast
import contextlib
import importlib
import inspect
import keyword
import pkgutil
import re
import warnings
from pathlib import Path
from typing import Any

import pyarrow as pa
import pytest
import voyager_ogm
import voyager_ogm._voyager_rs as _voyager_rs
from voyager_ogm import (
    AsyncMockBridge,
    AsyncResultStream,
    AsyncSession,
    AsyncTransaction,
    Field,
    Mapped,
    MockBridge,
    Node,
    Query,
    ResultStream,
    Session,
    Transaction,
    VoyagerError,
    VoyagerInputValueError,
    VoyagerRuntimeError,
    VoyagerTransactionError,
    alias,
)
from voyager_ogm.models import (
    AliasProxy,
    reset_alias_counters,
)

STUB_PATH = Path(__file__).resolve().parents[1] / "voyager_ogm" / "_voyager_rs.pyi"
SNAPSHOT_DIR = Path(__file__).resolve().parent / "snapshots"
PUBLIC_ALL_SNAPSHOT = SNAPSHOT_DIR / "public_all.txt"
DEPRECATED_IMPORTS_SNAPSHOT = SNAPSHOT_DIR / "deprecated_imports.txt"
SQLALCHEMY_EXPORTS = frozenset(
    {
        "PropertyGraph",
        "as_cte",
        "graph_relationship",
        "graph_table",
    }
)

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


def _stub_parameters(node: ast.FunctionDef | ast.AsyncFunctionDef) -> list[tuple[str, str, bool]]:
    args = node.args
    positional = [*args.posonlyargs, *args.args]
    default_start = len(positional) - len(args.defaults)
    params: list[tuple[str, str, bool]] = [
        (arg.arg, "positional", index >= default_start) for index, arg in enumerate(positional)
    ]
    if args.vararg is not None:
        params.append((args.vararg.arg, "vararg", False))
    params.extend(
        (arg.arg, "keyword_only", default is not None)
        for arg, default in zip(args.kwonlyargs, args.kw_defaults, strict=True)
    )
    if args.kwarg is not None:
        params.append((args.kwarg.arg, "var_keyword", False))
    return params


def _runtime_parameters(target: Any) -> list[tuple[str, str, bool]]:
    kind_names = {
        inspect.Parameter.POSITIONAL_ONLY: "positional",
        inspect.Parameter.POSITIONAL_OR_KEYWORD: "positional",
        inspect.Parameter.VAR_POSITIONAL: "vararg",
        inspect.Parameter.KEYWORD_ONLY: "keyword_only",
        inspect.Parameter.VAR_KEYWORD: "var_keyword",
    }
    return [
        (param.name, kind_names[param.kind], param.default is not inspect.Parameter.empty)
        for param in inspect.signature(target).parameters.values()
    ]


def _signature_drift(
    stub_params: list[tuple[str, str, bool]],
    runtime_params: list[tuple[str, str, bool]],
) -> str | None:
    runtime_has_kwargs = any(kind == "var_keyword" for _, kind, _ in runtime_params)
    stub_has_kwargs = any(kind == "var_keyword" for _, kind, _ in stub_params)
    if runtime_has_kwargs and not stub_has_kwargs:
        runtime_non_kw = [
            param for param in runtime_params if param[1] not in ("keyword_only", "var_keyword")
        ]
        stub_non_kw = [
            param for param in stub_params if param[1] not in ("keyword_only", "var_keyword")
        ]
        if stub_non_kw != runtime_non_kw:
            return f"non-keyword params differ: stub={stub_non_kw} runtime={runtime_non_kw}"
        runtime_kwonly = [param for param in runtime_params if param[1] == "keyword_only"]
        stub_kwonly = [param for param in stub_params if param[1] == "keyword_only"]
        if stub_kwonly[: len(runtime_kwonly)] != runtime_kwonly:
            return f"keyword-only params differ: stub={stub_kwonly} runtime={runtime_kwonly}"
        return None
    if stub_params != runtime_params:
        return f"params differ: stub={stub_params} runtime={runtime_params}"
    return None


def _property_accessor_kind(node: ast.FunctionDef | ast.AsyncFunctionDef) -> str | None:
    for decorator in node.decorator_list:
        if isinstance(decorator, ast.Name) and decorator.id == "property":
            return "getter"
        if (
            isinstance(decorator, ast.Attribute)
            and isinstance(decorator.value, ast.Name)
            and decorator.value.id == node.name
            and decorator.attr in ("setter", "deleter")
        ):
            return decorator.attr
    return None


def _property_signature_drift(
    owner: str,
    cls: type,
    name: str,
    kind: str,
    stub_params: list[tuple[str, str, bool]],
) -> str | None:
    raw = cls.__dict__.get(name)
    if raw is None:
        return f"Missing runtime member {owner}.{name}"
    expected_self = ("self", "positional", False)
    if kind == "getter":
        if stub_params != [expected_self]:
            return f"property getter stub must accept only self: stub={stub_params}"
    elif (
        len(stub_params) != 2
        or stub_params[0] != expected_self
        or stub_params[1][1] != "positional"
        or stub_params[1][2]
    ):
        return f"property {kind} stub must accept (self, value): stub={stub_params}"

    if isinstance(raw, property):
        accessor = {"getter": raw.fget, "setter": raw.fset, "deleter": raw.fdel}[kind]
        if accessor is None:
            return f"runtime property {owner}.{name} has no {kind}"
        runtime_params = _runtime_parameters(accessor)
        if not runtime_params or runtime_params[0] != expected_self:
            return f"{kind} runtime params must start with self: runtime={runtime_params}"
        extra_required = [param for param in runtime_params[1:] if not param[2]]
        if extra_required:
            return f"{kind} runtime params have required arguments: runtime={runtime_params}"
        if kind == "setter":
            if len(runtime_params) < 2 or runtime_params[1][1] != "positional":
                return f"setter runtime params missing value: runtime={runtime_params}"
            if runtime_params[1][0] != stub_params[1][0]:
                return (
                    f"setter param name differs: stub={stub_params[1][0]} "
                    f"runtime={runtime_params[1][0]}"
                )
        return None
    if type(raw).__name__ == "getset_descriptor":
        # PyO3 properties are getset_descriptor objects whose accessor is not
        # callable, so inspect.signature cannot read it; the stub shape check above
        # still fails on added/renamed parameters.
        if kind in ("setter", "deleter") and not hasattr(raw, "__set__"):
            return f"runtime member {owner}.{name} has no {kind}"
        return None
    return (
        f"{owner}.{name} is declared as a property in the stub but runtime member "
        f"is {type(raw).__name__}"
    )


def test_voyager_rs_stub_signatures_match_compiled_module() -> None:
    """Every public _voyager_rs.pyi function, method and property accessor matches runtime."""
    tree = ast.parse(STUB_PATH.read_text(encoding="utf-8"), filename=str(STUB_PATH))
    checked = 0
    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if node.name.startswith("_"):
                continue
            obj = getattr(_voyager_rs, node.name)
            drift = _signature_drift(_stub_parameters(node), _runtime_parameters(obj))
            assert drift is None, f"{node.name}: {drift}"
            checked += 1
        elif isinstance(node, ast.ClassDef):
            if node.name.startswith("_"):
                continue
            cls = getattr(_voyager_rs, node.name)
            for item in node.body:
                if not isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                stub_params = _stub_parameters(item)
                property_kind = _property_accessor_kind(item)
                if property_kind is not None:
                    drift = _property_signature_drift(
                        node.name, cls, item.name, property_kind, stub_params
                    )
                    assert drift is None, f"{node.name}.{item.name}: {drift}"
                    checked += 1
                    continue
                if item.name == "__init__":
                    if stub_params and stub_params[0][0] in ("self", "cls"):
                        stub_params = stub_params[1:]
                    runtime_params = _runtime_parameters(cls)
                else:
                    raw = cls.__dict__.get(item.name)
                    assert raw is not None, f"Missing runtime member {node.name}.{item.name}"
                    assert not isinstance(raw, property) and not (
                        type(raw).__name__ == "getset_descriptor"
                    ), (
                        f"{node.name}.{item.name} is a property at runtime but declared "
                        "as a method in the stub"
                    )
                    if isinstance(raw, (staticmethod, classmethod)):
                        raw = raw.__func__
                    runtime_params = _runtime_parameters(raw)
                drift = _signature_drift(stub_params, runtime_params)
                assert drift is None, f"{node.name}.{item.name}: {drift}"
                checked += 1
    assert checked > 0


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
    assert err.statement is None
    assert err.hint is None
    assert err.position is None
    assert VoyagerError.statement is None
    assert VoyagerError.hint is None
    assert VoyagerError.position is None
    assert err.cause_kind == "user"


def test_top_level_all_exports_and_parity() -> None:
    """Top-level __all__ matches the golden snapshot and every export resolves."""
    expected_all = set(PUBLIC_ALL_SNAPSHOT.read_text(encoding="utf-8").splitlines())
    if not voyager_ogm._HAS_SQLALCHEMY:
        expected_all -= SQLALCHEMY_EXPORTS
    actual_list = list(voyager_ogm.__all__)
    all_set = set(actual_list)
    assert len(actual_list) == len(all_set), "voyager_ogm.__all__ contains duplicate names"
    assert all_set == expected_all, (
        "voyager_ogm.__all__ drifted from packages/python/tests/snapshots/public_all.txt. "
        "If the change is intentional, update the snapshot file deliberately "
        "(sorted, one name per line) together with stubs, docs, and CHANGELOG."
    )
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
    assert Mapped is voyager_ogm.Mapped
    assert alias is voyager_ogm.alias
    assert VoyagerRuntimeError is voyager_ogm.VoyagerRuntimeError
    assert VoyagerInputValueError is voyager_ogm.VoyagerInputValueError


def test_deprecated_import_shims_warn_and_resolve_to_submodule_objects() -> None:
    """Every checked-in compatibility shim warns and matches its submodule object."""
    expected = {}
    for line in DEPRECATED_IMPORTS_SNAPSHOT.read_text(encoding="utf-8").splitlines():
        name, module_name = line.split()
        expected[name] = module_name
    assert expected, "deprecated import snapshot must not be empty"
    assert voyager_ogm._DEPRECATED_IMPORTS == expected, (
        "Deprecated root import shims drifted from "
        "packages/python/tests/snapshots/deprecated_imports.txt. "
        "If the change is intentional, update the snapshot file deliberately."
    )
    all_set = set(voyager_ogm.__all__)
    for name, module_name in expected.items():
        assert name not in all_set
        assert name not in dir(voyager_ogm)
        if name in {"GraphRelationshipProperty", "GraphTableClause"}:
            if not voyager_ogm._HAS_SQLALCHEMY:
                continue
        module = importlib.import_module(module_name)
        expected_object = getattr(module, name)
        with pytest.warns(DeprecationWarning, match=re.escape(module_name)):
            resolved = getattr(voyager_ogm, name)
        assert resolved is expected_object
        assert name not in dir(voyager_ogm)
        assert name not in voyager_ogm.__dict__

    shim_name = "reset_alias_counters"
    shim_module = expected[shim_name]
    for label, statement in (
        ("from-import", f"from voyager_ogm import {shim_name}"),
        ("attribute", f"voyager_ogm.{shim_name}"),
        ("getattr", f"getattr(voyager_ogm, {shim_name!r})"),
    ):
        filename = f"<shim-{label}>"
        source = f"pass\npass\n{statement}\n"
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            exec(compile(source, filename, "exec"), {"voyager_ogm": voyager_ogm})
        deprecations = [w for w in caught if issubclass(w.category, DeprecationWarning)]
        assert len(deprecations) == 1, f"{label}: expected 1 warning, got {len(deprecations)}"
        warning = deprecations[0]
        assert warning.filename == filename
        assert warning.lineno == 3
        assert shim_module in str(warning.message)
        assert shim_name not in dir(voyager_ogm)
        assert shim_name not in voyager_ogm.__dict__


def test_public_submodule_all_exports_have_no_private_names() -> None:
    """No public module __all__ exports underscore-prefixed names."""
    private_root = [name for name in voyager_ogm.__all__ if name.startswith("_")]
    assert private_root == []
    for module_info in pkgutil.walk_packages(voyager_ogm.__path__, prefix="voyager_ogm."):
        if any(part.startswith("_") for part in module_info.name.split(".")[1:]):
            continue
        module = importlib.import_module(module_info.name)
        exported = vars(module).get("__all__")
        if exported is None:
            continue
        private_names = [name for name in exported if name.startswith("_")]
        assert private_names == [], (
            f"{module_info.name}.__all__ exports private names: {private_names}"
        )


def test_sync_async_method_name_parity() -> None:
    """AsyncSession, AsyncTransaction, and AsyncResultStream expose matching sync method names."""
    for sync_cls, async_cls, allowed_async_only in [
        (Session, AsyncSession, {"aclose"}),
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


def test_bridge_all_exports_no_private_names() -> None:
    """The bridge compatibility module never re-exports underscore-prefixed helpers."""
    import voyager_ogm.bridge as bridge_module

    assert bridge_module.__all__
    private_names = [name for name in bridge_module.__all__ if name.startswith("_")]
    assert private_names == []
    assert all(hasattr(bridge_module, name) for name in bridge_module.__all__)


@pytest.mark.asyncio
async def test_async_session_aclose_alias_closes_without_deprecation_warning() -> None:
    """AsyncSession.aclose() delegates to close() and works with contextlib.aclosing."""

    class _TrackingAsyncMockBridge(AsyncMockBridge):
        def __init__(self) -> None:
            super().__init__()
            self.close_calls = 0

        async def close(self) -> None:
            self.close_calls += 1
            await super().close()

    bridge = _TrackingAsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher")
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        await session.aclose()
    assert bridge.close_calls == 1

    bridge2 = _TrackingAsyncMockBridge()
    session2 = AsyncSession(bridge=bridge2, dialect="cypher")
    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        async with contextlib.aclosing(session2) as closing_session:
            assert closing_session is session2
    assert bridge2.close_calls == 1


def test_session_close_is_idempotent() -> None:
    """A second Session.close() call is a no-op."""

    class _TrackingMockBridge(MockBridge):
        def __init__(self) -> None:
            super().__init__()
            self.close_calls = 0

        def close(self) -> None:
            self.close_calls += 1
            super().close()

    bridge = _TrackingMockBridge()
    session = Session(bridge=bridge, dialect="cypher")
    session.close()
    session.close()
    session.close()
    assert bridge.close_calls == 1


@pytest.mark.asyncio
async def test_async_session_close_and_aclose_are_idempotent() -> None:
    """Second AsyncSession.close()/aclose() calls are no-ops, including after aclosing."""

    class _TrackingAsyncMockBridge(AsyncMockBridge):
        def __init__(self) -> None:
            super().__init__()
            self.close_calls = 0

        async def close(self) -> None:
            self.close_calls += 1
            await super().close()

    bridge = _TrackingAsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher")
    await session.close()
    await session.close()
    await session.aclose()
    assert bridge.close_calls == 1

    bridge2 = _TrackingAsyncMockBridge()
    session2 = AsyncSession(bridge=bridge2, dialect="cypher")
    async with contextlib.aclosing(session2):
        pass
    await session2.aclose()
    await session2.close()
    assert bridge2.close_calls == 1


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
