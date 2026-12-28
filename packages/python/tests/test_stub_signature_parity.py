"""Strict parity between ``_voyager_rs.pyi`` and the compiled native module signatures."""

from __future__ import annotations

import ast
import inspect
from pathlib import Path
from typing import Any

import voyager_ogm._voyager_rs as _voyager_rs

STUB_PATH = Path(__file__).resolve().parents[1] / "voyager_ogm" / "_voyager_rs.pyi"

# The implementation accepts arbitrary ``**options``/``**kwargs`` and validates the
# names itself, so ``inspect.signature`` cannot show which options are supported.
# The stub spells them out as keyword-only parameters; these entries are compared
# against the stub's keyword-only list in the test below.
KEYWORD_OPTION_EXCLUSIONS: dict[str, tuple[str, ...]] = {
    "NativeClient.execute_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.execute": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.execute_arrow_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.execute_arrow": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.stream_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.stream": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.begin_transaction_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeClient.begin_transaction": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.execute_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.execute": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.execute_arrow_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.execute_arrow": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.stream_sync": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "NativeTransaction.stream": (
        "database",
        "timeout",
        "tx_metadata",
        "bookmarks",
        "cancel",
        "read_only",
    ),
    "compile_query_from_spec": ("engine", "engine_version"),
}

# PyO3 renders non-literal Rust defaults (``String::from(...)``, ``Some(30.0)``)
# as ``...`` in ``__text_signature__``, so the runtime placeholder cannot be
# compared to the stub's real default. The stub keeps the documented default;
# for these entries the test requires a present, non-``None`` default.
PYO3_ELLIPSIS_DEFAULT_EXCLUSIONS = frozenset(
    {
        "NativeQueryBuilder.load_csv",
        "NativeQueryBuilder.fulltext_search",
        "NativeClient",
        "compile_bulk_create",
        "compile_bulk_merge",
        "compile_bulk_merge_create_only",
        "compile_bulk_merge_labels",
        "compile_bulk_create_rel",
    }
)


def _stub_parameters(
    node: ast.FunctionDef | ast.AsyncFunctionDef,
) -> list[tuple[str, str, str | None]]:
    args = node.args
    positional = [*args.posonlyargs, *args.args]
    defaults: list[ast.expr | None] = [None] * (len(positional) - len(args.defaults)) + list(
        args.defaults
    )
    params: list[tuple[str, str, str | None]] = []
    for arg, default in zip(positional, defaults, strict=True):
        params.append((arg.arg, "pos", _stub_default(default)))
    if args.vararg is not None:
        params.append((args.vararg.arg, "vararg", None))
    for arg, default in zip(args.kwonlyargs, args.kw_defaults, strict=True):
        params.append((arg.arg, "kwonly", _stub_default(default)))
    if args.kwarg is not None:
        params.append((args.kwarg.arg, "varkw", None))
    return params


def _stub_default(node: ast.expr | None) -> str | None:
    if node is None:
        return None
    if isinstance(node, ast.Constant) and node.value is Ellipsis:
        return "..."
    return ast.unparse(node)


def _runtime_parameters(obj: Any) -> list[tuple[str, str, str | None]]:
    kind_names = {
        inspect.Parameter.POSITIONAL_ONLY: "pos",
        inspect.Parameter.POSITIONAL_OR_KEYWORD: "pos",
        inspect.Parameter.VAR_POSITIONAL: "vararg",
        inspect.Parameter.KEYWORD_ONLY: "kwonly",
        inspect.Parameter.VAR_KEYWORD: "varkw",
    }
    params: list[tuple[str, str, str | None]] = []
    for parameter in inspect.signature(obj).parameters.values():
        if parameter.default is inspect.Parameter.empty:
            default = None
        elif parameter.default is Ellipsis:
            default = "..."
        else:
            default = repr(parameter.default)
        params.append((parameter.name, kind_names[parameter.kind], default))
    return params


def _compare(
    qualified_name: str,
    stub_params: list[tuple[str, str, str | None]],
    runtime_params: list[tuple[str, str, str | None]],
) -> None:
    excluded_keyword_options = KEYWORD_OPTION_EXCLUSIONS.get(qualified_name)
    if excluded_keyword_options is not None:
        runtime_varkw = [param for param in runtime_params if param[1] == "varkw"]
        assert len(runtime_varkw) == 1, (
            f"{qualified_name}: expected exactly one runtime **options parameter, "
            f"got {runtime_params}"
        )
        stub_varkw = [param for param in stub_params if param[1] == "varkw"]
        assert not stub_varkw, f"{qualified_name}: stub must spell out keyword options"
        runtime_prefix = [param for param in runtime_params if param[1] != "varkw"]
        stub_prefix = [param for param in stub_params if param[1] != "kwonly"]
        assert stub_prefix == runtime_prefix, (
            f"{qualified_name}: positional parameters differ: "
            f"stub={stub_prefix} runtime={runtime_prefix}"
        )
        stub_kwonly = [param for param in stub_params if param[1] == "kwonly"]
        assert stub_kwonly == [(name, "kwonly", "None") for name in excluded_keyword_options], (
            f"{qualified_name}: keyword-only options differ: stub={stub_kwonly}"
        )
        return

    assert len(stub_params) == len(runtime_params), (
        f"{qualified_name}: parameter list differs: stub={stub_params} runtime={runtime_params}"
    )
    for stub_param, runtime_param in zip(stub_params, runtime_params, strict=True):
        stub_name, stub_kind, stub_default = stub_param
        runtime_name, runtime_kind, runtime_default = runtime_param
        assert (stub_name, stub_kind) == (runtime_name, runtime_kind), (
            f"{qualified_name}: parameter differs: stub={stub_param} runtime={runtime_param}"
        )
        if stub_default != runtime_default:
            assert (
                qualified_name in PYO3_ELLIPSIS_DEFAULT_EXCLUSIONS
                and runtime_default == "..."
                and stub_default not in (None, "None")
            ), (
                f"{qualified_name}.{stub_name}: default differs: "
                f"stub={stub_default!r} runtime={runtime_default!r}"
            )


def test_stub_signatures_match_runtime_names_kinds_and_defaults() -> None:
    """Every stub function and method matches runtime names, kinds and defaults."""
    tree = ast.parse(STUB_PATH.read_text(encoding="utf-8"), filename=str(STUB_PATH))
    checked: set[str] = set()

    for node in tree.body:
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
            if node.name.startswith("_"):
                continue
            obj = getattr(_voyager_rs, node.name)
            if not callable(obj):
                continue
            _compare(node.name, _stub_parameters(node), _runtime_parameters(obj))
            checked.add(node.name)
        elif isinstance(node, ast.ClassDef):
            if node.name.startswith("_"):
                continue
            cls = getattr(_voyager_rs, node.name)
            if not isinstance(cls, type):
                continue
            for item in node.body:
                if not isinstance(item, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                if item.decorator_list and _is_property(item):
                    # Properties are getset descriptors whose accessors are not
                    # callable; their stub shape is checked by test_stubs_and_exports.
                    continue
                stub_params = _stub_parameters(item)
                if item.name == "__init__":
                    if stub_params and stub_params[0][0] in ("self", "cls"):
                        stub_params = stub_params[1:]
                    runtime_params = _runtime_parameters(cls)
                else:
                    raw = cls.__dict__.get(item.name)
                    assert raw is not None, f"{node.name}.{item.name} is missing at runtime"
                    if isinstance(raw, (staticmethod, classmethod)):
                        raw = raw.__func__
                    runtime_params = _runtime_parameters(raw)
                qualified_name = (
                    node.name if item.name == "__init__" else f"{node.name}.{item.name}"
                )
                _compare(qualified_name, stub_params, runtime_params)
                checked.add(qualified_name)
                checked.add(f"{node.name}.{item.name}")

    assert checked, "no stub callables were checked"
    assert set(KEYWORD_OPTION_EXCLUSIONS) <= checked
    assert PYO3_ELLIPSIS_DEFAULT_EXCLUSIONS <= checked


def _is_property(node: ast.FunctionDef | ast.AsyncFunctionDef) -> bool:
    return any(
        (isinstance(decorator, ast.Name) and decorator.id == "property")
        or (
            isinstance(decorator, ast.Attribute)
            and isinstance(decorator.value, ast.Name)
            and decorator.value.id == node.name
            and decorator.attr in ("setter", "deleter")
        )
        for decorator in node.decorator_list
    )
