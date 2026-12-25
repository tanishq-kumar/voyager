"""Apache AGE agtype large integers decode as float like the native parser."""

from __future__ import annotations

from voyager_ogm.agtype import decode_agtype


def test_decode_agtype_large_integer_matches_native_float() -> None:
    for raw in (
        "9223372036854775808",
        "9223372036854775808::numeric",
        "-9223372036854775809",
    ):
        value = decode_agtype(raw)
        assert isinstance(value, float)
        assert value == float(raw.removesuffix("::numeric"))
