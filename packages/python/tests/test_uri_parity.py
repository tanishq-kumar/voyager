"""Unit tests for shared Rust URI parsing, bridge parity, SessionContext, and classifier read-only checks."""

from __future__ import annotations

import ssl
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import MagicMock

import pytest
from voyager_ogm import (
    AsyncSession,
    Field,
    Mapped,
    MigrationRunner,
    Node,
    ReadOnlyViolation,
    Session,
    VoyagerError,
    VoyagerInputValueError,
    drift_report,
    introspect_schema,
    node,
    validate_migrations,
)
from voyager_ogm._context import SessionContext
from voyager_ogm._voyager_rs import ParsedUri
from voyager_ogm.bridges import _resolve_bridge_dialect, create_bridge
from voyager_ogm.bridges.falkordb import AsyncFalkorDBBridge, FalkorDBBridge
from voyager_ogm.bridges.mock import MockBridge
from voyager_ogm.bridges.relate import RelateBridge
from voyager_ogm.schema import SchemaManager


@node("UriParityItem")
class UriParityItem(Node):
    code: Mapped[str] = Field(unique=True)
    tag: Mapped[str] = Field(index=True)


@node("UriParityPgqNode")
class UriParityPgqNode(Node):
    id: Mapped[int] = Field(primary_key=True)
    code: Mapped[str] = Field()


# ---------------------------------------------------------------------------
# 1. Shared Valid & Invalid URI Corpus: ParsedUri vs Python create_bridge
# ---------------------------------------------------------------------------

VALID_URI_PARITY_CASES: list[dict[str, object]] = [
    {
        "uri": "bolt://neo4j:secret@127.0.0.1:7687/neo4j",
        "protocol": "bolt",
        "scheme": "bolt",
        "host": "127.0.0.1",
        "port": 7687,
        "tls": "disabled",
        "database": "neo4j",
        "graph_name": None,
        "bolt_uri": "bolt://127.0.0.1:7687/neo4j",
        "auth": ("neo4j", "secret"),
    },
    {
        "uri": "voyager+bridge:bolt+s://user%3Aa:p%40ss%231@db.example.com/analytics",
        "protocol": "bolt",
        "scheme": "bolt+s",
        "host": "db.example.com",
        "port": 7687,
        "tls": "required",
        "database": "analytics",
        "graph_name": None,
        "bolt_uri": "bolt+s://db.example.com:7687/analytics",
        "auth": ("user:a", "p@ss#1"),
    },
    {
        "uri": "vn:neo4j+ssc://[::1]:7691?connect_timeout=7.5&database=team_db",
        "protocol": "bolt",
        "scheme": "neo4j+ssc",
        "host": "[::1]",
        "port": 7691,
        "tls": "self_signed",
        "database": "team_db",
        "graph_name": None,
        "bolt_uri": "neo4j+ssc://[::1]:7691/team_db",
        "auth": None,
        "timeout": 7.5,
    },
    {
        "uri": "memgraph://127.0.0.1:7688",
        "protocol": "bolt",
        "scheme": "memgraph",
        "host": "127.0.0.1",
        "port": 7688,
        "tls": "disabled",
        "database": None,
        "graph_name": None,
        "bolt_uri": "bolt://127.0.0.1:7688",
        "bolt_engine": "memgraph",
    },
    {
        "uri": "memgraph+s://mg.internal",
        "protocol": "bolt",
        "scheme": "memgraph+s",
        "host": "mg.internal",
        "port": 7687,
        "tls": "required",
        "database": None,
        "graph_name": None,
        "bolt_uri": "bolt+s://mg.internal:7687",
        "bolt_engine": "memgraph",
    },
    {
        "uri": "memgraph+ssc://127.0.0.1:7688?tls=insecure",
        "protocol": "bolt",
        "scheme": "memgraph+ssc",
        "host": "127.0.0.1",
        "port": 7688,
        "tls": "self_signed",
        "database": None,
        "graph_name": None,
        "bolt_uri": "bolt+ssc://127.0.0.1:7688",
        "bolt_engine": "memgraph",
    },
    {
        "uri": "bolt://127.0.0.1:7687?tls=true",
        "protocol": "bolt",
        "scheme": "bolt",
        "host": "127.0.0.1",
        "port": 7687,
        "tls": "required",
        "database": None,
        "graph_name": None,
        "bolt_uri": "bolt+s://127.0.0.1:7687",
    },
    {
        "uri": "postgresql://postgres:p%40ss@[::1]:5456/voyager_graph?graph=pgq_net",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "[::1]",
        "port": 5456,
        "tls": "disabled",
        "database": "voyager_graph",
        "graph_name": "pgq_net",
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql://postgres:p%40ss@[::1]:5456/voyager_graph",
    },
    {
        "uri": "postgres+s://pguser:pw@127.0.0.1/app_db?connect_timeout=4",
        "protocol": "postgres",
        "scheme": "postgres+s",
        "host": "127.0.0.1",
        "port": 5432,
        "tls": "required",
        "database": "app_db",
        "graph_name": None,
        "sslmode": "verify-full",
        "uses_age": False,
        "pg_uri": "postgresql://pguser:pw@127.0.0.1/app_db?sslmode=verify-full&connect_timeout=4",
    },
    {
        "uri": "postgresql+ssc://pguser:pw@127.0.0.1:5456/app_db",
        "protocol": "postgres",
        "scheme": "postgresql+ssc",
        "host": "127.0.0.1",
        "port": 5456,
        "tls": "self_signed",
        "database": "app_db",
        "graph_name": None,
        "sslmode": "require",
        "uses_age": False,
        "pg_uri": "postgresql://pguser:pw@127.0.0.1:5456/app_db?sslmode=require",
    },
    {
        "uri": "age://postgres:pw@127.0.0.1:5455/voyager_graph?graph_name=age_space",
        "protocol": "postgres",
        "scheme": "age",
        "host": "127.0.0.1",
        "port": 5455,
        "tls": "disabled",
        "database": "voyager_graph",
        "graph_name": "age_space",
        "sslmode": "disable",
        "uses_age": True,
        "pg_uri": "postgresql://postgres:pw@127.0.0.1:5455/voyager_graph",
    },
    {
        "uri": "voyager:postgresql://postgres:pw@127.0.0.1:5455/voyager_graph?dialect=age&graph=age_g1",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "127.0.0.1",
        "port": 5455,
        "tls": "disabled",
        "database": "voyager_graph",
        "graph_name": "age_g1",
        "sslmode": "disable",
        "uses_age": True,
        "pg_uri": "postgresql://postgres:pw@127.0.0.1:5455/voyager_graph",
    },
    {
        "uri": "age+s://postgres:pw@127.0.0.1:5455/voyager_graph?sslnegotiation=direct",
        "protocol": "postgres",
        "scheme": "age+s",
        "host": "127.0.0.1",
        "port": 5455,
        "tls": "required",
        "database": "voyager_graph",
        "graph_name": None,
        "sslmode": "verify-full",
        "sslnegotiation": "direct",
        "uses_age": True,
        "pg_uri": "postgresql://postgres:pw@127.0.0.1:5455/voyager_graph?sslmode=verify-full&sslnegotiation=direct",
    },
    {
        "uri": "falkor://127.0.0.1:6379?graph=team%20graph&connect_timeout=3",
        "protocol": "redis",
        "scheme": "falkor",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "team graph",
        "graph_name": "team graph",
        "logical_database": None,
        "redis_url": "redis://127.0.0.1:6379?socket_connect_timeout=3",
    },
    {
        "uri": "falkordbs://:s3cr%40t@[::1]/social_net",
        "protocol": "redis",
        "scheme": "falkordbs",
        "host": "[::1]",
        "port": 6379,
        "tls": "required",
        "database": "social_net",
        "graph_name": "social_net",
        "logical_database": None,
        "redis_url": "rediss://:s3cr%40t@[::1]:6379?ssl_cert_reqs=required",
    },
    {
        "uri": "redis://127.0.0.1?tls=insecure&graph=dev_g",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "self_signed",
        "database": "dev_g",
        "graph_name": "dev_g",
        "logical_database": None,
        "redis_url": "rediss://127.0.0.1:6379?ssl_cert_reqs=none",
    },
    {
        "uri": "redis://127.0.0.1:6379/0?graph=g",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "g",
        "graph_name": "g",
        "logical_database": 0,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/3?graph=g",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "g",
        "graph_name": "g",
        "logical_database": 3,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/3",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "3",
        "graph_name": "3",
        "logical_database": 3,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/0",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "0",
        "graph_name": "0",
        "logical_database": 0,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/3?db=5",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "3",
        "graph_name": "3",
        "logical_database": 5,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/g1?db=2",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "g1",
        "graph_name": "g1",
        "logical_database": 2,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379?db=2",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": None,
        "graph_name": None,
        "logical_database": 2,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "redis://127.0.0.1:6379/3?database=g2",
        "protocol": "redis",
        "scheme": "redis",
        "host": "127.0.0.1",
        "port": 6379,
        "tls": "disabled",
        "database": "g2",
        "graph_name": "g2",
        "logical_database": 3,
        "redis_url": "redis://127.0.0.1:6379",
    },
    {
        "uri": "postgresql://h/db?database=d2",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "h",
        "port": 5432,
        "tls": "disabled",
        "database": "d2",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql://h/d2",
    },
    {
        "uri": "postgresql://h/db?DIALECT=age",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "h",
        "port": 5432,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": True,
        "pg_uri": "postgresql://h/db",
    },
    {
        "uri": "postgresql://h/db?dialect=sql_pgq",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "h",
        "port": 5432,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql://h/db",
    },
    {
        "uri": "postgresql://h/db?DATABASE=d2&DIALECT=age&Age=1&GRAPH=age_g",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "h",
        "port": 5432,
        "tls": "disabled",
        "database": "d2",
        "graph_name": "age_g",
        "sslmode": "disable",
        "uses_age": True,
        "pg_uri": "postgresql://h/d2",
    },
    {
        "uri": "postgresql:///db",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "localhost",
        "port": 5432,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql:///db",
    },
    {
        "uri": "postgresql:///db?host=/var/run/postgresql",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "localhost",
        "port": 5432,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql:///db?host=%2Fvar%2Frun%2Fpostgresql",
    },
    {
        "uri": "postgresql://u@/db?host=/var/run/postgresql",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "localhost",
        "port": 5432,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql://u@/db?host=%2Fvar%2Frun%2Fpostgresql",
    },
    {
        "uri": "postgresql://:5456/db?host=/var/run/postgresql",
        "protocol": "postgres",
        "scheme": "postgresql",
        "host": "localhost",
        "port": 5456,
        "tls": "disabled",
        "database": "db",
        "graph_name": None,
        "sslmode": "disable",
        "uses_age": False,
        "pg_uri": "postgresql:///db?host=%2Fvar%2Frun%2Fpostgresql&port=5456",
    },
    {
        "uri": "duckdb://:memory:?graph=duck_g",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": None,
        "graph_name": "duck_g",
    },
    {
        "uri": "duckdb",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": None,
        "graph_name": None,
    },
    {
        "uri": "duckdb:///abs/my%20db.duckdb",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/my db.duckdb",
        "graph_name": None,
        "mock_embedded_path": "/abs/my db.duckdb",
    },
    {
        "uri": "duckdb:///abs/a+b%2B.duckdb",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/a+b+.duckdb",
        "graph_name": None,
        "mock_embedded_path": "/abs/a+b+.duckdb",
    },
    {
        "uri": "duckdb:///abs/100%.db",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/100%.db",
        "graph_name": None,
        "mock_embedded_path": "/abs/100%.db",
    },
    {
        "uri": "duckdb:///abs/a%23b.duckdb",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/a#b.duckdb",
        "graph_name": None,
        "mock_embedded_path": "/abs/a#b.duckdb",
    },
    {
        "uri": "duckdb://rel/a.db",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "rel/a.db",
        "graph_name": None,
        "mock_embedded_path": "rel/a.db",
    },
    {
        "uri": "DuckDB://a.db",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "a.db",
        "graph_name": None,
        "mock_embedded_path": "a.db",
    },
    {
        "uri": "duckdb://C:\\x\\a.db",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "C:\\x\\a.db",
        "graph_name": None,
        "mock_embedded_path": "C:\\x\\a.db",
    },
    {
        "uri": "duckdb://a.db?access_mode=read_only",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "a.db",
        "graph_name": None,
        "mock_embedded_path": "a.db",
        "duck_read_only": True,
    },
    {
        "uri": "duckdb://a.db?read_only=true",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "a.db",
        "graph_name": None,
        "mock_embedded_path": "a.db",
        "duck_read_only": True,
    },
    {
        "uri": "duckdb://a.db?access_mode=read_write",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "a.db",
        "graph_name": None,
        "mock_embedded_path": "a.db",
        "duck_read_only": False,
    },
    {
        "uri": "duckdb://a.db?read_only=false",
        "protocol": "duckdb",
        "scheme": "duckdb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "a.db",
        "graph_name": None,
        "mock_embedded_path": "a.db",
        "duck_read_only": False,
    },
    {
        "uri": "relate://:memory:?graph=rel_g",
        "protocol": "relate",
        "scheme": "relate",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": None,
        "graph_name": "rel_g",
    },
    {
        "uri": "relate:///abs/my%20db",
        "protocol": "relate",
        "scheme": "relate",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/my db",
        "graph_name": None,
        "mock_embedded_path": "/abs/my db",
    },
    {
        "uri": "relate:///abs/a?b",
        "protocol": "relate",
        "scheme": "relate",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/a",
        "graph_name": None,
        "mock_embedded_path": "/abs/a",
    },
    {
        "uri": "relate:///abs/100%.db",
        "protocol": "relate",
        "scheme": "relate",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/100%.db",
        "graph_name": None,
        "mock_embedded_path": "/abs/100%.db",
    },
    {
        "uri": "relate:///abs/a%23b",
        "protocol": "relate",
        "scheme": "relate",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/a#b",
        "graph_name": None,
        "mock_embedded_path": "/abs/a#b",
    },
    {
        "uri": "relatedb:///abs/my%20db",
        "protocol": "relate",
        "scheme": "relatedb",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": "/abs/my db",
        "graph_name": None,
        "mock_embedded_path": "/abs/my db",
    },
    {
        "uri": "mock://ignored_host?graph=mock_g",
        "protocol": "mock",
        "scheme": "mock",
        "host": "ignored_host",
        "port": None,
        "tls": "disabled",
        "database": None,
        "graph_name": "mock_g",
    },
    {
        "uri": "MOCK://",
        "protocol": "mock",
        "scheme": "mock",
        "host": "localhost",
        "port": None,
        "tls": "disabled",
        "database": None,
        "graph_name": None,
    },
]

INVALID_URI_PARITY_CASES: list[str] = [
    "",
    "   ",
    "localhost:7687",
    "mysql://user:pw@localhost:3306/db",
    "bolt://user:secret@[::1",
    "bolt://user:secret@127.0.0.1:notaport",
    "bolt://user:secret@127.0.0.1:70000",
    "bolt://user:p@ssword@127.0.0.1:7687",
    "bolt://user:pa#ss@127.0.0.1:7687",
    "bolt://user:pa?ss@127.0.0.1:7687",
    "bolt://user:pa/ss@127.0.0.1:7687",
    "bolt://user:%FF@127.0.0.1:7687",
    "bolt+s://127.0.0.1:7687?tls=false",
    "neo4j+s://127.0.0.1:7687?tls=insecure",
    "rediss://127.0.0.1:6379?ssl=false",
    "valkeys://cache.internal:6380?tls=insecure&graph=vg",
    "redis://127.0.0.1:6379?db=abc",
    "redis://127.0.0.1:6379?db=-1",
    "redis://127.0.0.1:6379?db=",
    "redis://127.0.0.1:6379?db=+2",
    "redis://127.0.0.1:6379?db=4294967296",
    "postgresql+s://pg@127.0.0.1/db?sslmode=disable",
    "postgresql+s://pg@127.0.0.1/db?sslmode=require",
    "postgresql://pg@127.0.0.1/db?sslrootcert=system&sslmode=require",
    "postgresql://pg@127.0.0.1/db?sslmode=bogus",
    "postgresql://pg@127.0.0.1/db?ssl=true&ssl=false",
    "postgresql://h1:1,h2:2/db",
    "postgresql://h1,h2/db",
    "postgresql://u:pw@h1,h2/db",
    "age://h1:5455,h2:5455/db",
    "duckdb:///abs/a#b.duckdb",
    "relate:///abs/a#b",
    "relatedb:///abs/a#b",
    "duckdb:///abs/%FF.db",
    "relate:///abs/%FF.db",
    "duckdb://:memory:?tls=true",
    "duckdb://:memory:?tls_server_name=x",
    "duckdb://:memory:?tls_ca_file=/a.pem",
    "relate://:memory:?ssl=true",
    "relate://:memory:?tls_server_name=x",
    "mock://?tls=true",
    "mock://?tls_server_name=x",
    "mock://?sslnegotiation=direct",
]


@pytest.mark.parametrize("case", VALID_URI_PARITY_CASES, ids=lambda c: str(c["uri"]))
def test_valid_uri_parity_between_parsed_uri_and_bridges(
    case: dict[str, object], monkeypatch: pytest.MonkeyPatch
) -> None:
    """Every valid URI resolves identically in Rust ParsedUri and Python create_bridge."""
    raw = str(case["uri"])
    parsed = ParsedUri.parse(raw)

    assert parsed.protocol == case["protocol"]
    assert parsed.scheme == case["scheme"]
    assert parsed.host == case["host"]
    assert parsed.port == case["port"]
    assert parsed.tls == case["tls"]
    assert parsed.database == case["database"]
    assert parsed.graph_name == case["graph_name"]
    if "logical_database" in case:
        assert parsed.logical_database == case["logical_database"]
    if "sslmode" in case:
        assert parsed.sslmode == case["sslmode"]
    if "sslnegotiation" in case:
        assert parsed.sslnegotiation == case["sslnegotiation"]
    if "uses_age" in case:
        assert parsed.uses_age() is case["uses_age"]

    if parsed.protocol == "bolt":
        import neo4j

        mock_drv_fn = MagicMock(return_value=SimpleNamespace(close=lambda: None))
        monkeypatch.setattr(neo4j.GraphDatabase, "driver", mock_drv_fn)
        bridge = create_bridge(raw)
        args, kwargs = mock_drv_fn.call_args
        assert args[0] == case["bolt_uri"]
        if "auth" in case:
            assert kwargs.get("auth") == case["auth"]
        if "timeout" in case:
            assert kwargs.get("connection_timeout") == case["timeout"]
        if "bolt_engine" in case:
            assert bridge.engine == case["bolt_engine"]
        assert bridge.database == case["database"]
    elif parsed.protocol == "postgres":
        psycopg = pytest.importorskip("psycopg")

        class FakePgConn:
            __module__ = "psycopg.connection"

            def cursor(self) -> MagicMock:
                cur = MagicMock()
                cur.__enter__ = lambda s: cur
                cur.__exit__ = lambda s, *a: False
                cur.fetchone.return_value = (1,)
                return cur

            def close(self) -> None:
                pass

        mock_connect = MagicMock(return_value=FakePgConn())
        monkeypatch.setattr(psycopg, "connect", mock_connect)
        bridge = create_bridge(raw)
        args, kwargs = mock_connect.call_args
        assert args[0] == case["pg_uri"]
        expected_dialect = "age" if case["uses_age"] else "sql_pgq"
        assert bridge.dialect == expected_dialect
        assert bridge.graph_name == case["graph_name"]
        if "sslnegotiation" in case:
            assert kwargs.get("sslnegotiation") == case["sslnegotiation"]
    elif parsed.protocol == "redis":
        falkordb = pytest.importorskip("falkordb")
        mock_from_url = MagicMock(return_value=MagicMock())
        monkeypatch.setattr(falkordb.FalkorDB, "from_url", mock_from_url)
        bridge = create_bridge(raw)
        args, kwargs = mock_from_url.call_args
        assert args[0] == case["redis_url"]
        assert kwargs.get("db") == case.get("logical_database")
        assert bridge.graph_name == (case["graph_name"] or "voyager_graph")
    elif parsed.protocol == "duckdb":
        duckdb = pytest.importorskip("duckdb")
        if "mock_embedded_path" in case:
            mock_connect = MagicMock(return_value=MagicMock())
            monkeypatch.setattr(duckdb, "connect", mock_connect)
            bridge = create_bridge(raw)
            assert mock_connect.call_args[0][0] == case["mock_embedded_path"]
            expected_ro = bool(case.get("duck_read_only", False))
            if expected_ro:
                assert mock_connect.call_args.kwargs.get("read_only") is True
            else:
                assert not mock_connect.call_args.kwargs.get("read_only")
            assert bridge.read_only is expected_ro
        else:
            bridge = create_bridge(raw)
            bridge.close()
        assert bridge.graph_name == case["graph_name"]
    elif parsed.protocol == "relate":
        relate = pytest.importorskip("relate")
        if "mock_embedded_path" in case:
            mock_connect = MagicMock(return_value=MagicMock())
            monkeypatch.setattr(relate, "connect", mock_connect)
            bridge = create_bridge(raw)
            assert isinstance(bridge, RelateBridge)
            assert mock_connect.call_args[0][0] == case["mock_embedded_path"]
        else:
            bridge = create_bridge(raw)
            assert isinstance(bridge, RelateBridge)
            bridge.close()
    elif parsed.protocol == "mock":
        bridge = create_bridge(raw)
        assert isinstance(bridge, MockBridge)
        assert bridge.graph_name == case["graph_name"]


@pytest.mark.parametrize("raw", INVALID_URI_PARITY_CASES)
def test_invalid_uri_parity_between_parsed_uri_and_bridges(raw: str) -> None:
    """Every invalid URI is rejected by both ParsedUri.parse and create_bridge without leaking secrets."""
    with pytest.raises(VoyagerError) as native_exc:
        ParsedUri.parse(raw)
    assert isinstance(native_exc.value, ValueError)

    with pytest.raises(VoyagerError) as bridge_exc:
        create_bridge(raw)
    assert isinstance(bridge_exc.value, ValueError)
    for secret_marker in ("secret", "p@ss", "pa#ss", "pa?ss", "pa/ss"):
        if secret_marker in raw:
            assert secret_marker not in str(native_exc.value)
            assert secret_marker not in str(bridge_exc.value)


def test_bolt_custom_tls_certs_configure_ssl_context(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Bolt URI with ?tls=true and ?tls_ca_file= passes SSLContext on plain bolt:// scheme."""
    import neo4j

    ca_file = tmp_path / "ca.pem"
    ca_file.write_text("placeholder", encoding="utf-8")

    monkeypatch.setattr(
        ssl,
        "create_default_context",
        lambda cafile=None: SimpleNamespace(
            cafile=cafile,
            check_hostname=True,
            verify_mode=ssl.CERT_REQUIRED,
        ),
    )
    mock_drv_fn = MagicMock(return_value=SimpleNamespace(close=lambda: None))
    monkeypatch.setattr(neo4j.GraphDatabase, "driver", mock_drv_fn)

    create_bridge(f"bolt://127.0.0.1:7687?tls=true&tls_ca_file={ca_file}")
    args, kwargs = mock_drv_fn.call_args
    assert args[0] == "bolt://127.0.0.1:7687"
    assert kwargs["ssl_context"].cafile == str(ca_file)


def test_postgres_uses_age_query_selector_precedence() -> None:
    """postgresql://...?age and ?dialect=age default dialect to 'age' and reject conflicting dialects."""
    assert _resolve_bridge_dialect(
        "postgresql://postgres@127.0.0.1:5455/voyager_graph?age", None
    ) == (
        "age",
        True,
    )
    assert _resolve_bridge_dialect(
        "postgresql://postgres@127.0.0.1:5455/voyager_graph?dialect=age", None
    ) == ("age", True)
    with pytest.raises(VoyagerInputValueError, match="conflicts"):
        _resolve_bridge_dialect("postgresql://postgres@127.0.0.1:5455/voyager_graph?age", "sql_pgq")


def test_parsed_uri_equality_and_redacted_repr() -> None:
    """ParsedUri supports structural equality and never prints passwords in str/repr."""
    u1 = ParsedUri.parse("bolt://alice:top_secret@127.0.0.1:7687/neo4j")
    u2 = ParsedUri("bolt://alice:top_secret@127.0.0.1:7687/neo4j")
    u3 = ParsedUri("bolt://bob:top_secret@127.0.0.1:7687/neo4j")
    assert u1 == u2
    assert u1 != u3
    assert "top_secret" not in repr(u1)
    assert "top_secret" not in str(u1)


# ---------------------------------------------------------------------------
# 2. SessionContext propagation across Session, MigrationRunner, Introspection, SchemaManager
# ---------------------------------------------------------------------------


def test_session_and_async_session_expose_frozen_context(monkeypatch: pytest.MonkeyPatch) -> None:
    """Session and AsyncSession expose the same immutable SessionContext."""
    import neo4j

    monkeypatch.setattr(
        neo4j.GraphDatabase,
        "driver",
        lambda *a, **kw: SimpleNamespace(
            close=lambda: None, execute_query=lambda *a, **kw: ([], None, [])
        ),
    )
    monkeypatch.setattr(
        neo4j.AsyncGraphDatabase,
        "driver",
        lambda *a, **kw: SimpleNamespace(close=lambda: None),
    )

    uri = "bolt://neo4j:pw@127.0.0.1:7687/custom_db"
    sess = Session(
        uri,
        backend="bridge",
        dialect="neo4j",
        graph_name="g_sync",
        read_only=True,
        protected=True,
    )
    try:
        ctx = sess.context
        assert isinstance(ctx, SessionContext)
        assert ctx.dialect == "neo4j"
        assert ctx.database == "custom_db"
        assert ctx.graph_name == "g_sync"
        assert ctx.read_only is True
        assert ctx.protected is True
        assert ctx.uri == uri
        assert "pw@" not in repr(ctx)
        assert "***" in repr(ctx)
        with pytest.raises(AttributeError):
            ctx.read_only = False  # type: ignore[misc]
    finally:
        sess.close()

    asess = AsyncSession(
        uri,
        backend="bridge",
        dialect="neo4j",
        graph_name="g_async",
        read_only=True,
        protected=True,
    )
    assert asess.context.dialect == "neo4j"
    assert asess.context.database == "custom_db"
    assert asess.context.graph_name == "g_async"
    assert asess.context.read_only is True
    assert asess.context.protected is True
    assert asess.context.uri == uri


def test_migration_runner_reads_context_and_refuses_loosening(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """MigrationRunner consumes SessionContext and never loosens read_only or protected."""
    import neo4j

    monkeypatch.setattr(
        neo4j.GraphDatabase,
        "driver",
        lambda *a, **kw: SimpleNamespace(close=lambda: None),
    )

    sess = Session(
        "bolt://neo4j:pw@127.0.0.1:7687/team_db",
        backend="bridge",
        dialect="neo4j",
        graph_name="team_graph",
        read_only=True,
        protected=True,
    )
    try:
        runner = MigrationRunner(sess, migrations_dir=tmp_path)
        assert runner._context == sess.context
        assert runner._uri == sess.context.uri
        assert runner._dialect == "neo4j"
        assert runner._database == "team_db"
        assert runner._graph_name == "team_graph"
        assert runner._read_only is True
        assert runner._protected is True

        ctx_runner = MigrationRunner(sess.context, migrations_dir=tmp_path)
        assert ctx_runner._dialect == "neo4j"
        assert ctx_runner._database == "team_db"

        with pytest.raises(ReadOnlyViolation):
            MigrationRunner(sess, migrations_dir=tmp_path, read_only=False)
        with pytest.raises(VoyagerError) as prot_exc:
            MigrationRunner(sess, migrations_dir=tmp_path, protected=False)
        assert prot_exc.value.code == "MIGRATION_GUARDRAIL_BLOCKED"

        unlocked = MigrationRunner(
            sess, migrations_dir=tmp_path, protected=False, allow_destructive=True
        )
        assert unlocked._protected is True
        assert unlocked._allow_destructive is True
    finally:
        sess.close()


def test_drift_validate_and_introspect_read_session_context(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """drift_report, validate_migrations, and introspect_schema pull settings from SessionContext."""
    captured: dict[str, object] = {}

    monkeypatch.setattr(
        "voyager_ogm.migrations.migrate_drift_json",
        lambda uri, declared, sample, prefix, graph, opts: (
            captured.update({"drift_uri": uri, "drift_graph": graph, "drift_opts": opts})
            or '{"engine_target": "PostgreSQL", "has_drift": false, "diff": {}, "summary": {}}'
        ),
    )
    monkeypatch.setattr(
        "voyager_ogm.migrations.migrate_validate_json",
        lambda mdir, uri, wsum, graph, sfile, opts: (
            captured.update({"val_uri": uri, "val_graph": graph, "val_opts": opts})
            or '{"valid": true, "revisions": 0, "head": null, "checksum_manifest_present": false, "wrote_sum": false, "errors": []}'
        ),
    )
    monkeypatch.setattr(
        "voyager_ogm._voyager_rs.introspect_schema_json",
        lambda uri, sample_size=1000, database=None, graph_name=None, dialect=None: (
            captured.update(
                {
                    "intro_uri": uri,
                    "intro_db": database,
                    "intro_graph": graph_name,
                    "intro_dialect": dialect,
                }
            )
            or '{"nodes": [], "relationships": [], "constraints": [], "indexes": [], "source": {"kind": "live"}}'
        ),
    )

    ctx = SessionContext(
        dialect="sql_pgq",
        database="voyager_graph",
        graph_name="pgq_ctx",
        read_only=True,
        protected=True,
        uri="postgresql://postgres:pw@127.0.0.1:5456/voyager_graph",
    )
    holder = SimpleNamespace(context=ctx)

    drift_report(holder, [UriParityItem])
    assert captured["drift_uri"] == ctx.uri
    assert captured["drift_graph"] == "pgq_ctx"
    assert '"database": "voyager_graph"' in str(captured["drift_opts"])
    assert '"dialect": "sql_pgq"' in str(captured["drift_opts"])

    validate_migrations(tmp_path, source=holder)
    assert captured["val_uri"] == ctx.uri
    assert captured["val_graph"] == "pgq_ctx"
    assert '"database": "voyager_graph"' in str(captured["val_opts"])
    assert '"dialect": "sql_pgq"' in str(captured["val_opts"])

    introspect_schema(holder)
    assert captured["intro_uri"] == ctx.uri
    assert captured["intro_db"] == "voyager_graph"
    assert captured["intro_graph"] == "pgq_ctx"
    assert captured["intro_dialect"] == "sql_pgq"


def test_schema_manager_consumes_session_context() -> None:
    """SchemaManager reads dialect and graph_name from SessionContext without copying internals."""
    executed: list[str] = []

    class ContextOnlySession:
        def __init__(self, context: SessionContext) -> None:
            self.context = context

        def execute(self, stmt: str) -> list[object]:
            executed.append(stmt)
            return []

        def __getattr__(self, name: str) -> object:
            raise AttributeError(name)

    duck_ctx = SessionContext(dialect="duck_pgq", graph_name="duck_g")
    duck_sess = ContextOnlySession(duck_ctx)
    ddl = SchemaManager.create_property_graph(duck_sess, "duck_g", UriParityPgqNode)  # type: ignore[arg-type]
    assert "CREATE PROPERTY GRAPH" in ddl
    assert "PROPERTIES" not in ddl  # DuckPGQ form selected from SessionContext.dialect

    fk_sess = ContextOnlySession(SessionContext(dialect="falkordb", graph_name="fk_ctx_g"))
    executed.clear()
    SchemaManager.apply_schema(fk_sess, UriParityItem)  # type: ignore[arg-type]
    assert any("fk_ctx_g" in s for s in executed)


def test_postgres_sslnegotiation_conflict_parity() -> None:
    """Weak sslmode with sslnegotiation=direct is rejected identically by ParsedUri and create_bridge."""
    raw = "postgresql://pg@127.0.0.1/db?sslmode=prefer&sslnegotiation=direct"
    parsed = ParsedUri.parse(raw)
    with pytest.raises(VoyagerError) as native_exc:
        _ = parsed.sslnegotiation
    assert native_exc.value.code == "INVALID_URI"
    with pytest.raises(VoyagerError) as bridge_exc:
        create_bridge(raw)
    assert bridge_exc.value.code == "INVALID_URI"


# ---------------------------------------------------------------------------
# 3. FalkorDB bridge read-only classification via shared Rust classifier
# ---------------------------------------------------------------------------


def test_falkordb_bridge_read_only_uses_shared_classifier() -> None:
    """FalkorDBBridge enforces read-only classification via the shared Rust statement classifier."""

    class FakeResult:
        header: list[object] = []
        result_set: list[object] = []

    class FakeGraph:
        def __init__(self) -> None:
            self.ro_calls: list[str] = []
            self.rw_calls: list[str] = []

        def ro_query(self, stmt: str, params: object = None, **kwargs: object) -> FakeResult:
            self.ro_calls.append(stmt)
            return FakeResult()

        def query(self, stmt: str, params: object = None, **kwargs: object) -> FakeResult:
            self.rw_calls.append(stmt)
            return FakeResult()

    class FakeClient:
        def __init__(self, graph: FakeGraph) -> None:
            self._graph = graph

        def select_graph(self, name: str) -> FakeGraph:
            return self._graph

    graph = FakeGraph()
    bridge = FalkorDBBridge(FakeClient(graph), graph_name="test_g", read_only=True)

    # Pure read runs via ro_query
    bridge.execute("MATCH (n:Person) RETURN n")
    assert graph.ro_calls == ["MATCH (n:Person) RETURN n"]
    assert graph.rw_calls == []

    # Shared classifier (server_enforced_ro=True) blocks unterminated query text
    # client-side before ever reaching ro_query.
    with pytest.raises(VoyagerError) as lex_exc:
        bridge.execute("MATCH 'unterminated")
    assert lex_exc.value.code == "UNTERMINATED_QUERY_TEXT"

    # Explicit GRAPH.CONSTRAINT commands are rejected with ReadOnlyViolation before Redis RPC.
    for blocked in (
        "GRAPH.CONSTRAINT CREATE test_g UNIQUE NODE Person PROPERTIES 1 name",
        "GRAPH.CONSTRAINT DROP test_g UNIQUE NODE Person PROPERTIES 1 name",
    ):
        with pytest.raises(ReadOnlyViolation):
            bridge.execute(blocked)
    assert graph.rw_calls == []
    assert graph.ro_calls == ["MATCH (n:Person) RETURN n"]

    # AsyncFalkorDBBridge shares the same enforcement
    async_bridge = AsyncFalkorDBBridge(FakeClient(graph), graph_name="test_g", read_only=True)
    with pytest.raises(VoyagerError) as async_lex_exc:
        import asyncio

        asyncio.run(async_bridge.execute("MATCH 'unterminated"))
    assert isinstance(async_lex_exc.value, VoyagerError)
    assert async_lex_exc.value.code == "UNTERMINATED_QUERY_TEXT"


@pytest.mark.parametrize(
    "uri",
    [
        "bolt://127.0.0.1:7687?tls_server_name=override.example",
        "bolt+s://127.0.0.1:7687?tls_server_name=override.example",
        "postgresql+s://pg@127.0.0.1:5456/db?tls_server_name=override.example",
        "rediss://127.0.0.1:6379?tls_server_name=override.example",
    ],
)
def test_tls_server_name_refused_before_io_across_bridges(uri: str) -> None:
    """create_bridge refuses tls_server_name before I/O and suggests backend='native'."""
    parsed = ParsedUri.parse(uri)
    assert parsed.server_name == "override.example"
    with pytest.raises(VoyagerInputValueError) as exc:
        create_bridge(uri)
    assert exc.value.code == "INVALID_INPUT"
    msg = str(exc.value)
    assert "tls_server_name" in msg
    assert "native" in msg.lower()


def test_ssc_with_ca_file_matches_native_per_protocol(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """+ssc / ?tls=insecure combined with a CA file matches native behavior on Bolt, Redis, and PG."""
    ca_file = tmp_path / "ca.pem"
    ca_file.write_text("placeholder", encoding="utf-8")

    # Bolt +ssc / ?tls=insecure with CA file ignores CA file verification (VerifyMode.CERT_NONE)
    import neo4j

    mock_drv_fn = MagicMock(return_value=SimpleNamespace(close=lambda: None))
    monkeypatch.setattr(neo4j.GraphDatabase, "driver", mock_drv_fn)
    for bolt_uri in (
        f"bolt+ssc://127.0.0.1:7687?tls_ca_file={ca_file}",
        f"bolt://127.0.0.1:7687?tls=insecure&tls_ca_file={ca_file}",
    ):
        create_bridge(bolt_uri)
        args, kwargs = mock_drv_fn.call_args
        assert args[0] == "bolt://127.0.0.1:7687"
        assert kwargs["ssl_context"].verify_mode == ssl.CERT_NONE
        assert kwargs["ssl_context"].check_hostname is False

    # Redis ?tls=insecure with CA file does not pass ssl_ca_certs (AcceptAnyCertificate)
    falkordb = pytest.importorskip("falkordb")
    mock_from_url = MagicMock(return_value=MagicMock())
    monkeypatch.setattr(falkordb.FalkorDB, "from_url", mock_from_url)
    create_bridge(f"redis://127.0.0.1:6379?tls=insecure&tls_ca_file={ca_file}")
    args, kwargs = mock_from_url.call_args
    assert args[0] == "rediss://127.0.0.1:6379?ssl_cert_reqs=none"
    assert "ssl_ca_certs" not in kwargs

    # Rediss refuses ssl_cert_reqs=none downgrade; matching ssl_cert_reqs=required applies CA file
    with pytest.raises(VoyagerError) as ssl_exc:
        create_bridge(f"rediss://127.0.0.1:6379?ssl_cert_reqs=none&tls_ca_file={ca_file}")
    assert ssl_exc.value.code == "INVALID_URI"
    assert "redis://host?tls=insecure" in str(ssl_exc.value)

    create_bridge(f"rediss://127.0.0.1:6379?ssl_cert_reqs=required&tls_ca_file={ca_file}")
    args, kwargs = mock_from_url.call_args
    assert args[0] == "rediss://127.0.0.1:6379?ssl_cert_reqs=required"
    assert kwargs["ssl_ca_certs"] == str(ca_file)

    # PostgreSQL +ssc / ?tls=insecure with CA file passes sslmode=require + sslrootcert (CaOnly)
    psycopg = pytest.importorskip("psycopg")

    class FakePgConn:
        __module__ = "psycopg.connection"

        def cursor(self) -> MagicMock:
            cur = MagicMock()
            cur.__enter__ = lambda s: cur
            cur.__exit__ = lambda s, *a: False
            cur.fetchone.return_value = (1,)
            return cur

    mock_pg = MagicMock(return_value=FakePgConn())
    monkeypatch.setattr(psycopg, "connect", mock_pg)
    for pg_uri in (
        f"postgresql+ssc://pg@127.0.0.1:5456/db?tls_ca_file={ca_file}",
        f"postgresql://pg@127.0.0.1:5456/db?tls=insecure&tls_ca_file={ca_file}",
    ):
        create_bridge(pg_uri)
        _, pg_kwargs = mock_pg.call_args
        assert pg_kwargs["sslmode"] == "require"
        assert pg_kwargs["sslrootcert"] == str(ca_file)


@pytest.mark.parametrize(
    "uri",
    [
        "bolt://127.0.0.1:7687?sslnegotiation=direct",
        "redis://127.0.0.1:6379?sslnegotiation=direct",
        "bolt://127.0.0.1:7687?tls_ca_file=/a/ca.pem",
        "redis://127.0.0.1:6379?tls_ca_file=/a/ca.pem",
        "bolt+s://127.0.0.1:7687?tls_cert_file=/a/cert.pem",
        "bolt+s://127.0.0.1:7687?tls_key_file=/a/key.pem",
        "rediss://127.0.0.1:6379?tls_cert_file=/a/cert.pem",
        "rediss://127.0.0.1:6379?tls_key_file=/a/key.pem",
    ],
)
def test_unsupported_or_incomplete_tls_params_refused_before_io(uri: str) -> None:
    """TLS parameters that would otherwise be dropped are refused before I/O."""
    with pytest.raises(VoyagerInputValueError) as exc:
        create_bridge(uri)
    assert exc.value.code == "INVALID_INPUT"


def test_introspect_schema_preserves_age_uri_with_non_age_session_dialect() -> None:
    """introspect_schema does not turn an AGE URI into SQL/PGQ when session dialect is non-AGE."""
    with pytest.raises(VoyagerError) as exc:
        introspect_schema(
            "age://postgres:pw@127.0.0.1:1/voyager_graph",
            dialect="sql_pgq",
        )
    assert exc.value.code == "UNSUPPORTED_FEATURE"
    assert "AGE" in str(exc.value)


def test_embedded_raw_fragment_gives_percent23_hint() -> None:
    """Embedded URIs refuse raw '#' with a hint to use '%23'."""
    for bad in ("duckdb:///a#b.db", "relate:///a#b", "relatedb:///a#b"):
        with pytest.raises(VoyagerError) as exc:
            ParsedUri.parse(bad)
        assert exc.value.code == "INVALID_URI"
        assert "%23" in str(exc.value)


# ---------------------------------------------------------------------------
# 4. Round-3 parity checks: ssl_cert_reqs, query_timeout, DuckDB read_only, PGPORT, SessionContext, redaction
# ---------------------------------------------------------------------------


@pytest.mark.parametrize(
    ("uri", "expected_url"),
    [
        ("redis://127.0.0.1:6379?ssl_cert_reqs=none", "redis://127.0.0.1:6379"),
        (
            "rediss://127.0.0.1:6379?ssl_cert_reqs=required",
            "rediss://127.0.0.1:6379?ssl_cert_reqs=required",
        ),
        (
            "redis://127.0.0.1:6379?tls=true&ssl_cert_reqs=required",
            "rediss://127.0.0.1:6379?ssl_cert_reqs=required",
        ),
        (
            "redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=none",
            "rediss://127.0.0.1:6379?ssl_cert_reqs=none",
        ),
    ],
)
def test_redis_ssl_cert_reqs_matching_accepted(
    uri: str, expected_url: str, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Matching ssl_cert_reqs parses in Rust and forwards the right redis-py URL."""
    falkordb = pytest.importorskip("falkordb")
    mock_from_url = MagicMock(return_value=MagicMock())
    monkeypatch.setattr(falkordb.FalkorDB, "from_url", mock_from_url)

    ParsedUri.parse(uri)
    create_bridge(uri)
    assert mock_from_url.call_args[0][0] == expected_url


@pytest.mark.parametrize(
    ("uri", "hint"),
    [
        ("rediss://127.0.0.1:6379?ssl_cert_reqs=none", "redis://host?tls=insecure"),
        ("rediss://127.0.0.1:6379?ssl_cert_reqs=optional", "redis://host?tls=insecure"),
        ("redis://127.0.0.1:6379?ssl_cert_reqs=required", "rediss://"),
        ("redis://127.0.0.1:6379?ssl_cert_reqs=optional", "rediss://"),
        ("redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=required", "rediss://"),
        ("redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=optional", "rediss://"),
        ("rediss://127.0.0.1:6379?ssl_cert_reqs=bogus", "required"),
    ],
)
def test_redis_ssl_cert_reqs_mismatch_refused_with_invalid_uri(uri: str, hint: str) -> None:
    """Conflicting or invalid ssl_cert_reqs is refused identically with INVALID_URI and working hint."""
    for fn in (ParsedUri.parse, create_bridge):
        with pytest.raises(VoyagerError) as exc:
            fn(uri)
        assert exc.value.code == "INVALID_URI"
        assert hint in str(exc.value)


def test_query_timeout_default_and_explicit_override_across_bridges(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """Bolt, FalkorDB, and PostgreSQL bridges apply ?query_timeout= as default timeout; explicit wins."""
    # Bolt
    import neo4j

    captured_bolt: list[object] = []

    class FakeBoltSession:
        def __enter__(self) -> FakeBoltSession:
            return self

        def __exit__(self, *args: object) -> bool:
            return False

        def run(self, query_obj: object, params: object = None) -> list[object]:
            captured_bolt.append(query_obj)
            return []

    fake_bolt_drv = SimpleNamespace(
        session=lambda **kw: FakeBoltSession(),
        close=lambda: None,
    )
    monkeypatch.setattr(neo4j.GraphDatabase, "driver", lambda *a, **kw: fake_bolt_drv)
    bolt_bridge = create_bridge("bolt://127.0.0.1:7687?query_timeout=15")
    assert bolt_bridge.query_timeout == 15.0
    bolt_bridge.execute("RETURN 1")
    assert captured_bolt[-1].timeout == 15.0  # type: ignore[attr-defined]
    bolt_bridge.execute("RETURN 1", timeout=2.5)
    assert captured_bolt[-1].timeout == 2.5  # type: ignore[attr-defined]

    # FalkorDB
    falkordb = pytest.importorskip("falkordb")
    captured_fk: list[dict[str, object]] = []

    class FakeFkGraph:
        def query(self, stmt: str, params: object = None, **kwargs: object) -> SimpleNamespace:
            captured_fk.append(dict(kwargs))
            return SimpleNamespace(header=[], result_set=[])

    class FakeFkClient:
        def select_graph(self, name: str) -> FakeFkGraph:
            return FakeFkGraph()

    monkeypatch.setattr(falkordb.FalkorDB, "from_url", lambda *a, **kw: FakeFkClient())
    fk_bridge = create_bridge("redis://127.0.0.1:6379?query_timeout=15")
    assert fk_bridge.query_timeout == 15.0
    fk_bridge.execute("RETURN 1")
    assert captured_fk[-1]["timeout"] == 15000
    fk_bridge.execute("RETURN 1", timeout=2.0)
    assert captured_fk[-1]["timeout"] == 2000

    # PostgreSQL (also verifies query_timeout and prepared_statement_cache_size are stripped and ?ssl=false sets sslmode=disable)
    psycopg = pytest.importorskip("psycopg")
    captured_pg_connect: list[tuple[tuple[object, ...], dict[str, object]]] = []
    captured_pg_timeouts: list[float | None] = []

    class FakePgConn:
        __module__ = "psycopg.connection"

        def cursor(self) -> MagicMock:
            cur = MagicMock()
            cur.__enter__ = lambda s: cur
            cur.__exit__ = lambda s, *a: False
            cur.description = None
            cur.fetchone.return_value = (1,)
            return cur

        def close(self) -> None:
            pass

    def fake_pg_connect(*args: object, **kwargs: object) -> FakePgConn:
        captured_pg_connect.append((args, dict(kwargs)))
        return FakePgConn()

    monkeypatch.setattr(psycopg, "connect", fake_pg_connect)
    pg_bridge = create_bridge(
        "postgresql://pg@127.0.0.1/voyager_graph"
        "?query_timeout=15&prepared_statement_cache_size=0&ssl=false"
    )
    assert (
        captured_pg_connect[-1][0][0] == "postgresql://pg@127.0.0.1/voyager_graph?sslmode=disable"
    )
    assert captured_pg_connect[-1][1]["sslmode"] == "disable"
    assert pg_bridge.query_timeout == 15.0

    orig_track_cancel = pg_bridge._track_cancel

    def spy_track_cancel(timeout: float | None) -> object:
        captured_pg_timeouts.append(timeout)
        return orig_track_cancel(timeout)

    monkeypatch.setattr(pg_bridge, "_track_cancel", spy_track_cancel)
    pg_bridge.execute("SELECT 1")
    assert captured_pg_timeouts[-1] == 15.0
    pg_bridge.execute("SELECT 1", timeout=3.5)
    assert captured_pg_timeouts[-1] == 3.5


@pytest.mark.parametrize(
    "uri",
    [
        "duckdb://:memory:?query_timeout=5",
        "relate://:memory:?query_timeout=5",
        "mock://?query_timeout=5",
        "bolt://127.0.0.1:7687?query_timeout=0",
        "bolt://127.0.0.1:7687?query_timeout=-1",
        "bolt://127.0.0.1:7687?query_timeout=1.5",
        "bolt://127.0.0.1:7687?query_timeout=abc",
        "postgresql://pg@127.0.0.1/db?query_timeout=abc",
        "redis://127.0.0.1:6379?query_timeout=0",
    ],
)
def test_query_timeout_unsupported_or_invalid_refused(uri: str) -> None:
    """Unsupported bridges and non-positive/non-integer query_timeout values raise INVALID_INPUT."""
    with pytest.raises(VoyagerInputValueError) as exc:
        create_bridge(uri)
    assert exc.value.code == "INVALID_INPUT"


def test_duckdb_uri_read_only_and_access_mode(tmp_path: Path) -> None:
    """DuckDB ?access_mode=read_only and ?read_only=true enforce read-only; read_only=True is never loosened."""
    import duckdb

    db_file = tmp_path / "ro_parity.duckdb"
    duckdb.connect(str(db_file)).close()

    for uri in (
        f"duckdb://{db_file}?access_mode=read_only",
        f"duckdb://{db_file}?read_only=true",
        f"duckdb://{db_file}?access_mode=read_write",
    ):
        kwargs_ro = uri.endswith("read_write")
        bridge = create_bridge(uri, read_only=kwargs_ro)
        try:
            assert bridge.read_only is True
            with pytest.raises(VoyagerError) as w_exc:
                bridge.execute("CREATE TABLE t (id INT)")
            assert w_exc.value.code == "READ_ONLY_VIOLATION"
        finally:
            bridge.close()

    # Writable spellings open writable when read_only=False
    for uri in (
        f"duckdb://{db_file}?access_mode=read_write",
        f"duckdb://{db_file}?read_only=false",
    ):
        bridge = create_bridge(uri)
        try:
            assert bridge.read_only is False
        finally:
            bridge.close()

    # In-memory DuckDB refuses URI-requested read-only just like read_only=True
    for mem_ro in (
        "duckdb://:memory:?access_mode=read_only",
        "duckdb://:memory:?read_only=true",
    ):
        with pytest.raises(VoyagerError) as mem_exc:
            create_bridge(mem_ro)
        assert mem_exc.value.code == "READ_ONLY_UNSUPPORTED"

    # Invalid or conflicting values raise INVALID_INPUT before I/O
    for bad in (
        f"duckdb://{db_file}?access_mode=automatic",
        f"duckdb://{db_file}?read_only=maybe",
        f"duckdb://{db_file}?access_mode=read_only&read_only=false",
    ):
        with pytest.raises(VoyagerInputValueError) as bad_exc:
            create_bridge(bad)
        assert bad_exc.value.code == "INVALID_INPUT"


def test_postgres_omitted_port_uses_pgport_and_tls_false(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """PostgreSQL URIs without an explicit port omit :5432 so PGPORT works, and ?tls=false sets sslmode=disable."""
    psycopg = pytest.importorskip("psycopg")
    seen: list[tuple[str, dict[str, object]]] = []

    class FakePgConn:
        __module__ = "psycopg.connection"

        def cursor(self) -> MagicMock:
            cur = MagicMock()
            cur.__enter__ = lambda s: cur
            cur.__exit__ = lambda s, *a: False
            cur.fetchone.return_value = (1,)
            return cur

        def close(self) -> None:
            pass

    def fake_connect(dsn: str, **kwargs: object) -> FakePgConn:
        seen.append((dsn, dict(kwargs)))
        return FakePgConn()

    monkeypatch.setenv("PGPORT", "5456")
    monkeypatch.setattr(psycopg, "connect", fake_connect)
    create_bridge("postgresql://pg:pw@127.0.0.1/voyager_graph?tls=false")
    dsn, kw = seen[-1]
    assert dsn == "postgresql://pg:pw@127.0.0.1/voyager_graph?sslmode=disable"
    assert ":5432" not in dsn
    assert kw["sslmode"] == "disable"


def test_session_context_duckdb_mock_and_existing_bridge(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """SessionContext handles voyager:duckdb, MOCK://, voyager:mock://, and existing bridges safely."""
    duck_sess = Session("voyager:duckdb")
    try:
        assert duck_sess.context.uri == "voyager:duckdb"
        with pytest.raises(VoyagerError) as intro_exc:
            introspect_schema(duck_sess)
        assert intro_exc.value.code == "UNSUPPORTED_FEATURE"
    finally:
        duck_sess.close()

    for mock_uri in ("MOCK://", "voyager:mock://"):
        msess = Session(mock_uri)
        try:
            assert msess._is_explicit_mock is True
        finally:
            msess.close()

    # Existing read-only bridge with database propagates read_only and database into SessionContext
    from voyager_ogm.bridges.neo4j import AsyncNeo4jBoltBridge, Neo4jBoltBridge

    fake_drv = SimpleNamespace(close=lambda: None)
    ro_bridge = Neo4jBoltBridge(fake_drv, database="movies_db", read_only=True)
    ro_bridge.uri = "bolt://neo4j:pw@127.0.0.1:7687/movies_db"  # type: ignore[attr-defined]
    sess = Session(ro_bridge)
    try:
        assert sess.context.read_only is True
        assert sess.context.database == "movies_db"
        assert sess.read_only is True
        runner = MigrationRunner(sess, migrations_dir=tmp_path)
        assert runner._read_only is True
        assert runner._database == "movies_db"
        with pytest.raises(ReadOnlyViolation):
            MigrationRunner(sess, migrations_dir=tmp_path, read_only=False)
    finally:
        sess.close()

    async_ro_bridge = AsyncNeo4jBoltBridge(fake_drv, database="async_movies", read_only=True)
    asess = AsyncSession(async_ro_bridge)
    assert asess.context.read_only is True
    assert asess.context.database == "async_movies"


def test_redaction_covers_schemeless_unknown_schemes_and_keeps_memory_uris() -> None:
    """Error messages and SessionContext.__repr__ redact secrets while keeping :memory: readable."""
    from voyager_ogm._voyager_rs import mask_uri_password, redact_uri_credentials

    secret = "S3cr3tVal99"
    for bad in (
        f"not_a_uri_u:{secret}@host",
        f"not_a_uri?password={secret}",
        f"mysql://u:{secret}@host/db",
        f"mysql://host?password={secret}",
    ):
        assert secret not in mask_uri_password(bad)
        with pytest.raises(VoyagerInputValueError) as exc:
            create_bridge(bad)
        assert secret not in str(exc.value)
        ctx = SessionContext(uri=bad)
        assert secret not in repr(ctx)

    for mem_uri in (
        "relate://:memory:",
        "relate://:memory:?graph=rg",
        "duckdb://:memory:",
    ):
        assert mask_uri_password(mem_uri) == mem_uri
        assert redact_uri_credentials(mem_uri) == mem_uri
        ctx = SessionContext(uri=mem_uri)
        assert mem_uri in repr(ctx)
