"""Offline PostgreSQL bridge json/jsonb cast parameter encoding checks."""

from __future__ import annotations

import importlib
from typing import Any
from unittest.mock import MagicMock

import pytest
from voyager_ogm import Json
from voyager_ogm.bridge import PostgresBridge

Jsonb: Any = None
try:
    Jsonb = importlib.import_module("psycopg.types.json").Jsonb
except ImportError:  # pragma: no cover - psycopg is a test dependency
    pass


@pytest.mark.skipif(Jsonb is None, reason="psycopg is not installed")
def test_json_cast_keeps_null_and_plain_strings_for_server_to_parse() -> None:
    bridge = PostgresBridge(MagicMock())

    _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": None})
    assert ordered == [None]

    for text in ['{"a": 1}', "[1, 2]", '"text"']:
        _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": text})
        assert ordered == [text]

    _, ordered = bridge._format_pgq_statement("SELECT $v::json AS v", {"v": None})
    assert ordered == [None]

    _, ordered = bridge._format_pgq_statement("SELECT $v::json AS v", {"v": "{}"})
    assert ordered == ["{}"]


@pytest.mark.skipif(Jsonb is None, reason="psycopg is not installed")
def test_json_cast_still_wraps_dict_list_and_json_marker() -> None:
    bridge = PostgresBridge(MagicMock())

    _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": {"a": 1}})
    assert isinstance(ordered[0], Jsonb)
    assert ordered[0].obj == {"a": 1}

    _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": [1, {}]})
    assert isinstance(ordered[0], Jsonb)
    assert ordered[0].obj == [1, {}]

    _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": Json(None)})
    assert isinstance(ordered[0], Jsonb)
    assert ordered[0].obj is None

    _, ordered = bridge._format_pgq_statement("SELECT $v::jsonb AS v", {"v": Json("not json")})
    assert isinstance(ordered[0], Jsonb)
    assert ordered[0].obj == "not json"


@pytest.mark.skipif(Jsonb is None, reason="psycopg is not installed")
def test_function_call_parentheses_do_not_force_json_encoding() -> None:
    bridge = PostgresBridge(MagicMock())

    for statement in (
        "SELECT array_to_json($v)::jsonb AS v",
        "SELECT coalesce($v)::jsonb AS v",
        "SELECT lower($v)::jsonb AS v",
        "SELECT ROW($v)::jsonb AS v",
        "SELECT f(($v))::jsonb AS v",
        'SELECT "lower"($v)::jsonb AS v',
        "SELECT left($v)::jsonb AS v",
        "SELECT coalesce($v, '{}')::jsonb AS v",
    ):
        _, ordered = bridge._format_pgq_statement(statement, {"v": [1, 2]})
        assert not isinstance(ordered[0], Jsonb), statement

    for statement in (
        "SELECT array_to_json($v)::jsonb AS v",
        "SELECT lower($v)::jsonb AS v",
        "SELECT ROW($v)::jsonb AS v",
    ):
        _, ordered = bridge._format_pgq_statement(statement, {"v": [1, 2]})
        assert ordered == [[1, 2]], statement


@pytest.mark.skipif(Jsonb is None, reason="psycopg is not installed")
def test_untyped_and_other_cast_parameters_stay_plain() -> None:
    bridge = PostgresBridge(MagicMock())

    _, ordered = bridge._format_pgq_statement("SELECT $v AS v", {"v": "text"})
    assert ordered == ["text"]

    _, ordered = bridge._format_pgq_statement("SELECT $v::text AS v", {"v": None})
    assert ordered == [None]

    _, ordered = bridge._format_pgq_statement("SELECT $v::int AS v", {"v": 3})
    assert ordered == [3]
