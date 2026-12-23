"""Compile-level tests for the FalkorDB UNION-inside-CALL guard."""

from __future__ import annotations

import datetime
from types import SimpleNamespace

import pytest
from voyager_ogm import (
    Query,
    ServerInfo,
    Session,
    VoyagerError,
    compile_query_from_spec,
    lit,
)
from voyager_ogm.bridges import Neo4jBoltBridge
from voyager_ogm.bridges.falkordb import FalkorDBBridge, _parse_falkordb_module_version


def _call_union(all_: bool = False) -> Query:
    first = Query().return_(v=lit(1))
    second = Query().return_(v=lit(2))
    if all_:
        first.union_all(second)
    else:
        first.union(second)
    return Query().call_subquery(first).return_("v")


def _call_without_union() -> Query:
    return Query().call_subquery(Query().return_(v=lit(1))).return_("v")


def _top_level_union() -> Query:
    first = Query().return_(v=lit(1))
    second = Query().return_(v=lit(2))
    first.union_all(second)
    return first


def _nested_call_union(depth: int) -> Query:
    query = _call_union(all_=True)
    for _ in range(depth):
        query = Query().call_subquery(query).return_("v")
    return query


def test_falkordb_refuses_union_in_call_for_affected_and_unknown_versions() -> None:
    for query in (_call_union(), _call_union(all_=True)):
        for version, expected in [
            ("4.14.0", "4.14.0"),
            ("4.22.5", "4.22.5"),
            ("41600", "41600"),
            ("5.0.0", "5.0.0"),
            ("5.5.0", "5.5.0"),
            ("7.0.0", "7.0.0"),
            ("8.10.2", "8.10.2"),
            ("not-a-version", "not-a-version"),
            (None, "unknown"),
            ("", "unknown"),
        ]:
            with pytest.raises(VoyagerError) as exc_info:
                query.compile("falkordb", engine="falkordb", engine_version=version)
            error = exc_info.value
            assert error.code == "UNSUPPORTED_FEATURE", (version, error)
            message = str(error)
            assert "falkordb" in message and "4.22.6" in message, message
            assert expected in message, message
            assert "verified" in message and "engine_version" in message, message


def test_falkordb_fixed_versions_compile_byte_identically() -> None:
    for dialect in ("cypher", "falkordb", "cypher_25"):
        for query in (_call_union(), _call_union(all_=True), _nested_call_union(4)):
            baseline = query.compile(dialect)
            for version in (
                "4.22.6",
                "4.22.7",
                "4.24.0",
                "4.24.1",
                "v4.22.6",
                "42206",
                "6.0.0",
                "6.0.4",
                "6.2.1",
                "6.4.0",
                "60004",
            ):
                compiled = query.compile(dialect, engine="falkordb", engine_version=version)
                assert compiled.statement == baseline.statement, (dialect, version)
                assert compiled.parameters == baseline.parameters, (dialect, version)


def test_falkordb_nested_call_union_depths_are_refused() -> None:
    for depth in (1, 2, 4, 8, 32):
        with pytest.raises(VoyagerError) as exc_info:
            _nested_call_union(depth).compile(
                "falkordb", engine="falkordb", engine_version="4.14.0"
            )
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_cypher25_call_form_is_refused_on_affected_falkordb() -> None:
    fixed = _call_union().compile("cypher_25", engine="falkordb", engine_version="4.22.6")
    assert "CALL () {" in fixed.statement
    with pytest.raises(VoyagerError) as exc_info:
        _call_union().compile("cypher_25", engine="falkordb", engine_version="4.14.0")
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"


def test_shapes_without_union_in_call_are_unchanged() -> None:
    for dialect in ("cypher", "falkordb", "cypher_25"):
        for query in (_call_without_union(), _top_level_union()):
            baseline = query.compile(dialect)
            for version in (None, "4.14.0", "bad"):
                compiled = query.compile(dialect, engine="falkordb", engine_version=version)
                assert compiled.statement == baseline.statement
                assert compiled.parameters == baseline.parameters


def test_other_engines_keep_union_in_call_byte_identical() -> None:
    baseline = _call_union().compile("cypher")
    for engine in (
        "neo4j_community",
        "neo4j_enterprise",
        "memgraph",
        "age",
        "postgres19",
        "duckpgq",
    ):
        for version in (None, "4.14.0", "4.22.6"):
            compiled = _call_union().compile("cypher", engine=engine, engine_version=version)
            assert compiled.statement == baseline.statement, (engine, version)
            assert compiled.parameters == baseline.parameters, (engine, version)


def test_engine_guard_refuses_reports_the_falkordb_gate() -> None:
    query = _call_union()
    assert query._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
        engine_version="4.14.0",
    )
    assert query._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
    )
    assert query._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
        engine_version="7.0.0",
    )
    assert not query._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
        engine_version="4.22.6",
    )
    assert not query._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
        engine_version="6.0.4",
    )
    assert not _call_without_union()._native.engine_guard_refuses(
        dialect="falkordb",
        engine="falkordb",
    )


class _FakeSyncDriverTransaction:
    def __init__(self, driver: _FakeSyncDriver) -> None:
        self._driver = driver
        self.is_active = True
        self.state = "ACTIVE"

    def run(self, statement: str, parameters: object) -> list[dict[str, object]]:
        self._driver.run_calls.append((statement, parameters))
        return [{"v": "ok"}]

    def commit(self) -> None:
        self.is_active = False

    def rollback(self) -> None:
        self.is_active = False


class _FakeSyncSessionContext:
    def __init__(self, driver: _FakeSyncDriver) -> None:
        self._driver = driver

    def __enter__(self) -> _FakeSyncSessionContext:
        return self

    def __exit__(self, *_args: object) -> bool:
        return False

    def run(self, statement: str, parameters: object) -> list[dict[str, object]]:
        self._driver.run_calls.append((statement, parameters))
        return [{"v": "ok"}]

    def begin_transaction(self, **_kwargs: object) -> _FakeSyncDriverTransaction:
        return _FakeSyncDriverTransaction(self._driver)

    def close(self) -> None:
        return None


class _FakeSyncDriver:
    def __init__(self, agent: str) -> None:
        self.agent = agent
        self.run_calls: list[tuple[str, object]] = []
        self.server_info_calls = 0

    def get_server_info(self) -> SimpleNamespace:
        self.server_info_calls += 1
        return SimpleNamespace(
            agent=self.agent,
            protocol_version=(5, 4),
            _metadata={"server": self.agent},
        )

    def session(self, **_kwargs: object) -> _FakeSyncSessionContext:
        return _FakeSyncSessionContext(self)

    def close(self) -> None:
        return None


def test_session_auto_detects_affected_falkordb_and_refuses_before_running() -> None:
    driver = _FakeSyncDriver("FalkorDB/4.14.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="falkordb")
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        error = exc_info.value
        assert error.code == "UNSUPPORTED_FEATURE"
        assert "falkordb" in str(error) and "4.22.6" in str(error)
        assert driver.run_calls == []
        assert session.execute(_call_without_union()).all() == [{"v": "ok"}]
        assert len(driver.run_calls) == 1
    finally:
        session.close()


def test_session_unknown_falkordb_version_fails_closed_before_running() -> None:
    driver = _FakeSyncDriver("FalkorDB/4.14.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="falkordb")
    try:
        session._remember_server_info(
            ServerInfo(product="FalkorDB", version="8.10.2", module_version=None)
        )
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        error = exc_info.value
        assert error.code == "UNSUPPORTED_FEATURE"
        assert "unknown" in str(error)
        assert driver.run_calls == []
    finally:
        session.close()


def test_session_redis_product_without_module_version_fails_closed() -> None:
    driver = _FakeSyncDriver("FalkorDB/4.14.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="falkordb")
    try:
        session._uri_scheme = "redis"
        session._remember_server_info(
            ServerInfo(product="Redis", version="8.10.2", module_version=None)
        )
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(_call_union())
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert driver.run_calls == []
    finally:
        session.close()


def test_session_detected_fixed_falkordb_version_allows_the_shape() -> None:
    bridge = _falkor_bridge(lambda: [{"name": "graph", "ver": 42400}])
    session = Session(bridge=bridge, dialect="falkordb")
    try:
        info = session.server_info()
        assert info.version == "8.10.2"
        assert info.module_version == "4.24.0"
        assert session._server_version == "8.10.2"
        assert session._server_module_version == "4.24.0"
        compiled = session._compile_query_for_engine(
            _call_union(),
            "falkordb",
            optimize=True,
            optimization_level="standard",
            dry_run=False,
        )
        assert "UNION" in compiled.statement
    finally:
        session.close()


def test_memgraph_temporal_guard_still_works_with_falkordb_detection() -> None:
    driver = _FakeSyncDriver("Memgraph/2.20.0")
    session = Session(bridge=Neo4jBoltBridge(driver), dialect="cypher")
    try:
        with pytest.raises(VoyagerError) as exc_info:
            session.execute(Query().return_(v=datetime.time(12, 30, tzinfo=datetime.UTC)))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"
        assert "zoned time" in str(exc_info.value)
        assert driver.run_calls == []
    finally:
        session.close()


def test_falkordb_module_version_parses_packed_integer() -> None:
    for raw, expected in (
        (60004, "6.0.4"),
        (41400, "4.14.0"),
        (42206, "4.22.6"),
        (40000, "4.0.0"),
        ("60004", "6.0.4"),
        (b"41400", "4.14.0"),
    ):
        assert _parse_falkordb_module_version(raw) == expected, raw
    for garbage in ("garbage", "", "4.14.0", "1234", "-60004", "60004x", True, None, 3.5):
        assert _parse_falkordb_module_version(garbage) is None, garbage


def _falkor_bridge(
    module_list: object,
    info: object = None,
) -> FalkorDBBridge:
    connection = SimpleNamespace(
        info=lambda _section: {"redis_version": "8.10.2"} if info is None else info,
        module_list=module_list,
        connection_pool=SimpleNamespace(connection_kwargs={"protocol": 3}),
    )
    graph = SimpleNamespace(name="zz_g")
    client = SimpleNamespace(
        select_graph=lambda _name: graph,
        connection=connection,
    )
    return FalkorDBBridge(client, graph_name="zz_g")


def test_falkordb_bridge_reads_module_version_without_caching_and_keeps_redis_version() -> None:
    calls = 0

    def module_list() -> list[dict[str, object]]:
        nonlocal calls
        calls += 1
        return [
            {"name": "vectorset", "ver": 1},
            {"name": "graph", "ver": 60004},
        ]

    bridge = _falkor_bridge(module_list)
    first = bridge.server_info()
    second = bridge.server_info()
    assert first == ServerInfo(
        product="FalkorDB",
        version="8.10.2",
        module_version="6.0.4",
        protocol_version="RESP3",
        agent=None,
    )
    assert second.module_version == "6.0.4"
    assert calls == 2


def test_falkordb_bridge_accepts_flat_resp2_module_list() -> None:
    bridge = _falkor_bridge(lambda: [["name", "graph", "ver", 42206]])
    info = bridge.server_info()
    assert info.version == "8.10.2"
    assert info.module_version == "4.22.6"


def test_falkordb_bridge_module_list_unavailable_fails_closed() -> None:
    def module_list() -> list[object]:
        raise RuntimeError("NOPERM this user has no permissions to run the 'module_list' command")

    info = _falkor_bridge(module_list).server_info()
    assert info.product == "FalkorDB"
    assert info.version == "8.10.2"
    assert info.module_version is None

    garbage = _falkor_bridge(lambda: [{"name": "graph", "ver": "garbage"}]).server_info()
    assert garbage.version == "8.10.2"
    assert garbage.module_version is None


def test_falkordb_bridge_retries_module_lookup_after_failure() -> None:
    calls = 0

    def module_list() -> list[dict[str, object]]:
        nonlocal calls
        calls += 1
        if calls == 1:
            raise RuntimeError("temporary module_list failure")
        return [{"name": "graph", "ver": 60004}]

    bridge = _falkor_bridge(module_list)
    assert bridge.server_info().module_version is None
    recovered = bridge.server_info()
    assert recovered.version == "8.10.2"
    assert recovered.module_version == "6.0.4"
    assert calls == 2
    assert bridge.server_info().module_version == "6.0.4"
    assert calls == 3


def test_falkordb_bridge_revalidates_module_version_on_same_target_reconnect() -> None:
    versions = iter((60004, 41400))

    def module_list() -> list[dict[str, object]]:
        return [{"name": "graph", "ver": next(versions)}]

    bridge = _falkor_bridge(module_list)
    assert bridge.server_info().module_version == "6.0.4"
    bridge.client.connection = SimpleNamespace(
        info=lambda _section: {"redis_version": "8.10.2"},
        module_list=module_list,
        connection_pool=SimpleNamespace(connection_kwargs={"protocol": 3}),
    )
    assert bridge.server_info().module_version == "4.14.0"


def test_falkordb_bridge_server_info_to_dict_exposes_module_version() -> None:
    bridge = _falkor_bridge(lambda: [{"name": "graph", "ver": 60004}])
    payload = bridge.server_info().to_dict()
    assert payload["version"] == "8.10.2"
    assert payload["module_version"] == "6.0.4"
    assert "redis_version" not in payload


def test_compile_query_from_spec_engine_options_guard_union_in_call() -> None:
    spec = _call_union().to_spec_dict()
    baseline = compile_query_from_spec(spec, "falkordb")
    assert "UNION" in baseline["statement"]
    for version in (
        None,
        "",
        "4.14.0",
        "4.22.5",
        "5.0.0",
        "7.0.0",
        "8.10.2",
        "not-a-version",
    ):
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(
                spec,
                "falkordb",
                engine="falkordb",
                engine_version=version,
            )
        assert exc_info.value.code == "UNSUPPORTED_FEATURE", (version, exc_info.value)
        message = str(exc_info.value)
        assert "4.22.6" in message and "verified" in message, message
    for version in ("4.22.6", "4.24.0", "6.0.0", "6.0.4", "60004"):
        compiled = compile_query_from_spec(
            spec,
            "falkordb",
            engine="falkordb",
            engine_version=version,
        )
        assert compiled["statement"] == baseline["statement"]
        assert compiled["parameters"] == baseline["parameters"]
    for engine in (
        "neo4j_community",
        "neo4j_enterprise",
        "memgraph",
        "age",
        "postgres19",
        "duckpgq",
    ):
        compiled = compile_query_from_spec(
            spec,
            "cypher",
            engine=engine,
            engine_version="4.14.0",
        )
        assert "UNION" in compiled["statement"]
