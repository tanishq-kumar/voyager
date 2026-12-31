"""Voyager Python database bridge implementations.

The package groups every driver adapter behind the ``DatabaseBridge`` and
``AsyncDatabaseBridge`` protocols. :func:`create_bridge` detects a driver,
connection, or URI and returns the matching adapter; ``voyager_ogm.bridge``
remains a compatibility shim over these modules.
"""

from __future__ import annotations

import inspect
import ssl
from collections.abc import Callable
from typing import Any, Literal, overload
from urllib.parse import quote, urlencode

from voyager_ogm._voyager_rs import ParsedUri
from voyager_ogm.bridges.base import (
    AsyncDatabaseBridge,
    DatabaseBridge,
    mask_uri_password,
    validate_graph_name,
)
from voyager_ogm.bridges.base import (
    BulkExecutionResult as BulkExecutionResult,
)
from voyager_ogm.bridges.base import (
    QuerySummary as QuerySummary,
)
from voyager_ogm.bridges.duckdb import AsyncDuckDbBridge, DuckDbBridge
from voyager_ogm.bridges.falkordb import AsyncFalkorDBBridge, FalkorDBBridge
from voyager_ogm.bridges.mock import AsyncMockBridge, MockBridge
from voyager_ogm.bridges.neo4j import AsyncNeo4jBoltBridge, Neo4jBoltBridge
from voyager_ogm.bridges.postgres import (
    AsyncPostgresBridge,
    PostgresBridge,
    setup_postgres_age,
)
from voyager_ogm.bridges.relate import AsyncRelateBridge, RelateBridge
from voyager_ogm.errors import VoyagerInputValueError

# Optional namespace prefixes accepted in front of a connection URI, matching the
# native URI parser (voyager-drivers `ParsedUri::parse`). They select the backend
# for a Session; the Python driver bridge ignores them and uses the URI after them.
_URI_NAMESPACE_PREFIXES = (
    "voyager+native:",
    "voyager+bridge:",
    "voyager-drivers:",
    "voyager:",
    "voy:",
    "vn:",
)


def _strip_uri_namespace_prefix(uri: str) -> str:
    """Removes an optional Voyager namespace prefix such as ``vn:`` or ``voy:``."""
    stripped = uri.strip()
    for prefix in _URI_NAMESPACE_PREFIXES:
        if stripped.startswith(prefix):
            return stripped[len(prefix) :].strip()
    return stripped


_BRIDGE_REGISTRY: list[tuple[Callable[[Any], bool], type, bool]] = []


def register_bridge(
    predicate_or_type: type | Callable[[Any], bool],
    bridge_class: type,
    is_async: bool = False,
) -> None:
    """Registers a new database driver adapter into the global bridge registry.

    Allows third-party and custom drivers to be auto-detected by Session.

    Args:
        predicate_or_type: Driver class type or matcher predicate function.
        bridge_class: Adapter class to instantiate.
        is_async: Flag indicating whether this adapter implements AsyncDatabaseBridge.
    """
    matcher: Callable[[Any], bool]
    if isinstance(predicate_or_type, type):
        target_cls = predicate_or_type

        def _matcher(obj: Any) -> bool:
            return isinstance(obj, target_cls)

        matcher = _matcher
    else:
        matcher = predicate_or_type

    _BRIDGE_REGISTRY.insert(0, (matcher, bridge_class, is_async))


def _is_neo4j_sync_driver(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    return "neo4j" in type_name and "Async" not in type_name and hasattr(obj, "session")


def _is_neo4j_async_driver(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    return "neo4j" in type_name and "Async" in type_name and hasattr(obj, "session")


def _is_duckdb_conn(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    return "duckdb" in type_name and hasattr(obj, "execute")


def _is_postgres_conn(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    return "psycopg" in type_name and hasattr(obj, "cursor")


def _is_falkordb_conn(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    return "falkordb" in type_name and (hasattr(obj, "query") or hasattr(obj, "select_graph"))


def _is_falkordb_graph_key_target(driver_or_connection: Any) -> bool:
    if isinstance(driver_or_connection, (FalkorDBBridge, AsyncFalkorDBBridge)):
        return True
    if isinstance(driver_or_connection, str):
        stripped = _strip_uri_namespace_prefix(driver_or_connection)
        if "://" in stripped:
            scheme = stripped.split("://", 1)[0].lower()
            return scheme in (
                "falkordb",
                "falkordbs",
                "falkor",
                "redis",
                "rediss",
                "valkey",
                "valkeys",
            )
        return False
    return _is_falkordb_conn(driver_or_connection)


def _is_relate_conn(obj: Any) -> bool:
    type_name = f"{type(obj).__module__}.{type(obj).__qualname__}"
    if "relate" in type_name and hasattr(obj, "execute"):
        return True
    if hasattr(obj, "execute_arrow") and hasattr(obj, "begin_transaction"):
        return True
    return False


_AGE_DIALECT_ALIASES = frozenset({"age", "apache_age", "postgres_age"})
_SQL_PGQ_DIALECT_ALIASES = frozenset(
    {
        "sql_pgq",
        "postgres_pgq",
        "postgres",
        "postgresql",
        "postgres19",
        "postgresql19",
        "pg19",
        "pgq",
        "sql",
    }
)
_DUCK_PGQ_DIALECT_ALIASES = frozenset({"duck_pgq", "duckpgq", "duckdb"})
_FALKORDB_DIALECT_ALIASES = frozenset(
    {
        "falkordb",
        "falkor",
        "falkordbs",
        "redis",
        "rediss",
        "valkey",
        "valkeys",
        "cypher_falkordb",
    }
)
_NEO4J_ONLY_DIALECT_ALIASES = frozenset(
    {"neo4j", "neo4j_community", "neo4j_enterprise", "cypher_neo4j"}
)
_MEMGRAPH_ONLY_DIALECT_ALIASES = frozenset({"memgraph", "cypher_memgraph"})
_GENERIC_CYPHER_DIALECT_ALIASES = frozenset({"cypher", "cypher_25", "opencypher"})
_NEO4J_DIALECT_ALIASES = _GENERIC_CYPHER_DIALECT_ALIASES | _NEO4J_ONLY_DIALECT_ALIASES
_MEMGRAPH_DIALECT_ALIASES = _GENERIC_CYPHER_DIALECT_ALIASES | _MEMGRAPH_ONLY_DIALECT_ALIASES
_BOLT_DIALECT_ALIASES = (
    _NEO4J_DIALECT_ALIASES
    | _MEMGRAPH_DIALECT_ALIASES
    | frozenset({"falkordb", "falkor", "cypher_falkordb"})
)
_RELATE_DIALECT_ALIASES = _GENERIC_CYPHER_DIALECT_ALIASES | frozenset({"relate", "cypher_relate"})

_PG_URI_SCHEMES = frozenset(
    {
        "postgresql",
        "postgres",
        "postgresql+s",
        "postgres+s",
        "postgresql+ssc",
        "postgres+ssc",
    }
)
_AGE_URI_SCHEMES = frozenset({"age", "age+s", "age+ssc"})
_FALKORDB_URI_SCHEMES = frozenset(
    {"falkordb", "falkordbs", "falkor", "redis", "rediss", "valkey", "valkeys"}
)
_NEO4J_URI_SCHEMES = frozenset({"neo4j", "neo4j+s", "neo4j+ssc"})
_MEMGRAPH_URI_SCHEMES = frozenset({"memgraph", "memgraph+s", "memgraph+ssc"})
_BOLT_URI_SCHEMES = frozenset({"bolt", "bolt+s", "bolt+ssc"})
_RELATE_URI_SCHEMES = frozenset({"relate", "relatedb"})


def _normalize_bridge_dialect_arg(dialect: Any) -> str:
    """Validates and normalizes an explicit ``dialect`` argument for ``create_bridge``."""
    if not isinstance(dialect, str):
        raise VoyagerInputValueError(
            f"Invalid graph dialect: expected a string, got {type(dialect).__name__}",
            code="INVALID_INPUT",
        )
    normalized = dialect.strip().lower()
    if not normalized:
        raise VoyagerInputValueError(
            "Invalid dialect: expected a non-empty dialect string",
            code="INVALID_INPUT",
        )
    return normalized


def _canonical_bridge_dialect(dialect: str) -> str:
    """Maps dialect aliases onto canonical family names for conflict checks."""
    norm = dialect.strip().lower()
    if norm in _AGE_DIALECT_ALIASES:
        return "age"
    if norm in _SQL_PGQ_DIALECT_ALIASES:
        return "sql_pgq"
    if norm in _DUCK_PGQ_DIALECT_ALIASES:
        return "duck_pgq"
    if norm in _FALKORDB_DIALECT_ALIASES:
        return "falkordb"
    if norm in _NEO4J_ONLY_DIALECT_ALIASES:
        return "neo4j"
    if norm in _MEMGRAPH_ONLY_DIALECT_ALIASES:
        return "memgraph"
    if norm in _GENERIC_CYPHER_DIALECT_ALIASES:
        return "cypher"
    if norm in {"relate", "cypher_relate"}:
        return "relate"
    if norm in {"iso_gql", "gql"}:
        return "iso_gql"
    return norm


def _bridge_dialects_conflict(bridge_dialect: str, requested_dialect: str) -> bool:
    """Returns True when ``requested_dialect`` conflicts with ``bridge_dialect``."""
    return _canonical_bridge_dialect(bridge_dialect) != _canonical_bridge_dialect(requested_dialect)


_PG_NON_LIBPQ_PARAMS = frozenset(
    {
        "database",
        "graph",
        "graph_name",
        "age",
        "dialect",
        "query_timeout",
        "prepared_statement_cache_size",
        "ssl",
        "tls",
        "tls_ca_file",
        "tls_cert_file",
        "tls_key_file",
        "tls_server_name",
    }
)


def _uri_has_explicit_host(raw_uri: str) -> bool:
    """Returns whether ``raw_uri`` specifies a non-empty host in its authority."""
    stripped = _strip_uri_namespace_prefix(raw_uri)
    if "://" not in stripped:
        return False
    rest = stripped.split("://", 1)[1]
    authority = rest.split("/", 1)[0].split("?", 1)[0].split("#", 1)[0]
    hostport = authority.rsplit("@", 1)[-1]
    return bool(hostport) and not hostport.startswith(":")


def _uri_has_explicit_port(raw_uri: str) -> bool:
    """Returns whether ``raw_uri`` specifies an explicit ``:port`` in its authority."""
    stripped = _strip_uri_namespace_prefix(raw_uri)
    if "://" not in stripped:
        return False
    rest = stripped.split("://", 1)[1]
    authority = rest.split("/", 1)[0].split("?", 1)[0].split("#", 1)[0]
    hostport = authority.rsplit("@", 1)[-1]
    if hostport.startswith("["):
        bracket_end = hostport.find("]")
        if bracket_end == -1:
            return False
        after_bracket = hostport[bracket_end + 1 :]
        return after_bracket.startswith(":") and len(after_bracket) > 1
    return ":" in hostport and bool(hostport.split(":", 1)[1])


def _format_uri_authority(
    parsed: ParsedUri,
    *,
    include_auth: bool = False,
    omit_host_if_implicit: bool = False,
    omit_port_if_implicit: bool = False,
) -> str:
    """Formats ``[user[:password]@]host[:port]`` from a ``ParsedUri``."""
    if omit_host_if_implicit and not _uri_has_explicit_host(parsed.raw):
        hostport = ""
    else:
        host = (
            f"[{parsed.host}]"
            if ":" in parsed.host and not parsed.host.startswith("[")
            else parsed.host
        )
        include_port = parsed.port is not None and (
            not omit_port_if_implicit or _uri_has_explicit_port(parsed.raw)
        )
        hostport = f"{host}:{parsed.port}" if include_port else host
    if include_auth and (parsed.username is not None or parsed.password is not None):
        user_q = quote(parsed.username or "", safe="")
        if parsed.password is not None:
            return f"{user_q}:{quote(parsed.password, safe='')}@{hostport}"
        return f"{user_q}@{hostport}"
    return hostport


def _resolve_bridge_query_timeout(parsed_uri: ParsedUri) -> float | None:
    """Parses and validates ``?query_timeout=`` (integer seconds) for bridges."""
    raw_qt = parsed_uri.params.get("query_timeout")
    if raw_qt is None:
        return None
    if parsed_uri.protocol not in ("bolt", "redis", "postgres"):
        raise VoyagerInputValueError(
            f"URI parameter 'query_timeout' is not supported by the {parsed_uri.protocol} bridge",
            code="INVALID_INPUT",
        )
    if not raw_qt.isascii() or not raw_qt.isdigit():
        raise VoyagerInputValueError(
            f"Invalid URI parameter 'query_timeout={raw_qt}': expected a positive integer number of seconds",
            code="INVALID_INPUT",
        )
    seconds = int(raw_qt)
    if seconds <= 0 or seconds > (2**64 - 1):
        raise VoyagerInputValueError(
            f"Invalid URI parameter 'query_timeout={raw_qt}': expected a positive integer number of seconds",
            code="INVALID_INPUT",
        )
    return float(seconds)


def _resolve_duckdb_uri_read_only(parsed_uri: ParsedUri, *, explicit_read_only: bool) -> bool:
    """Resolves DuckDB read-only mode from ``access_mode``/``read_only`` URI params and ``read_only`` arg."""
    am_ro: bool | None = None
    ro_ro: bool | None = None
    for key, val in parsed_uri.params.items():
        lower = key.lower()
        if lower == "access_mode":
            norm = val.strip().lower()
            if norm == "read_only":
                parsed_am = True
            elif norm == "read_write":
                parsed_am = False
            else:
                raise VoyagerInputValueError(
                    f"Invalid DuckDB URI parameter 'access_mode={val}': expected 'read_only' or 'read_write'",
                    code="INVALID_INPUT",
                )
            if am_ro is not None and am_ro != parsed_am:
                raise VoyagerInputValueError(
                    "Conflicting DuckDB URI 'access_mode' values",
                    code="INVALID_INPUT",
                )
            am_ro = parsed_am
        elif lower == "read_only":
            norm = val.strip().lower()
            if norm == "true":
                parsed_ro = True
            elif norm == "false":
                parsed_ro = False
            else:
                raise VoyagerInputValueError(
                    f"Invalid DuckDB URI parameter 'read_only={val}': expected 'true' or 'false'",
                    code="INVALID_INPUT",
                )
            if ro_ro is not None and ro_ro != parsed_ro:
                raise VoyagerInputValueError(
                    "Conflicting DuckDB URI 'read_only' values",
                    code="INVALID_INPUT",
                )
            ro_ro = parsed_ro
    if am_ro is not None and ro_ro is not None and am_ro != ro_ro:
        raise VoyagerInputValueError(
            "Conflicting DuckDB URI parameters 'access_mode' and 'read_only'",
            code="INVALID_INPUT",
        )
    uri_ro = am_ro if am_ro is not None else (ro_ro if ro_ro is not None else False)
    return bool(explicit_read_only) or uri_ro


def _validate_bridge_tls_params(parsed_uri: ParsedUri) -> None:
    """Validates TLS parameters supported by Python driver bridges before any I/O."""
    if parsed_uri.server_name is not None:
        raise VoyagerInputValueError(
            f"URI parameter 'tls_server_name' is not supported by the Python {parsed_uri.protocol} "
            "bridge; use backend='native' (NativeClient) to override the TLS server name.",
            code="INVALID_INPUT",
        )
    if parsed_uri.protocol in ("bolt", "redis"):
        if "sslnegotiation" in parsed_uri.params:
            raise VoyagerInputValueError(
                f"URI parameter 'sslnegotiation' is only supported for PostgreSQL URIs, "
                f"not '{parsed_uri.scheme}://'.",
                code="INVALID_INPUT",
            )
        has_cert_options = any(
            v is not None
            for v in (
                parsed_uri.ca_file,
                parsed_uri.client_cert_file,
                parsed_uri.client_key_file,
            )
        )
        if parsed_uri.tls == "disabled" and has_cert_options:
            raise VoyagerInputValueError(
                f"TLS certificate parameters require TLS to be enabled on '{parsed_uri.scheme}://' "
                "(use '+s', '+ssc', or '?tls=true').",
                code="INVALID_INPUT",
            )
        if (parsed_uri.client_cert_file is None) != (parsed_uri.client_key_file is None):
            raise VoyagerInputValueError(
                "TLS client authentication requires both 'tls_cert_file'/'sslcert' "
                "and 'tls_key_file'/'sslkey'.",
                code="INVALID_INPUT",
            )


def _parse_bridge_uri(
    uri: str,
    *,
    fallback: str | None = None,
    allow_fallback_on_unrecognized: bool = False,
) -> tuple[ParsedUri | None, str | None, str | None]:
    """Parses a bridge URI via the shared Rust ``ParsedUri`` parser.

    Returns ``(parsed, unrecognized_reason, unrecognized_scheme)`` where
    ``unrecognized_reason`` is ``"missing_scheme"`` or ``"unsupported_scheme"``
    when the URI has no valid Voyager scheme.
    """
    parsed, reason, bad_scheme = ParsedUri.parse_or_classify(uri)
    if parsed is not None:
        return parsed, None, None
    stripped = _strip_uri_namespace_prefix(uri)
    if reason == "missing_scheme":
        if allow_fallback_on_unrecognized or fallback == "mock":
            return None, "missing_scheme", None
        raise VoyagerInputValueError(
            f"Invalid connection URI: '{mask_uri_password(stripped)}'. Expected a valid URI scheme (e.g. 'bolt://', 'duckdb://', 'postgresql://', 'falkordb://', or 'mock://').",
            code="INVALID_INPUT",
        )
    if reason == "unsupported_scheme":
        if allow_fallback_on_unrecognized or fallback == "mock":
            return None, "unsupported_scheme", bad_scheme
        raise VoyagerInputValueError(
            f"No bridge available for URI '{mask_uri_password(stripped)}' (unrecognized scheme: '{bad_scheme}'). "
            "Tried adapters: bolt, duckdb, postgres, falkordb, relate. "
            "Install required driver or check the URI, or pass fallback='mock' (or use a 'mock://' URI) for offline testing.",
            code="INVALID_INPUT",
        )
    raise VoyagerInputValueError(
        f"Invalid connection URI: '{mask_uri_password(stripped)}'.",
        code="INVALID_INPUT",
    )


def _resolve_bridge_dialect(
    driver_or_connection: Any,
    dialect: str | None,
    *,
    parsed_uri: ParsedUri | None = None,
) -> tuple[str | None, bool]:
    """Resolves the single effective dialect for ``create_bridge`` before any I/O.

    Returns ``(resolved_dialect, should_prevalidate)``. Raises
    ``VoyagerInputValueError`` (``INVALID_INPUT``) if ``dialect`` is invalid or
    conflicts with a fixed URI scheme, an existing bridge's dialect, or a
    PostgreSQL target.
    """
    norm_dialect = _normalize_bridge_dialect_arg(dialect) if dialect is not None else None

    if isinstance(driver_or_connection, str):
        parsed = parsed_uri
        if parsed is None:
            parsed, reason, _ = _parse_bridge_uri(
                driver_or_connection,
                allow_fallback_on_unrecognized=True,
            )
            if reason is not None or parsed is None:
                return dialect, True
        scheme = parsed.scheme
        if parsed.protocol == "mock":
            return dialect, True
        if scheme in _AGE_URI_SCHEMES:
            if norm_dialect is not None and norm_dialect not in _AGE_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'age')",
                    code="INVALID_INPUT",
                )
            return "age", True
        if parsed.protocol == "duckdb":
            if norm_dialect is not None and norm_dialect not in _DUCK_PGQ_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'duck_pgq')",
                    code="INVALID_INPUT",
                )
            return "duck_pgq", True
        if scheme in _PG_URI_SCHEMES:
            if parsed.uses_age():
                if norm_dialect is not None and norm_dialect not in _AGE_DIALECT_ALIASES:
                    raise VoyagerInputValueError(
                        f"Dialect {dialect!r} conflicts with Apache AGE query selector in URI '{scheme}://' (fixed dialect 'age')",
                        code="INVALID_INPUT",
                    )
                return "age", True
            if norm_dialect is None:
                return "sql_pgq", True
            if norm_dialect in _AGE_DIALECT_ALIASES:
                return "age", True
            if norm_dialect in _SQL_PGQ_DIALECT_ALIASES:
                return "sql_pgq", True
            raise VoyagerInputValueError(
                f"Invalid dialect {dialect!r} for URI scheme '{scheme}://'; expected 'age' or 'sql_pgq'",
                code="INVALID_INPUT",
            )
        if parsed.protocol == "redis":
            if norm_dialect is not None and norm_dialect not in _FALKORDB_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'falkordb')",
                    code="INVALID_INPUT",
                )
            return "falkordb", True
        if scheme in _NEO4J_URI_SCHEMES:
            if norm_dialect is not None and norm_dialect not in _NEO4J_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'neo4j')",
                    code="INVALID_INPUT",
                )
            return dialect or "cypher", True
        if scheme in _MEMGRAPH_URI_SCHEMES:
            if norm_dialect is not None and norm_dialect not in _MEMGRAPH_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'memgraph')",
                    code="INVALID_INPUT",
                )
            return dialect or "memgraph", True
        if scheme in _BOLT_URI_SCHEMES:
            if norm_dialect is not None and norm_dialect not in _BOLT_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (expected a Bolt Cypher dialect)",
                    code="INVALID_INPUT",
                )
            return dialect or "cypher", True
        if scheme in _RELATE_URI_SCHEMES:
            if norm_dialect is not None and norm_dialect not in _RELATE_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with URI scheme '{scheme}://' (fixed dialect 'relate')",
                    code="INVALID_INPUT",
                )
            return dialect or "relate", True
        return dialect, True

    if isinstance(driver_or_connection, (DatabaseBridge, AsyncDatabaseBridge)):
        bridge_dialect = getattr(driver_or_connection, "dialect", None)
        if isinstance(bridge_dialect, str) and bridge_dialect.strip():
            if dialect is not None and _bridge_dialects_conflict(bridge_dialect, dialect):
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with existing bridge dialect {bridge_dialect!r}",
                    code="INVALID_INPUT",
                )
            return bridge_dialect, True
        if isinstance(driver_or_connection, (Neo4jBoltBridge, AsyncNeo4jBoltBridge)):
            engine = getattr(driver_or_connection, "engine", "neo4j")
            if norm_dialect is not None and norm_dialect not in _BOLT_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with existing {engine} Bolt bridge",
                    code="INVALID_INPUT",
                )
            return dialect or engine, True
        if isinstance(driver_or_connection, (RelateBridge, AsyncRelateBridge)):
            if norm_dialect is not None and norm_dialect not in _RELATE_DIALECT_ALIASES:
                raise VoyagerInputValueError(
                    f"Dialect {dialect!r} conflicts with existing Relate bridge",
                    code="INVALID_INPUT",
                )
            return dialect or "relate", True
        return dialect, True

    if _is_postgres_conn(driver_or_connection):
        if norm_dialect is None:
            # Raw psycopg connections resolve AGE vs SQL/PGQ inside PostgresBridge
            # after probing the connection, while PostgresBridge.__init__ still
            # refuses names invalid under every supported rule before touching it.
            return None, False
        if norm_dialect in _AGE_DIALECT_ALIASES:
            return "age", True
        if norm_dialect in _SQL_PGQ_DIALECT_ALIASES:
            return "sql_pgq", True
        raise VoyagerInputValueError(
            f"Invalid dialect {dialect!r} for PostgreSQL connection; expected 'age' or 'sql_pgq'",
            code="INVALID_INPUT",
        )

    if _is_duckdb_conn(driver_or_connection):
        if norm_dialect is not None and norm_dialect not in _DUCK_PGQ_DIALECT_ALIASES:
            raise VoyagerInputValueError(
                f"Dialect {dialect!r} conflicts with DuckDB connection (fixed dialect 'duck_pgq')",
                code="INVALID_INPUT",
            )
        return "duck_pgq", True

    if _is_falkordb_conn(driver_or_connection):
        if norm_dialect is not None and norm_dialect not in _FALKORDB_DIALECT_ALIASES:
            raise VoyagerInputValueError(
                f"Dialect {dialect!r} conflicts with FalkorDB connection (fixed dialect 'falkordb')",
                code="INVALID_INPUT",
            )
        return "falkordb", True

    if _is_neo4j_sync_driver(driver_or_connection) or _is_neo4j_async_driver(driver_or_connection):
        if norm_dialect is not None and norm_dialect not in _BOLT_DIALECT_ALIASES:
            raise VoyagerInputValueError(
                f"Dialect {dialect!r} conflicts with Neo4j/Bolt driver",
                code="INVALID_INPUT",
            )
        return dialect or "cypher", True

    if _is_relate_conn(driver_or_connection):
        if norm_dialect is not None and norm_dialect not in _RELATE_DIALECT_ALIASES:
            raise VoyagerInputValueError(
                f"Dialect {dialect!r} conflicts with Relate connection",
                code="INVALID_INPUT",
            )
        return dialect or "relate", True

    return dialect, True


register_bridge(_is_neo4j_sync_driver, Neo4jBoltBridge, is_async=False)
register_bridge(_is_neo4j_async_driver, AsyncNeo4jBoltBridge, is_async=True)
register_bridge(_is_duckdb_conn, DuckDbBridge, is_async=False)
register_bridge(_is_duckdb_conn, AsyncDuckDbBridge, is_async=True)
register_bridge(_is_postgres_conn, PostgresBridge, is_async=False)
register_bridge(_is_postgres_conn, AsyncPostgresBridge, is_async=True)
register_bridge(_is_falkordb_conn, FalkorDBBridge, is_async=False)
register_bridge(_is_falkordb_conn, AsyncFalkorDBBridge, is_async=True)
register_bridge(_is_relate_conn, RelateBridge, is_async=False)
register_bridge(_is_relate_conn, AsyncRelateBridge, is_async=True)


@overload
def create_bridge(
    driver_or_connection: Any = None,
    is_async: Literal[False] = False,
    fallback: str | None = None,
    *,
    auth: tuple[str, str] | Any | None = None,
    graph_name: str | None = None,
    read_only: bool = False,
    dialect: str | None = None,
) -> DatabaseBridge: ...


@overload
def create_bridge(
    driver_or_connection: Any = None,
    is_async: Literal[True] = True,
    fallback: str | None = None,
    *,
    auth: tuple[str, str] | Any | None = None,
    graph_name: str | None = None,
    read_only: bool = False,
    dialect: str | None = None,
) -> AsyncDatabaseBridge: ...


@overload
def create_bridge(
    driver_or_connection: Any = None,
    is_async: bool = False,
    fallback: str | None = None,
    *,
    auth: tuple[str, str] | Any | None = None,
    graph_name: str | None = None,
    read_only: bool = False,
    dialect: str | None = None,
) -> DatabaseBridge | AsyncDatabaseBridge: ...


def create_bridge(
    driver_or_connection: Any = None,
    is_async: bool = False,
    fallback: str | None = None,
    *,
    auth: tuple[str, str] | Any | None = None,
    graph_name: str | None = None,
    read_only: bool = False,
    dialect: str | None = None,
) -> DatabaseBridge | AsyncDatabaseBridge:
    """Creates or adapts a database bridge from a user-supplied driver, connection, or URI.

    Args:
        driver_or_connection: Database driver, connection instance, MockBridge, or custom bridge.
        is_async: Whether an async bridge is required.
        fallback: Fallback strategy when driver import fails or URI scheme is unrecognized.
            Pass ``fallback="mock"`` to explicitly opt into returning an in-memory MockBridge
            for testing, mocking, or demonstrations.
        auth: Explicit authentication credentials. For Bolt schemes, accepts a (username, password)
            tuple or a neo4j auth token (e.g. bearer_auth). For PostgreSQL/AGE schemes, accepts
            a (username, password) tuple passed as connect kwargs. For FalkorDB/Redis schemes,
            accepts a (username, password) tuple. Explicit auth overrides credentials present
            in the URI.
        graph_name: Optional graph name, validated as a safe identifier. For Apache AGE and
            PostgreSQL it selects the AGE graph. For FalkorDB over Redis/RESP it selects one
            of the server's named graphs; without it, the graph comes from the URI path
            (``redis://host:6379/<graph>``) or ``?graph=``, and otherwise defaults to
            ``voyager_graph``, the native FalkorDB client's default. Over the opt-in
            FalkorDB 4.x Bolt listener the server exposes a single default graph, so a
            ``bolt://`` connection cannot select a named graph through ``graph_name``.
        read_only: Enforce read-only access on the created bridge (Bolt READ access mode,
            PostgreSQL read-only transactions, or FalkorDB ``GRAPH.RO_QUERY``). Over the
            opt-in FalkorDB 4.x Bolt listener, which ignores Bolt read mode, on a Bolt
            bridge whose server product is not positively recognised as Neo4j or
            Memgraph, on a native transaction opened with ``read_only=True`` on a
            writable client, and on a directly constructed read-only transaction,
            recognized mutations are refused client-side with ``READ_ONLY_VIOLATION``
            using the same lexical classifier as the native driver; identifiers spelled
            like mutation keywords are also refused. Reads still run. Memgraph Bolt
            connections use an explicit read-only transaction for auto-commit statements
            and streams.
        dialect: Optional dialect selector for graph-name validation and PostgreSQL
            dialect selection, decided before any I/O. Fixed URI schemes (``age://`` ->
            ``"age"``, ``duckdb://`` -> ``"duck_pgq"``, ``falkordb://``/``redis://``/``valkey://``
            -> ``"falkordb"``, ``neo4j*://``, ``memgraph*://``, ``bolt*://``,
            ``relate://``/``relatedb://``), raw non-PostgreSQL connections, and existing
            bridges with a fixed ``dialect`` reject conflicting values with
            ``VoyagerInputValueError`` (``INVALID_INPUT``). ``postgresql://``/``postgres://``
            URIs and raw ``psycopg`` connections accept only ``"age"`` or ``"sql_pgq"``
            (and their aliases); when omitted, ``postgresql://`` defaults to ``"sql_pgq"``
            and raw ``psycopg`` connections probe AGE vs ``"sql_pgq"``. ``mock://``,
            ``MockBridge``/``AsyncMockBridge``, and ``None`` with ``fallback="mock"`` use
            ``dialect`` for graph-name validation. Graph-name validation and bridge
            construction both use this single resolved dialect.

    Notes:
        URI parameters ``query_timeout`` (positive integer seconds on Bolt, FalkorDB,
        and PostgreSQL bridges; refused on DuckDB, Relate, and Mock) and DuckDB
        ``access_mode=read_only|read_write`` / ``read_only=true|false`` are validated
        before I/O. PostgreSQL URIs strip Voyager-only parameters such as
        ``prepared_statement_cache_size`` (a native-only performance setting) before
        passing the URI to ``psycopg``, and omit ``:5432`` when no explicit port was
        given so ``PGPORT`` and service files continue to apply.

    Returns:
        Configured database bridge adapter.

    Raises:
        VoyagerInputValueError: If ``dialect`` is invalid or conflicts with the URI
            scheme, connection type, or existing bridge; if no driver/URI was provided;
            if the URI scheme is unrecognized without ``fallback="mock"``; or if
            ``graph_name`` is invalid for the resolved dialect.
        ImportError: If the official driver package required for the URI scheme is not installed
            and fallback="mock" was not explicitly requested.
        TypeError: If the driver_or_connection object type is unsupported, or if an invalid
            auth type was provided for the scheme.
    """
    resolved_dialect, should_prevalidate = _resolve_bridge_dialect(driver_or_connection, dialect)
    if (
        graph_name is not None
        and should_prevalidate
        and not _is_falkordb_graph_key_target(driver_or_connection)
    ):
        validate_graph_name(graph_name, dialect=resolved_dialect)

    if driver_or_connection is None:
        if fallback == "mock":
            if is_async:
                async_mock = AsyncMockBridge()
                async_mock.sync_mock.graph_name = graph_name
                return async_mock
            mock = MockBridge()
            mock.graph_name = graph_name
            return mock
        raise VoyagerInputValueError(
            "No database driver, connection, or URI provided. "
            "Provide a valid driver instance, connection URI, or pass fallback='mock' (or use a 'mock://' URI) for offline testing.",
            code="INVALID_INPUT",
        )

    if isinstance(driver_or_connection, MockBridge):
        if graph_name is not None:
            driver_or_connection.graph_name = graph_name
        if is_async:
            async_mock = AsyncMockBridge(driver_or_connection)
            if graph_name is not None:
                async_mock.sync_mock.graph_name = graph_name
            return async_mock
        return driver_or_connection
    if isinstance(driver_or_connection, AsyncMockBridge):
        if graph_name is not None:
            driver_or_connection.sync_mock.graph_name = graph_name
        return driver_or_connection if is_async else driver_or_connection.sync_mock

    if (
        is_async
        and isinstance(driver_or_connection, AsyncDatabaseBridge)
        and inspect.iscoroutinefunction(getattr(driver_or_connection, "execute", None))
    ):
        if (
            read_only
            and not isinstance(driver_or_connection, AsyncMockBridge)
            and not bool(getattr(driver_or_connection, "read_only", False))
        ):
            raise VoyagerInputValueError(
                "read_only=True cannot be enforced on a caller-supplied bridge that is not read-only; "
                "pass a URI or a bridge constructed with read_only=True",
                code="READ_ONLY_UNSUPPORTED",
            )
        if graph_name is not None and hasattr(driver_or_connection, "graph_name"):
            driver_or_connection.graph_name = graph_name
        return driver_or_connection
    if (
        not is_async
        and isinstance(driver_or_connection, DatabaseBridge)
        and not inspect.iscoroutinefunction(getattr(driver_or_connection, "execute", None))
    ):
        if (
            read_only
            and not isinstance(driver_or_connection, MockBridge)
            and not bool(getattr(driver_or_connection, "read_only", False))
        ):
            raise VoyagerInputValueError(
                "read_only=True cannot be enforced on a caller-supplied bridge that is not read-only; "
                "pass a URI or a bridge constructed with read_only=True",
                code="READ_ONLY_UNSUPPORTED",
            )
        if graph_name is not None and hasattr(driver_or_connection, "graph_name"):
            driver_or_connection.graph_name = graph_name
        return driver_or_connection

    for matcher, bridge_cls, reg_is_async in _BRIDGE_REGISTRY:
        if reg_is_async == is_async and matcher(driver_or_connection):
            if read_only and bridge_cls in (DuckDbBridge, AsyncDuckDbBridge):
                # A caller-supplied DuckDB connection is already open in writable
                # mode and cannot be flipped without mutating the caller's handle.
                raise VoyagerInputValueError(
                    "read_only=True cannot be enforced on a caller-supplied DuckDB connection; "
                    "pass a duckdb:// file URI so Voyager can open it read-only",
                    code="READ_ONLY_UNSUPPORTED",
                )
            sig_params = inspect.signature(bridge_cls).parameters
            kwargs: dict[str, Any] = {}
            if read_only and "read_only" in sig_params:
                kwargs["read_only"] = True
            if graph_name is not None and "graph_name" in sig_params:
                kwargs["graph_name"] = graph_name
            if resolved_dialect is not None and "dialect" in sig_params:
                kwargs["dialect"] = resolved_dialect
            bridge_inst = bridge_cls(driver_or_connection, **kwargs)
            if (
                graph_name is not None
                and bridge_cls not in (PostgresBridge, AsyncPostgresBridge)
                and hasattr(bridge_inst, "graph_name")
            ):
                bridge_inst.graph_name = graph_name
            if read_only and not bool(getattr(bridge_inst, "read_only", False)):
                raise VoyagerInputValueError(
                    "read_only=True cannot be enforced on this caller-supplied connection; "
                    "pass a URI or a read-only handle",
                    code="READ_ONLY_UNSUPPORTED",
                )
            return bridge_inst

    if is_async:
        for matcher, bridge_cls, reg_is_async in _BRIDGE_REGISTRY:
            if not reg_is_async and matcher(driver_or_connection):
                sig_params = inspect.signature(bridge_cls).parameters
                sync_kwargs: dict[str, Any] = {}
                if graph_name is not None and "graph_name" in sig_params:
                    sync_kwargs["graph_name"] = graph_name
                if resolved_dialect is not None and "dialect" in sig_params:
                    sync_kwargs["dialect"] = resolved_dialect
                sync_inst = bridge_cls(driver_or_connection, **sync_kwargs)
                if isinstance(sync_inst, DuckDbBridge):
                    if read_only:
                        raise VoyagerInputValueError(
                            "read_only=True cannot be enforced on a caller-supplied DuckDB connection; "
                            "pass a duckdb:// file URI so Voyager can open it read-only",
                            code="READ_ONLY_UNSUPPORTED",
                        )
                    return AsyncDuckDbBridge(
                        driver_or_connection,
                        graph_name=graph_name if graph_name is not None else sync_inst.graph_name,
                    )
                elif isinstance(sync_inst, FalkorDBBridge):
                    return AsyncFalkorDBBridge(
                        driver_or_connection,
                        graph_name=graph_name if graph_name is not None else sync_inst.graph_name,
                        read_only=read_only,
                    )
                elif isinstance(sync_inst, RelateBridge):
                    if read_only:
                        raise VoyagerInputValueError(
                            "read_only=True cannot be enforced on a caller-supplied Relate "
                            "connection; pass a URI for an engine with a read-only mode",
                            code="READ_ONLY_UNSUPPORTED",
                        )
                    return AsyncRelateBridge(driver_or_connection)
                elif isinstance(sync_inst, PostgresBridge):
                    return AsyncPostgresBridge(
                        driver_or_connection,
                        graph_name=graph_name if graph_name is not None else sync_inst.graph_name,
                        dialect=sync_inst.dialect,
                        read_only=read_only,
                    )

    # If a database connection URI string was provided, parse it through the shared
    # Rust ParsedUri parser so bridges and native drivers agree on syntax and defaults.
    if isinstance(driver_or_connection, str):
        parsed_uri, reason, _ = _parse_bridge_uri(driver_or_connection, fallback=fallback)
        if reason is not None or parsed_uri is None:
            return AsyncMockBridge() if is_async else MockBridge()

        scheme = parsed_uri.scheme
        query_timeout = _resolve_bridge_query_timeout(parsed_uri)
        if parsed_uri.protocol == "mock":
            resolved_mock_graph = graph_name if graph_name is not None else parsed_uri.graph_name
            if resolved_mock_graph is not None:
                validate_graph_name(resolved_mock_graph, dialect=resolved_dialect)
            if is_async:
                async_mock = AsyncMockBridge()
                async_mock.sync_mock.graph_name = resolved_mock_graph
                return async_mock
            mock = MockBridge()
            mock.graph_name = resolved_mock_graph
            return mock

        if parsed_uri.protocol == "bolt":
            _validate_bridge_tls_params(parsed_uri)
            try:
                import neo4j
            except ImportError as e:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise ImportError(
                    f"The 'neo4j' Python package is required to connect to URI '{mask_uri_password(parsed_uri.raw)}'. "
                    "Install the optional extra with: "
                    "pip install \"voyager-ogm[neo4j]\", or pass fallback='mock' for offline testing."
                ) from e

            bolt_engine = "memgraph" if scheme.startswith("memgraph") else "neo4j"
            base_scheme = "neo4j" if scheme.startswith("neo4j") else "bolt"
            has_cert_options = any(
                v is not None
                for v in (
                    parsed_uri.ca_file,
                    parsed_uri.client_cert_file,
                    parsed_uri.client_key_file,
                )
            )
            bolt_kwargs: dict[str, Any] = {}
            if has_cert_options and parsed_uri.tls != "disabled":
                target_scheme = base_scheme
                if parsed_uri.tls == "required":
                    ssl_ctx = ssl.create_default_context(cafile=parsed_uri.ca_file)
                else:
                    ssl_ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
                    ssl_ctx.check_hostname = False
                    ssl_ctx.verify_mode = ssl.CERT_NONE
                if parsed_uri.client_cert_file is not None:
                    ssl_ctx.load_cert_chain(
                        certfile=parsed_uri.client_cert_file,
                        keyfile=parsed_uri.client_key_file,
                    )
                bolt_kwargs["ssl_context"] = ssl_ctx
            else:
                tls_suffix = {
                    "disabled": "",
                    "required": "+s",
                    "self_signed": "+ssc",
                }[parsed_uri.tls]
                target_scheme = f"{base_scheme}{tls_suffix}"

            db_path = f"/{quote(parsed_uri.database, safe='/')}" if parsed_uri.database else ""
            bolt_clean_uri = f"{target_scheme}://{_format_uri_authority(parsed_uri)}{db_path}"

            for timeout_key in ("connect_timeout", "connection_timeout"):
                raw_timeout = parsed_uri.params.get(timeout_key)
                if raw_timeout is not None:
                    try:
                        bolt_kwargs["connection_timeout"] = float(raw_timeout)
                    except ValueError:
                        pass

            effective_auth: Any = None
            if auth is not None:
                effective_auth = auth
            elif parsed_uri.username is not None or parsed_uri.password is not None:
                effective_auth = (parsed_uri.username or "", parsed_uri.password or "")

            if effective_auth is not None:
                bolt_kwargs["auth"] = effective_auth

            if is_async and hasattr(neo4j, "AsyncGraphDatabase"):
                async_drv = neo4j.AsyncGraphDatabase.driver(bolt_clean_uri, **bolt_kwargs)
                return AsyncNeo4jBoltBridge(
                    async_drv,
                    database=parsed_uri.database,
                    engine=bolt_engine,
                    read_only=read_only,
                    query_timeout=query_timeout,
                )
            elif hasattr(neo4j, "GraphDatabase"):
                sync_drv = neo4j.GraphDatabase.driver(bolt_clean_uri, **bolt_kwargs)
                return Neo4jBoltBridge(
                    sync_drv,
                    database=parsed_uri.database,
                    engine=bolt_engine,
                    read_only=read_only,
                    query_timeout=query_timeout,
                )
            else:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise RuntimeError(
                    f"Unable to instantiate neo4j driver from '{mask_uri_password(parsed_uri.raw)}'."
                )
        elif parsed_uri.protocol == "duckdb":
            if auth is not None:
                raise TypeError("DuckDB does not accept auth credentials")
            resolved_graph = graph_name if graph_name is not None else parsed_uri.graph_name
            if resolved_graph is not None:
                validate_graph_name(resolved_graph, dialect=resolved_dialect)
            effective_read_only = _resolve_duckdb_uri_read_only(
                parsed_uri, explicit_read_only=read_only
            )

            try:
                import duckdb
            except ImportError as e:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise ImportError(
                    f"The 'duckdb' Python package is required to connect to URI '{mask_uri_password(parsed_uri.raw)}'. "
                    "Install the optional extra with: "
                    "pip install \"voyager-ogm[duckdb]\", or pass fallback='mock' for offline testing."
                ) from e

            path = parsed_uri.database or ":memory:"
            if effective_read_only and path in (":memory:", ""):
                raise VoyagerInputValueError(
                    "In-memory DuckDB cannot be opened read-only; use a file-backed duckdb:// URI",
                    code="READ_ONLY_UNSUPPORTED",
                )
            duck_conn = (
                duckdb.connect(path, read_only=True)
                if effective_read_only
                else duckdb.connect(path)
            )
            duck_bridge = DuckDbBridge(duck_conn, graph_name=resolved_graph)
            duck_bridge.read_only = effective_read_only
            if is_async:
                async_bridge = AsyncDuckDbBridge(duck_conn, graph_name=resolved_graph)
                async_bridge.read_only = effective_read_only
                return async_bridge
            return duck_bridge
        elif parsed_uri.protocol == "postgres":
            _validate_bridge_tls_params(parsed_uri)
            is_age_target = parsed_uri.uses_age()
            resolved_graph = graph_name if graph_name is not None else parsed_uri.graph_name
            pg_dialect = resolved_dialect or ("age" if is_age_target else "sql_pgq")
            if resolved_graph is not None:
                validate_graph_name(resolved_graph, dialect=pg_dialect)

            eff_sslmode = parsed_uri.sslmode
            eff_sslneg = parsed_uri.sslnegotiation

            try:
                import psycopg
            except ImportError as e:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise ImportError(
                    f"The 'psycopg' Python package is required to connect to URI '{mask_uri_password(parsed_uri.raw)}'. "
                    "Install the optional extra with: "
                    "pip install \"voyager-ogm[age]\", or pass fallback='mock' for offline testing."
                ) from e

            # psycopg rejects Voyager-only keywords, so they are stripped case-insensitively
            # before handing the connection string to libpq while TLS settings pass through.
            pg_params = {
                k: v for k, v in parsed_uri.params.items() if k.lower() not in _PG_NON_LIBPQ_PARAMS
            }
            if (
                parsed_uri.tls != "disabled"
                or "ssl" in parsed_uri.params
                or "tls" in parsed_uri.params
            ) and "sslmode" not in pg_params:
                pg_params["sslmode"] = eff_sslmode
            elif (
                eff_sslmode == "verify-full"
                and (
                    parsed_uri.params.get("sslrootcert") == "system"
                    or parsed_uri.params.get("tls_ca_file") == "system"
                )
                and "sslmode" not in pg_params
            ):
                pg_params["sslmode"] = eff_sslmode

            pg_authority = _format_uri_authority(
                parsed_uri,
                include_auth=True,
                omit_host_if_implicit=True,
                omit_port_if_implicit=True,
            )
            if not _uri_has_explicit_host(parsed_uri.raw) and parsed_uri.port is not None:
                stripped_raw = _strip_uri_namespace_prefix(parsed_uri.raw)
                raw_auth = (
                    stripped_raw.split("://", 1)[1]
                    .split("/", 1)[0]
                    .split("?", 1)[0]
                    .split("#", 1)[0]
                )
                raw_hostport = raw_auth.rsplit("@", 1)[-1]
                if raw_hostport.startswith(":"):
                    pg_params.setdefault("port", str(parsed_uri.port))

            pg_query_pairs = sorted(
                pg_params.items(),
                key=lambda kv: (0 if kv[0] == "sslmode" else 1, kv[0]),
            )
            new_query = urlencode(pg_query_pairs)
            db_path = f"/{quote(parsed_uri.database, safe='/')}" if parsed_uri.database else ""
            clean_pg_uri = f"postgresql://{pg_authority}{db_path}"
            if new_query:
                clean_pg_uri = f"{clean_pg_uri}?{new_query}"

            pg_kwargs: dict[str, Any] = {"autocommit": True}
            if read_only:
                existing_opts = pg_params.get("options", "").strip()
                ro_opt = "-c default_transaction_read_only=on"
                pg_kwargs["options"] = (
                    f"{existing_opts} {ro_opt}".strip() if existing_opts else ro_opt
                )
            if parsed_uri.tls != "disabled" or "sslmode" in pg_params or eff_sslmode != "disable":
                pg_kwargs["sslmode"] = eff_sslmode
            if "sslnegotiation" in parsed_uri.params:
                pg_kwargs["sslnegotiation"] = eff_sslneg
            if parsed_uri.ca_file is not None:
                pg_kwargs["sslrootcert"] = parsed_uri.ca_file
            elif parsed_uri.params.get("tls_ca_file") == "system":
                pg_kwargs["sslrootcert"] = "system"
            if parsed_uri.client_cert_file is not None:
                pg_kwargs["sslcert"] = parsed_uri.client_cert_file
            if parsed_uri.client_key_file is not None:
                pg_kwargs["sslkey"] = parsed_uri.client_key_file

            if auth is not None:
                if not isinstance(auth, tuple) or len(auth) != 2:
                    raise TypeError(
                        f"Postgres/AGE auth must be a (username, password) tuple, got {type(auth).__name__}"
                    )
                pg_kwargs["user"] = auth[0]
                pg_kwargs["password"] = auth[1]

            pg_conn = psycopg.connect(clean_pg_uri, **pg_kwargs)
            try:
                setup_postgres_age(pg_conn, force=is_age_target, read_only=read_only)
                if is_async:
                    return AsyncPostgresBridge(
                        pg_conn,
                        graph_name=resolved_graph,
                        dialect=pg_dialect,
                        read_only=read_only,
                        query_timeout=query_timeout,
                    )
                return PostgresBridge(
                    pg_conn,
                    graph_name=resolved_graph,
                    dialect=pg_dialect,
                    read_only=read_only,
                    query_timeout=query_timeout,
                )
            except BaseException:
                try:
                    pg_conn.close()
                except Exception:
                    pass
                raise
        elif parsed_uri.protocol == "redis":
            _validate_bridge_tls_params(parsed_uri)
            try:
                from falkordb import FalkorDB
            except ImportError as e:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise ImportError(
                    f"The 'falkordb' Python package is required to connect to URI '{mask_uri_password(parsed_uri.raw)}'. "
                    f"Install it with 'pip install falkordb', or pass fallback='mock' for offline testing."
                ) from e

            redis_scheme = "rediss" if parsed_uri.tls != "disabled" else "redis"
            redis_qs: dict[str, str] = {}
            for k, val in sorted(parsed_uri.params.items()):
                if k == "connect_timeout":
                    redis_qs.setdefault("socket_connect_timeout", val)
                elif k in (
                    "socket_timeout",
                    "socket_connect_timeout",
                    "password",
                    "username",
                    "decode_responses",
                ):
                    redis_qs[k] = val
            if parsed_uri.tls == "required":
                redis_qs["ssl_cert_reqs"] = "required"
            elif parsed_uri.tls == "self_signed":
                redis_qs["ssl_cert_reqs"] = "none"

            falkor_kwargs: dict[str, Any] = {}
            if parsed_uri.logical_database is not None:
                falkor_kwargs["db"] = parsed_uri.logical_database
            if parsed_uri.tls == "required" and parsed_uri.ca_file is not None:
                falkor_kwargs["ssl_ca_certs"] = parsed_uri.ca_file
            if parsed_uri.tls != "disabled":
                if parsed_uri.client_cert_file is not None:
                    falkor_kwargs["ssl_certfile"] = parsed_uri.client_cert_file
                if parsed_uri.client_key_file is not None:
                    falkor_kwargs["ssl_keyfile"] = parsed_uri.client_key_file
            if auth is not None:
                if not isinstance(auth, tuple) or len(auth) != 2:
                    raise TypeError(
                        f"FalkorDB/Redis auth must be a (username, password) tuple, got {type(auth).__name__}"
                    )
                falkor_kwargs["username"] = auth[0]
                falkor_kwargs["password"] = auth[1]

            clean_url = f"{redis_scheme}://{_format_uri_authority(parsed_uri, include_auth=True)}"
            if redis_qs:
                clean_url = f"{clean_url}?{urlencode(sorted(redis_qs.items()))}"

            resolved_graph = (
                graph_name if graph_name is not None else (parsed_uri.graph_name or "voyager_graph")
            )
            parsed_client = FalkorDB.from_url(clean_url, **falkor_kwargs)
            if is_async:
                falkor_async_bridge = AsyncFalkorDBBridge(
                    parsed_client,
                    graph_name=resolved_graph,
                    read_only=read_only,
                    query_timeout=query_timeout,
                )
                falkor_async_bridge.sync_bridge._owns_client = True
                return falkor_async_bridge
            f_bridge = FalkorDBBridge(
                parsed_client,
                graph_name=resolved_graph,
                read_only=read_only,
                query_timeout=query_timeout,
            )
            f_bridge._owns_client = True
            return f_bridge
        elif parsed_uri.protocol == "relate":
            if auth is not None:
                raise TypeError("Relate does not accept auth credentials")
            if read_only:
                raise VoyagerInputValueError(
                    "read_only=True cannot be enforced on a relate:// connection; "
                    "drop read_only or use an engine with a read-only mode",
                    code="READ_ONLY_UNSUPPORTED",
                )
            resolved_graph = graph_name if graph_name is not None else parsed_uri.graph_name
            if resolved_graph is not None:
                validate_graph_name(resolved_graph, dialect=resolved_dialect)
            try:
                import relate
            except ImportError as e:
                if fallback == "mock":
                    return AsyncMockBridge() if is_async else MockBridge()
                raise ImportError(
                    f"The 'relate-db' Python package is required to connect to URI '{mask_uri_password(parsed_uri.raw)}'. "
                    "Install the optional extra with: "
                    "pip install \"voyager-ogm[relate]\", or pass fallback='mock' for offline testing."
                ) from e
            target_path = parsed_uri.database or ":memory:"
            relate_conn = relate.connect(target_path)
            r_bridge = RelateBridge(relate_conn)
            return AsyncRelateBridge(relate_conn) if is_async else r_bridge
        else:
            if fallback == "mock":
                return AsyncMockBridge() if is_async else MockBridge()
            raise VoyagerInputValueError(
                f"No bridge available for URI '{mask_uri_password(parsed_uri.raw)}' (unrecognized scheme: '{scheme}'). "
                "Tried adapters: bolt, duckdb, postgres, falkordb, relate. "
                "Install required driver or check the URI, or pass fallback='mock' (or use a 'mock://' URI) for offline testing.",
                code="INVALID_INPUT",
            )

    if fallback == "mock":
        return AsyncMockBridge() if is_async else MockBridge()
    raise TypeError(
        f"Unsupported database driver or connection object of type {type(driver_or_connection).__name__}. "
        f"Expected a recognized driver connection instance, DatabaseBridge, or URI string."
    )
