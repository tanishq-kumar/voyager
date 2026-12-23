"""Unit tests for signature resolution and multi-label bulk plans."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    AmbiguousModelError,
    Field,
    Mapped,
    Node,
    SchemaRegistry,
)
from voyager_ogm._voyager_rs import ModelBinding
from voyager_ogm.ingestion import (
    create_bulk_create_plan,
    create_bulk_merge_plan,
)


class ZzIid1Employee(Node):
    __labels__ = ["zz_iid1_Person", "zz_iid1_Employee"]

    id: Mapped[int] = Field(primary_key=True)
    name: str


class ZzIid1Contractor(Node):
    __labels__ = ["zz_iid1_Person", "zz_iid1_Contractor"]

    id: Mapped[int] = Field(primary_key=True)
    name: str


class ZzIid1Person(Node):
    __labels__ = ["zz_iid1_Person"]

    id: Mapped[int] = Field(primary_key=True)
    name: str


class ZzIid1DuplicateLabels(Node):
    __labels__ = ["zz_iid1_Dup", "zz_iid1_Dup"]

    id: Mapped[int] = Field(primary_key=True)
    name: str


def _registry() -> SchemaRegistry:
    registry = SchemaRegistry()
    for model_id, name, labels in [
        ("pkg.ZzIid1Person", "ZzIid1Person", ["zz_iid1_Person"]),
        ("pkg.ZzIid1Employee", "ZzIid1Employee", ["zz_iid1_Person", "zz_iid1_Employee"]),
        (
            "pkg.ZzIid1Contractor",
            "ZzIid1Contractor",
            ["zz_iid1_Person", "zz_iid1_Contractor"],
        ),
    ]:
        registry.register_node_with_identity(model_id, name, labels, {})
    return registry


def test_resolve_signature_picks_largest_match() -> None:
    binding = _registry().resolve_signature(["zz_iid1_Person", "zz_iid1_Employee"])
    assert isinstance(binding, ModelBinding)
    assert binding is not None
    assert binding.model_id == "pkg.ZzIid1Employee"
    assert binding.name == "ZzIid1Employee"
    assert binding.labels == ["zz_iid1_Person", "zz_iid1_Employee"]
    assert binding.storage_label() == "zz_iid1_Person"


def test_resolve_signature_unmapped_returns_none() -> None:
    assert _registry().resolve_signature(["zz_iid1_Other"]) is None


def test_resolve_signature_tie_raises_ambiguous_model_error() -> None:
    with pytest.raises(AmbiguousModelError) as exc_info:
        _registry().resolve_signature(["zz_iid1_Person", "zz_iid1_Employee", "zz_iid1_Contractor"])
    assert exc_info.value.code == "AMBIGUOUS_MODEL"
    assert "pkg.ZzIid1Contractor" in str(exc_info.value)
    assert "pkg.ZzIid1Employee" in str(exc_info.value)


def test_bulk_create_plan_writes_every_declared_label() -> None:
    plan = create_bulk_create_plan(
        ZzIid1Employee,
        [{"id": 1, "name": "Ada"}],
    )
    assert ":zz_iid1_Person:zz_iid1_Employee" in plan.statement
    assert plan.batches_data == [[{"id": 1, "name": "Ada"}]]


def test_bulk_merge_plan_adds_extra_labels_only_on_create() -> None:
    plan = create_bulk_merge_plan(
        ZzIid1Employee,
        "id",
        [{"id": 1, "name": "Ada"}],
    )
    assert "MERGE (_zz_iid1_person_0:zz_iid1_Person {id: row.id})" in plan.statement
    assert "ON CREATE SET _zz_iid1_person_0:zz_iid1_Employee" in plan.statement
    on_match = plan.statement.split("ON MATCH SET", maxsplit=1)[1]
    assert ":zz_iid1_Employee" not in on_match


def test_duplicate_declared_labels_are_deduplicated_in_bulk_plans() -> None:
    create = create_bulk_create_plan(
        ZzIid1DuplicateLabels,
        [{"id": 1, "name": "Ada"}],
    )
    assert "CREATE (_zz_iid1_dup_0:zz_iid1_Dup)" in create.statement
    assert ":zz_iid1_Dup:zz_iid1_Dup" not in create.statement

    merge = create_bulk_merge_plan(
        ZzIid1DuplicateLabels,
        "id",
        [{"id": 1, "name": "Ada"}],
    )
    assert "MERGE (_zz_iid1_dup_0:zz_iid1_Dup {id: row.id})" in merge.statement
    assert ":zz_iid1_Dup:zz_iid1_Dup" not in merge.statement
    assert "ON CREATE SET _zz_iid1_dup_0:zz_iid1_Dup" not in merge.statement


def test_compile_bulk_create_accepts_the_legacy_label_keyword() -> None:
    from voyager_ogm._voyager_rs import compile_bulk_create as compile_bulk_create_native

    compiled = compile_bulk_create_native(label="Person", properties=["name"])
    assert "CREATE (_person_0:Person)" in compiled["statement"]

    both = compile_bulk_create_native(
        labels=["Person", "Employee"],
        label="Ignored",
        properties=["name"],
    )
    assert "CREATE (_person_0:Person:Employee)" in both["statement"]
