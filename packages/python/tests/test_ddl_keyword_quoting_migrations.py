"""Offline tests for quoting SQL keyword constraint and index object names in migrations."""

from __future__ import annotations

import json
from pathlib import Path

from voyager_ogm.migrations import plan_migrations_offline

PG_UNRESERVED_FORBIDDEN = [
    "update",
    "delete",
    "copy",
    "merge",
    "set",
    "alter",
    "truncate",
    "execute",
    "call",
    "match",
    "return",
]

DUCK_UNRESERVED_FORBIDDEN = [
    "update",
    "delete",
    "copy",
    "merge",
    "set",
    "alter",
    "truncate",
    "execute",
    "call",
    "match",
]


def _write_revision(mig_dir: Path, payload: dict[str, object]) -> None:
    rev_id = str(payload["id"])
    (mig_dir / f"{rev_id}.json").write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def test_plan_migrations_offline_quotes_pg_keyword_object_names_and_keeps_caution(
    tmp_path: Path,
) -> None:
    mig_dir = tmp_path / "pg_kw"
    mig_dir.mkdir()
    steps: list[dict[str, object]] = []
    for idx, kw in enumerate(PG_UNRESERVED_FORBIDDEN):
        label = f"User{idx}"
        steps.extend(
            [
                {
                    "kind": "add_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["id"],
                    "constraint_kind": "key",
                    "name": kw,
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["email", "tag"],
                    "index_type": "BTREE",
                    "name": kw,
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["email"],
                    "index_type": "FULLTEXT",
                    "name": kw,
                },
            ]
        )
    _write_revision(
        mig_dir,
        {
            "schema_version": 1,
            "id": "0001_pg_kw",
            "parent": None,
            "upgrade": steps,
            "downgrade": [],
        },
    )

    plan = plan_migrations_offline(mig_dir, "postgres_pgq", protected=True)
    planned_steps = plan["revisions"][0]["steps"]
    assert len(planned_steps) == len(PG_UNRESERVED_FORBIDDEN) * 3
    for idx, kw in enumerate(PG_UNRESERVED_FORBIDDEN):
        table = f"user{idx}"
        base = idx * 3
        assert planned_steps[base]["safety"] == "caution"
        assert planned_steps[base]["statements"] == [
            f'ALTER TABLE "{table}" ADD CONSTRAINT "{kw}" PRIMARY KEY ("id");'
        ]
        assert planned_steps[base + 1]["safety"] == "safe"
        assert planned_steps[base + 1]["statements"] == [
            f'CREATE INDEX IF NOT EXISTS "{kw}" ON "{table}" ("email", "tag");'
        ]
        assert planned_steps[base + 2]["safety"] == "safe"
        assert planned_steps[base + 2]["statements"] == [
            f'CREATE INDEX IF NOT EXISTS "{kw}" ON "{table}" USING gin (to_tsvector(\'english\', "email"));'
        ]


def test_plan_migrations_offline_quotes_duckdb_keyword_object_names_and_keeps_caution(
    tmp_path: Path,
) -> None:
    mig_dir = tmp_path / "duck_kw"
    mig_dir.mkdir()
    steps: list[dict[str, object]] = []
    for idx, kw in enumerate(DUCK_UNRESERVED_FORBIDDEN):
        label = f"User{idx}"
        steps.extend(
            [
                {
                    "kind": "add_constraint",
                    "entity": "node",
                    "label_or_type": label,
                    "properties": ["email"],
                    "constraint_kind": "unique",
                    "name": kw,
                },
                {
                    "kind": "add_index",
                    "entity": "node",
                    "labels_or_types": [label],
                    "properties": ["email", "tag"],
                    "index_type": "BTREE",
                    "name": kw,
                },
            ]
        )
    _write_revision(
        mig_dir,
        {
            "schema_version": 1,
            "id": "0001_duck_kw",
            "parent": None,
            "upgrade": steps,
            "downgrade": [],
        },
    )

    plan = plan_migrations_offline(mig_dir, "duck_pgq", protected=True)
    planned_steps = plan["revisions"][0]["steps"]
    assert len(planned_steps) == len(DUCK_UNRESERVED_FORBIDDEN) * 2
    for idx, kw in enumerate(DUCK_UNRESERVED_FORBIDDEN):
        table = f"user{idx}"
        base = idx * 2
        assert planned_steps[base]["safety"] == "caution"
        assert planned_steps[base]["statements"] == [
            f'CREATE UNIQUE INDEX IF NOT EXISTS "{kw}" ON "{table}" ("email");'
        ]
        assert planned_steps[base + 1]["safety"] == "safe"
        assert planned_steps[base + 1]["statements"] == [
            f'CREATE INDEX IF NOT EXISTS "{kw}" ON "{table}" ("email", "tag");'
        ]
