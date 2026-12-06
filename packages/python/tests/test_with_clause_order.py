"""Tests for clear builder errors when clauses would be silently re-ordered across WITH."""

from __future__ import annotations

from collections.abc import Callable
from typing import Any

import pytest
from voyager_ogm import (
    Field,
    Node,
    Path,
    Query,
    Relationship,
    VoyagerError,
    col,
    compile_query_from_spec,
    lit,
    node,
    relationship,
    reset_alias_counters,
)


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


@node(label="Person")
class Person(Node):
    name = Field()
    age = Field()


@relationship(type_name="KNOWS")
class Knows(Relationship):
    since = Field()


def _assert_reorder_error(error: VoyagerError, expected_prefix: str) -> None:
    assert error.code == "INVALID_CLAUSE", str(error)
    message = str(error)
    assert expected_prefix in message, message
    assert "fixed order" in message, message
    assert "Multi-stage queries are not supported yet" in message, message
    assert "run two separate queries" in message, message
    assert "not in scope" not in message, message
    assert "#" not in message, message


def test_bh09_match_after_with_raises_immediately_on_builder_call() -> None:
    """BH-09 repro raises immediately at .match(), never as a confusing scope error."""
    p1 = Person.alias("p1")
    p2 = Person.alias("p2")
    k = Knows.alias("k")

    q = Query.match(p1).where(p1.name == "Alice").with_(p1)
    with pytest.raises(VoyagerError) as exc_info:
        q.match(p1).to(k).node(p2).return_(a=p1.name, b=p2.name)

    _assert_reorder_error(exc_info.value, "MATCH after WITH is not supported")
    assert "before .with_()" in str(exc_info.value)

    # Original builder remains valid and compilable when the error is caught.
    compiled = q.return_(a=p1.name).compile("cypher")
    assert compiled.statement == "MATCH (p1:Person {name: $__v0}) WITH p1 RETURN p1.name AS a"


def test_clauses_before_with_cannot_be_added_after_with() -> None:
    """Every pre-WITH clause raises immediately when chained after .with_()."""
    p1 = Person.alias("p1")
    p2 = Person.alias("p2")
    k = Knows.alias("k")

    cases: list[tuple[str, Callable[[Query], Any]]] = [
        ("MATCH after WITH is not supported", lambda q: q.match(p2)),
        ("MATCH after WITH is not supported", lambda q: q.match_node("p2", ["Person"])),
        (
            "MATCH after WITH is not supported",
            lambda q: q.match_patterns(Path.match(p2)),
        ),
        (
            "OPTIONAL MATCH after WITH is not supported",
            lambda q: q.optional_match(p1).to(k).node(p2),
        ),
        ("UNWIND after WITH is not supported", lambda q: q.unwind("$items", "item")),
        ("LOAD CSV after WITH is not supported", lambda q: q.load_csv("file:///a.csv")),
        ("LET after WITH is not supported", lambda q: q.let_("x", lit(1))),
        ("FILTER after WITH is not supported", lambda q: q.linear_filter(col("n") == "Alice")),
        ("FILTER after WITH is not supported", lambda q: q.filter_(col("n") == "Alice")),
    ]

    for expected_prefix, action in cases:
        q = Query.match(p1).with_(n=p1.name)
        with pytest.raises(VoyagerError) as exc_info:
            action(q)
        _assert_reorder_error(exc_info.value, expected_prefix)


def test_with_cannot_follow_mutations_or_return() -> None:
    """Calling .with_() after a mutation or .return_() raises immediately."""
    p1 = Person.alias("p1")
    p2 = Person.alias("p2")

    mutation_cases: list[Callable[[], Any]] = [
        lambda: Query.create(p1).with_(p1),
        lambda: Query.merge(p1).with_(p1),
        lambda: Query.match(p1).set(p1.name == "Bob").with_(p1),
        lambda: Query.match(p1).set_merge(p1, {"name": "Bob"}).with_(p1),
        lambda: Query.match(p1).delete(p1).with_(p1),
        lambda: Query.match(p1).detach_delete(p1).with_(p1),
        lambda: Query.match(p1).remove(p1.age).with_(p1),
        lambda: Query.match(p1).with_(p1).set(p1.name == "Bob").with_(p1),
        lambda: Query.match(p1).match(p2).create_relationship(p1, Knows, p2).with_(p1),
        lambda: Query.match(p1).match(p2).merge_relationship(p1, Knows, p2).with_(p1),
    ]

    for factory in mutation_cases:
        with pytest.raises(VoyagerError) as exc_info:
            factory()
        _assert_reorder_error(exc_info.value, "WITH after a mutation is not supported")

    with pytest.raises(VoyagerError) as ret_exc:
        Query.match(p1).return_(p1.name).with_(p1)
    _assert_reorder_error(ret_exc.value, "WITH after RETURN is not supported")


def test_valid_with_pipelines_and_spec_roundtrip_unchanged() -> None:
    """Valid WITH + WHERE, chained WITH, WITH + SET, and QuerySpec roundtrip remain working."""
    p = Person.alias("p")

    q_set = Query.match(p).with_(p).set(p.age == 30).return_(p.name)
    assert (
        q_set.compile("cypher").statement
        == "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    )
    spec = q_set.to_spec_dict()
    assert compile_query_from_spec(spec, "cypher")["statement"] == (
        "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    )

    q_chain = Query.match(p).with_(n=p.name).with_("n").return_("n")
    assert (
        q_chain.compile("cypher").statement == "MATCH (p:Person) WITH p.name AS n WITH n RETURN n"
    )
