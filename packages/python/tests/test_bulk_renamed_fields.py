"""Regression tests for renamed fields on bulk, ingest, flush, and hydration paths (#515)."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    MockBridge,
    Node,
    Relationship,
    Session,
    VoyagerError,
    node,
    relationship,
)
from voyager_ogm.bridge import AsyncMockBridge
from voyager_ogm.ingestion import (
    create_bulk_create_plan,
    create_bulk_create_rel_plan,
    create_bulk_merge_plan,
    create_csv_ingest_plan,
    create_parquet_ingest_plan,
)
from voyager_ogm.session import AsyncSession

DIALECTS = ["cypher", "iso_gql", "age", "falkordb"]


@node("ZzFix515Movie")
class Movie(Node):
    id: Mapped[str] = Field(primary_key=True)
    title: Mapped[str] = Field(name="movie_title")
    year: Mapped[int] = Field(default=2000, name="release_year")


@node("ZzFix515RenamedKey")
class RenamedKey(Node):
    key: Mapped[str] = Field(primary_key=True, name="record_key")
    value: Mapped[int] = Field(name="stored_value")


@relationship("ZZ_FIX515_ACTED_IN")
class ActedIn(Relationship):
    role: Mapped[str] = Field(name="character_name")
    weight: Mapped[float] = Field(default=1.0)


def _graph_name(dialect: str) -> str | None:
    return "zz_fix515_graph" if dialect in ("age", "apache_age") else None


def _assert_database_keys(record: dict[str, object]) -> None:
    assert "release_year" in record
    assert "year" not in record
    assert "movie_title" in record
    assert "title" not in record


@pytest.mark.parametrize("dialect", DIALECTS)
def test_bulk_create_plan_uses_database_names_for_attribute_input(dialect: str) -> None:
    plan = create_bulk_create_plan(
        Movie,
        [{"id": "a", "title": "Alien", "year": 1979}],
        dialect=dialect,
        graph_name=_graph_name(dialect),
    )

    assert "release_year" in plan.statement
    assert "movie_title" in plan.statement
    assert "row.year" not in plan.statement
    _assert_database_keys(plan.batches_data[0][0])


@pytest.mark.parametrize("dialect", DIALECTS)
def test_bulk_create_plan_uses_database_names_for_database_input(dialect: str) -> None:
    plan = create_bulk_create_plan(
        Movie,
        [{"id": "a", "movie_title": "Alien", "release_year": 1979}],
        dialect=dialect,
        graph_name=_graph_name(dialect),
    )

    assert "release_year" in plan.statement
    assert "movie_title" in plan.statement
    _assert_database_keys(plan.batches_data[0][0])


@pytest.mark.parametrize("dialect", DIALECTS)
def test_bulk_upsert_plan_uses_database_names_and_key(dialect: str) -> None:
    plan = create_bulk_merge_plan(
        Movie,
        key_field="id",
        data=[{"id": "a", "title": "Alien", "year": 1979}],
        dialect=dialect,
        graph_name=_graph_name(dialect),
    )

    assert "release_year" in plan.statement
    assert "movie_title" in plan.statement
    assert "row.year" not in plan.statement
    _assert_database_keys(plan.batches_data[0][0])


@pytest.mark.parametrize("dialect", DIALECTS)
def test_bulk_upsert_accepts_renamed_key_by_either_name(dialect: str) -> None:
    for key_field, row in (
        ("key", {"key": "a", "value": 1}),
        ("record_key", {"key": "a", "value": 1}),
        ("key", {"record_key": "a", "stored_value": 1}),
        ("record_key", {"record_key": "a", "stored_value": 1}),
    ):
        plan = create_bulk_merge_plan(
            RenamedKey,
            key_field=key_field,
            data=[row],
            dialect=dialect,
            graph_name=_graph_name(dialect),
        )

        assert "record_key" in plan.statement
        assert "stored_value" in plan.statement
        assert "row.key" not in plan.statement
        assert plan.batches_data[0][0] == {"record_key": "a", "stored_value": 1}


def test_bulk_create_relationships_uses_database_names_for_edge_properties() -> None:
    plan = create_bulk_create_rel_plan(
        ActedIn,
        data=[
            {"from_id": "a", "to_id": "b", "role": "Ripley"},
            {"from_id": "b", "to_id": "c", "character_name": "Bishop"},
        ],
        from_label="ZzFix515Movie",
        from_key="id",
        to_label="ZzFix515Movie",
        to_key="id",
        dialect="cypher",
    )

    assert "character_name" in plan.statement
    assert "row.role" not in plan.statement
    assert plan.batches_data[0][0]["character_name"] == "Ripley"
    assert plan.batches_data[0][1]["character_name"] == "Bishop"
    assert "role" not in plan.batches_data[0][0]


def test_explicit_relationship_properties_accept_either_name() -> None:
    plan = create_bulk_create_rel_plan(
        ActedIn,
        data=[{"from_id": "a", "to_id": "b", "role": "Ripley"}],
        from_label="ZzFix515Movie",
        from_key="id",
        to_label="ZzFix515Movie",
        to_key="id",
        properties=["role"],
        dialect="cypher",
    )

    assert "character_name" in plan.statement
    assert "row.character_name" in plan.statement


def test_csv_and_parquet_plans_accept_attribute_or_database_headers(tmp_path) -> None:
    import polars as pl

    attr_frame = pl.DataFrame(
        {"id": ["a"], "title": ["Alien"], "year": [1979]},
    )
    db_frame = pl.DataFrame(
        {"id": ["a"], "movie_title": ["Alien"], "release_year": [1979]},
    )
    csv_attr = tmp_path / "attr.csv"
    csv_db = tmp_path / "db.csv"
    parquet_attr = tmp_path / "attr.parquet"
    parquet_db = tmp_path / "db.parquet"
    attr_frame.write_csv(csv_attr)
    db_frame.write_csv(csv_db)
    attr_frame.write_parquet(parquet_attr)
    db_frame.write_parquet(parquet_db)

    for plan in (
        create_csv_ingest_plan(Movie, csv_attr, mode="create"),
        create_csv_ingest_plan(Movie, csv_db, mode="upsert", key_field="id"),
        create_parquet_ingest_plan(Movie, parquet_attr, mode="create"),
        create_parquet_ingest_plan(Movie, parquet_db, mode="upsert", key_field="id"),
    ):
        assert "release_year" in plan.statement
        assert "movie_title" in plan.statement
        _assert_database_keys(plan.batches_data[0][0])


@pytest.mark.parametrize(
    "builder",
    [
        lambda row: create_bulk_create_plan(Movie, [row]),
        lambda row: create_bulk_merge_plan(Movie, key_field="id", data=[row]),
        lambda row: create_bulk_create_rel_plan(
            ActedIn,
            [{"from_id": "a", "to_id": "b", "role": "Ripley", "character_name": "Ripley"}],
            from_label="ZzFix515Movie",
            from_key="id",
            to_label="ZzFix515Movie",
            to_key="id",
        ),
    ],
)
def test_row_supplying_both_names_raises_invalid_input(builder) -> None:
    row = {"id": "a", "title": "Alien", "year": 1979, "movie_title": "Alien"}
    with pytest.raises(VoyagerError) as exc_info:
        builder(row)
    assert exc_info.value.code == "INVALID_INPUT"


def test_constructor_hydrates_database_names_to_attributes() -> None:
    movie = Movie(**{"id": "a", "movie_title": "Alien", "release_year": 1979})

    assert movie._values == {"id": "a", "title": "Alien", "year": 1979}
    assert movie.title == "Alien"
    assert movie.year == 1979
    assert movie.get("release_year") == 1979

    session = Session(enable_identity_map=True)
    registered = session.register(movie, is_clean=True)
    assert session.get(Movie, "a") is registered


def test_constructor_rejects_both_names_for_one_field() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        Movie(id="a", title="Alien", year=1979, movie_title="Alien")
    assert exc_info.value.code == "INVALID_INPUT"


def test_flush_creates_new_entity_with_database_names_without_identity_map() -> None:
    bridge = MockBridge()
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)
    assert not session.identity_map_enabled

    movie = Movie(id="a", title="Alien", year=1979)
    session.register(movie)
    results = session.flush()

    assert len(results) == 1
    assert results[0].total_records == 1
    statement, parameters = bridge.executed_queries[-1]
    assert "release_year" in statement
    assert "movie_title" in statement
    assert parameters["batch"] == [{"id": "a", "movie_title": "Alien", "release_year": 1979}]
    assert movie.dirty_fields == {}


@pytest.mark.asyncio
async def test_async_flush_creates_new_entity_with_database_names_without_identity_map() -> None:
    bridge = AsyncMockBridge()
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=False)
    assert not session.identity_map_enabled

    movie = Movie(id="a", title="Alien", year=1979)
    session.register(movie)
    results = await session.flush()

    assert len(results) == 1
    assert results[0].total_records == 1
    statement, parameters = bridge.sync_mock.executed_queries[-1]
    assert "release_year" in statement
    assert "movie_title" in statement
    assert parameters["batch"] == [{"id": "a", "movie_title": "Alien", "release_year": 1979}]
