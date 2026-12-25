"""Stream schema widening keeps non-finite floats as JSON tokens on every path."""

from __future__ import annotations

import math

import pytest
from test_native_result_stream import (
    _BoltStreamStub,
    _ps_float,
    _ps_int_any,
    _ps_list_any,
    _ps_str_any,
)
from voyager_ogm import AsyncMockBridge, AsyncSession, MockBridge, Session

pytestmark = pytest.mark.filterwarnings("ignore::ResourceWarning")


def _expected_strings(values: list[float]) -> list[str]:
    return [
        "NaN" if math.isnan(value) else ("Infinity" if value > 0 else "-Infinity")
        for value in values
    ]


def _bridge_rows() -> list[dict[str, object]]:
    return [
        {"v": 1},
        {"v": "x"},
        {"v": float("nan")},
        {"v": float("inf")},
        {"v": float("-inf")},
        {"v": 2.0},
    ]


def _assert_bridge_table(table: object) -> None:
    assert table.schema.field("v").type == __import__("pyarrow").string()
    assert table.to_pydict() == {
        "v": ["1", '"x"', *_expected_strings([float("nan"), float("inf"), float("-inf")]), "2.0"]
    }


def test_sync_bridge_stream_widening_emits_nonfinite_tokens() -> None:
    bridge = MockBridge()
    bridge.queue_result(_bridge_rows())
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 6) AS i RETURN i AS v", fetch_size=2) as stream:
            table = stream.to_arrow_reader().read_all()
    _assert_bridge_table(table)


@pytest.mark.asyncio
async def test_async_bridge_stream_widening_emits_nonfinite_tokens() -> None:
    bridge = AsyncMockBridge()
    bridge.queue_result(_bridge_rows())
    async with AsyncSession(bridge=bridge, dialect="cypher") as session:
        async with session.stream("UNWIND range(1, 6) AS i RETURN i AS v", fetch_size=2) as stream:
            table = (await stream.to_arrow_reader()).read_all()
    _assert_bridge_table(table)


def test_bridge_stream_widening_emits_nested_nonfinite_tokens() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {"v": 1},
            {"v": "x"},
            {"v": [float("nan"), 1.5]},
            {"v": [float("-inf"), 2.5]},
        ]
    )
    with Session(bridge=bridge, dialect="cypher") as session:
        with session.stream("UNWIND range(1, 4) AS i RETURN i AS v", fetch_size=2) as stream:
            table = stream.to_arrow_reader().read_all()
    assert table.to_pydict() == {"v": ["1", '"x"', "[NaN,1.5]", "[-Infinity,2.5]"]}


def _native_provider(query: str) -> tuple[list[str], list[list[bytes]]]:
    del query
    rows = [
        [_ps_int_any(1)],
        [_ps_str_any("x")],
        [_ps_float(float("nan"))],
        [_ps_float(float("inf"))],
        [_ps_float(float("-inf"))],
        [_ps_float(2.0)],
    ]
    return ["v"], rows


def _assert_native_table(table: object) -> None:
    import pyarrow as pa

    assert table.schema.field("v").type == pa.string()
    assert table.to_pydict() == {
        "v": ["1", '"x"', *_expected_strings([float("nan"), float("inf"), float("-inf")]), "2.0"]
    }


def test_sync_native_stream_widening_emits_nonfinite_tokens() -> None:
    stub = _BoltStreamStub(row_provider=_native_provider)
    try:
        with Session(stub.uri, dialect="cypher", pool_size=1) as session:
            with session.stream("WIDEN_JSON", fetch_size=2) as stream:
                table = stream.to_arrow_reader().read_all()
    finally:
        stub.close()
    _assert_native_table(table)


@pytest.mark.asyncio
async def test_async_native_stream_widening_emits_nonfinite_tokens() -> None:
    stub = _BoltStreamStub(row_provider=_native_provider)
    try:
        async with AsyncSession(stub.uri, dialect="cypher", pool_size=1) as session:
            async with session.stream("WIDEN_JSON", fetch_size=2) as stream:
                table = (await stream.to_arrow_reader()).read_all()
    finally:
        stub.close()
    _assert_native_table(table)


def test_bridge_stream_widening_emits_nested_list_nonfinite_tokens_from_native_values() -> None:
    # Native list chunks skip JSON encoding and widen through the same Python serializer.
    stub = _BoltStreamStub(
        row_provider=lambda _query: (
            ["v"],
            [
                [_ps_int_any(1)],
                [_ps_str_any("x")],
                [_ps_list_any([_ps_float(float("nan")), _ps_float(1.5)])],
                [_ps_list_any([_ps_float(float("-inf")), _ps_float(2.5)])],
            ],
        )
    )
    try:
        with Session(stub.uri, dialect="cypher", pool_size=1) as session:
            with session.stream("WIDEN_NESTED", fetch_size=2) as stream:
                table = stream.to_arrow_reader().read_all()
    finally:
        stub.close()
    assert table.to_pydict() == {"v": ["1", '"x"', "[NaN,1.5]", "[-Infinity,2.5]"]}
