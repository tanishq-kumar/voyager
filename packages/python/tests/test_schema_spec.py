"""Tests for Schema Spec v1 JSON Schema validation and capability-aware SchemaDiff (#496)."""

from __future__ import annotations

import datetime
import json
from pathlib import Path
from typing import Any

import pytest
from jsonschema import Draft202012Validator, ValidationError
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Point,
    Relationship,
    VoyagerError,
    diff_schemas,
    export_schema,
    node,
    relationship,
)
from voyager_ogm.errors import SchemaValidationError

REPO_ROOT = Path(__file__).resolve().parents[3]
SCHEMA_SPEC_PATH = REPO_ROOT / "spec" / "schema_spec.v1.schema.json"
SCHEMA_SPEC = json.loads(SCHEMA_SPEC_PATH.read_text(encoding="utf-8"))
VALIDATOR = Draft202012Validator(SCHEMA_SPEC)


@node("Spec496Person")
class Spec496Person(Node):
    pid: Mapped[str] = Field(primary_key=True)
    email: Mapped[str] = Field(unique=True)
    name: Mapped[str | None] = Field(default=None, index=True)
    tags: Mapped[list[str]] = Field(default_factory=list)
    scores: Mapped[list[int]] = Field(default_factory=list)
    wake: datetime.time | None = None
    avatar: bytes | None = None
    home: Point | None = None
    seen_at: datetime.datetime | None = None
    tenure: datetime.timedelta | None = None


@relationship("SPEC496_KNOWS", source_node=Spec496Person, target_node=Spec496Person)
class Spec496Knows(Relationship):
    since: Mapped[int] = Field(nullable=False, index=True)


def test_schema_spec_is_valid_draft_2020_12() -> None:
    Draft202012Validator.check_schema(SCHEMA_SPEC)


def test_declared_export_validates_against_schema_spec() -> None:
    doc = export_schema([Spec496Person, Spec496Knows])
    VALIDATOR.validate(doc)
    assert doc["schema_version"] == 1
    assert doc["source"]["kind"] == "declared"
    assert doc["confidence"] == "catalog"

    props = doc["nodes"][0]["properties"]
    assert props["tags"]["type"] == "LIST"
    assert props["tags"]["element_type"] == "STRING"
    assert props["scores"]["type"] == "LIST"
    assert props["scores"]["element_type"] == "INTEGER"
    assert props["wake"]["type"] == "TIME"
    assert props["avatar"]["type"] == "BYTES"
    assert props["home"]["type"] == "POINT"
    assert props["name"]["default"] is None
    assert "default" not in props["tags"]

    # Authoritative top-level constraints and indexes are populated.
    assert any(
        c["kind"] == "key" and c["label_or_type"] == "Spec496Person" and c["properties"] == ["pid"]
        for c in doc["constraints"]
    )
    assert any(
        c["kind"] == "unique"
        and c["label_or_type"] == "Spec496Person"
        and c["properties"] == ["email"]
        for c in doc["constraints"]
    )
    assert any(
        i["index_type"] == "BTREE"
        and i["labels_or_types"] == ["Spec496Person"]
        and i["properties"] == ["name"]
        for i in doc["indexes"]
    )


def test_empty_export_validates_against_schema_spec() -> None:
    empty = export_schema([])
    VALIDATOR.validate(empty)
    assert empty["schema_version"] == 1
    assert empty["nodes"] == []
    assert empty["relationships"] == []
    assert empty["constraints"] == []
    assert empty["indexes"] == []


def test_observed_with_pgq_physical_validates_against_schema_spec() -> None:
    observed: dict[str, Any] = {
        "schema_version": 1,
        "source": {
            "kind": "observed",
            "engine": "postgresql",
            "server_version": "19.0",
            "edition": None,
            "database": "zz_core496_g",
            "sample_size": 1000,
        },
        "confidence": "catalog",
        "nodes": [
            {
                "name": "Person",
                "model": None,
                "labels": ["Person"],
                "description": None,
                "primary_key": "pid",
                "properties": {
                    "pid": {
                        "name": "pid",
                        "attribute": None,
                        "type": "STRING",
                        "nullable": False,
                        "primary_key": True,
                        "unique": True,
                        "indexed": False,
                        "index_type": None,
                        "description": None,
                        "has_default": None,
                        "constraints": None,
                    }
                },
                "relationship_attributes": None,
            }
        ],
        "relationships": [],
        "constraints": [
            {
                "entity": "node",
                "label_or_type": "Person",
                "properties": ["pid"],
                "kind": "key",
                "property_type": None,
                "name": "person_pkey",
                "engine_type": "PRIMARY KEY",
            }
        ],
        "indexes": [],
        "physical": {
            "graph": "zz_core496_g",
            "elements": [
                {
                    "kind": "vertex",
                    "relid": 12345,
                    "table": "person",
                    "alias": "person",
                    "labels": ["Person", "Actor"],
                    "key": ["pid"],
                    "source_key": [],
                    "source_ref": [],
                    "destination_key": [],
                    "destination_ref": [],
                }
            ],
        },
    }
    VALIDATOR.validate(observed)


@pytest.mark.parametrize(
    "bad",
    [
        {"nodes": [], "relationships": []},  # missing schema_version, source, confidence, etc.
        {
            "schema_version": 2,
            "source": {"kind": "declared"},
            "confidence": "catalog",
            "nodes": [],
            "relationships": [],
            "constraints": [],
            "indexes": [],
        },
        {
            "schema_version": 1,
            "source": {"kind": "unknown"},
            "confidence": "catalog",
            "nodes": [],
            "relationships": [],
            "constraints": [],
            "indexes": [],
        },
        {
            "schema_version": 1,
            "source": {"kind": "declared"},
            "confidence": "guess",
            "nodes": [],
            "relationships": [],
            "constraints": [],
            "indexes": [],
        },
    ],
)
def test_invalid_schema_documents_fail_json_schema(bad: dict[str, Any]) -> None:
    with pytest.raises(ValidationError):
        VALIDATOR.validate(bad)


@pytest.mark.parametrize(
    ("engine", "edition"),
    [
        ("postgres_pgq", None),
        ("postgres19", None),
        ("duck_pgq", None),
        ("duckpgq", None),
        ("age", None),
        ("neo4j", "community"),
        ("neo4j", "enterprise"),
        ("memgraph", None),
        ("falkordb", None),
    ],
)
def test_diff_schemas_per_engine_sampled_rule_and_buckets(engine: str, edition: str | None) -> None:
    declared = export_schema([Spec496Person, Spec496Knows])
    observed_sampled: dict[str, Any] = {
        "schema_version": 1,
        "source": {
            "kind": "observed",
            "engine": engine,
            "server_version": None,
            "edition": edition,
            "database": "g",
            "sample_size": 1000,
        },
        "confidence": "sampled",
        "nodes": [
            {
                "name": "Spec496Person",
                "model": None,
                "labels": ["Spec496Person"],
                "description": None,
                "primary_key": None,
                "properties": {
                    "pid": {
                        "name": "pid",
                        "attribute": None,
                        "type": "INTEGER",  # differs from declared STRING
                        "nullable": True,
                        "primary_key": None,
                        "unique": True,
                        "indexed": False,
                        "index_type": None,
                        "description": None,
                        "has_default": None,
                        "constraints": None,
                    },
                    "extra_sampled": {
                        "name": "extra_sampled",
                        "attribute": None,
                        "type": "STRING",
                        "nullable": True,
                        "primary_key": None,
                        "unique": False,
                        "indexed": False,
                        "index_type": None,
                        "description": None,
                        "has_default": None,
                        "constraints": None,
                    },
                },
                "relationship_attributes": None,
            }
        ],
        "relationships": [],
        "constraints": [
            {
                "entity": "node",
                "label_or_type": "Spec496Person",
                "properties": ["pid"],
                "kind": "unique",
                "property_type": None,
                "name": "db_generated_uq_1234",
                "engine_type": "UNIQUENESS",
            }
        ],
        "indexes": [],
    }
    VALIDATOR.validate(observed_sampled)

    result = diff_schemas(declared, observed_sampled, engine=engine, edition=edition)
    severities = {c["severity"] for c in result["changes"]}
    assert "destructive" not in severities, result
    assert "additive" in severities
    assert "unverifiable" in severities


def test_diff_schemas_rejects_bad_version_and_unknown_engine() -> None:
    declared = export_schema([Spec496Person])
    bad = dict(declared)
    bad["schema_version"] = 99
    with pytest.raises(SchemaValidationError) as exc_info:
        diff_schemas(bad, declared, engine="postgres19")
    assert isinstance(exc_info.value, VoyagerError)
    assert exc_info.value.code == "INVALID_SCHEMA"
    assert "schema" in str(exc_info.value).lower()

    from voyager_ogm._voyager_rs import diff_schemas_json
    from voyager_ogm.schema import SchemaRegistry

    with pytest.raises(SchemaValidationError) as exc_malformed:
        diff_schemas_json("{not valid", json.dumps(declared), "postgres19")
    assert exc_malformed.value.code == "INVALID_SCHEMA"
    assert "schema" in str(exc_malformed.value).lower()

    bad_content = dict(declared)
    bad_content["nodes"] = [dict(declared["nodes"][0], name="  ")]
    with pytest.raises(SchemaValidationError) as exc_content:
        diff_schemas(bad_content, declared, engine="postgres19")
    assert exc_content.value.code == "INVALID_SCHEMA"
    assert "schema" in str(exc_content.value).lower()

    with pytest.raises(SchemaValidationError) as exc_extras:
        SchemaRegistry().to_schema_document_json("{bad")
    assert exc_extras.value.code == "INVALID_SCHEMA"
    assert "schema" in str(exc_extras.value).lower()

    with pytest.raises(VoyagerError) as exc_info2:
        diff_schemas(declared, declared, engine="nosuchengine")
    assert exc_info2.value.code == "UNSUPPORTED_DIALECT"
