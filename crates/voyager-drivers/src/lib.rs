#![doc = include_str!("../README.md")]
//!
//! # Architecture
//! - [`ConnectionPool`]: Thread-safe, generic connection pool with RAII leasing guards and liveness probes.
//! - [`ParsedUri`]: Structured URI parser for Bolt, PostgreSQL, Redis/FalkorDB, and DuckDB endpoints.
//! - [`AsyncEngine`], [`AsyncConnection`], [`AsyncTransaction`]: Core asynchronous database abstractions.
//! - [`QueryResult`], [`QuerySummary`]: High-performance columnar result containers using Apache Arrow.
//!
//! # Modules
//! - [`bolt`]: Native Bolt wire protocol (PackStream framing, state machines and connection).
//! - [`cancel`]: Cooperative cancellation primitives for queries, streams and transactions.
//! - [`circuit`]: Native connection circuit breaker and backend routing.
//! - [`client`]: Unified asynchronous client with connection pooling across backends.
//! - [`config`]: Connection pool, TLS, authentication and engine configuration.
//! - [`engine`]: Asynchronous engine, connection and transaction traits.
//! - [`error`]: Network, protocol and connection pool error types.
//! - [`introspect`](mod@introspect): Live schema introspection.
//! - [`migrations`]: Database-backed migrations, lease locking, progress and drift reporting.
#![cfg_attr(
    feature = "testkit",
    doc = "- [`mock`]: In-memory mock connection and mock engine for zero-network testing."
)]
//! - [`native_transaction`]: Transaction handle that leases one pooled connection.
//! - [`params`]: Compatibility re-export of the parameter types and helpers in [`value::param`].
//! - [`pool`]: Generic asynchronous connection pool with RAII leasing and idle eviction.
#![cfg_attr(
    feature = "postgres",
    doc = "- [`postgres`]: Native PostgreSQL Frontend/Backend Protocol v3.0 and Apache AGE."
)]
//! - [`redact`]: Credential redaction helpers for `Debug` output and user-facing messages.
#![cfg_attr(
    feature = "redis",
    doc = "- [`redis`]: Native RESP2/RESP3 and the FalkorDB graph engine."
)]
//! - [`stream`]: Pull-based streaming cursors and RAII stream handles.
//! - [`tls`]: TLS transport options and PostgreSQL `sslmode` rules.
//! - [`uri`]: Connection URI parsing and protocol resolution.
//! - [`value`]: Shared value contract, Arrow metadata and result/parameter IR.

#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]

pub mod bolt;
pub mod cancel;
pub mod circuit;
pub mod client;
pub mod config;
pub mod engine;
pub mod error;
pub mod introspect;
pub mod migrations;
#[cfg(feature = "testkit")]
#[cfg_attr(docsrs, doc(cfg(feature = "testkit")))]
pub mod mock;
pub mod native_transaction;
pub mod params;
pub mod pool;
#[cfg(feature = "postgres")]
#[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
pub mod postgres;
pub mod redact;
#[cfg(feature = "redis")]
#[cfg_attr(docsrs, doc(cfg(feature = "redis")))]
pub mod redis;
pub mod stream;
pub mod tls;
pub mod uri;
pub mod value;

// Re-exports
#[cfg(feature = "testkit")]
#[cfg_attr(docsrs, doc(cfg(feature = "testkit")))]
pub use bolt::BoltStubServer;
#[cfg(feature = "bolt")]
#[cfg_attr(docsrs, doc(cfg(feature = "bolt")))]
pub use bolt::{BoltConnection, BoltRequest, BoltResponse, BoltStreamCursor, BoltVersion};
pub use bolt::{
    BoltNode, BoltPath, BoltRelationship, BoltUnboundRelationship, BoltValue, PackStream,
    bolt_node_to_canonical_json, bolt_path_to_canonical_json, bolt_relationship_to_canonical_json,
    bolt_value_to_canonical_json, build_bolt_record_batch,
};
pub use cancel::CancelHandle;
pub use circuit::{
    BackendRoute, CircuitConfig, CircuitRouter, CircuitSnapshot, CircuitState, ErrorClassification,
    classify_driver_exception, classify_error, classify_net_error, is_semantic_error,
};
pub use client::{ConnectOptions, NativeClient, connect_any, connect_any_with_options};
pub use config::{Auth, ConnectionConfig, PoolConfig, TlsMode};
pub use engine::{
    AsyncConnection, AsyncEngine, AsyncTransaction, ConnectionFactory, DriverWarning,
    ExecuteOptions, FnConnectionFactory, NotificationPosition, QueryNotification, QueryResult,
    QuerySummary, ResultMode, ServerInfo,
};
pub use error::{DatabaseErrorDetails, NetError, Result};
pub use introspect::{GraphSchema, IntrospectOptions, introspect};
#[cfg(feature = "testkit")]
#[cfg_attr(docsrs, doc(cfg(feature = "testkit")))]
pub use mock::{MockConnection, MockConnectionFactory, MockEngine};
pub use native_transaction::{NativeTransaction, NativeTransactionState};
pub use params::{
    CompiledQueryDriverExt, ParamTimezone, ParamValue, compiled_query_params,
    literal_map_to_driver_params,
};
pub use pool::{ConnectionPool, PoolMetricsSnapshot, PooledConnection};
#[cfg(feature = "postgres")]
#[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
pub use postgres::{
    AgeEdge, AgePath, AgeValue, AgeVertex, AuthenticationRequest, BackendMessage, FieldDescription,
    FrontendMessage, PgDiagnostic, PostgresConnection, PostgresStreamCursor, ScramClient,
    StartupMessage, TransactionStatus, age_value_to_canonical_json, clean_agtype_string,
    compute_md5_password, parse_agtype, rows_to_record_batch,
    rows_to_record_batch_with_age_columns,
};
#[cfg(feature = "redis")]
#[cfg_attr(docsrs, doc(cfg(feature = "redis")))]
pub use redis::{
    FalkorNode, FalkorQueryResult, FalkorRelationship, FalkorStatistics, RedisConnection,
    RespCodec, RespValue,
};
pub use stream::{
    BufferedStreamCursor, DEFAULT_STREAM_FETCH_SIZE, MAX_STREAM_FETCH_SIZE, ResultChunk,
    ResultStream, StreamCursor, StreamOptions, TransactionStream,
};
pub use tls::{NetStream, SslMode, SslNegotiation, TLS_AVAILABLE, TlsOptions, TlsVerification};
pub use uri::{DatabaseProtocol, ParsedUri, inject_uri_credentials};
pub use value::{ResultValue, values_to_record_batch};
