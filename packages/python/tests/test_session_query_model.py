"""Unit tests for model-hydrating ``session.query(Model)``."""

from __future__ import annotations

import datetime
import warnings
from decimal import Decimal
from typing import Any

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    GraphNode,
    Mapped,
    Node,
    SchemaValidationError,
    Session,
    VoyagerError,
)
from voyager_ogm.bridge import AsyncMockBridge, MockBridge


class ModelQueryPerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)


class ModelQueryRenamed(Node, label="ModelQueryRenamedNode"):
    id: Mapped[str] = Field(primary_key=True, name="person_id")
    display: Mapped[str] = Field(name="display_name")


class ModelQueryNoKey(Node, label="ModelQueryNoKeyNode"):
    text: Mapped[str] = Field()


class ModelQueryEmpty(Node, label="ModelQueryEmptyNode"):
    pass


class ModelQueryTyped(Node, label="ModelQueryTypedNode"):
    id: Mapped[str] = Field(primary_key=True)
    born: Mapped[datetime.date | None] = Field(default=None)
    seen: Mapped[datetime.datetime | None] = Field(default=None)
    amount: Mapped[Decimal] = Field()


class ModelQueryRequired(Node, label="ModelQueryRequiredNode"):
    id: Mapped[str] = Field(primary_key=True)
    loc: Mapped[str] = Field()


class ModelQueryDefaulted(Node, label="ModelQueryDefaultedNode"):
    id: Mapped[str] = Field(primary_key=True)
    age: Mapped[int] = Field(default=0)


class ModelQueryAny(Node, label="ModelQueryAnyNode"):
    id: Mapped[str] = Field(primary_key=True)
    payload: Mapped[Any | None] = Field(default=None)
    mixed: Mapped[int | Any] = Field(default=0)


class ModelQueryDecimalConstrained(Node, label="ModelQueryDecimalConstrainedNode"):
    id: Mapped[str] = Field(primary_key=True)
    amount: Mapped[Decimal | float] = Field(ge=0)


class ModelQueryDateUnion(Node, label="ModelQueryDateUnionNode"):
    id: Mapped[str] = Field(primary_key=True)
    when: Mapped[datetime.date | datetime.datetime] = Field()


class ModelQueryAgeScalars(Node, label="ModelQueryAgeScalarsNode"):
    id: Mapped[str] = Field(primary_key=True)
    code: Mapped[str] = Field()
    flag_text: Mapped[str] = Field()
    null_text: Mapped[str] = Field()
    float_text: Mapped[str] = Field()
    count: Mapped[int] = Field()
    active: Mapped[bool] = Field()


class ModelQueryOptionalId(Node, label="ModelQueryOptionalIdNode"):
    id: Mapped[str | None] = Field()
    text: Mapped[str] = Field()


class ModelQueryNullableDefault(Node, label="ModelQueryNullableDefaultNode"):
    id: Mapped[str] = Field(primary_key=True)
    note: Mapped[str | None] = Field(default="fallback")
    age: Mapped[int] = Field(default=0)


def test_model_query_projects_declared_columns_without_deprecation() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {"id": "p1", "name": "Ada", "age": 36},
            {"id": "p2", "name": "Bob", "age": 17},
        ]
    )
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    with warnings.catch_warnings():
        warnings.simplefilter("error", DeprecationWarning)
        bound = (
            session.query(ModelQueryPerson)
            .where(ModelQueryPerson.age >= 18)
            .order_by(ModelQueryPerson.id)
            .limit(5)
        )
        rows = bound.all()

    statement = bridge.executed_queries[0][0]
    assert (
        "RETURN modelqueryperson.id AS id, modelqueryperson.name AS name, modelqueryperson.age AS age"
        in (statement)
    )
    assert "RETURN modelqueryperson " not in statement
    assert "WHERE modelqueryperson.age >= $__v0" in statement
    assert "ORDER BY modelqueryperson.id ASC" in statement
    assert "LIMIT 5" in statement
    assert [row.id for row in rows] == ["p1", "p2"]
    assert all(isinstance(row, ModelQueryPerson) for row in rows)
    assert rows[0].name == "Ada"
    assert rows[0].age == 36


def test_model_query_hydrates_renamed_fields_and_matches_statement() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "r1", "display": "Ada"}])
    session = Session(bridge=bridge, dialect="cypher")

    rows = session.query(ModelQueryRenamed).all()

    statement = bridge.executed_queries[0][0]
    assert "MATCH (modelqueryrenamed:ModelQueryRenamedNode)" in statement
    assert (
        "RETURN modelqueryrenamed.person_id AS id, modelqueryrenamed.display_name AS display"
        in statement
    )
    assert isinstance(rows[0], ModelQueryRenamed)
    assert rows[0].id == "r1"
    assert rows[0].display == "Ada"


def test_model_query_first_iteration_and_empty_result() -> None:
    bridge = MockBridge()
    bridge.queue_result([])
    session = Session(bridge=bridge, dialect="cypher")

    assert list(session.query(ModelQueryPerson)) == []
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    first = session.query(ModelQueryPerson).first()
    assert isinstance(first, ModelQueryPerson)
    assert first.id == "p1"

    bridge.queue_result([])
    assert session.query(ModelQueryPerson).first() is None
    bridge.queue_result([{"id": "p2", "name": "Bob", "age": 17}])
    iterated = list(session.query(ModelQueryPerson))
    assert [row.id for row in iterated] == ["p2"]
    assert isinstance(iterated[0], ModelQueryPerson)


def test_model_query_chaining_keeps_model_hydration() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    session = Session(bridge=bridge, dialect="cypher")

    rows = (
        session.query(ModelQueryPerson)
        .where(ModelQueryPerson.name == "Ada")
        .order_by(ModelQueryPerson.name)
        .skip(1)
        .limit(2)
        .all()
    )
    assert isinstance(rows[0], ModelQueryPerson)
    statement = bridge.executed_queries[0][0]
    assert "{name: $__v0}" in statement
    assert "ORDER BY modelqueryperson.name ASC" in statement
    assert statement.endswith("SKIP 1 LIMIT 2")


def test_model_query_registers_clean_identity_mapped_instances() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    bridge.queue_result([{"id": "p1", "name": "Ada Lovelace", "age": 37}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    first = session.query(ModelQueryPerson).all()[0]
    assert session.get(ModelQueryPerson, "p1") is first
    assert first.dirty_fields == {}

    second = session.query(ModelQueryPerson).all()[0]
    assert second is first
    assert session.get(ModelQueryPerson, "p1") is first
    assert second.dirty_fields == {}
    assert second.name == "Ada"
    assert second.age == 36


def test_model_query_preserves_dirty_edits_on_requery_and_flushes_them() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    bridge.queue_result([{"id": "p1", "name": "Ada Lovelace", "age": 37}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    first = session.query(ModelQueryPerson).all()[0]
    first.name = "Edited"
    assert first.dirty_fields == {"name": "Edited"}

    second = session.query(ModelQueryPerson).all()[0]

    assert second is first
    assert second.name == "Edited"
    assert second.dirty_fields == {"name": "Edited"}
    plans = session._prepare_flush_batches()
    assert len(plans) == 1
    assert plans[0][2].statement.startswith("UNWIND")
    session.flush()
    assert first.dirty_fields == {}
    assert "Edited" in str(bridge.executed_queries[-1][1])


def test_model_query_without_identity_map_does_not_register_read_results() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=False)

    row = session.query(ModelQueryPerson).all()[0]
    assert isinstance(row, ModelQueryPerson)
    assert row.dirty_fields == {}
    assert session._flush_registrations == {}

    row.name = "Edited"
    assert session._prepare_flush_batches() == []
    assert session.flush() == []
    assert len(bridge.executed_queries) == 1


def test_model_query_without_primary_key_or_id_hydrates_without_registration() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"text": "note"}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    rows = session.query(ModelQueryNoKey).all()

    assert isinstance(rows[0], ModelQueryNoKey)
    assert rows[0].text == "note"
    assert rows[0].dirty_fields == {}
    assert session._node_identity_map == {}
    assert session._node_pk_index == {}
    assert session._flush_registrations == {}
    assert session.get(ModelQueryNoKey, "note") is None


def test_model_query_hydrates_through_from_graph_node_on_projected_values() -> None:
    expected_node = GraphNode(
        id=1,
        labels=frozenset({"ModelQueryTypedNode"}),
        properties={
            "id": "t1",
            "born": "2000-01-02",
            "seen": "2000-01-02T03:04:05Z",
            "amount": "1.50::numeric",
        },
    )
    expected = ModelQueryTyped.from_graph_node(expected_node)

    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "t1",
                "born": "2000-01-02",
                "seen": "2000-01-02T03:04:05Z",
                "amount": "1.50::numeric",
            }
        ]
    )
    session = Session(bridge=bridge, dialect="age")

    rows = session.query(ModelQueryTyped).all()
    row = rows[0]

    assert row.id == expected.id == "t1"
    assert row.born == expected.born == "2000-01-02"
    assert row.seen == expected.seen == "2000-01-02T03:04:05Z"
    assert row.amount == expected.amount == "1.50::numeric"


def test_model_query_applies_defaults_and_preserves_union_values() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "d1", "age": None}])
    session = Session(bridge=bridge, dialect="cypher")

    defaulted = session.query(ModelQueryDefaulted).all()[0]
    assert defaulted.age == 0
    assert (
        defaulted.age
        == ModelQueryDefaulted.from_graph_node(
            GraphNode(labels=frozenset({"ModelQueryDefaultedNode"}), properties={"id": "d1"})
        ).age
    )

    bridge.queue_result([{"id": "a1", "payload": "raw", "mixed": 7}])
    row = session.query(ModelQueryAny).all()[0]
    assert row.payload == "raw"
    assert row.mixed == 7
    assert ModelQueryAny(id="a1", payload="raw", mixed=7).mixed == 7

    bridge.queue_result([{"id": "c1", "amount": 1.5}])
    constrained = session.query(ModelQueryDecimalConstrained).all()[0]
    assert constrained.amount == 1.5
    assert (
        constrained.amount
        == ModelQueryDecimalConstrained.from_graph_node(
            GraphNode(
                labels=frozenset({"ModelQueryDecimalConstrainedNode"}),
                properties={"id": "c1", "amount": 1.5},
            )
        ).amount
    )

    when = datetime.datetime(2000, 1, 2, 3, 4, 5)
    bridge.queue_result([{"id": "u1", "when": when}])
    union_row = session.query(ModelQueryDateUnion).all()[0]
    assert union_row.when == when
    assert isinstance(union_row.when, datetime.datetime)


def test_model_query_rejects_null_required_non_key_field() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "r1", "loc": None}])
    session = Session(bridge=bridge, dialect="cypher")

    with pytest.raises(SchemaValidationError) as exc_info:
        session.query(ModelQueryRequired).all()
    assert exc_info.value.code == "SCHEMA_VALIDATION_ERROR"
    assert "missing required field 'loc'" in str(exc_info.value)

    equivalent = GraphNode(
        id=1,
        labels=frozenset({"ModelQueryRequiredNode"}),
        properties={"id": "r1"},
    )
    with pytest.raises(SchemaValidationError) as graph_exc:
        ModelQueryRequired.from_graph_node(equivalent)
    assert graph_exc.value.code == exc_info.value.code


def test_model_query_empty_field_model_returns_typed_instances() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {"modelqueryempty": {"name": "a"}},
            {"modelqueryempty": {"name": "b"}},
        ]
    )
    session = Session(bridge=bridge, dialect="cypher")

    rows = session.query(ModelQueryEmpty).all()

    assert len(rows) == 2
    assert all(isinstance(row, ModelQueryEmpty) for row in rows)
    statement = bridge.executed_queries[0][0]
    assert "RETURN modelqueryempty" in statement

    pgq_session = Session(dialect="sql_pgq")
    with pytest.raises(VoyagerError) as exc_info:
        pgq_session.query(ModelQueryEmpty).query.compile("sql_pgq", graph_name="g")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_model_query_query_property_does_not_mutate_bound_builder() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    bridge.queue_result([{"modelqueryperson.id": "p1"}])
    session = Session(bridge=bridge, dialect="cypher")

    bound = session.query(ModelQueryPerson)
    compiled = bound.query.compile("cypher")
    assert compiled.statement.endswith(
        "RETURN modelqueryperson.id AS id, modelqueryperson.name AS name, "
        "modelqueryperson.age AS age, elementId(modelqueryperson) AS __voyager_eid, "
        "labels(modelqueryperson) AS __voyager_labels"
    )

    rows = bound.where(ModelQueryPerson.name == "Ada").all()
    assert isinstance(rows[0], ModelQueryPerson)
    assert rows[0].name == "Ada"
    where_statement = bridge.executed_queries[0][0]
    assert where_statement.count("RETURN") == 1
    assert "{name: $__v0}" in where_statement
    assert "modelqueryperson.name AS name" in where_statement

    raw = session.query(ModelQueryPerson)
    _ = raw.query.compile("cypher")
    assert raw.return_(ModelQueryPerson.id).all() == [{"modelqueryperson.id": "p1"}]
    return_statement = bridge.executed_queries[1][0]
    assert return_statement.count("RETURN") == 1
    assert "RETURN modelqueryperson.id" in return_statement
    assert "modelqueryperson.name" not in return_statement


def test_model_query_uses_age_values_without_double_decoding() -> None:
    bridge = MockBridge()
    bridge.queue_result(
        [
            {
                "id": "123",
                "code": "123",
                "flag_text": "true",
                "null_text": "null",
                "float_text": "1.5",
                "count": 7,
                "active": True,
            }
        ]
    )
    session = Session(bridge=bridge, dialect="age")

    row = session.query(ModelQueryAgeScalars).all()[0]

    assert row.id == "123" and type(row.id) is str
    assert row.code == "123" and type(row.code) is str
    assert row.flag_text == "true" and type(row.flag_text) is str
    assert row.null_text == "null" and type(row.null_text) is str
    assert row.float_text == "1.5" and type(row.float_text) is str
    assert row.count == 7 and type(row.count) is int
    assert row.active is True


def test_model_query_rejects_missing_columns() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "p1", "name": "Ada"}])
    session = Session(bridge=bridge, dialect="cypher")
    with pytest.raises(VoyagerError) as missing:
        session.query(ModelQueryPerson).all()
    assert missing.value.code == "SCHEMA_ERROR"
    assert "has no 'age' column" in str(missing.value)


def test_model_query_null_primary_key_matches_from_graph_node_error() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": None, "name": "Ada", "age": 36}])
    session = Session(bridge=bridge, dialect="cypher")

    with pytest.raises(SchemaValidationError) as null_key:
        session.query(ModelQueryPerson).all()
    assert null_key.value.code == "SCHEMA_VALIDATION_ERROR"
    assert "missing required field 'id'" in str(null_key.value)

    with pytest.raises(SchemaValidationError) as graph_exc:
        ModelQueryPerson.from_graph_node(
            GraphNode(labels=frozenset({"ModelQueryPerson"}), properties={"name": "Ada", "age": 36})
        )
    assert graph_exc.value.code == null_key.value.code
    assert str(graph_exc.value) == str(null_key.value)


def test_model_query_nullable_id_fallback_hydrates_unregistered() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": None, "text": "hello"}])
    session = Session(bridge=bridge, dialect="cypher", enable_identity_map=True)

    rows = session.query(ModelQueryOptionalId).all()

    assert isinstance(rows[0], ModelQueryOptionalId)
    assert rows[0].id is None
    assert rows[0].text == "hello"
    assert rows[0].dirty_fields == {}
    assert session._node_identity_map == {}
    assert session._node_pk_index == {}
    assert session._flush_registrations == {}


def test_model_query_null_handling_matches_from_graph_node_per_dialect() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"id": "c1", "note": None, "age": None}])
    cypher_session = Session(bridge=bridge, dialect="cypher")

    cypher_row = cypher_session.query(ModelQueryNullableDefault).all()[0]
    cypher_expected = ModelQueryNullableDefault.from_graph_node(
        GraphNode(labels=frozenset({"ModelQueryNullableDefaultNode"}), properties={"id": "c1"})
    )
    assert cypher_row.note == cypher_expected.note == "fallback"
    assert cypher_row.age == cypher_expected.age == 0

    for dialect in ("sql_pgq", "duck_pgq", "duckpgq"):
        bridge.queue_result([{"id": "s1", "note": None, "age": 5}])
        sql_session = Session(bridge=bridge, dialect=dialect)
        sql_row = sql_session.query(ModelQueryNullableDefault).all()[0]
        sql_expected = ModelQueryNullableDefault.from_graph_node(
            GraphNode(
                labels=frozenset({"ModelQueryNullableDefaultNode"}),
                properties={"id": "s1", "note": None, "age": 5},
            )
        )
        assert sql_row.note is None
        assert sql_row.note is sql_expected.note
        assert sql_row.age == sql_expected.age == 5

        bridge.queue_result([{"id": "s2", "note": "present", "age": None}])
        with pytest.raises(SchemaValidationError) as sql_null:
            sql_session.query(ModelQueryNullableDefault).all()
        assert sql_null.value.code == "SCHEMA_VALIDATION_ERROR"
        assert "age cannot be None" in str(sql_null.value)


def test_model_query_compiles_for_sql_pgq_and_duckpgq() -> None:
    session = Session(dialect="sql_pgq")

    pgq = session.query(ModelQueryPerson).query.compile("sql_pgq", graph_name="g")
    assert pgq.statement == (
        'SELECT * FROM GRAPH_TABLE (g MATCH ("modelqueryperson" IS "ModelQueryPerson") '
        'COLUMNS ("modelqueryperson"."id" AS "id", "modelqueryperson"."name" AS "name", '
        '"modelqueryperson"."age" AS "age"))'
    )
    duck = session.query(ModelQueryPerson).query.compile("duck_pgq", graph_name="g")
    assert duck.statement == pgq.statement


def test_model_query_return_switches_back_to_dictionary_rows() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"name": "Ada"}])
    session = Session(bridge=bridge, dialect="cypher")

    rows = session.query(ModelQueryPerson).return_(name=ModelQueryPerson.name).all()

    statement = bridge.executed_queries[0][0]
    assert "RETURN modelqueryperson.name AS name" in statement
    assert rows == [{"name": "Ada"}]
    assert not isinstance(rows[0], ModelQueryPerson)


def test_model_query_return_accepts_distinct_keyword_like_query_return() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"name": "Ada"}])
    session = Session(bridge=bridge, dialect="cypher")

    rows = session.query(ModelQueryPerson).return_(distinct=True, name=ModelQueryPerson.name).all()

    statement = bridge.executed_queries[0][0]
    assert "RETURN DISTINCT modelqueryperson.name AS name" in statement
    assert rows == [{"name": "Ada"}]


def test_model_query_explicit_query_and_alias_proxy_still_return_dicts() -> None:
    bridge = MockBridge()
    bridge.queue_result([{"name": "Ada"}])
    bridge.queue_result([{"name": "Ada"}])
    session = Session(bridge=bridge, dialect="cypher")
    alias = ModelQueryPerson.alias("p")
    rows = session.query(alias).return_(alias.name).all()
    assert rows == [{"name": "Ada"}]

    p = ModelQueryPerson.alias("p2")
    rows = session.query(ModelQueryPerson.alias("p2")).where(p.age > 1).return_(p.name).all()
    assert rows == [{"name": "Ada"}]


@pytest.mark.asyncio
async def test_async_model_query_hydrates_and_switches_on_return() -> None:
    bridge = AsyncMockBridge()
    bridge.sync_mock.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    session = AsyncSession(bridge=bridge, dialect="cypher", enable_identity_map=True)

    rows = await session.query(ModelQueryPerson).all()
    assert isinstance(rows[0], ModelQueryPerson)
    assert session.get(ModelQueryPerson, "p1") is rows[0]

    bridge.sync_mock.queue_result([{"id": "p1", "name": "Ada", "age": 36}])
    first = await session.query(ModelQueryPerson).first()
    assert isinstance(first, ModelQueryPerson)

    bridge.sync_mock.queue_result([{"name": "Ada"}])
    raw = await session.query(ModelQueryPerson).return_(name=ModelQueryPerson.name).all()
    assert raw == [{"name": "Ada"}]


def test_bound_query_order_by_keeps_ascending_argument() -> None:
    """``order_by(field, ascending)`` forwards the direction like ``Query.order_by``."""
    bridge = MockBridge()
    bridge.queue_result([])
    bridge.queue_result([])
    session = Session(bridge=bridge, dialect="cypher")

    session.query(ModelQueryPerson).order_by(ModelQueryPerson.age, False).all()
    session.query(ModelQueryPerson).order_by(ModelQueryPerson.age, ascending=False).all()

    statements = [query for query, _params in bridge.executed_queries]
    assert "ORDER BY modelqueryperson.age DESC" in statements[0]
    assert "ORDER BY modelqueryperson.age DESC" in statements[1]
