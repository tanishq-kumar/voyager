"""Runtime help for the compiled ``_voyager_rs`` module and its public members."""

from __future__ import annotations

from typing import Any

import voyager_ogm._voyager_rs as _voyager_rs
from voyager_ogm import VoyagerError, VoyagerTransactionError


def _public_members(cls: type) -> list[tuple[str, Any]]:
    return [
        (name, raw)
        for name, raw in cls.__dict__.items()
        if not (name.startswith("__") and name.endswith("__"))
    ]


def test_public_native_functions_classes_and_members_have_docstrings() -> None:
    """Every public native callable, class, property and method has runtime help."""
    missing: list[str] = []
    for name in dir(_voyager_rs):
        if name.startswith("_"):
            continue
        obj = getattr(_voyager_rs, name)
        if isinstance(obj, type):
            if not obj.__doc__:
                missing.append(f"{name}.__doc__")
            for member_name, raw in _public_members(obj):
                if isinstance(raw, property):
                    target = raw.fget
                elif isinstance(raw, (staticmethod, classmethod)):
                    target = raw.__func__
                elif callable(raw) or type(raw).__name__.endswith("descriptor"):
                    target = raw
                else:
                    continue
                if not getattr(target, "__doc__", None):
                    missing.append(f"{name}.{member_name}.__doc__")
        elif callable(obj) and not obj.__doc__:
            missing.append(f"{name}.__doc__")
    assert missing == [], f"missing runtime docstrings: {missing}"


def test_exception_classes_have_docstrings() -> None:
    """VoyagerError and VoyagerTransactionError expose non-empty class help."""
    assert VoyagerError.__doc__
    assert VoyagerTransactionError.__doc__
    assert VoyagerError.__init__.__doc__


def test_native_query_builder_does_not_export_keyword_aliases() -> None:
    """Keyword-named aliases are gone; the trailing-underscore methods remain."""
    builder_cls = _voyager_rs.NativeQueryBuilder
    assert "with" not in builder_cls.__dict__
    assert "return" not in builder_cls.__dict__
    assert callable(builder_cls.with_)
    assert callable(builder_cls.return_)
    assert builder_cls.with_.__doc__
    assert builder_cls.return_.__doc__
