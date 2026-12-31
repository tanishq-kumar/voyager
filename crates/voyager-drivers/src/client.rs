//! High-level unified asynchronous client with connection pooling across Bolt, PostgreSQL, and Redis/FalkorDB.

use std::collections::HashMap;

#[cfg(feature = "bolt")]
use crate::bolt::BoltConnection;
#[cfg(feature = "bolt")]
use crate::config::ConnectionConfig;
use crate::config::PoolConfig;
use crate::engine::{AsyncConnection, ExecuteOptions, QueryResult, ResultMode, ServerInfo};
use crate::error::{NetError, Result};
use crate::native_transaction::NativeTransaction;
use crate::params::ParamValue;
use crate::pool::ConnectionPool;
#[cfg(feature = "postgres")]
use crate::postgres::PostgresConnection;
#[cfg(feature = "redis")]
use crate::redis::RedisConnection;
use crate::stream::{ResultStream, StreamOptions};
use crate::uri::{DatabaseProtocol, ParsedUri};

/// Extra connection intent that is not encoded in the URI.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectOptions {
    /// Run Apache AGE setup (`LOAD 'age'; SET search_path = ...`) on every
    /// PostgreSQL connection, even when the URI has no AGE scheme or parameters.
    pub age: bool,
    /// Overrides the PostgreSQL named prepared-statement cache capacity.
    ///
    /// `None` uses the URI parameter `prepared_statement_cache_size` or the
    /// driver default (128). `Some(0)` disables caching, which is required
    /// behind a transaction-pooling PgBouncer.
    pub prepared_statement_cache_size: Option<usize>,
    /// Overrides the target database or graph name from the URI.
    pub database: Option<String>,
    /// Open connections with wire-level read-only access mode enforced.
    pub read_only: bool,
}

impl ConnectOptions {
    /// Creates default connection options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Enables or disables Apache AGE setup on PostgreSQL connections.
    pub fn with_age(mut self, age: bool) -> Self {
        self.age = age;
        self
    }

    /// Overrides the PostgreSQL prepared-statement cache capacity.
    pub fn with_prepared_statement_cache_size(mut self, size: Option<usize>) -> Self {
        self.prepared_statement_cache_size = size;
        self
    }

    /// Overrides the target database or graph name from the URI.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }

    /// Enables or disables wire-level read-only access mode.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

/// Asynchronously connects to any supported database protocol based on the URI scheme.
///
/// TLS URIs (`bolt+s`, `rediss`, `?sslmode=...`, ...) connect over TLS when the `tls`
/// feature is enabled and fail with [`NetError::TlsError`] naming the feature otherwise.
pub async fn connect_any(uri: &str) -> Result<Box<dyn AsyncConnection>> {
    connect_any_with_options(uri, ConnectOptions::default()).await
}

/// Like [`connect_any`], with extra connection intent carried separately from the URI.
pub async fn connect_any_with_options(
    uri: &str,
    options: ConnectOptions,
) -> Result<Box<dyn AsyncConnection>> {
    // Parsing already rejects protocols whose Cargo feature is disabled, with an
    // error that names the missing feature.
    let parsed = ParsedUri::parse(uri)?;
    let db_override = options
        .database
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match parsed.protocol {
        DatabaseProtocol::Bolt => {
            #[cfg(feature = "bolt")]
            {
                let mut config = ConnectionConfig::try_from_uri(uri)?;
                if let Some(db) = db_override {
                    config.database = Some(db.to_string());
                }
                config.read_only = options.read_only;
                let conn = BoltConnection::connect(&config).await?;
                Ok(Box::new(conn))
            }
            #[cfg(not(feature = "bolt"))]
            {
                let _ = db_override;
                Err(NetError::ProtocolError(
                    "voyager-drivers was built without the `bolt` feature; cannot open Bolt connections"
                        .to_string(),
                ))
            }
        }
        DatabaseProtocol::Postgres => {
            #[cfg(feature = "postgres")]
            {
                let mut parsed = parsed;
                if let Some(db) = db_override {
                    parsed.database = Some(db.to_string());
                }
                let mut conn = PostgresConnection::connect_with_tls_age_and_read_only(
                    &parsed,
                    &crate::tls::TlsOptions::new(),
                    options.age,
                    options.read_only,
                )
                .await?;
                if let Some(cache_size) = options.prepared_statement_cache_size {
                    conn.set_prepared_statement_cache_size(cache_size);
                }
                Ok(Box::new(conn))
            }
            #[cfg(not(feature = "postgres"))]
            {
                // AGE setup only applies to PostgreSQL connections.
                let _ = (&options, db_override);
                Err(NetError::ProtocolError(
                    "voyager-drivers was built without the `postgres` feature; cannot open PostgreSQL connections"
                        .to_string(),
                ))
            }
        }
        DatabaseProtocol::Redis => {
            #[cfg(feature = "redis")]
            {
                let mut parsed = parsed;
                if let Some(db) = db_override {
                    parsed.database = Some(db.to_string());
                    parsed.params.insert("graph".to_string(), db.to_string());
                    parsed.params.remove("graph_name");
                }
                let mut conn = RedisConnection::connect(&parsed).await?;
                conn.set_read_only(options.read_only);
                Ok(Box::new(conn))
            }
            #[cfg(not(feature = "redis"))]
            {
                let _ = db_override;
                Err(NetError::ProtocolError(
                    "voyager-drivers was built without the `redis` feature; cannot open Redis/FalkorDB connections"
                        .to_string(),
                ))
            }
        }
        DatabaseProtocol::DuckDb => Err(NetError::ProtocolError(
            "Embedded DuckDB does not use TCP network connections; use voyager's DuckDbBridge instead"
                .to_string(),
        )),
        DatabaseProtocol::Relate => Err(NetError::ProtocolError(
            "Embedded Relate does not use TCP network connections; use voyager's RelateBridge instead"
                .to_string(),
        )),
        DatabaseProtocol::Mock => Err(NetError::ProtocolError(
            "Mock endpoints do not use TCP network connections; use voyager's MockBridge instead"
                .to_string(),
        )),
    }
}

/// Unified high-performance database client managing a pooled connection.
#[derive(Clone)]
pub struct NativeClient {
    pool: ConnectionPool<Box<dyn AsyncConnection>>,
    uri: String,
    protocol: DatabaseProtocol,
}

impl NativeClient {
    /// Creates a new `NativeClient` connecting to the given URI.
    pub fn new(uri: &str, pool_config: Option<PoolConfig>) -> Result<Self> {
        Self::new_with_options(uri, pool_config, ConnectOptions::default())
    }

    /// Creates a new `NativeClient` with extra connection intent carried separately
    /// from the URI. Every pooled or reconnected connection receives the same intent.
    pub fn new_with_options(
        uri: &str,
        pool_config: Option<PoolConfig>,
        options: ConnectOptions,
    ) -> Result<Self> {
        let parsed = ParsedUri::parse(uri)?;
        let protocol = parsed.protocol;
        let uri_owned = uri.to_string();
        let uri_factory = uri_owned.clone();
        let config = pool_config.unwrap_or_default();

        let pool = ConnectionPool::from_fn(config, move || {
            let u = uri_factory.clone();
            let opts = options.clone();
            async move { connect_any_with_options(&u, opts).await }
        });

        Ok(Self {
            pool,
            uri: uri_owned,
            protocol,
        })
    }

    /// Returns the target connection URI.
    pub fn uri(&self) -> &str {
        &self.uri
    }

    /// Returns the active database protocol.
    pub fn protocol(&self) -> DatabaseProtocol {
        self.protocol
    }

    /// Acquires a pooled connection and returns its negotiated wire protocol version, if available.
    pub async fn protocol_version(&self) -> Result<Option<String>> {
        let conn = self.pool.acquire().await?;
        Ok(conn.protocol_version())
    }

    /// Acquires a pooled connection and returns its [`ServerInfo`] (product, version, protocol version).
    pub async fn server_info(&self) -> Result<ServerInfo> {
        let conn = self.pool.acquire().await?;
        Ok(conn.server_info())
    }

    /// Acquires a pooled connection and returns the server-reported
    /// `standard_conforming_strings` setting.
    pub async fn standard_conforming_strings(&self) -> Result<bool> {
        let conn = self.pool.acquire().await?;
        Ok(conn.standard_conforming_strings())
    }

    /// Probes whether the connected PostgreSQL server supports SQL/PGQ.
    ///
    /// Returns `Ok(None)` for non-PostgreSQL protocols. The capability is cached
    /// on the physical pooled connection that performed the probe, so a replaced
    /// or reconnected connection probes again. Probe errors are never cached.
    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    pub async fn pgq_support(&self) -> Result<Option<crate::introspect::PgqSupport>> {
        if self.protocol != DatabaseProtocol::Postgres {
            return Ok(None);
        }
        let mut conn = self.pool.acquire().await?;
        match conn.pgq_support().await? {
            Some(support) => Ok(Some(support)),
            None => Err(NetError::ProtocolError(
                "PostgreSQL connection did not report SQL/PGQ capability".to_string(),
            )),
        }
    }

    /// Ensures the connected PostgreSQL server supports SQL/PGQ, failing with
    /// [`NetError::PostgresPgqUnavailable`] and actionable guidance when it does not.
    ///
    /// No-ops on non-PostgreSQL protocols.
    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    pub async fn ensure_pgq_support(&self) -> Result<()> {
        if let Some(crate::introspect::PgqSupport::Unsupported { server_version, .. }) =
            self.pgq_support().await?
        {
            return Err(NetError::PostgresPgqUnavailable {
                message: crate::introspect::pgq_unavailable_guidance(server_version.as_deref()),
                server_version,
            });
        }
        Ok(())
    }

    /// Returns a reference to the underlying connection pool.
    pub fn pool(&self) -> &ConnectionPool<Box<dyn AsyncConnection>> {
        &self.pool
    }

    /// Executes a parameterized query using an automatically leased connection from the pool.
    pub async fn execute(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        let mut conn = self.pool.acquire().await?;
        conn.execute(query, params).await
    }

    /// Executes a parameterized query honoring per-call [`ExecuteOptions`].
    pub async fn execute_with_options(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute(query, params).await;
        }
        let mut conn = self.pool.acquire().await?;
        conn.execute_with_options(query, params, ResultMode::Arrow, options)
            .await
    }

    /// Executes a parameterized query retaining decoded [`ResultValue`](crate::ResultValue) rows
    /// without building an Apache Arrow `RecordBatch`.
    pub async fn execute_rows(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        let mut conn = self.pool.acquire().await?;
        conn.execute_with_mode(query, params, ResultMode::Rows)
            .await
    }

    /// Executes a parameterized query in [`ResultMode::Rows`] honoring per-call [`ExecuteOptions`].
    pub async fn execute_rows_with_options(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute_rows(query, params).await;
        }
        let mut conn = self.pool.acquire().await?;
        conn.execute_with_options(query, params, ResultMode::Rows, options)
            .await
    }

    /// Executes a parameterized query building an Apache Arrow `RecordBatch` directly
    /// without retaining `result_rows` or `bolt_rows`.
    pub async fn execute_arrow(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        let mut conn = self.pool.acquire().await?;
        conn.execute_with_mode(query, params, ResultMode::Arrow)
            .await
    }

    /// Executes a parameterized query in [`ResultMode::Arrow`] honoring per-call [`ExecuteOptions`].
    pub async fn execute_arrow_with_options(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute_arrow(query, params).await;
        }
        let mut conn = self.pool.acquire().await?;
        conn.execute_with_options(query, params, ResultMode::Arrow, options)
            .await
    }

    /// Opens a pull-based result stream over a pooled connection.
    ///
    /// Server-streaming protocols (Bolt 4.0+) retain the leased connection until
    /// the stream is exhausted or closed. Buffered protocols (FalkorDB, Bolt v3)
    /// release the pooled connection immediately on open.
    pub async fn stream(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: StreamOptions,
    ) -> Result<ResultStream<Box<dyn AsyncConnection>>> {
        self.stream_with_options(query, params, options, &ExecuteOptions::default())
            .await
    }

    /// Opens a pull-based result stream over a pooled connection honoring per-call [`ExecuteOptions`].
    pub async fn stream_with_options(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        stream_options: StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<ResultStream<Box<dyn AsyncConnection>>> {
        let _ = stream_options.validate_fetch_size()?;
        let cancel_handle = exec_options.cancel.clone().unwrap_or_default();
        let mut open_opts = exec_options.clone();
        open_opts.cancel = Some(cancel_handle.clone());
        let mut conn = self.pool.acquire().await?;
        let (cursor, warnings) = conn
            .open_stream_with_options(query, params, &stream_options, &open_opts)
            .await?;
        let server_info = conn.server_info();
        let leased = if cursor.is_server_streaming() {
            Some(conn)
        } else {
            drop(conn);
            None
        };
        Ok(ResultStream::new_with_options(
            leased,
            cursor,
            cancel_handle,
            warnings,
            server_info,
        ))
    }

    /// Leases one pooled connection and begins an explicit transaction on it.
    pub async fn begin_transaction(&self) -> Result<NativeTransaction<Box<dyn AsyncConnection>>> {
        let conn = self.pool.acquire().await?;
        let tx = NativeTransaction::begin(conn).await?;
        Ok(tx)
    }

    /// Leases one pooled connection and begins an explicit transaction honoring [`ExecuteOptions`].
    pub async fn begin_transaction_with_options(
        &self,
        options: &ExecuteOptions,
    ) -> Result<NativeTransaction<Box<dyn AsyncConnection>>> {
        if options.is_empty() {
            return self.begin_transaction().await;
        }
        let conn = self.pool.acquire().await?;
        let tx = NativeTransaction::begin_with_options(conn, options).await?;
        Ok(tx)
    }

    /// Sends a lightweight liveness probe ping to the database.
    pub async fn ping(&self) -> Result<()> {
        let (mut conn, already_pinged) = self.pool.acquire_with_probe_status().await?;
        if !already_pinged {
            conn.ping().await?;
        }
        Ok(())
    }

    /// Closes the connection pool and evicts all active connections.
    pub async fn close(&self) {
        self.pool.close().await;
    }
}
