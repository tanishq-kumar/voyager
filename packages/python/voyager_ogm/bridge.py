"""Compatibility shim over the modular :mod:`voyager_ogm.bridges` package.

The bridge layer used to be one large module. It now lives in
``voyager_ogm.bridges`` (one module per engine plus shared base classes); this
module re-exports every public name so existing imports keep working.
"""

from __future__ import annotations

from voyager_ogm.bridges import (
    _is_postgres_conn as _is_postgres_conn,
)
from voyager_ogm.bridges import (
    _strip_uri_namespace_prefix as _strip_uri_namespace_prefix,
)
from voyager_ogm.bridges import (
    create_bridge,
    register_bridge,
)
from voyager_ogm.bridges._duckdb_arrow import (
    _duckdb_timetz_text_iso as _duckdb_timetz_text_iso,
)
from voyager_ogm.bridges.base import (
    AsyncDatabaseBridge,
    BridgeResult,
    BulkExecutionResult,
    DatabaseBridge,
    mask_uri_password,
    validate_graph_name,
    validate_pagination_parameters,
)
from voyager_ogm.bridges.base import (
    _infer_record_columns as _infer_record_columns,
)
from voyager_ogm.bridges.duckdb import (
    AsyncDuckDbBridge,
    AsyncDuckDbBridgeTransaction,
    DuckDbBridge,
    DuckDbBridgeTransaction,
)
from voyager_ogm.bridges.duckdb import (
    _encode_duckdb_literal as _encode_duckdb_literal,
)
from voyager_ogm.bridges.falkordb import (
    AsyncFalkorDBBridge,
    FalkorDBBridge,
)
from voyager_ogm.bridges.falkordb import (
    _adapt_falkordb_parameters as _adapt_falkordb_parameters,
)
from voyager_ogm.bridges.falkordb import (
    _adapt_falkordb_value as _adapt_falkordb_value,
)
from voyager_ogm.bridges.falkordb import (
    _strip_falkordb_utc as _strip_falkordb_utc,
)
from voyager_ogm.bridges.mock import (
    AsyncMockBridge,
    AsyncMockTransaction,
    MockBridge,
    MockTransaction,
)
from voyager_ogm.bridges.neo4j import (
    AsyncNeo4jBoltBridge,
    AsyncNeo4jBoltTransaction,
    Neo4jBoltBridge,
    Neo4jBoltTransaction,
)
from voyager_ogm.bridges.neo4j import (
    _adapt_bolt_parameters as _adapt_bolt_parameters,
)
from voyager_ogm.bridges.neo4j import (
    _adapt_bolt_value as _adapt_bolt_value,
)
from voyager_ogm.bridges.postgres import (
    AsyncPostgresBridge,
    AsyncPostgresBridgeTransaction,
    PostgresBridge,
    PostgresBridgeTransaction,
    setup_postgres_age,
)
from voyager_ogm.bridges.postgres import (
    _configure_pg_adapters as _configure_pg_adapters,
)
from voyager_ogm.bridges.relate import (
    AsyncRelateBridge,
    AsyncRelateBridgeTransaction,
    RelateBridge,
    RelateBridgeTransaction,
)

__all__ = [
    "AsyncDatabaseBridge",
    "AsyncDuckDbBridge",
    "AsyncDuckDbBridgeTransaction",
    "AsyncFalkorDBBridge",
    "AsyncMockBridge",
    "AsyncMockTransaction",
    "AsyncNeo4jBoltBridge",
    "AsyncNeo4jBoltTransaction",
    "AsyncPostgresBridge",
    "AsyncPostgresBridgeTransaction",
    "AsyncRelateBridge",
    "AsyncRelateBridgeTransaction",
    "BridgeResult",
    "BulkExecutionResult",
    "DatabaseBridge",
    "DuckDbBridge",
    "DuckDbBridgeTransaction",
    "FalkorDBBridge",
    "MockBridge",
    "MockTransaction",
    "Neo4jBoltBridge",
    "Neo4jBoltTransaction",
    "PostgresBridge",
    "PostgresBridgeTransaction",
    "RelateBridge",
    "RelateBridgeTransaction",
    "create_bridge",
    "mask_uri_password",
    "register_bridge",
    "setup_postgres_age",
    "validate_graph_name",
    "validate_pagination_parameters",
]
