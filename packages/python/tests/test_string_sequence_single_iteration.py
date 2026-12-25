"""User sequences are materialized once, matching main branch iteration counts."""

from __future__ import annotations

import pytest
from voyager_ogm import VoyagerError
from voyager_ogm._voyager_rs import (
    AstExpr,
    NativeQueryBuilder,
    NativeSchemaRegistry,
    compile_bulk_merge,
)


class CountingSequence:
    def __init__(self, items: list[object]) -> None:
        self.items = items
        self.iter_calls = 0
        self.len_calls = 0
        self.getitem_calls = 0

    def __len__(self) -> int:
        self.len_calls += 1
        return len(self.items)

    def __getitem__(self, index: int) -> object:
        self.getitem_calls += 1
        return self.items[index]

    def __iter__(self):
        self.iter_calls += 1
        return iter(self.items)


class StatefulSequence:
    """Yields an invalid second pass after a valid-looking first pass."""

    def __init__(self, first: list[object], later: list[object]) -> None:
        self.first = first
        self.later = later
        self.iter_calls = 0

    def __len__(self) -> int:
        return len(self.first)

    def __getitem__(self, index: int) -> object:
        return self.first[index]

    def __iter__(self):
        self.iter_calls += 1
        return iter(self.first if self.iter_calls == 1 else self.later)


STRING_SEQUENCE_CALLS = [
    ("AstExpr.label", lambda v: AstExpr.label("n", v)),
    ("node labels", lambda v: NativeQueryBuilder().node("n", v, None)),
    ("schema labels", lambda v: NativeSchemaRegistry().register_node("N", v, {})),
    (
        "bulk merge properties",
        lambda v: compile_bulk_merge(label="L", key_property="id", properties=v),
    ),
]

PROPERTY_SEQUENCE_CALLS = [
    ("node properties", lambda v: NativeQueryBuilder().node("n", ["L"], v)),
    ("to properties", lambda v: NativeQueryBuilder().to(["T"], "r", v)),
    ("edge properties", lambda v: NativeQueryBuilder().edge(["T"], "r", v)),
    ("from_edge properties", lambda v: NativeQueryBuilder().from_edge(["T"], "r", v)),
    (
        "node_label_expr properties",
        lambda v: NativeQueryBuilder().node_label_expr({"label": "L"}, "n", v),
    ),
    (
        "create_relationship properties",
        lambda v: NativeQueryBuilder().create_relationship("a", "R", "b", properties=v),
    ),
]


@pytest.mark.parametrize(
    ("name", "call"), STRING_SEQUENCE_CALLS, ids=[n for n, _ in STRING_SEQUENCE_CALLS]
)
def test_string_sequence_is_iterated_once(name: str, call) -> None:
    sequence = CountingSequence(["L"])
    call(sequence)
    assert sequence.iter_calls == 1, name
    assert sequence.len_calls == 1, name
    assert sequence.getitem_calls == 0, name


@pytest.mark.parametrize(
    ("name", "call"), STRING_SEQUENCE_CALLS, ids=[n for n, _ in STRING_SEQUENCE_CALLS]
)
def test_generator_is_rejected_without_being_consumed(name: str, call) -> None:
    generator = (item for item in ["L"])
    with pytest.raises(TypeError) as exc_info:
        call(generator)
    assert str(exc_info.value) == "'generator' object is not an instance of 'Sequence'", name
    assert next(generator) == "L", name


@pytest.mark.parametrize(
    ("name", "call"), STRING_SEQUENCE_CALLS, ids=[n for n, _ in STRING_SEQUENCE_CALLS]
)
def test_stateful_sequence_is_not_reiterated_to_accept(name: str, call) -> None:
    sequence = StatefulSequence(["L", 7], ["L"])
    with pytest.raises(TypeError) as exc_info:
        call(sequence)
    assert str(exc_info.value) == "'int' object is not an instance of 'str'", name
    assert sequence.iter_calls == 1, name


@pytest.mark.parametrize(
    ("name", "call"), PROPERTY_SEQUENCE_CALLS, ids=[n for n, _ in PROPERTY_SEQUENCE_CALLS]
)
def test_property_sequence_is_iterated_once(name: str, call) -> None:
    sequence = CountingSequence([("p", 1)])
    try:
        call(sequence)
    except VoyagerError:
        # A bare builder can reject the clause after extracting the properties.
        pass
    assert sequence.iter_calls == 1, name
    assert sequence.len_calls == 1, name
    assert sequence.getitem_calls == 0, name


@pytest.mark.parametrize(
    ("name", "call"), PROPERTY_SEQUENCE_CALLS, ids=[n for n, _ in PROPERTY_SEQUENCE_CALLS]
)
def test_stateful_property_sequence_is_not_reiterated_to_accept(name: str, call) -> None:
    sequence = StatefulSequence([("p", 1), 7], [("p", 1)])
    with pytest.raises(TypeError) as exc_info:
        call(sequence)
    assert str(exc_info.value) == "'int' object is not an instance of 'tuple'", name
    assert sequence.iter_calls == 1, name
