"""FalkorDB writes use one duration text across bridge, native, and typed literals."""

from __future__ import annotations

import datetime

import pytest
from voyager_ogm import _voyager_rs
from voyager_ogm.bridge import _adapt_falkordb_value
from voyager_ogm.query import Query

TIMEDELTA_CASES = [
    ("zero", datetime.timedelta(0), "PT0S"),
    ("positive", datetime.timedelta(days=3, seconds=14706), "P3DT4H5M6S"),
    ("positive-hours", datetime.timedelta(hours=2), "PT2H"),
    ("positive-microseconds", datetime.timedelta(microseconds=1), "PT0.000001S"),
    ("whole-negative-days", datetime.timedelta(days=-2), "-P2D"),
    ("negative-hours", datetime.timedelta(hours=-2), "P-1DT22H"),
    ("negative-days-hours", datetime.timedelta(days=-1, hours=-2), "P-2DT22H"),
    ("negative-seconds", datetime.timedelta(seconds=-5), "P-1DT23H59M55S"),
    ("negative-microseconds", datetime.timedelta(microseconds=-1), "P-1DT23H59M59.999999S"),
]


@pytest.mark.parametrize(
    ("label", "value", "expected"),
    TIMEDELTA_CASES,
    ids=[case[0] for case in TIMEDELTA_CASES],
)
def test_falkordb_bridge_timedelta_matches_native_encoder(
    label: str, value: datetime.timedelta, expected: str
) -> None:
    """The bridge binds the driver's text, including mixed-sign negative values."""
    native_text = _voyager_rs.format_timedelta_iso(
        value.days,
        value.seconds,
        value.microseconds,
    )

    assert native_text == expected, label
    assert _adapt_falkordb_value(value) == native_text


@pytest.mark.parametrize(
    ("label", "value", "expected"),
    TIMEDELTA_CASES,
    ids=[case[0] for case in TIMEDELTA_CASES],
)
def test_falkordb_typed_literal_matches_bridge_timedelta(
    label: str, value: datetime.timedelta, expected: str
) -> None:
    """A typed timedelta predicate binds exactly the text the bridge writes."""
    compiled = Query().return_(v=value).compile("falkordb")

    assert compiled.parameters == {"__v0": expected}, label
    assert _adapt_falkordb_value(value) == compiled.parameters["__v0"]


def test_falkordb_bridge_adapts_nested_timedeltas_with_driver_text() -> None:
    """Recursive parameter adaptation keeps the same text inside lists and maps."""
    value = datetime.timedelta(days=-1, hours=-2)
    expected = _voyager_rs.format_timedelta_iso(
        value.days,
        value.seconds,
        value.microseconds,
    )

    assert _adapt_falkordb_value([value, {"du": value}]) == [expected, {"du": expected}]
