"""Runs the ``>>>`` docstring examples in ``voyager_ogm`` offline."""

from __future__ import annotations

import doctest
import importlib
import io
from pathlib import Path
from typing import Any

import pytest
import voyager_ogm
from voyager_ogm import (
    Field,
    FullTextIndex,
    Json,
    Mapped,
    Node,
    Query,
    Relationship,
    label,
)
from voyager_ogm._voyager_rs import generate_synthetic_stream
from voyager_ogm.models import reset_alias_counters
from voyager_ogm.schema_export import export_schema, introspect_schema
from voyager_ogm.session import Session
from voyager_ogm.streaming import QueryResult, to_arrow, to_polars
from voyager_ogm.unit_of_work import UnitOfWork


def _fixture_globals() -> dict[str, Any]:
    """Builds the example models and objects shared by the docstring examples."""

    class Person(Node):
        __label__ = "Person"
        name: str
        age: int | None = Field(ge=0)
        city: str = "NY"
        id: int = Field(primary_key=True)
        first_name: str = ""
        last_name: str = ""
        salary: float = 0.0
        country: str = ""
        lat: float = 0.0
        lon: float = 0.0
        embedding: list[float] = Field(default_factory=list)

    class Movie(Node):
        __label__ = "Movie"
        title: str

    class Knows(Relationship):
        __type__ = "KNOWS"
        since: int = 2024

    class ActedIn(Relationship):
        __type__ = "ACTED_IN"
        __source_labels__ = ["Person"]
        __target_labels__ = ["Movie"]
        role: str = "Actor"
        since: int = 2000

    reset_alias_counters()
    p = Person.alias("p")
    u = Person.alias("u")
    f = Person.alias("f")
    c = Person.alias("c")
    query = Query.match(p).where(p.age >= 21).return_(p.name, p.age).limit(10)
    fn_module = importlib.import_module("voyager_ogm.fn")
    return {
        "Person": Person,
        "Movie": Movie,
        "Knows": Knows,
        "ActedIn": ActedIn,
        "p": p,
        "u": u,
        "f": f,
        "c": c,
        "query": query,
        "fn": fn_module,
        "label": label,
        "target_vec": [0.25, 0.75],
        "stream": generate_synthetic_stream(3),
        "uow": UnitOfWork(),
        "session": Session(),
        "Field": Field,
        "FullTextIndex": FullTextIndex,
        "Json": Json,
        "Mapped": Mapped,
        "Node": Node,
        "Query": Query,
        "QueryResult": QueryResult,
        "Relationship": Relationship,
        "to_polars": to_polars,
        "to_arrow": to_arrow,
        "export_schema": export_schema,
        "introspect_schema": introspect_schema,
        "reset_alias_counters": reset_alias_counters,
    }


def _modules_with_doctests() -> list[str]:
    package_dir = Path(voyager_ogm.__file__).resolve().parent
    names: list[str] = []
    for path in sorted(package_dir.rglob("*.py")):
        if ">>>" not in path.read_text(encoding="utf-8"):
            continue
        relative = path.relative_to(package_dir.parent).with_suffix("")
        parts = list(relative.parts)
        if parts[-1] == "__init__":
            parts.pop()
        names.append(".".join(parts))
    return names


@pytest.mark.parametrize("module_name", _modules_with_doctests())
def test_module_docstring_examples(module_name: str) -> None:
    """Every ``>>>`` example in the module runs offline with the shared fixtures."""
    module = importlib.import_module(module_name)
    # Module-level ``__getattr__`` dispatch (for example ``voyager_ogm.fn``)
    # would answer the finder's ``__test__`` probe with a callable, so pin it.
    had_test_dict = "__test__" in module.__dict__
    if not had_test_dict:
        module.__dict__["__test__"] = {}
    try:
        finder = doctest.DocTestFinder()
        tests = [
            test for test in finder.find(module, globs=module.__dict__.copy()) if test.examples
        ]
    finally:
        if not had_test_dict:
            module.__dict__.pop("__test__", None)
    assert tests, f"{module_name} has no doctest examples"

    for test in tests:
        test.globs.update(_fixture_globals())
        runner = doctest.DocTestRunner()
        output = io.StringIO()
        result = runner.run(test, out=output.write)
        assert result.failed == 0, f"{test.name} failed:\n{output.getvalue()}"
