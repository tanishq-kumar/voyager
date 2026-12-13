"""Typed temporal and spatial literal conversion tests."""

from __future__ import annotations

import datetime
from zoneinfo import ZoneInfo

import pytest
from voyager_ogm import Duration, Field, Mapped, Node, Point, VoyagerError, fn, lit
from voyager_ogm.expressions import AstExpr
from voyager_ogm.query import Query


def compile_value(value: object, dialect: str = "cypher"):
    return Query().return_(v=value).compile(dialect)


def test_python_datetime_values_become_typed_constructors() -> None:
    cases = [
        (datetime.date(2026, 11, 1), "date", "2026-11-01"),
        (
            datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
            "datetime",
            "2026-11-01T12:30:00+00:00",
        ),
        (
            datetime.datetime(2026, 11, 1, 12, 30),
            "localdatetime",
            "2026-11-01T12:30:00",
        ),
        (
            datetime.time(12, 30, tzinfo=datetime.UTC),
            "time",
            "12:30:00+00:00",
        ),
        (datetime.time(12, 30), "localtime", "12:30:00"),
        (datetime.timedelta(days=2, seconds=3661), "duration", "P2DT1H1M1S"),
        (Duration(days=2, seconds=3661), "duration", "P2DT1H1M1S"),
    ]
    for value, constructor, expected in cases:
        compiled = compile_value(value)
        assert compiled.statement == f" RETURN {constructor}($__v0) AS v"
        assert compiled.parameters == {"__v0": expected}


def test_lit_helper_also_uses_typed_descriptors() -> None:
    compiled = Query().return_(v=lit(datetime.date(2026, 11, 1))).compile("cypher")
    assert compiled.statement == " RETURN date($__v0) AS v"
    assert compiled.parameters == {"__v0": "2026-11-01"}


def test_point_to_spec_is_a_typed_literal() -> None:
    point = Point(latitude=48.85, longitude=2.35)
    assert point.to_spec() == ("lit_point", [4326, 2.35, 48.85])
    point3d = Point(latitude=48.85, longitude=2.35, height=35.0)
    assert point3d.to_spec() == ("lit_point", [4979, 2.35, 48.85, 35.0])

    compiled = compile_value(point)
    assert compiled.statement == " RETURN point($__v0) AS v"
    assert compiled.parameters == {"__v0": {"latitude": 48.85, "longitude": 2.35}}


def test_point_lowering_is_unsupported_on_dialects_without_spatial_literals() -> None:
    point = Point(latitude=48.85, longitude=2.35)
    for dialect in ("age", "iso_gql", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            compile_value(point, dialect)
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert dialect in str(exc_info.value)
        assert "Point" in str(exc_info.value)


def test_falkordb_point_guards() -> None:
    wgs84 = Point(latitude=48.85, longitude=2.35)
    compiled = compile_value(wgs84, "falkordb")
    assert compiled.statement == " RETURN point($__v0) AS v"
    assert compiled.parameters == {"__v0": {"latitude": 48.85, "longitude": 2.35}}

    for point in (
        Point(x=1.5, y=2.5),
        Point(latitude=48.85, longitude=2.35, height=35.0),
    ):
        with pytest.raises(VoyagerError) as exc_info:
            compile_value(point, "falkordb")
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "falkordb" in str(exc_info.value).lower()


def test_falkordb_binds_all_temporal_kinds_as_plain_strings() -> None:
    # FalkorDB has no temporal type and its save/bulk path stores strings, so
    # every temporal kind keeps main's plain `$__v0` ISO text.
    cases = [
        (datetime.date(2026, 11, 1), "2026-11-01"),
        (
            datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
            "2026-11-01T12:30:00+00:00",
        ),
        (datetime.datetime(2026, 11, 1, 12, 30), "2026-11-01T12:30:00"),
        (datetime.time(12, 30, tzinfo=datetime.UTC), "12:30:00+00:00"),
        (datetime.time(12, 30), "12:30:00"),
        (datetime.timedelta(days=3, seconds=14706), "P3DT4H5M6S"),
        (datetime.timedelta(hours=-2), "P-1DT22H"),
        (Duration(months=1, days=-2), "P1M-2D"),
    ]
    for value, iso in cases:
        compiled = compile_value(value, "falkordb")
        assert compiled.statement == " RETURN $__v0 AS v", value
        assert compiled.parameters == {"__v0": iso}, value


def test_temporal_constructors_per_dialect() -> None:
    compiled = compile_value(datetime.date(2026, 11, 1), "sql_pgq")
    assert compiled.statement == 'SELECT CAST($__v0 AS DATE) AS "v"'
    assert compiled.parameters == {"__v0": "2026-11-01"}

    compiled = compile_value(datetime.date(2026, 11, 1), "iso_gql")
    assert compiled.statement == " RETURN CAST($__v0 AS DATE) AS v"

    compiled = compile_value(datetime.date(2026, 11, 1), "age")
    assert compiled.statement == (
        "SELECT * FROM cypher('age_graph', $$  RETURN $__v0 AS v $$, %s) AS (\"v\" agtype)"
    )
    assert compiled.parameters == {"__v0": "2026-11-01"}


def test_duckpgq_duration_uses_sql_interval_text() -> None:
    compiled = compile_value(datetime.timedelta(days=2, seconds=3661), "duck_pgq")
    assert compiled.statement == 'SELECT CAST($__v0 AS INTERVAL) AS "v"'
    assert compiled.parameters == {"__v0": "2 days 1 hours 1 minutes 1 seconds"}


def test_query_spec_export_uses_typed_descriptors() -> None:
    query = Query().return_(
        d=datetime.date(2026, 11, 1),
        dt=datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
        dur=Duration(days=2, seconds=3661),
        p=Point(latitude=48.85, longitude=2.35),
    )
    projections = query.to_spec_dict()["projections"]
    descriptors = [item[1] for item in projections]
    assert ["lit_date", "2026-11-01"] in descriptors
    assert ["lit_datetime", "2026-11-01T12:30:00+00:00"] in descriptors
    assert ["lit_duration", "P2DT1H1M1S"] in descriptors
    assert ["lit_point", [4326, 2.35, 48.85]] in descriptors


def test_typed_literals_compile_in_every_clause_position() -> None:
    class Event(Node):
        id: Mapped[str] = Field(primary_key=True)
        created: Mapped[datetime.datetime] = Field()

    created = datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC)
    event = Event(id="zz_f156c_event", created=created)

    compiled = Query.create(event).compile("cypher")
    assert "datetime($__v1)" in compiled.statement
    assert compiled.parameters["__v1"] == "2026-11-01T12:30:00+00:00"

    compiled = (
        Query.match(Event.alias("n"))
        .where(Event.created > created)
        .return_(n=Event.id)
        .compile("cypher")
    )
    assert compiled.statement == (
        "MATCH (n:Event) WHERE n.created > datetime($__v0) RETURN n.id AS n"
    )

    compiled = Query.merge(event).compile("cypher")
    assert "datetime($__v1)" in compiled.statement
    assert "datetime($__v2)" in compiled.statement

    compiled = Query.match(Event.alias("n")).set(event).compile("cypher")
    assert "n.created = datetime($__v1)" in compiled.statement

    compiled = (
        Query.unwind("batch", alias="row")
        .create(Event)
        .set(Event.created == created)
        .compile("cypher")
    )
    assert "SET _event_1.created = datetime($__v0)" in compiled.statement

    compiled = Query().return_(v=fn.coalesce(created, created)).compile("cypher")
    assert compiled.statement == (" RETURN coalesce(datetime($__v0), datetime($__v1)) AS v")

    compiled = (
        Query.match(Event.alias("n"))
        .where(Event.created > created)
        .return_(n=Event.id)
        .compile("sql_pgq")
    )
    assert "CAST($__v0 AS TIMESTAMPTZ)" in compiled.statement
    assert compiled.statement.startswith("SELECT * FROM GRAPH_TABLE")


def test_duration_compiles_in_create_where_and_set() -> None:
    class Schedule(Node):
        id: Mapped[str] = Field(primary_key=True)
        du: Mapped[Duration] = Field()

    value = Duration(months=-1, days=-2)
    schedule = Schedule(id="zz_f156c_dur", du=value)

    compiled = Query.create(schedule).compile("cypher")
    assert "duration($__v1)" in compiled.statement
    assert compiled.parameters["__v1"] == "P-1M-2D"

    compiled = (
        Query.match(Schedule.alias("n"))
        .where(Schedule.du > value)
        .return_(n=Schedule.id)
        .compile("cypher")
    )
    assert compiled.statement == (
        "MATCH (n:Schedule) WHERE n.du > duration($__v0) RETURN n.id AS n"
    )
    assert compiled.parameters == {"__v0": "P-1M-2D"}

    compiled = Query.match(Schedule.alias("n")).set(Schedule.du == value).compile("cypher")
    assert "n.du = duration($__v0)" in compiled.statement
    assert compiled.parameters == {"__v0": "P-1M-2D"}


class _OpaqueValue:
    """A Python object with no supported literal conversion."""


def test_unsupported_python_object_raises_a_coded_error_naming_the_type() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        AstExpr.literal(_OpaqueValue())
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "OpaqueValue" in str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        Query().return_(v=_OpaqueValue())
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "OpaqueValue" in str(exc_info.value)


def test_nested_duration_and_timedelta_are_refused_as_on_main() -> None:
    for nested in (
        [datetime.timedelta(days=1)],
        {"a": Duration(months=1)},
    ):
        with pytest.raises(ValueError):
            Query().return_(v=nested).compile("cypher")


def test_nested_python_containers_keep_plain_values() -> None:
    # Origin/main bound a Python list of temporals as one plain parameter with
    # ISO strings; that text, the parameters and the exported spec are unchanged.
    compiled = (
        Query()
        .return_(v=[datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC)])
        .compile("cypher")
    )
    assert compiled.statement == " RETURN $__v0 AS v"
    assert compiled.parameters == {"__v0": ["2026-11-01T12:30:00+00:00"]}
    assert Query().return_(
        v=[datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC)]
    ).to_spec_dict()["projections"] == [["expr", ["lit", ["2026-11-01T12:30:00+00:00"]], "v"]]

    compiled = Query().return_(v={"a": datetime.date(2026, 11, 1)}).compile("cypher")
    assert compiled.statement == " RETURN $__v0 AS v"
    assert compiled.parameters == {"__v0": {"a": "2026-11-01"}}
    assert Query().return_(v={"a": datetime.date(2026, 11, 1)}).to_spec_dict()["projections"] == [
        ["expr", ["lit", {"a": "2026-11-01"}], "v"]
    ]

    # A nested Point was unsupported on origin/main; it is still refused rather
    # than silently downgraded to a map parameter, with main's plain ValueError.
    with pytest.raises(ValueError):
        Query().return_(v=[Point(latitude=1.0, longitude=2.0)]).compile("cypher")


def test_mapped_list_of_datetimes_create_matches_the_plain_parameter() -> None:
    class Event(Node):
        id: Mapped[str] = Field(primary_key=True)
        times: Mapped[list[datetime.datetime]] = Field(default_factory=list)

    event = Event(
        id="zz_f156c_event",
        times=[
            datetime.datetime(2026, 11, 1, 12, 30),
            datetime.datetime(2026, 11, 2, 12, 30),
        ],
    )
    compiled = Query.create(event, variable="zz_f156c_event").compile("cypher")
    assert compiled.statement == ("CREATE (zz_f156c_event:Event {id: $__v0, times: $__v1})")
    assert compiled.parameters == {
        "__v0": "zz_f156c_event",
        "__v1": ["2026-11-01T12:30:00", "2026-11-02T12:30:00"],
    }
    spec = Query.create(event, variable="zz_f156c_event").to_spec_dict()
    assert spec["mutations"][0][1][0][0][3]["times"] == [
        "lit",
        ["2026-11-01T12:30:00", "2026-11-02T12:30:00"],
    ]


def test_fluent_invalid_typed_literals_raise_a_coded_error() -> None:
    with pytest.raises(VoyagerError) as date_error:
        AstExpr.lit_date("2026-02-30")
    assert date_error.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as srid_error:
        AstExpr.lit_point_2d(-1, 1.0, 2.0)
    assert srid_error.value.code == "INVALID_CLAUSE"
    assert "SRID" in str(srid_error.value)


def test_negative_durations_use_per_component_signs() -> None:
    from voyager_ogm.types import to_iso_duration

    # to_iso_duration keeps origin/main's leading-sign text, but the typed
    # literal and Voyager's native write share the driver's encoder over the
    # raw timedelta fields, so the predicate matches what save/bulk/ingest wrote
    # on a plain-string engine (FalkorDB, Apache AGE).
    assert to_iso_duration(datetime.timedelta(days=-1, hours=-2)) == "-P1DT2H"
    assert Duration(months=-1, days=-2).to_iso() == "-P1M2D"

    # The Cypher-family duration($p) lowering rewrites a leading sign to
    # per-component signs, which Memgraph and FalkorDB's duration() accept.
    cases = [
        (datetime.timedelta(days=-1, hours=-2), "P-2DT22H"),
        (datetime.timedelta(hours=-2), "P-1DT22H"),
        (datetime.timedelta(seconds=-1.5), "P-1DT23H59M58.5S"),
        (Duration(months=-1, days=-2), "P-1M-2D"),
        (Duration(months=1, days=-2), "P1M-2D"),
    ]
    for value, iso in cases:
        compiled = compile_value(value)
        assert compiled.statement == " RETURN duration($__v0) AS v", value
        assert compiled.parameters == {"__v0": iso}, value

    # FalkorDB binds the plain string without a constructor, so a timedelta
    # keeps the driver's mixed-sign text and a Duration keeps its leading sign.
    compiled = compile_value(Duration(months=-1, days=-2), "falkordb")
    assert compiled.statement == " RETURN $__v0 AS v"
    assert compiled.parameters == {"__v0": "-P1M2D"}

    compiled = compile_value(datetime.timedelta(days=-1, hours=-2), "falkordb")
    assert compiled.parameters == {"__v0": "P-2DT22H"}

    compiled = compile_value(datetime.timedelta(days=-1, hours=-2), "sql_pgq")
    assert compiled.parameters == {"__v0": "-2 days 22 hours"}


def test_duration_subclass_is_accepted_and_an_unrelated_named_point_is_refused() -> None:
    class _DurationSubclass(Duration):
        pass

    compiled = compile_value(_DurationSubclass(days=-1, seconds=-7200))
    assert compiled.statement == " RETURN duration($__v0) AS v"
    assert compiled.parameters == {"__v0": "P-1DT-2H"}

    fake_point = type("Point", (), {"srid": 4326, "x": 1.5, "y": 2.5})
    with pytest.raises(VoyagerError) as exc_info:
        compile_value(fake_point())
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Point" in str(exc_info.value)


def test_sub_minute_offset_datetime_is_not_swallowed() -> None:
    value = datetime.datetime(1950, 1, 1, 12, 0, tzinfo=ZoneInfo("Africa/Monrovia"))
    compiled = Query().return_(v=value).compile("cypher")
    assert compiled.statement == " RETURN datetime($__v0) AS v"
    # Neo4j cannot parse a seconds component in an offset, so the emitter binds
    # the same instant with a whole-minute UTC offset.
    assert compiled.parameters == {"__v0": "1950-01-01T12:44:30Z"}

    with pytest.raises(VoyagerError) as exc_info:
        Query().return_(
            v=datetime.time(
                12,
                0,
                tzinfo=datetime.timezone(datetime.timedelta(seconds=-2670)),
            )
        ).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "seconds component" in str(exc_info.value)


def test_cypher_normalises_wide_offsets_and_refuses_a_wide_time() -> None:
    wide = datetime.timezone(datetime.timedelta(hours=19))
    compiled = (
        Query().return_(v=datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)).compile("cypher")
    )
    assert compiled.statement == " RETURN datetime($__v0) AS v"
    assert compiled.parameters == {"__v0": "2026-10-31T17:00:00Z"}

    # Exactly +/-18:00 is inside the Neo4j/Memgraph range and keeps its offset.
    edge = datetime.timezone(datetime.timedelta(hours=18))
    compiled = (
        Query().return_(v=datetime.datetime(2026, 11, 1, 12, 0, tzinfo=edge)).compile("cypher")
    )
    assert compiled.parameters == {"__v0": "2026-11-01T12:00:00+18:00"}

    with pytest.raises(VoyagerError) as exc_info:
        Query().return_(v=datetime.time(12, 0, tzinfo=wide)).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "+/-18:00" in str(exc_info.value)


def test_zoneinfo_time_without_a_resolved_offset_is_local() -> None:
    # A zoneinfo tzinfo on a bare time has no date to resolve, so Python emits
    # no offset; origin/main bound the wall-clock string and that must still run.
    value = datetime.time(12, 0, tzinfo=ZoneInfo("Europe/Paris"))
    compiled = Query().return_(v=value).compile("cypher")
    assert compiled.statement == " RETURN localtime($__v0) AS v"
    assert compiled.parameters == {"__v0": "12:00:00"}


def test_postgres_normalises_wide_and_sub_minute_offsets() -> None:
    compiled = (
        Query()
        .return_(v=datetime.datetime(2026, 11, 1, 12, 0, tzinfo=datetime.UTC))
        .compile("sql_pgq")
    )
    assert compiled.parameters == {"__v0": "2026-11-01T12:00:00+00:00"}

    wide = datetime.timezone(datetime.timedelta(hours=18))
    compiled = (
        Query().return_(v=datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)).compile("sql_pgq")
    )
    assert compiled.parameters == {"__v0": "2026-10-31T18:00:00Z"}

    with pytest.raises(VoyagerError) as exc_info:
        Query().return_(v=datetime.time(12, 0, tzinfo=wide)).compile("sql_pgq")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "+/-15:59" in str(exc_info.value)
