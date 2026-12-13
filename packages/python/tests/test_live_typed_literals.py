"""Live typed temporal/spatial literal tests for every supported engine.

Each test compiles a Voyager query and runs the compiled text through a
Voyager Session. An unreachable database is skipped unless
``VOYAGER_LIVE_REQUIRED=1``.
"""

from __future__ import annotations

import datetime
import math
import os
import socket
from collections.abc import Iterator
from contextlib import contextmanager
from typing import Any
from zoneinfo import ZoneInfo

import pytest
from voyager_ogm import (
    Duration,
    Field,
    Mapped,
    Node,
    Point,
    Session,
    VoyagerError,
    node,
    param,
)
from voyager_ogm.query import Query

HOST = "127.0.0.1"
PW = "voyagerpass123"


class _TemporalProbe(Node):
    """Node used to compare a typed temporal predicate with a plain parameter."""

    id: Mapped[str] = Field(primary_key=True)
    created: Mapped[datetime.datetime] = Field()


class _DateProbe(Node):
    """Date-valued node for the FalkorDB and Cypher write-then-filter checks."""

    id: Mapped[str] = Field(primary_key=True)
    created: Mapped[datetime.date] = Field()


class _DurationProbe(Node):
    """Duration-valued node for the negative-duration write-then-filter checks."""

    id: Mapped[str] = Field(primary_key=True)
    du: Mapped[Duration] = Field()


class _TimedeltaProbe(Node):
    """Timedelta-valued node for the negative-duration write-then-filter checks."""

    id: Mapped[str] = Field(primary_key=True)
    du: Mapped[datetime.timedelta] = Field()


@node(label="ZzF156ePgProbe")
class _PgProbe(Node):
    """Node mapped onto the PostgreSQL 19 property graph used by the GRAPH_TABLE test."""

    id: Mapped[str] = Field(primary_key=True)
    created: Mapped[datetime.datetime] = Field()


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(port: int, label: str) -> None:
    message = f"{label} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


@contextmanager
def _session(uri: str, dialect: str, *, graph_name: str | None = None) -> Iterator[Session]:
    kwargs: dict[str, Any] = {"dialect": dialect, "backend": "native", "pool_size": 1}
    if graph_name is not None:
        kwargs["graph_name"] = graph_name
    session = Session(uri, **kwargs)
    try:
        yield session
    finally:
        session.close()


def _run(session: Session, value: Any, dialect: str) -> Any:
    compiled = Query().return_(v=value).compile(dialect)
    return session.execute(compiled).all()[0]["v"]


def _assert_datetime(actual: Any, expected: datetime.datetime) -> None:
    assert isinstance(actual, datetime.datetime)
    assert actual == expected


def _assert_time(actual: Any, expected: datetime.time) -> None:
    assert isinstance(actual, datetime.time)
    assert actual == expected


def _assert_duration(actual: Any, expected: datetime.timedelta) -> None:
    assert isinstance(actual, Duration)
    # A negative timedelta is normalised by Python (days=-2, seconds=79200) while
    # the engine preserves the (-1 day, -2 hours) components; compare the
    # instant instead of the component split.
    assert actual.months == 0
    assert actual.to_timedelta() == expected


def _assert_point(actual: Any, expected: Point, *, tolerance: float = 1e-6) -> None:
    assert isinstance(actual, Point)
    assert actual.srid == expected.srid
    assert math.isclose(actual.x, expected.x, abs_tol=tolerance)
    assert math.isclose(actual.y, expected.y, abs_tol=tolerance)
    if expected.is_3d:
        assert actual.z is not None
        assert math.isclose(actual.z, expected.z or 0.0, abs_tol=tolerance)


def _write_then_filter(
    session: Session,
    dialect: str,
    model: type[Node],
    *,
    key: str,
    value: Any,
    threshold: Any,
    mode: str = "save",
    graph_name: str | None = None,
    initial: Any | None = None,
    field: str = "created",
    comparison: str = "gt",
    prefix: str = "zz_f156e_",
) -> str:
    """Writes one model row with Voyager and filters it with a typed predicate.

    ``mode`` selects the Voyager write path under test: ``save`` (native
    node save), ``create`` (fluent CREATE) or ``set`` (CREATE a seed row, then
    fluent SET). ``prefix`` namespaces rows created by a particular test run.
    """
    identifier = f"{prefix}{key}"
    instance = model(**{"id": identifier, field: value})
    compile_kwargs: dict[str, Any] = {}
    if graph_name is not None:
        compile_kwargs["graph_name"] = graph_name
    if mode == "save":
        instance.save(session)
    elif mode == "create":
        session.execute(Query.create(instance).compile(dialect, **compile_kwargs))
    elif mode == "set":
        seed = model(**{"id": identifier, field: threshold if initial is None else initial})
        session.execute(Query.create(seed).compile(dialect, **compile_kwargs))
        session.execute(
            Query.match(model.alias("n"))
            .where(model.id == identifier)
            .set(getattr(model, field) == value)
            .compile(dialect, **compile_kwargs)
        )
    else:
        raise ValueError(f"unknown write mode: {mode}")
    try:
        field_expr = getattr(model, field)
        predicate = field_expr > threshold if comparison == "gt" else field_expr == threshold
        compiled = (
            Query.match(model.alias("n"))
            .where(predicate)
            .return_(n=model.id)
            .compile(dialect, **compile_kwargs)
        )
        rows = session.execute(compiled).all()
        assert [row["n"] for row in rows] == [identifier], (compiled.statement, rows)
        return compiled.statement
    finally:
        deleted = (
            Query.match(model.alias("n"))
            .where(model.id == identifier)
            .delete(model.alias("n"))
            .compile(dialect, **compile_kwargs)
        )
        session.execute(deleted)


def _exercise_cypher_literals(session: Session, dialect: str, *, zoned_time: bool) -> None:
    date = datetime.date(2026, 11, 1)
    local_datetime = datetime.datetime(2026, 11, 1, 12, 30)
    local_time = datetime.time(12, 30)
    duration = datetime.timedelta(days=3, seconds=14706)
    point_2d = Point(latitude=48.85, longitude=2.35)
    point_3d = Point(latitude=48.85, longitude=2.35, height=35.0)
    cartesian = Point(x=1.5, y=2.5)
    cartesian_3d = Point(x=1.5, y=2.5, z=3.5)

    assert _run(session, date, dialect) == date
    _assert_datetime(_run(session, local_datetime, dialect), local_datetime)
    _assert_time(_run(session, local_time, dialect), local_time)
    _assert_duration(_run(session, duration, dialect), duration)
    _assert_point(_run(session, point_2d, dialect), point_2d)
    _assert_point(_run(session, point_3d, dialect), point_3d)
    _assert_point(_run(session, cartesian, dialect), cartesian)
    _assert_point(_run(session, cartesian_3d, dialect), cartesian_3d)

    if zoned_time:
        zoned_datetime = datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC)
        zoned_time = datetime.time(12, 30, tzinfo=datetime.UTC)
        _assert_datetime(_run(session, zoned_datetime, dialect), zoned_datetime)
        _assert_time(_run(session, zoned_time, dialect), zoned_time)
        sub_minute = datetime.datetime(1950, 1, 1, 12, 0, tzinfo=ZoneInfo("Africa/Monrovia"))
        _assert_datetime(_run(session, sub_minute, dialect), sub_minute)
        wide = datetime.timezone(datetime.timedelta(hours=19))
        wide_value = datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)
        # The emitter normalises an offset beyond +/-18:00 to the same instant.
        _assert_datetime(_run(session, wide_value, dialect), wide_value)


@pytest.mark.live
@pytest.mark.parametrize(
    ("port", "label"),
    [(7687, "Neo4j 5.26"), (7691, "Neo4j 2026.04")],
)
def test_live_neo4j_typed_literals(port: int, label: str) -> None:
    if not _reachable(port):
        _skip_or_fail(port, label)
    uri = f"bolt://neo4j:{PW}@{HOST}:{port}"
    with _session(uri, "cypher") as session:
        _exercise_cypher_literals(session, "cypher", zoned_time=True)
        # A mixed-sign Duration that Neo4j itself returns must round-trip.
        mixed = Duration(months=1, days=-2)
        returned = _run(session, mixed, "cypher")
        assert returned == mixed
        assert _run(session, returned, "cypher") == mixed

        # Voyager save writes a native temporal; the typed predicate matches it.
        value = datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC)
        statement = _write_then_filter(
            session,
            "cypher",
            _TemporalProbe,
            key="neo4j_dt",
            value=value,
            threshold=datetime.datetime(2026, 1, 1, tzinfo=datetime.UTC),
        )
        assert "datetime($__v0)" in statement
        statement = _write_then_filter(
            session,
            "cypher",
            _DateProbe,
            key="neo4j_date",
            value=datetime.date(2026, 11, 1),
            threshold=datetime.date(2026, 1, 1),
        )
        assert "date($__v0)" in statement

        negative = datetime.timedelta(days=-1, hours=-2)
        _assert_duration(_run(session, negative, "cypher"), negative)

        # The Duration.to_iso() text keeps main's leading sign, while a
        # timedelta typed literal uses the driver encoder's mixed-sign text for
        # the same value, which is already a per-component spelling.
        assert Duration(days=-1, seconds=-7200).to_iso() == "-P1DT2H"
        compiled = Query().return_(v=negative).compile("cypher")
        assert compiled.parameters == {"__v0": "P-2DT22H"}
        _assert_duration(session.execute(compiled).all()[0]["v"], negative)

        statement = _write_then_filter(
            session,
            "cypher",
            _DurationProbe,
            key="neo4j_neg_dur",
            value=Duration(days=-1, seconds=-7200),
            threshold=Duration(days=-1, seconds=-7200),
            mode="save",
            field="du",
            comparison="eq",
        )
        assert "duration($__v0)" in statement

        for mode in ("create", "set"):
            statement = _write_then_filter(
                session,
                "cypher",
                _DurationProbe,
                key=f"neo4j_dur_{mode}",
                value=Duration(days=-1, seconds=-7200),
                threshold=Duration(days=-1, seconds=-7200),
                mode=mode,
                field="du",
                comparison="eq",
            )
            assert "duration($__v0)" in statement

        for mode in ("create", "set"):
            statement = _write_then_filter(
                session,
                "cypher",
                _TemporalProbe,
                key=f"neo4j_dt_{mode}",
                value=datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                threshold=datetime.datetime(2026, 1, 1, tzinfo=datetime.UTC),
                mode=mode,
            )
            assert "datetime($__v0)" in statement

        # A negative timedelta shares the driver encoder with save; the typed
        # predicate must still match the native duration Neo4j stored.
        for label, value in (
            ("hours", datetime.timedelta(hours=-2)),
            ("days_hours", datetime.timedelta(days=-1, hours=-2)),
            ("seconds", datetime.timedelta(seconds=-5)),
        ):
            statement = _write_then_filter(
                session,
                "cypher",
                _TimedeltaProbe,
                key=f"neo4j_neg_td_{label}",
                value=value,
                threshold=value,
                prefix="zz_f156h_",
                field="du",
                comparison="eq",
            )
            assert "duration($__v0)" in statement


@pytest.mark.live
def test_live_memgraph_typed_literals() -> None:
    if not _reachable(7688):
        _skip_or_fail(7688, "Memgraph")
    with _session(f"bolt://{HOST}:7688", "cypher") as session:
        # Memgraph has no zoned time() function; all other kinds use the same
        # Cypher constructors as Neo4j.
        _exercise_cypher_literals(session, "cypher", zoned_time=False)

        # A wide offset is normalised to the same instant before it reaches the
        # engine; Memgraph's datetime() accepts the resulting UTC text.
        wide = datetime.timezone(datetime.timedelta(hours=19))
        wide_value = datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)
        _assert_datetime(_run(session, wide_value, "cypher"), wide_value)

        # Negative durations use per-component signs because the engine rejects
        # a leading '-P'; Duration.to_iso keeps main's leading-sign text, while
        # a timedelta typed literal uses the driver encoder's mixed-sign text.
        assert Duration(days=-1, seconds=-7200).to_iso() == "-P1DT2H"
        negative = datetime.timedelta(days=-1, hours=-2)
        compiled = Query().return_(v=negative).compile("cypher")
        assert compiled.parameters == {"__v0": "P-2DT22H"}
        _assert_duration(session.execute(compiled).all()[0]["v"], negative)

        # Voyager save writes native temporals; typed predicates match them.
        statement = _write_then_filter(
            session,
            "cypher",
            _TemporalProbe,
            key="memgraph_dt",
            value=datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
            threshold=datetime.datetime(2026, 1, 1, tzinfo=datetime.UTC),
        )
        assert "datetime($__v0)" in statement
        statement = _write_then_filter(
            session,
            "cypher",
            _DateProbe,
            key="memgraph_date",
            value=datetime.date(2026, 11, 1),
            threshold=datetime.date(2026, 1, 1),
        )
        assert "date($__v0)" in statement

        # A negative timedelta shares the driver encoder with save; Memgraph
        # accepts the per-component text inside duration().
        for label, value in (
            ("hours", datetime.timedelta(hours=-2)),
            ("days_hours", datetime.timedelta(days=-1, hours=-2)),
            ("seconds", datetime.timedelta(seconds=-5)),
        ):
            statement = _write_then_filter(
                session,
                "cypher",
                _TimedeltaProbe,
                key=f"memgraph_neg_td_{label}",
                value=value,
                threshold=value,
                prefix="zz_f156h_",
                field="du",
                comparison="eq",
            )
            assert "duration($__v0)" in statement

        # Documented runtime limitation: Memgraph has no zoned time() function.
        # This is pinned as a failure instead of being skipped.
        compiled = Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)).compile("cypher")
        assert compiled.statement == " RETURN time($__v0) AS v"
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(compiled).all()
        assert "time" in str(exc_info.value).lower()


@pytest.mark.live
def test_live_falkordb_typed_literals() -> None:
    if not _reachable(6379):
        _skip_or_fail(6379, "FalkorDB")
    graph = "zz_f156e_fb"
    uri = f"falkordb://{HOST}:6379/{graph}"
    try:
        with _session(uri, "falkordb") as session:
            # FalkorDB has no temporal type and its save/bulk path stores
            # strings, so all six kinds keep main's plain `$__v0` ISO text.
            for value, iso in (
                (datetime.date(2026, 11, 1), "2026-11-01"),
                (datetime.datetime(2026, 11, 1, 12, 30), "2026-11-01T12:30:00"),
                (
                    datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                    "2026-11-01T12:30:00+00:00",
                ),
                (datetime.time(12, 30), "12:30:00"),
                (datetime.time(12, 30, tzinfo=datetime.UTC), "12:30:00+00:00"),
                (datetime.timedelta(days=3, seconds=14706), "P3DT4H5M6S"),
            ):
                typed = Query().return_(v=value).compile("falkordb")
                plain = Query().return_(v=param("p")).compile("falkordb")
                assert typed.statement == " RETURN $__v0 AS v", value
                assert typed.parameters == {"__v0": iso}, value
                assert typed.statement.replace("$__v0", "$p") == plain.statement
                assert session.execute(typed).all() == session.execute(plain, {"p": iso}).all()

            # A lit_duration round-trips as the plain ISO string on FalkorDB; the
            # month-to-30-days note only applies to engine-native fn.duration.
            assert _run(session, datetime.timedelta(days=3, seconds=14706), "falkordb") == (
                "P3DT4H5M6S"
            )
            assert _run(session, Duration(months=1), "falkordb") == "P1M"

            # FalkorDB stores point coordinates as float32.
            point_2d = Point(latitude=48.85, longitude=2.35)
            _assert_point(_run(session, point_2d, "falkordb"), point_2d, tolerance=1e-4)

            # save writes a string on FalkorDB; the typed predicate now binds
            # plain strings too (it used to emit date()/localdatetime()).
            statement = _write_then_filter(
                session,
                "falkordb",
                _DateProbe,
                key="fb_date",
                value=datetime.date(2026, 11, 1),
                threshold=datetime.date(2026, 1, 1),
            )
            assert "date(" not in statement
            statement = _write_then_filter(
                session,
                "falkordb",
                _TemporalProbe,
                key="fb_dt",
                value=datetime.datetime(2026, 11, 1, 12, 30),
                threshold=datetime.datetime(2026, 1, 1),
            )
            assert "localdatetime(" not in statement

            for mode in ("create", "set"):
                statement = _write_then_filter(
                    session,
                    "falkordb",
                    _DateProbe,
                    key=f"fb_date_{mode}",
                    value=datetime.date(2026, 11, 1),
                    threshold=datetime.date(2026, 1, 1),
                    mode=mode,
                )
                assert "date(" not in statement

            # A negative Duration saved by Voyager writes main's leading-sign
            # string; the typed predicate must bind the same bytes or it silently
            # matches zero rows.
            statement = _write_then_filter(
                session,
                "falkordb",
                _DurationProbe,
                key="fb_neg_dur",
                value=Duration(days=-1, seconds=-7200),
                threshold=Duration(days=-1, seconds=-7200),
                field="du",
                comparison="eq",
            )
            assert "duration(" not in statement
            compiled = (
                Query.match(_DurationProbe.alias("n"))
                .where(_DurationProbe.du == Duration(days=-1, seconds=-7200))
                .return_(n=_DurationProbe.id)
                .compile("falkordb")
            )
            assert compiled.parameters == {"__v0": "-P1DT2H"}

            for mode in ("create", "set"):
                statement = _write_then_filter(
                    session,
                    "falkordb",
                    _DurationProbe,
                    key=f"fb_dur_{mode}",
                    value=Duration(days=-1, seconds=-7200),
                    threshold=Duration(days=-1, seconds=-7200),
                    mode=mode,
                    field="du",
                    comparison="eq",
                )
                assert "duration(" not in statement

            # The same round trip for a negative datetime.timedelta: the typed
            # predicate binds exactly the mixed-sign text save wrote.
            for label, value, iso in (
                ("hours", datetime.timedelta(hours=-2), "P-1DT22H"),
                ("days_hours", datetime.timedelta(days=-1, hours=-2), "P-2DT22H"),
                ("seconds", datetime.timedelta(seconds=-5), "P-1DT23H59M55S"),
            ):
                statement = _write_then_filter(
                    session,
                    "falkordb",
                    _TimedeltaProbe,
                    key=f"fb_neg_td_{label}",
                    value=value,
                    threshold=value,
                    prefix="zz_f156h_",
                    field="du",
                    comparison="eq",
                )
                assert "duration(" not in statement
                compiled = (
                    Query.match(_TimedeltaProbe.alias("n"))
                    .where(_TimedeltaProbe.du == value)
                    .return_(n=_TimedeltaProbe.id)
                    .compile("falkordb")
                )
                assert compiled.parameters == {"__v0": iso}

        for unsupported in (
            Point(x=1.5, y=2.5),
            Point(latitude=48.85, longitude=2.35, height=35.0),
        ):
            with pytest.raises(VoyagerError) as exc_info:
                Query().return_(v=unsupported).compile("falkordb")
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        redis = pytest.importorskip("redis")
        client = redis.Redis(host=HOST, port=6379)
        try:
            client.delete(graph)
        finally:
            client.close()


@pytest.mark.live
def test_live_postgres19_typed_literals() -> None:
    if not _reachable(5456):
        _skip_or_fail(5456, "PostgreSQL 19")
    uri = f"postgresql://postgres:{PW}@{HOST}:5456/voyager_graph"
    with _session(uri, "sql_pgq") as session:
        _assert_date = _run(session, datetime.date(2026, 11, 1), "sql_pgq")
        assert _assert_date == datetime.date(2026, 11, 1)
        _assert_datetime(
            _run(
                session,
                datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                "sql_pgq",
            ),
            datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
        )
        _assert_datetime(
            _run(session, datetime.datetime(2026, 11, 1, 12, 30), "sql_pgq"),
            datetime.datetime(2026, 11, 1, 12, 30),
        )
        wide = datetime.timezone(datetime.timedelta(hours=18))
        wide_value = datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)
        _assert_datetime(_run(session, wide_value, "sql_pgq"), wide_value)
        _assert_time(
            _run(
                session,
                datetime.time(12, 30, tzinfo=datetime.UTC),
                "sql_pgq",
            ),
            datetime.time(12, 30, tzinfo=datetime.UTC),
        )
        _assert_time(
            _run(session, datetime.time(12, 30), "sql_pgq"),
            datetime.time(12, 30),
        )
        _assert_duration(
            _run(session, datetime.timedelta(days=3, seconds=14706), "sql_pgq"),
            datetime.timedelta(days=3, seconds=14706),
        )
        negative = datetime.timedelta(days=-1, hours=-2)
        _assert_duration(_run(session, negative, "sql_pgq"), negative)
        point = Point(latitude=48.85, longitude=2.35)
        with pytest.raises(VoyagerError) as exc_info:
            Query().return_(v=point).compile("sql_pgq")
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"


@pytest.mark.live
def test_live_postgres19_graph_table_typed_predicate() -> None:
    if not _reachable(5456):
        _skip_or_fail(5456, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    graph = "zz_f156e_gp"
    table = "zz_f156e_ts"
    uri = f"postgresql://postgres:{PW}@{HOST}:5456/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True)
    try:
        with conn.cursor() as cur:
            cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
            cur.execute(f'DROP TABLE IF EXISTS "{table}"')
            cur.execute(f'CREATE TABLE "{table}" (id text PRIMARY KEY, created timestamptz)')
            cur.execute(
                f'INSERT INTO "{table}" (id, created) VALUES (%s, %s), (%s, %s)',
                (
                    "zz_f156e_old",
                    datetime.datetime(2025, 1, 1, tzinfo=datetime.UTC),
                    "zz_f156e_new",
                    datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                ),
            )
            cur.execute(
                f'CREATE PROPERTY GRAPH "{graph}" VERTEX TABLES ("{table}" LABEL "ZzF156ePgProbe")'
            )

        with _session(uri, "sql_pgq") as session:
            node = _PgProbe.alias("n")
            compiled = (
                Query.match(node)
                .where(node.created > datetime.datetime(2026, 1, 1, tzinfo=datetime.UTC))
                .return_(n=node.id)
                .compile("sql_pgq", graph_name=graph)
            )
            assert "CAST($__v0 AS TIMESTAMPTZ)" in compiled.statement
            assert session.execute(compiled).all() == [{"n": "zz_f156e_new"}]
    finally:
        with conn.cursor() as cur:
            cur.execute(f'DROP PROPERTY GRAPH IF EXISTS "{graph}" CASCADE')
            cur.execute(f'DROP TABLE IF EXISTS "{table}"')
        conn.close()


@pytest.mark.live
def test_live_duckpgq_typed_literals() -> None:
    duckdb = pytest.importorskip("duckdb")
    from voyager_ogm.bridge import DuckDbBridge

    con = duckdb.connect()
    con.execute("SET TimeZone = 'UTC'")
    session = Session(bridge=DuckDbBridge(con), dialect="sql_pgq")
    try:
        assert _run(session, datetime.date(2026, 11, 1), "duck_pgq") == datetime.date(2026, 11, 1)
        _assert_datetime(
            _run(
                session,
                datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                "duck_pgq",
            ),
            datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
        )
        _assert_datetime(
            _run(session, datetime.datetime(2026, 11, 1, 12, 30), "duck_pgq"),
            datetime.datetime(2026, 11, 1, 12, 30),
        )
        wide = datetime.timezone(datetime.timedelta(hours=18))
        wide_value = datetime.datetime(2026, 11, 1, 12, 0, tzinfo=wide)
        _assert_datetime(_run(session, wide_value, "duck_pgq"), wide_value)
        _assert_time(
            _run(session, datetime.time(12, 30, tzinfo=datetime.UTC), "duck_pgq"),
            datetime.time(12, 30, tzinfo=datetime.UTC),
        )
        _assert_time(
            _run(session, datetime.time(12, 30), "duck_pgq"),
            datetime.time(12, 30),
        )
        _assert_duration(
            _run(session, datetime.timedelta(days=3, seconds=14706), "duck_pgq"),
            datetime.timedelta(days=3, seconds=14706),
        )
        negative = datetime.timedelta(days=-1, hours=-2)
        _assert_duration(_run(session, negative, "duck_pgq"), negative)
    finally:
        session.close()
        con.close()


@pytest.mark.live
def test_live_age_binds_temporals_as_plain_strings() -> None:
    if not _reachable(5455):
        _skip_or_fail(5455, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    uri = f"postgresql://postgres:{PW}@{HOST}:5455/voyager_graph"
    graph = "zz_f156e_age"
    raw = psycopg.connect(uri, autocommit=True)
    try:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
        with _session(uri, "age", graph_name=graph) as session:
            for value, iso in (
                (datetime.date(2026, 11, 1), "2026-11-01"),
                (
                    datetime.datetime(2026, 11, 1, 12, 30, tzinfo=datetime.UTC),
                    "2026-11-01T12:30:00+00:00",
                ),
                (datetime.datetime(2026, 11, 1, 12, 30), "2026-11-01T12:30:00"),
                (datetime.time(12, 30, tzinfo=datetime.UTC), "12:30:00+00:00"),
                (datetime.time(12, 30), "12:30:00"),
                (datetime.timedelta(days=3, seconds=14706), "P3DT4H5M6S"),
            ):
                typed = Query().return_(v=value).compile("age", graph_name=graph)
                plain = Query().return_(v=param("p")).compile("age", graph_name=graph)
                assert f"cypher('{graph}'" in typed.statement
                assert typed.statement.replace("$__v0", "$p") == plain.statement
                assert session.execute(typed).all() == session.execute(plain, {"p": iso}).all()

            # The fluent where() path uses the same plain string binding and
            # the session's graph really receives the row.
            created = datetime.datetime(2026, 1, 1, tzinfo=datetime.UTC)
            session.execute(
                Query.create(_TemporalProbe(id="zz_f156e_a", created=created)).compile(
                    "age", graph_name=graph
                )
            )
            try:
                predicate = _TemporalProbe.created > datetime.datetime(
                    2025, 12, 31, tzinfo=datetime.UTC
                )
                typed = (
                    Query.match(_TemporalProbe.alias("n"))
                    .where(predicate)
                    .return_(n=_TemporalProbe.id)
                    .compile("age", graph_name=graph)
                )
                assert f"cypher('{graph}'" in typed.statement
                assert "$__v0" in typed.statement
                assert "datetime(" not in typed.statement
                assert session.execute(typed).all()[0]["n"] == "zz_f156e_a"
            finally:
                session.execute(
                    Query.match(_TemporalProbe.alias("n"))
                    .where(_TemporalProbe.id == "zz_f156e_a")
                    .delete(_TemporalProbe.alias("n"))
                    .compile("age", graph_name=graph)
                )

            # A duration round-trips as the plain ISO string on AGE too.
            typed = (
                Query()
                .return_(v=datetime.timedelta(days=3, seconds=14706))
                .compile("age", graph_name=graph)
            )
            assert session.execute(typed).all()[0]["v"] == "P3DT4H5M6S"

            # A negative Duration saved by Voyager writes main's leading-sign
            # string; the typed predicate must bind the same bytes or it silently
            # matches zero rows on AGE.
            statement = _write_then_filter(
                session,
                "age",
                _DurationProbe,
                key="age_neg_dur",
                value=Duration(days=-1, seconds=-7200),
                threshold=Duration(days=-1, seconds=-7200),
                graph_name=graph,
                field="du",
                comparison="eq",
            )
            assert "duration(" not in statement
            compiled = (
                Query.match(_DurationProbe.alias("n"))
                .where(_DurationProbe.du == Duration(days=-1, seconds=-7200))
                .return_(n=_DurationProbe.id)
                .compile("age", graph_name=graph)
            )
            assert compiled.parameters == {"__v0": "-P1DT2H"}

            for mode in ("create", "set"):
                statement = _write_then_filter(
                    session,
                    "age",
                    _DateProbe,
                    key=f"age_date_{mode}",
                    value=datetime.date(2026, 11, 1),
                    threshold=datetime.date(2026, 1, 1),
                    mode=mode,
                    graph_name=graph,
                )
                assert "date(" not in statement

            # The same negative-timedelta round trip on AGE: save and the typed
            # predicate share the driver encoder, so the saved row matches.
            for label, value, iso in (
                ("hours", datetime.timedelta(hours=-2), "P-1DT22H"),
                ("days_hours", datetime.timedelta(days=-1, hours=-2), "P-2DT22H"),
                ("seconds", datetime.timedelta(seconds=-5), "P-1DT23H59M55S"),
            ):
                statement = _write_then_filter(
                    session,
                    "age",
                    _TimedeltaProbe,
                    key=f"age_neg_td_{label}",
                    value=value,
                    threshold=value,
                    prefix="zz_f156h_",
                    graph_name=graph,
                    field="du",
                    comparison="eq",
                )
                assert "duration(" not in statement
                compiled = (
                    Query.match(_TimedeltaProbe.alias("n"))
                    .where(_TimedeltaProbe.du == value)
                    .return_(n=_TimedeltaProbe.id)
                    .compile("age", graph_name=graph)
                )
                assert compiled.parameters == {"__v0": iso}

            with pytest.raises(VoyagerError) as exc_info:
                Query().return_(v=Point(latitude=48.85, longitude=2.35)).compile(
                    "age", graph_name=graph
                )
            assert exc_info.value.code == "UNSUPPORTED_FEATURE"
    finally:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        raw.close()
