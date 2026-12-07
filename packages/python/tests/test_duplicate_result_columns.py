"""Duplicate result column names fail for mappings and Polars, not for Arrow."""

from __future__ import annotations

import pytest
from voyager_ogm.bridges.base import BridgeResult
from voyager_ogm.codecs import ensure_unique_columns, records_to_polars
from voyager_ogm.errors import VoyagerError
from voyager_ogm.session import ExecutionResult


def test_ensure_unique_columns_names_every_repeat() -> None:
    ensure_unique_columns(("id", "tag", "value"))
    with pytest.raises(VoyagerError) as exc_info:
        ensure_unique_columns(("id", "tag", "id", "tag", "id"))
    error = exc_info.value
    assert error.code == "INVALID_INPUT"
    assert "'id'" in str(error) and "'tag'" in str(error)
    assert "AS " in str(error)
    assert error.context.get("columns") == ["id", "tag"]


def test_execution_result_keeps_columns_but_rejects_mapping_output() -> None:
    result = ExecutionResult(
        records=[{"id": 2, "tag": "right"}],
        columns=("id", "tag", "id", "tag"),
    )
    assert result.columns == ("id", "tag", "id", "tag")
    with pytest.raises(VoyagerError) as exc_info:
        result.all()
    assert exc_info.value.code == "INVALID_INPUT"

    table = result.to_arrow()
    assert table.num_columns == 4
    assert table.column_names == ["id", "tag", "id", "tag"]


def test_bridge_records_to_polars_rejects_duplicate_columns() -> None:
    records = BridgeResult([{"id": 2, "tag": "right"}], columns=("id", "tag", "id", "tag"))
    with pytest.raises(VoyagerError) as exc_info:
        records_to_polars(records)
    assert exc_info.value.code == "INVALID_INPUT"
