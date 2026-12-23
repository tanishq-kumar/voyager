"""Unit tests for server info, query notifications/notices, and model entity hydration."""

from __future__ import annotations

import datetime
import logging
import socket
import threading
import warnings
from types import SimpleNamespace
from typing import Any

import pytest
from test_native_result_types import (
    _bolt_recv_frame,
    _bolt_send_frame,
    _ps_int,
    _ps_list,
    _ps_map,
    _ps_str,
    _ps_struct,
)
from voyager_ogm import (
    AsyncMockBridge,
    AsyncSession,
    Field,
    GraphNode,
    GraphRelationship,
    Mapped,
    MockBridge,
    Node,
    Point,
    Relationship,
    SchemaValidationError,
    ServerInfo,
    Session,
    node,
    relationship,
)
from voyager_ogm._voyager_rs import (
    NotificationPosition,
    QueryNotification,
)
from voyager_ogm.bridges import (
    AsyncNeo4jBoltBridge,
    AsyncPostgresBridge,
    Neo4jBoltBridge,
    PostgresBridge,
    QuerySummary,
    RelateBridge,
)
from voyager_ogm.bridges.falkordb import AsyncFalkorDBBridge, FalkorDBBridge


class PersonModel(Node, label="Person"):
    name: Mapped[str] = Field()
    age: Mapped[int] = Field(default=0)
    nickname: Mapped[str | None] = Field(default=None)
    location: Mapped[Point] = Field(default_factory=lambda: Point(0.0, 0.0))
    joined: Mapped[datetime.date] = Field(default=datetime.date(2024, 1, 1))


@node(labels=["User", "Admin"])
class AdminUser:
    username: Mapped[str] = Field()
    full_name: Mapped[str] = Field(name="fullName")


class WorksAtRel(Relationship, type_name="WORKS_AT"):
    role: Mapped[str] = Field()
    since: Mapped[int] = Field(default=2024)
    note: Mapped[str | None] = Field(default=None)


@relationship(type_name="MANAGES")
class ManagesRel:
    team: Mapped[str] = Field(name="teamName")


def test_from_graph_node_hydrates_matching_entity_and_renamed_fields() -> None:
    gnode = GraphNode(
        id=1,
        element_id="4:1:1",
        labels=frozenset({"Person", "Verified"}),
        properties={
            "name": "Ada",
            "age": 36,
            "location": {"srid": 4326, "x": -0.1, "y": 51.5},
            "joined": "2024-01-15",
        },
    )
    person = PersonModel.from_graph_node(gnode)
    assert isinstance(person, PersonModel)
    assert person.name == "Ada"
    assert person.age == 36
    assert person.nickname is None
    assert isinstance(person.location, Point)
    assert person.joined == datetime.date(2024, 1, 15)

    admin_node = GraphNode(
        id=2,
        labels=frozenset({"User", "Admin"}),
        properties={"username": "ada", "fullName": "Ada Lovelace"},
    )
    admin = AdminUser.from_graph_node(admin_node)
    assert isinstance(admin, AdminUser)
    assert admin.username == "ada"
    assert admin.full_name == "Ada Lovelace"


def test_from_graph_node_rejects_label_mismatch_and_missing_required_fields() -> None:
    wrong_label = GraphNode(id=1, labels=frozenset({"Movie"}), properties={"name": "Ada"})
    with pytest.raises(SchemaValidationError, match="Label mismatch"):
        PersonModel.from_graph_node(wrong_label)

    partial_multi_label = GraphNode(
        id=2, labels=frozenset({"User"}), properties={"username": "ada", "fullName": "Ada"}
    )
    with pytest.raises(SchemaValidationError, match="Label mismatch"):
        AdminUser.from_graph_node(partial_multi_label)

    missing_required = GraphNode(id=3, labels=frozenset({"Person"}), properties={"age": 20})
    with pytest.raises(SchemaValidationError, match="missing required field 'name'"):
        PersonModel.from_graph_node(missing_required)

    null_required = GraphNode(
        id=4, labels=frozenset({"Person"}), properties={"name": None, "age": 20}
    )
    with pytest.raises(SchemaValidationError, match="cannot be None"):
        PersonModel.from_graph_node(null_required)

    with pytest.raises(TypeError, match="Node model subclass"):
        Node.from_graph_node(wrong_label)
    bad_node: Any = {"name": "Ada"}
    with pytest.raises(TypeError, match="Expected GraphNode"):
        PersonModel.from_graph_node(bad_node)


def test_from_graph_relationship_hydrates_and_validates() -> None:
    rel = GraphRelationship(
        id=10,
        element_id="5:1:10",
        type="WORKS_AT",
        start_id=1,
        end_id=2,
        properties={"role": "Engineer"},
    )
    works_at = WorksAtRel.from_graph_relationship(rel)
    assert isinstance(works_at, WorksAtRel)
    assert works_at.role == "Engineer"
    assert works_at.since == 2024
    assert works_at.note is None

    manages_rel = GraphRelationship(
        id=11,
        type="MANAGES",
        start_id=1,
        end_id=2,
        properties={"teamName": "Core"},
    )
    manages = ManagesRel.from_graph_relationship(manages_rel)
    assert isinstance(manages, ManagesRel)
    assert manages.team == "Core"

    wrong_type = GraphRelationship(
        id=12,
        type="KNOWS",
        start_id=1,
        end_id=2,
        properties={"role": "Engineer"},
    )
    with pytest.raises(SchemaValidationError, match="Relationship type mismatch"):
        WorksAtRel.from_graph_relationship(wrong_type)

    missing_required = GraphRelationship(
        id=13,
        type="WORKS_AT",
        start_id=1,
        end_id=2,
        properties={"since": 2020},
    )
    with pytest.raises(SchemaValidationError, match="missing required field 'role'"):
        WorksAtRel.from_graph_relationship(missing_required)

    null_required = GraphRelationship(
        id=14,
        type="WORKS_AT",
        start_id=1,
        end_id=2,
        properties={"role": None},
    )
    with pytest.raises(SchemaValidationError, match="cannot be None"):
        WorksAtRel.from_graph_relationship(null_required)

    with pytest.raises(TypeError, match="Relationship model subclass"):
        Relationship.from_graph_relationship(rel)
    bad_rel: Any = GraphNode(id=1, labels=frozenset({"WORKS_AT"}))
    with pytest.raises(TypeError, match="Expected GraphRelationship"):
        WorksAtRel.from_graph_relationship(bad_rel)


def _start_notification_bolt_stub(
    agent: str,
    notifications_map: list[bytes],
) -> tuple[int, threading.Thread]:
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.bind(("127.0.0.1", 0))
    srv.listen(1)
    port = srv.getsockname()[1]

    def serve() -> None:
        try:
            conn, _ = srv.accept()
            with conn:
                hs = b""
                while len(hs) < 20:
                    chunk = conn.recv(20 - len(hs))
                    if not chunk:
                        return
                    hs += chunk
                conn.sendall(b"\x00\x00\x04\x05")
                while True:
                    frame = _bolt_recv_frame(conn)
                    if not frame:
                        break
                    tag = frame[1] if len(frame) >= 2 else 0
                    if tag == 0x02:
                        break
                    if tag == 0x01:
                        _bolt_send_frame(
                            conn,
                            _ps_struct(0x70, [_ps_map([("server", _ps_str(agent))])]),
                        )
                    elif tag == 0x6A:
                        _bolt_send_frame(conn, _ps_struct(0x70, [_ps_map([])]))
                    elif tag == 0x10:
                        _bolt_send_frame(
                            conn,
                            _ps_struct(0x70, [_ps_map([("fields", _ps_list([_ps_str("x")]))])]),
                        )
                    elif tag == 0x3F:
                        _bolt_send_frame(conn, _ps_struct(0x71, [_ps_list([_ps_int(1)])]))
                        _bolt_send_frame(
                            conn,
                            _ps_struct(
                                0x70,
                                [
                                    _ps_map(
                                        [
                                            ("t_last", _ps_int(3)),
                                            ("notifications", _ps_list(notifications_map)),
                                        ]
                                    )
                                ],
                            ),
                        )
                    else:
                        _bolt_send_frame(conn, _ps_struct(0x70, [_ps_map([])]))
        finally:
            srv.close()

    thread = threading.Thread(target=serve, daemon=True)
    thread.start()
    return port, thread


def test_native_bolt_stub_server_info_notifications_and_logging(
    caplog: pytest.LogCaptureFixture,
) -> None:
    notif_entry = _ps_map(
        [
            ("code", _ps_str("Neo.ClientNotification.Statement.FeatureDeprecationWarning")),
            ("title", _ps_str("Deprecated feature")),
            ("description", _ps_str("id() is deprecated")),
            ("severity", _ps_str("WARNING")),
            ("category", _ps_str("DEPRECATION")),
            (
                "position",
                _ps_map([("offset", _ps_int(7)), ("line", _ps_int(1)), ("column", _ps_int(8))]),
            ),
        ]
    )
    port, thread = _start_notification_bolt_stub("Neo4j/5.26.33", [notif_entry])
    session = Session(f"bolt://127.0.0.1:{port}", dialect="cypher", backend="native", pool_size=1)
    try:
        info = session.server_info()
        assert info == ServerInfo(
            product="Neo4j",
            version="5.26.33",
            protocol_version="5.4",
            agent="Neo4j/5.26.33",
        )
        with caplog.at_level(logging.INFO, logger="voyager_ogm.notifications"):
            with warnings.catch_warnings(record=True) as caught:
                warnings.simplefilter("always")
                res = session.execute("RETURN 1 AS x")
        assert caught == []
        assert len(res.summary.notifications) == 1
        notif = res.summary.notifications[0]
        assert notif.code == "Neo.ClientNotification.Statement.FeatureDeprecationWarning"
        assert notif.title == "Deprecated feature"
        assert notif.description == "id() is deprecated"
        assert notif.severity == "WARNING"
        assert notif.category == "DEPRECATION"
        assert notif.position == NotificationPosition(offset=7, line=1, column=8)
        assert any("FeatureDeprecationWarning" in rec.message for rec in caplog.records)
    finally:
        session.close()
        thread.join(timeout=2)


def test_bridge_server_info_and_summary_mapping() -> None:
    # 1. Mock / DuckDB / Relate
    mock_session = Session(bridge=MockBridge(), dialect="cypher")
    assert mock_session.server_info() == ServerInfo(product="Mock")
    mock_res = mock_session.execute("RETURN 1 AS x")
    assert mock_res.summary == QuerySummary()
    assert mock_res.summary.notifications == ()
    mock_session.close()

    duck_session = Session("duckdb://:memory:")
    duck_info = duck_session.server_info()
    assert duck_info.product == "DuckDB"
    assert duck_info.version is not None
    duck_session.close()

    relate_bridge = RelateBridge(SimpleNamespace(execute=lambda *a, **kw: None))
    assert relate_bridge.server_info() == ServerInfo(product="Relate")

    # 2. Fake Neo4jBoltBridge with gql_status_objects + server_info
    gql_ok = SimpleNamespace(
        gql_status="00001",
        status_description="note: omitted result",
        is_notification=False,
    )
    gql_warn = SimpleNamespace(
        gql_status="01N50",
        status_description="warn: missing label",
        is_notification=True,
        neo4j_code="Neo.ClientNotification.Statement.UnknownLabelWarning",
        title="Missing label",
        raw_severity="WARNING",
        raw_classification="UNRECOGNIZED",
        position=SimpleNamespace(offset=10, line=1, column=11),
    )
    fake_summary = SimpleNamespace(
        counters=SimpleNamespace(nodes_created=2, properties_set=4),
        result_available_after=1,
        result_consumed_after=2,
        gql_status_objects=[gql_ok, gql_warn],
    )

    class FakeBoltResult:
        def keys(self) -> list[str]:
            return ["n"]

        def __iter__(self):
            return iter([{"n": 1}])

        def consume(self) -> Any:
            return fake_summary

    class FakeBoltSession:
        def __enter__(self) -> FakeBoltSession:
            return self

        def __exit__(self, *args: Any) -> None:
            return None

        def run(self, *_args: Any, **_kwargs: Any) -> FakeBoltResult:
            return FakeBoltResult()

    fake_neo4j_drv = SimpleNamespace(
        session=lambda **_kw: FakeBoltSession(),
        get_server_info=lambda: SimpleNamespace(agent="Neo4j/5.26.33", protocol_version=(5, 8)),
    )
    bolt_sess = Session(bridge=Neo4jBoltBridge(fake_neo4j_drv), dialect="cypher")
    assert bolt_sess.server_info() == ServerInfo(
        product="Neo4j",
        version="5.26.33",
        protocol_version="5.8",
        agent="Neo4j/5.26.33",
    )
    bolt_res = bolt_sess.execute("MATCH (n) RETURN n")
    assert bolt_res.nodes_created == 2
    assert bolt_res.properties_set == 4
    assert bolt_res.execution_time_ms == 3
    assert len(bolt_res.summary.notifications) == 1
    assert bolt_res.summary.notifications[0].code == (
        "Neo.ClientNotification.Statement.UnknownLabelWarning"
    )
    assert bolt_res.summary.notifications[0].gql_status == "01N50"
    assert bolt_res.summary.notifications[0].position == NotificationPosition(
        offset=10, line=1, column=11
    )

    # Memgraph agent parsing on Neo4jBoltBridge
    fake_mg_drv = SimpleNamespace(
        get_server_info=lambda: SimpleNamespace(
            agent="Neo4j/v5.11.0 compatible graph database server - Memgraph",
            protocol_version=(5, 2),
        )
    )
    assert Neo4jBoltBridge(fake_mg_drv, engine="memgraph").server_info() == ServerInfo(
        product="Memgraph",
        version=None,
        protocol_version="5.2",
        agent="Neo4j/v5.11.0 compatible graph database server - Memgraph",
    )

    # FalkorDB's Neo4j 5.13 compatibility agent with a UUID connection id.
    compat_agent = "Neo4j/5.13.0"
    uuid_connection_id = "b6f1f089-fc05-472f-a5c5-dccf08c26c8e"
    fake_falkor_compat_drv = SimpleNamespace(
        get_server_info=lambda: SimpleNamespace(
            agent=compat_agent,
            protocol_version=(5, 4),
            _metadata={"server": compat_agent, "connection_id": uuid_connection_id},
        )
    )
    assert Neo4jBoltBridge(fake_falkor_compat_drv).server_info() == ServerInfo(
        product="FalkorDB",
        version=None,
        protocol_version="5.4",
        agent=compat_agent,
    )
    fake_falkor_explicit_drv = SimpleNamespace(
        get_server_info=lambda: SimpleNamespace(
            agent="FalkorDB/4.14.0",
            protocol_version=(5, 4),
            _metadata={"server": "FalkorDB/4.14.0"},
        )
    )
    assert Neo4jBoltBridge(fake_falkor_explicit_drv).server_info() == ServerInfo(
        product="FalkorDB",
        version="4.14.0",
        protocol_version="5.4",
        agent="FalkorDB/4.14.0",
    )
    for other_agent in ("Neo4j/5.26.33", "Neo4j/2026.04.0", "SomeDB/1.0"):
        fake_other_drv = SimpleNamespace(
            get_server_info=lambda agent=other_agent: SimpleNamespace(
                agent=agent,
                protocol_version=(5, 4),
                _metadata={"server": agent, "connection_id": uuid_connection_id},
            )
        )
        other_product = "Neo4j" if other_agent.startswith("Neo4j/") else "SomeDB"
        assert Neo4jBoltBridge(fake_other_drv).server_info() == ServerInfo(
            product=other_product,
            version=other_agent.split("/", 1)[1],
            protocol_version="5.4",
            agent=other_agent,
        )

    # 3. Fake PostgresBridge with add_notice_handler + server_info
    handlers: list[Any] = []

    class FakePgCursor:
        description = None

        def __enter__(self) -> FakePgCursor:
            return self

        def __exit__(self, *args: Any) -> None:
            return None

        def execute(self, *_args: Any, **_kwargs: Any) -> None:
            diag = SimpleNamespace(
                severity="NOTICE",
                sqlstate="00000",
                message_primary="zz_drv399 notice",
                message_detail=None,
                message_hint=None,
                statement_position="3",
            )
            for cb in list(handlers):
                cb(diag)

    fake_pg_conn = SimpleNamespace(
        info=SimpleNamespace(
            dbname="voyager_graph",
            parameter_status=lambda k: "19beta3" if k == "server_version" else None,
        ),
        cursor=lambda: FakePgCursor(),
        add_notice_handler=lambda cb: handlers.append(cb),
        remove_notice_handler=lambda cb: handlers.remove(cb),
    )
    pg_sess = Session(bridge=PostgresBridge(fake_pg_conn), dialect="sql_pgq")
    assert pg_sess.server_info() == ServerInfo(
        product="PostgreSQL",
        version="19beta3",
        protocol_version="3.0",
        agent=None,
    )
    pg_res = pg_sess.execute("DO $$ BEGIN RAISE NOTICE 'zz_drv399 notice'; END $$;")
    assert len(pg_res.summary.notifications) == 1
    assert pg_res.summary.notifications[0] == QueryNotification(
        code="00000",
        title="NOTICE",
        description="zz_drv399 notice",
        severity="NOTICE",
        position=NotificationPosition(offset=2),
    )

    # 4. Fake FalkorDBBridge
    fake_falkor_graph = SimpleNamespace(
        name="zz_g",
        query=lambda *_a, **_kw: SimpleNamespace(
            header=[[1, "x"]],
            result_set=[[1]],
            statistics={"Nodes created": 1, "internal_execution_time": 2.4},
        ),
    )
    fake_falkor_client = SimpleNamespace(
        select_graph=lambda _name: fake_falkor_graph,
        connection=SimpleNamespace(
            info=lambda _section: {"redis_version": "8.10.2"},
            module_list=lambda: [{"name": "graph", "ver": 60004}],
            connection_pool=SimpleNamespace(connection_kwargs={"protocol": 3}),
        ),
    )
    falkor_sess = Session(bridge=FalkorDBBridge(fake_falkor_client, graph_name="zz_g"))
    assert falkor_sess.server_info() == ServerInfo(
        product="FalkorDB",
        version="8.10.2",
        module_version="6.0.4",
        protocol_version="RESP3",
        agent=None,
    )
    falkor_res = falkor_sess.execute("RETURN 1 AS x")
    assert falkor_res.nodes_created == 1
    assert falkor_res.execution_time_ms == 2


@pytest.mark.asyncio
async def test_async_session_server_info_across_bridges() -> None:
    async_mock = AsyncSession(bridge=AsyncMockBridge(), dialect="cypher")
    assert await async_mock.server_info() == ServerInfo(product="Mock")
    await async_mock.close()

    fake_bolt_drv = SimpleNamespace(
        get_server_info=lambda: SimpleNamespace(agent="Neo4j/5.26.33", protocol_version=(5, 8))
    )
    async_bolt = AsyncSession(bridge=AsyncNeo4jBoltBridge(fake_bolt_drv), dialect="cypher")
    assert await async_bolt.server_info() == ServerInfo(
        product="Neo4j", version="5.26.33", protocol_version="5.8", agent="Neo4j/5.26.33"
    )

    fake_pg = SimpleNamespace(
        info=SimpleNamespace(parameter_status=lambda _k: "19beta3"),
    )
    async_pg = AsyncSession(bridge=AsyncPostgresBridge(fake_pg), dialect="sql_pgq")
    assert await async_pg.server_info() == ServerInfo(
        product="PostgreSQL", version="19beta3", protocol_version="3.0"
    )

    fake_falkor_graph = SimpleNamespace(name="zz_g", query=lambda *_a, **_kw: None)
    fake_falkor_client = SimpleNamespace(
        select_graph=lambda _name: fake_falkor_graph,
        connection=SimpleNamespace(
            info=lambda _section: {"redis_version": "8.10.2"},
            module_list=lambda: [{"name": "graph", "ver": 60004}],
            connection_pool=SimpleNamespace(connection_kwargs={"protocol": 3}),
        ),
    )
    async_falkor = AsyncSession(bridge=AsyncFalkorDBBridge(fake_falkor_client, graph_name="zz_g"))
    assert await async_falkor.server_info() == ServerInfo(
        product="FalkorDB",
        version="8.10.2",
        module_version="6.0.4",
        protocol_version="RESP3",
    )


def test_bridge_stream_captures_summary_notifications_and_logs_once(
    caplog: pytest.LogCaptureFixture,
) -> None:
    """Neo4jBoltBridge and PostgresBridge streams populate summary notifications and log once."""
    import logging

    from voyager_ogm.bridges import PostgresBridge
    from voyager_ogm.bridges.base import QuerySummary
    from voyager_ogm.bridges.neo4j import Neo4jBoltBridge

    class _FakeNeo4jResult:
        def __init__(self) -> None:
            self._consumed = False

        def keys(self) -> list[str]:
            return ["n"]

        def __iter__(self) -> Any:
            yield {"n": 1}

        def consume(self) -> Any:
            return SimpleNamespace(
                counters=SimpleNamespace(
                    nodes_created=0,
                    nodes_deleted=0,
                    relationships_created=0,
                    relationships_deleted=0,
                    properties_set=0,
                    labels_added=0,
                    labels_removed=0,
                    indexes_added=0,
                    indexes_removed=0,
                    constraints_added=0,
                    constraints_removed=0,
                ),
                result_available_after=1,
                result_consumed_after=2,
                notifications=[
                    {
                        "code": "Neo.ClientNotification.Statement.UnknownLabelWarning",
                        "title": "Unknown label",
                        "description": "The label 'Missing' does not exist",
                        "severity": "WARNING",
                    }
                ],
                gql_status_objects=None,
            )

    class _FakeNeo4jDriver:
        def session(self, **_kw: Any) -> Any:
            result = _FakeNeo4jResult()
            return SimpleNamespace(
                run=lambda *_a, **_k: result,
                close=lambda: None,
            )

    with caplog.at_level(logging.INFO, logger="voyager_ogm.notifications"):
        with Session(bridge=Neo4jBoltBridge(_FakeNeo4jDriver()), dialect="cypher") as session:
            with session.stream("MATCH (n:Missing) RETURN n", fetch_size=10) as stream:
                rows = [row for batch in stream for row in batch]
            assert rows == [{"n": {"n": 1}}] or len(rows) == 1
            assert isinstance(stream.summary, QuerySummary)
            assert len(stream.summary.notifications) == 1
            assert (
                stream.summary.notifications[0].code
                == "Neo.ClientNotification.Statement.UnknownLabelWarning"
            )
    assert sum("Unknown label" in rec.message for rec in caplog.records) == 1

    caplog.clear()

    class _FakePgCursor:
        def __init__(self, notices_cb: Any) -> None:
            self.description = [("n", 23)]
            self.itersize = 10
            self._notices_cb = notices_cb
            self._done = False

        def execute(self, _stmt: str, _params: Any = None) -> None:
            if callable(self._notices_cb):
                self._notices_cb(
                    SimpleNamespace(
                        sqlstate="00000",
                        severity="NOTICE",
                        message_primary="zz_drv525 stream notice",
                    )
                )

        def fetchmany(self, _n: int) -> list[tuple[int]]:
            if self._done:
                return []
            self._done = True
            return [(1,)]

        def close(self) -> None:
            return None

    class _FakePgConn:
        def __init__(self) -> None:
            self._handlers: list[Any] = []
            self.info = SimpleNamespace(
                transaction_status=SimpleNamespace(name="INTRANS"),
                parameter_status=lambda _k: None,
            )

        def add_notice_handler(self, cb: Any) -> None:
            self._handlers.append(cb)

        def remove_notice_handler(self, cb: Any) -> None:
            if cb in self._handlers:
                self._handlers.remove(cb)

        def cursor(self, **_kw: Any) -> _FakePgCursor:
            return _FakePgCursor(lambda d: [h(d) for h in list(self._handlers)])

        def cancel(self) -> None:
            return None

    with caplog.at_level(logging.INFO, logger="voyager_ogm.notifications"):
        with Session(bridge=PostgresBridge(_FakePgConn()), dialect="sql_pgq") as pg_sess:
            with pg_sess.stream("SELECT 1 AS n", fetch_size=10) as pg_stream:
                assert list(pg_stream) == [[{"n": 1}]]
            assert pg_stream.summary is not None
            assert len(pg_stream.summary.notifications) == 1
            assert pg_stream.summary.notifications[0].description == "zz_drv525 stream notice"
    assert sum("zz_drv525 stream notice" in rec.message for rec in caplog.records) == 1


def test_server_info_repr_and_to_dict_omit_absent_module_version() -> None:
    plain = ServerInfo(
        product="Memgraph",
        version="2.20.0",
        protocol_version="5.4",
        agent="Memgraph/2.20.0",
    )
    assert repr(plain) == (
        'ServerInfo(product="Memgraph", version="2.20.0", protocol_version="5.4", '
        'agent="Memgraph/2.20.0")'
    )
    assert plain.to_dict() == {
        "product": "Memgraph",
        "version": "2.20.0",
        "protocol_version": "5.4",
        "agent": "Memgraph/2.20.0",
    }

    falkor = ServerInfo(
        product="FalkorDB",
        version="8.10.2",
        module_version="6.0.4",
        protocol_version="RESP3",
        agent=None,
    )
    assert 'module_version="6.0.4"' in repr(falkor)
    assert falkor.to_dict() == {
        "product": "FalkorDB",
        "version": "8.10.2",
        "module_version": "6.0.4",
        "protocol_version": "RESP3",
        "agent": None,
    }
