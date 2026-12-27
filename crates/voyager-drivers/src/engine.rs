//! Asynchronous database engine, connection, and transaction traits for Voyager OGM.

use arrow_array::RecordBatch;
#[cfg(feature = "arrow")]
use arrow_select::concat::concat_batches;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::bolt::BoltValue;
use crate::cancel::CancelHandle;
use crate::error::{NetError, Result};
use crate::params::ParamValue;
use crate::stream::{ResultChunk, StreamCursor, StreamOptions};
use crate::value::arrow::{ColumnHint, values_to_record_batch_with_hints};
use crate::value::result::ResultValue;

/// Non-fatal diagnostic warning recorded while applying [`ExecuteOptions`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DriverWarning {
    /// Registered diagnostic code (for example `"DRIVER_OPTION_IGNORED"`).
    pub code: String,
    /// Option name that triggered the warning (for example `"tx_metadata"`).
    pub option: String,
    /// Engine name that ignored the option (for example `"postgres"` or `"falkordb"`).
    pub engine: String,
    /// Optional extra detail describing why the option was ignored.
    pub detail: String,
}

impl DriverWarning {
    /// Creates a `DRIVER_OPTION_IGNORED` warning for an unsupported per-call option.
    pub fn option_ignored(
        option: impl Into<String>,
        engine: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            code: "DRIVER_OPTION_IGNORED".to_string(),
            option: option.into(),
            engine: engine.into(),
            detail: detail.into(),
        }
    }
}

/// Per-call execution options for queries, streams, and explicit transactions.
///
/// Any `None` field inherits the connection or session default.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ExecuteOptions {
    /// Target logical database or graph name.
    pub database: Option<String>,
    /// Per-call execution timeout.
    pub timeout: Option<Duration>,
    /// Key-value transaction metadata attached to Bolt `RUN`/`BEGIN` frames.
    pub tx_metadata: Option<HashMap<String, ParamValue>>,
    /// Causal consistency bookmarks passed to Neo4j Bolt `RUN`/`BEGIN` frames.
    pub bookmarks: Option<Vec<String>>,
    /// Optional cooperative cancellation handle monitored while awaiting I/O.
    pub cancel: Option<CancelHandle>,
    /// Optional per-call read-only override (`Some(true)` enforces read-only wire mode).
    pub read_only: Option<bool>,
}

impl ExecuteOptions {
    /// Creates an empty [`ExecuteOptions`] instance using session/connection defaults.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the target database or graph name for this call.
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    /// Sets the execution timeout for this call.
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Attaches transaction metadata parameters for this call.
    pub fn with_tx_metadata(mut self, tx_metadata: HashMap<String, ParamValue>) -> Self {
        self.tx_metadata = Some(tx_metadata);
        self
    }

    /// Attaches causal consistency bookmarks for this call.
    pub fn with_bookmarks(mut self, bookmarks: Vec<String>) -> Self {
        self.bookmarks = Some(bookmarks);
        self
    }

    /// Attaches a cooperative [`CancelHandle`] to abort this call mid-flight.
    pub fn with_cancel(mut self, cancel: CancelHandle) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Sets the per-call read-only enforcement flag.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = Some(read_only);
        self
    }

    /// Returns `true` when no per-call option fields are set.
    pub fn is_empty(&self) -> bool {
        self.database.is_none()
            && self.timeout.is_none()
            && self.tx_metadata.is_none()
            && self.bookmarks.is_none()
            && self.cancel.is_none()
            && self.read_only.is_none()
    }

    /// Validates caller-supplied options before dispatching I/O.
    pub fn validate(&self) -> Result<()> {
        if let Some(timeout) = self.timeout
            && timeout.is_zero()
        {
            return Err(NetError::UnsupportedOption(
                "Execution timeout must be greater than zero".to_string(),
            ));
        }
        Ok(())
    }

    /// Converts a positive `Duration` to whole milliseconds (clamping sub-ms positives to `1`).
    #[cfg(any(feature = "bolt", feature = "redis"))]
    pub(crate) fn duration_to_ms_ceil(timeout: Duration) -> Option<i64> {
        if timeout.is_zero() {
            return None;
        }
        let ms = timeout.as_millis();
        let clamped = if ms == 0 { 1 } else { ms.min(i64::MAX as u128) };
        Some(clamped as i64)
    }
}

/// Selects the primary in-memory representation produced by query execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResultMode {
    /// Build Apache Arrow `RecordBatch`es directly without retaining `result_rows`
    /// or `bolt_rows`. Used by `execute_arrow()` / `execute_to_polars()`.
    #[default]
    Arrow,
    /// Retain decoded [`ResultValue`] rows without constructing an Apache Arrow
    /// `RecordBatch`. Arrow can still be materialized lazily via
    /// [`QueryResult::to_record_batch`]. Used by OLTP `execute_rows()`.
    Rows,
}

/// Server product, version, and wire protocol metadata reported by a connection.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ServerInfo {
    /// Server product or engine name (for example `"Neo4j"`, `"Memgraph"`, `"PostgreSQL"`, `"Apache AGE"`, `"FalkorDB"`).
    pub product: Option<String>,
    /// Server version string (for example `"5.26.33"`, `"19.0"`, `"4.4.0"`).
    pub version: Option<String>,
    /// FalkorDB graph module version reported by a RESP connection whose
    /// product is FalkorDB, when available (for example `"6.0.4"`). This is
    /// never the Redis or Valkey server version, which stays in [`version`](Self::version).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub module_version: Option<String>,
    /// Negotiated wire protocol version (for example `"5.4"`, `"3.0"`, `"RESP3"`).
    pub protocol_version: Option<String>,
    /// Raw server agent or banner string reported during handshake, when available.
    pub agent: Option<String>,
}

impl ServerInfo {
    /// Creates an empty [`ServerInfo`] with all fields unset.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the server product or engine name.
    pub fn with_product(mut self, product: impl Into<String>) -> Self {
        self.product = Some(product.into());
        self
    }

    /// Sets the server version string.
    pub fn with_version(mut self, version: impl Into<String>) -> Self {
        self.version = Some(version.into());
        self
    }

    /// Sets the FalkorDB graph module version string.
    pub fn with_module_version(mut self, module_version: impl Into<String>) -> Self {
        self.module_version = Some(module_version.into());
        self
    }

    /// Sets the negotiated wire protocol version string.
    pub fn with_protocol_version(mut self, protocol_version: impl Into<String>) -> Self {
        self.protocol_version = Some(protocol_version.into());
        self
    }

    /// Sets the raw server agent or banner string.
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = Some(agent.into());
        self
    }
}

/// Source query position attached to a server notification or notice.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NotificationPosition {
    /// 0-based character offset in the query string, if reported.
    pub offset: Option<u64>,
    /// 1-based line number in the query string, if reported.
    pub line: Option<u64>,
    /// 1-based column number in the query string, if reported.
    pub column: Option<u64>,
}

impl NotificationPosition {
    /// Creates a [`NotificationPosition`] from optional 0-based offset and 1-based line/column.
    pub fn new(offset: Option<u64>, line: Option<u64>, column: Option<u64>) -> Self {
        Self {
            offset,
            line,
            column,
        }
    }
}

/// Non-fatal notification, GQL status warning/info, or PostgreSQL `NOTICE` returned with a query.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct QueryNotification {
    /// Engine-native notification, GQL status, or SQLSTATE code.
    pub code: String,
    /// Short notification title or severity summary.
    pub title: String,
    /// Detailed human-readable notification or notice description.
    pub description: String,
    /// Severity string (for example `"WARNING"`, `"INFORMATION"`, `"NOTICE"`).
    pub severity: String,
    /// Optional query source position where the notification applies.
    pub position: Option<NotificationPosition>,
    /// Optional classification/category (for example `"DEPRECATION"`, `"PERFORMANCE"`).
    pub category: Option<String>,
    /// Optional GQL status code (for example `"01N50"`, `"03N90"`).
    pub gql_status: Option<String>,
}

/// Execution summary metrics and mutation counters returned after query execution.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct QuerySummary {
    /// Number of graph nodes created by the query.
    pub nodes_created: u64,
    /// Number of graph nodes deleted by the query.
    pub nodes_deleted: u64,
    /// Number of graph relationships created by the query.
    pub relationships_created: u64,
    /// Number of graph relationships deleted by the query.
    pub relationships_deleted: u64,
    /// Number of properties set or updated on nodes/relationships.
    pub properties_set: u64,
    /// Number of node labels added.
    pub labels_added: u64,
    /// Number of node labels removed.
    pub labels_removed: u64,
    /// Number of schema indexes created.
    pub indexes_added: u64,
    /// Number of schema constraints created.
    pub constraints_added: u64,
    /// Total server-side query planning and execution duration in milliseconds.
    pub execution_time_ms: u64,
    /// Non-fatal server notifications, GQL status notices, or PostgreSQL `NOTICE` messages.
    pub notifications: Vec<QueryNotification>,
    /// Canonical JSON text of the Bolt `plan`/`profile` summary metadata, when the engine returned one.
    pub plan: Option<String>,
}

impl QuerySummary {
    /// Creates an empty summary with all counters initialized to zero.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Returns `true` if any mutating counters (creates, updates, deletes) are non-zero.
    pub fn is_mutating(&self) -> bool {
        self.nodes_created > 0
            || self.nodes_deleted > 0
            || self.relationships_created > 0
            || self.relationships_deleted > 0
            || self.properties_set > 0
            || self.labels_added > 0
            || self.labels_removed > 0
            || self.indexes_added > 0
            || self.constraints_added > 0
    }
}

/// Query result container containing projected column names, Apache Arrow record batches, and execution statistics.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct QueryResult {
    /// Ordered list of projected return column names.
    pub columns: Vec<String>,
    /// Apache Arrow record batches containing tabular columnar results.
    pub batches: Vec<RecordBatch>,
    /// Server-side execution statistics and mutation counters.
    pub summary: QuerySummary,
    /// Per-column flags marking Apache AGE `agtype` columns whose text values
    /// still need decoding before they reach Python.
    pub age_columns: Vec<bool>,
    /// Optional raw Bolt rows retained alongside Arrow batches so nested
    /// entities, maps, and mixed lists preserve full temporal/binary/float fidelity.
    pub bolt_rows: Option<Arc<Vec<Vec<BoltValue>>>>,
    /// Optional pre-converted [`ResultValue`] rows retained alongside Arrow batches
    /// so Bolt/FalkorDB results avoid a second `BoltValue` -> `ResultValue` copy in PyO3.
    pub result_rows: Option<Arc<Vec<Vec<ResultValue>>>>,
    /// Per-column Arrow conversion hints preserved alongside `result_rows`
    /// so lazy Arrow materialization matches `ResultMode::Arrow` identically.
    pub column_hints: Vec<ColumnHint>,
    /// Last causal bookmark returned by the server (Bolt `SUCCESS.bookmark`), if any.
    pub last_bookmark: Option<String>,
    /// Non-fatal driver warnings emitted while honoring [`ExecuteOptions`].
    pub warnings: Vec<DriverWarning>,
    /// Whether `summary.execution_time_ms` was reported by the server (even as 0).
    server_time_reported: bool,
}

impl QueryResult {
    /// Creates a new `QueryResult` with the given columns, record batches, and summary.
    pub fn new(columns: Vec<String>, batches: Vec<RecordBatch>, summary: QuerySummary) -> Self {
        Self {
            columns,
            batches,
            summary,
            age_columns: Vec::new(),
            bolt_rows: None,
            result_rows: None,
            column_hints: Vec::new(),
            last_bookmark: None,
            warnings: Vec::new(),
            server_time_reported: false,
        }
    }

    /// Creates a row-backed `QueryResult` without constructing an Apache Arrow [`RecordBatch`].
    ///
    /// Arrow can be materialized lazily later via [`Self::to_record_batch`].
    pub fn from_rows(
        columns: Vec<String>,
        rows: Vec<Vec<ResultValue>>,
        column_hints: Vec<ColumnHint>,
        summary: QuerySummary,
    ) -> Self {
        Self {
            columns,
            batches: Vec::new(),
            summary,
            age_columns: Vec::new(),
            bolt_rows: None,
            result_rows: Some(Arc::new(rows)),
            column_hints,
            last_bookmark: None,
            warnings: Vec::new(),
            server_time_reported: false,
        }
    }

    /// Attaches raw [`BoltValue`] rows for lossless nested entity/container conversion.
    pub fn with_bolt_rows(mut self, rows: Vec<Vec<BoltValue>>) -> Self {
        self.bolt_rows = Some(Arc::new(rows));
        self
    }

    /// Attaches pre-converted [`ResultValue`] rows for zero-copy nested entity/container conversion.
    pub fn with_result_rows(mut self, rows: Vec<Vec<ResultValue>>) -> Self {
        self.result_rows = Some(Arc::new(rows));
        self
    }

    /// Creates an empty `QueryResult` for non-returning mutating queries.
    pub fn empty(summary: QuerySummary) -> Self {
        Self {
            columns: Vec::new(),
            batches: Vec::new(),
            summary,
            age_columns: Vec::new(),
            bolt_rows: None,
            result_rows: None,
            column_hints: Vec::new(),
            last_bookmark: None,
            warnings: Vec::new(),
            server_time_reported: false,
        }
    }

    /// Returns whether the server reported an execution duration for this result.
    ///
    /// `true` even when a reported sub-millisecond duration floors to `0` milliseconds, so
    /// callers can distinguish a sub-millisecond server time from a server that reported
    /// nothing.
    pub fn server_time_reported(&self) -> bool {
        self.server_time_reported
    }

    /// Marks whether the server reported an execution duration for this result.
    #[cfg(any(feature = "bolt", feature = "redis"))]
    pub(crate) fn with_server_time_reported(mut self, reported: bool) -> Self {
        self.server_time_reported = reported;
        self
    }

    /// Returns total row count across batches or retained row buffers in the result.
    pub fn row_count(&self) -> usize {
        if !self.batches.is_empty() {
            self.batches.iter().map(|b| b.num_rows()).sum()
        } else if let Some(ref rows) = self.result_rows {
            rows.len()
        } else if let Some(ref rows) = self.bolt_rows {
            rows.len()
        } else {
            0
        }
    }

    /// Returns `true` if there are no rows in the result.
    pub fn is_empty(&self) -> bool {
        self.row_count() == 0
    }

    /// Returns or lazily materializes a single canonical Arrow [`RecordBatch`].
    ///
    /// Preserves `column_hints` (PostgreSQL OID/typmod, mixed-depth array, and
    /// Apache AGE rules) so lazy materialization from a [`ResultMode::Rows`] result
    /// matches [`ResultMode::Arrow`] identically.
    pub fn to_record_batch(&self) -> Result<Option<RecordBatch>> {
        if !self.batches.is_empty() {
            if self.batches.len() == 1 {
                return Ok(Some(self.batches[0].clone()));
            }
            #[cfg(feature = "arrow")]
            {
                let schema = self.batches[0].schema();
                let concatenated =
                    concat_batches(&schema, &self.batches).map_err(NetError::ArrowError)?;
                return Ok(Some(concatenated));
            }
            #[cfg(not(feature = "arrow"))]
            {
                return Err(NetError::ProtocolError(
                    "Concatenating multiple RecordBatches requires the `arrow` feature".to_string(),
                ));
            }
        }
        if let Some(ref rows) = self.result_rows {
            if self.columns.is_empty() && rows.is_empty() {
                return Ok(None);
            }
            let batch = values_to_record_batch_with_hints(&self.columns, rows, &self.column_hints)?;
            return Ok(Some(batch));
        }
        if !self.columns.is_empty() {
            let batch = values_to_record_batch_with_hints(&self.columns, &[], &self.column_hints)?;
            return Ok(Some(batch));
        }
        Ok(None)
    }

    /// Consolidates multiple Arrow record batches into a single `RecordBatch`.
    #[cfg(feature = "arrow")]
    #[cfg_attr(docsrs, doc(cfg(feature = "arrow")))]
    pub fn into_single_batch(self) -> Result<Option<RecordBatch>> {
        if !self.batches.is_empty() {
            if self.batches.len() == 1 {
                return Ok(Some(self.batches.into_iter().next().unwrap()));
            }
            let schema = self.batches[0].schema();
            let concatenated =
                concat_batches(&schema, &self.batches).map_err(NetError::ArrowError)?;
            return Ok(Some(concatenated));
        }
        if self.result_rows.is_some() || !self.columns.is_empty() {
            return self.to_record_batch();
        }
        Ok(None)
    }
}

/// Validates [`ExecuteOptions`] for backends that rely on the default
/// [`AsyncConnection::execute_with_options`] / `begin_transaction_with_options`
/// implementations (such as in-process mock or embedded backends).
///
/// Semantic options whose silent omission would change query target or causal
/// consistency (`database`, `bookmarks`) fail with [`NetError::UnsupportedOption`],
/// while non-semantic options (`timeout`, `tx_metadata`) emit [`DriverWarning`]s
/// with code `DRIVER_OPTION_IGNORED`.
pub(crate) fn validate_default_execute_options(
    engine: &str,
    options: &ExecuteOptions,
) -> Result<Vec<DriverWarning>> {
    options.validate()?;
    if options
        .cancel
        .as_ref()
        .is_some_and(CancelHandle::is_cancelled)
    {
        return Err(NetError::Cancelled(
            "Operation cancelled before dispatch".to_string(),
        ));
    }

    let mut warnings = Vec::new();
    if options.database.is_some() {
        return Err(NetError::UnsupportedOption(format!(
            "{engine} does not support per-call 'database' routing"
        )));
    }
    if options.bookmarks.is_some() {
        return Err(NetError::UnsupportedOption(format!(
            "{engine} does not support causal consistency bookmarks"
        )));
    }
    if options.timeout.is_some() {
        warnings.push(DriverWarning::option_ignored(
            "timeout",
            engine,
            format!("{engine} backend does not enforce per-call timeouts"),
        ));
    }
    if options
        .tx_metadata
        .as_ref()
        .is_some_and(|meta| !meta.is_empty())
    {
        warnings.push(DriverWarning::option_ignored(
            "tx_metadata",
            engine,
            format!("{engine} backend has no per-call transaction metadata support"),
        ));
    }
    Ok(warnings)
}

/// Abstract asynchronous physical connection to a database.
#[async_trait]
pub trait AsyncConnection: Send + Sync {
    /// Executes a parameterized query string against the active connection.
    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult>;

    /// Executes a parameterized query string with an explicit [`ResultMode`].
    ///
    /// Backends that do not override this fall back to [`Self::execute`].
    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        _mode: ResultMode,
    ) -> Result<QueryResult> {
        self.execute(query, params).await
    }

    /// Executes a parameterized query with an explicit [`ResultMode`] and [`ExecuteOptions`].
    async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let warnings = validate_default_execute_options(self.engine_name(), options)?;
        let mut result = self.execute_with_mode(query, params, mode).await?;
        if !warnings.is_empty() {
            result.warnings.extend(warnings);
        }
        Ok(result)
    }

    /// Executes a single statement using the backend's extended/prepared query protocol when
    /// available, so the server itself rejects multi-statement payloads.
    async fn execute_single_statement_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        self.execute_with_options(query, params, mode, options)
            .await
    }

    /// Returns a short lowercase engine identifier used in option diagnostics.
    fn engine_name(&self) -> &'static str {
        "generic"
    }

    /// Sends a lightweight liveness probe / ping to verify socket connectivity.
    async fn ping(&mut self) -> Result<()>;

    /// Resets the connection state, aborting any active open transactions or buffer states.
    async fn reset(&mut self) -> Result<()>;

    /// Consumes any deferred protocol acknowledgement (for example a Bolt `RESET`
    /// written after a failed query) so the connection is safe to lease again.
    ///
    /// The default implementation has nothing to do. A backend that leaves an
    /// acknowledgement unread must override this and report a failure if the peer
    /// rejected it or the socket failed.
    async fn prepare_for_reuse(&mut self) -> Result<()> {
        Ok(())
    }

    /// Returns `true` if the underlying network socket or stream is currently healthy and open.
    fn is_valid(&self) -> bool;

    /// Returns the server-reported `standard_conforming_strings` setting.
    ///
    /// Non-PostgreSQL backends return `true`; PostgreSQL connections report the
    /// startup parameter value (defaulting to `true` when absent).
    fn standard_conforming_strings(&self) -> bool {
        true
    }

    /// Performs a non-blocking local liveness check without sending any network round-trip.
    ///
    /// Returns `false` if the connection is marked invalid, the peer has closed the socket,
    /// the socket has an error, or unexpected unread data is pending on an idle connection.
    fn is_locally_alive(&self) -> bool {
        self.is_valid()
    }

    /// Returns the negotiated wire protocol version (for example `"5.4"` for Bolt), if available.
    fn protocol_version(&self) -> Option<String> {
        None
    }

    /// Returns server product, version, and negotiated wire protocol metadata, if available.
    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: self.protocol_version(),
            ..Default::default()
        }
    }

    /// Probes whether this connection exposes SQL/PGQ property graph catalogs, when applicable.
    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    async fn pgq_support(&mut self) -> Result<Option<crate::introspect::PgqSupport>> {
        Ok(None)
    }

    /// Returns a previously probed SQL/PGQ capability for this physical connection, if any.
    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    fn cached_pgq_support(&self) -> Option<bool> {
        None
    }

    /// Returns `true` when the underlying transport uses TLS encryption.
    fn is_tls(&self) -> bool {
        false
    }

    /// Returns `true` if the connection is currently inside an explicit transaction block.
    fn is_in_transaction(&self) -> bool;

    /// Returns `true` when a ROLLBACK can still be issued to end the current
    /// transaction. Failed transactions (for example PostgreSQL `INERROR`)
    /// need a rollback even though [`Self::is_in_transaction`] is false.
    fn can_rollback(&self) -> bool {
        self.is_in_transaction()
    }

    /// Gracefully closes the underlying socket and releases server resources.
    async fn close(&mut self) -> Result<()>;

    /// Begins an explicit database transaction on this connection.
    ///
    /// The default implementation reports that the dialect does not support
    /// transactions. Backends that do support them override this method.
    async fn begin_transaction(&mut self) -> Result<()> {
        Err(NetError::TransactionError(
            "This backend does not support transactions".to_string(),
        ))
    }

    /// Begins an explicit database transaction using caller [`ExecuteOptions`].
    ///
    /// Returns any non-fatal [`DriverWarning`]s produced while processing `options`.
    async fn begin_transaction_with_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        let warnings = validate_default_execute_options(self.engine_name(), options)?;
        self.begin_transaction().await?;
        Ok(warnings)
    }

    /// Commits the explicit database transaction currently open on this connection.
    async fn commit_transaction(&mut self) -> Result<()> {
        Err(NetError::TransactionError(
            "This backend does not support transactions".to_string(),
        ))
    }

    /// Rolls back the explicit database transaction currently open on this connection.
    async fn rollback_transaction(&mut self) -> Result<()> {
        Err(NetError::TransactionError(
            "This backend does not support transactions".to_string(),
        ))
    }

    /// Creates a named savepoint inside the active transaction.
    async fn create_savepoint(&mut self, name: &str) -> Result<()> {
        Err(NetError::TransactionError(format!(
            "Savepoint '{name}' is not supported by this backend"
        )))
    }

    /// Rolls the active transaction back to a named savepoint.
    async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        Err(NetError::TransactionError(format!(
            "Savepoint '{name}' is not supported by this backend"
        )))
    }

    /// Releases a named savepoint from the active transaction.
    async fn release_savepoint(&mut self, name: &str) -> Result<()> {
        Err(NetError::TransactionError(format!(
            "Savepoint '{name}' is not supported by this backend"
        )))
    }

    /// Returns `true` when the backend supports real transaction savepoints.
    fn supports_savepoints(&self) -> bool {
        false
    }

    /// Opens a pull-based result stream cursor for `query` using `options`.
    ///
    /// The default implementation executes the query in [`ResultMode::Rows`] and
    /// returns a [`StreamCursor::Buffered`] client-side chunk slicer.
    async fn open_stream(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &StreamOptions,
    ) -> Result<StreamCursor> {
        let fetch_size = options.validate_fetch_size()?;
        let result = self
            .execute_with_mode(query, params, ResultMode::Rows)
            .await?;
        Ok(StreamCursor::from_query_result(result, fetch_size))
    }

    /// Opens a pull-based result stream cursor honoring per-call [`ExecuteOptions`].
    async fn open_stream_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        stream_options: &StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<(StreamCursor, Vec<DriverWarning>)> {
        exec_options.validate()?;
        if exec_options
            .cancel
            .as_ref()
            .is_some_and(CancelHandle::is_cancelled)
        {
            return Err(NetError::Cancelled(
                "Stream cancelled before opening".to_string(),
            ));
        }
        if !exec_options.is_empty() {
            let fetch_size = stream_options.validate_fetch_size()?;
            let mut result = self
                .execute_with_options(query, params, ResultMode::Rows, exec_options)
                .await?;
            let warnings = std::mem::take(&mut result.warnings);
            return Ok((
                StreamCursor::from_query_result(result, fetch_size),
                warnings,
            ));
        }
        let cursor = self.open_stream(query, params, stream_options).await?;
        Ok((cursor, Vec::new()))
    }

    /// Pulls the next bounded chunk of rows from an open [`StreamCursor`], or `Ok(None)` when exhausted.
    async fn next_stream_chunk(
        &mut self,
        cursor: &mut StreamCursor,
    ) -> Result<Option<ResultChunk>> {
        match cursor {
            StreamCursor::Buffered(_) => Ok(cursor.next_buffered_chunk()),
            #[cfg(feature = "bolt")]
            StreamCursor::Bolt(_) => Err(NetError::ProtocolError(
                "Bolt stream cursor passed to non-Bolt connection".to_string(),
            )),
            #[cfg(feature = "postgres")]
            StreamCursor::Postgres(_) => Err(NetError::ProtocolError(
                "PostgreSQL stream cursor passed to non-PostgreSQL connection".to_string(),
            )),
        }
    }

    /// Pulls the next bounded chunk of rows while monitoring an optional [`CancelHandle`].
    async fn next_stream_chunk_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            return Err(NetError::Cancelled(
                "Stream cancelled before next chunk".to_string(),
            ));
        }
        self.next_stream_chunk(cursor).await
    }

    /// Closes an open [`StreamCursor`], discarding any unread server-side rows.
    async fn close_stream(&mut self, cursor: &mut StreamCursor) -> Result<()> {
        match cursor {
            StreamCursor::Buffered(_) => {
                cursor.close_buffered();
                Ok(())
            }
            #[cfg(feature = "bolt")]
            StreamCursor::Bolt(_) => Err(NetError::ProtocolError(
                "Bolt stream cursor passed to non-Bolt connection".to_string(),
            )),
            #[cfg(feature = "postgres")]
            StreamCursor::Postgres(_) => Err(NetError::ProtocolError(
                "PostgreSQL stream cursor passed to non-PostgreSQL connection".to_string(),
            )),
        }
    }

    /// Closes an open [`StreamCursor`] while honoring an optional [`CancelHandle`].
    async fn close_stream_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        _cancel: Option<&CancelHandle>,
    ) -> Result<()> {
        self.close_stream(cursor).await
    }

    /// Returns the most recent causal consistency bookmark seen by this connection, if supported.
    fn last_bookmark(&self) -> Option<&str> {
        None
    }

    /// Timeout applied when closing an active stream cursor (defaults to 5 seconds).
    fn stream_close_timeout(&self) -> std::time::Duration {
        std::time::Duration::from_secs(5)
    }
}

#[async_trait]
impl AsyncConnection for Box<dyn AsyncConnection> {
    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        (**self).execute(query, params).await
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
    ) -> Result<QueryResult> {
        (**self).execute_with_mode(query, params, mode).await
    }

    async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        (**self)
            .execute_with_options(query, params, mode, options)
            .await
    }

    async fn execute_single_statement_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        (**self)
            .execute_single_statement_with_options(query, params, mode, options)
            .await
    }

    fn engine_name(&self) -> &'static str {
        (**self).engine_name()
    }

    fn standard_conforming_strings(&self) -> bool {
        (**self).standard_conforming_strings()
    }

    async fn ping(&mut self) -> Result<()> {
        (**self).ping().await
    }

    async fn reset(&mut self) -> Result<()> {
        (**self).reset().await
    }

    async fn prepare_for_reuse(&mut self) -> Result<()> {
        (**self).prepare_for_reuse().await
    }

    fn is_valid(&self) -> bool {
        (**self).is_valid()
    }

    fn is_locally_alive(&self) -> bool {
        (**self).is_locally_alive()
    }

    fn protocol_version(&self) -> Option<String> {
        (**self).protocol_version()
    }

    fn server_info(&self) -> ServerInfo {
        (**self).server_info()
    }

    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    async fn pgq_support(&mut self) -> Result<Option<crate::introspect::PgqSupport>> {
        (**self).pgq_support().await
    }

    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    fn cached_pgq_support(&self) -> Option<bool> {
        (**self).cached_pgq_support()
    }

    fn is_tls(&self) -> bool {
        (**self).is_tls()
    }

    fn is_in_transaction(&self) -> bool {
        (**self).is_in_transaction()
    }

    fn can_rollback(&self) -> bool {
        (**self).can_rollback()
    }

    async fn close(&mut self) -> Result<()> {
        (**self).close().await
    }

    async fn begin_transaction(&mut self) -> Result<()> {
        (**self).begin_transaction().await
    }

    async fn begin_transaction_with_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        (**self).begin_transaction_with_options(options).await
    }

    async fn commit_transaction(&mut self) -> Result<()> {
        (**self).commit_transaction().await
    }

    async fn rollback_transaction(&mut self) -> Result<()> {
        (**self).rollback_transaction().await
    }

    async fn create_savepoint(&mut self, name: &str) -> Result<()> {
        (**self).create_savepoint(name).await
    }

    async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        (**self).rollback_to_savepoint(name).await
    }

    async fn release_savepoint(&mut self, name: &str) -> Result<()> {
        (**self).release_savepoint(name).await
    }

    fn supports_savepoints(&self) -> bool {
        (**self).supports_savepoints()
    }

    async fn open_stream(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &StreamOptions,
    ) -> Result<StreamCursor> {
        (**self).open_stream(query, params, options).await
    }

    async fn open_stream_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        stream_options: &StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<(StreamCursor, Vec<DriverWarning>)> {
        (**self)
            .open_stream_with_options(query, params, stream_options, exec_options)
            .await
    }

    async fn next_stream_chunk(
        &mut self,
        cursor: &mut StreamCursor,
    ) -> Result<Option<ResultChunk>> {
        (**self).next_stream_chunk(cursor).await
    }

    async fn next_stream_chunk_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        (**self).next_stream_chunk_with_cancel(cursor, cancel).await
    }

    async fn close_stream(&mut self, cursor: &mut StreamCursor) -> Result<()> {
        (**self).close_stream(cursor).await
    }

    async fn close_stream_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<()> {
        (**self).close_stream_with_cancel(cursor, cancel).await
    }

    fn last_bookmark(&self) -> Option<&str> {
        (**self).last_bookmark()
    }

    fn stream_close_timeout(&self) -> std::time::Duration {
        (**self).stream_close_timeout()
    }
}

/// Abstract asynchronous database transaction.
#[async_trait]
pub trait AsyncTransaction: Send + Sync {
    /// Executes a parameterized query within the transaction boundary.
    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult>;

    /// Commits the active transaction to durable storage.
    async fn commit(self: Box<Self>) -> Result<QuerySummary>;

    /// Aborts and rolls back the active transaction.
    async fn rollback(self: Box<Self>) -> Result<()>;
}

/// Factory trait for asynchronously spawning fresh physical database connections.
#[async_trait]
pub trait ConnectionFactory<C: AsyncConnection>: Send + Sync + 'static {
    /// Asynchronously establishes a new connection to the database.
    async fn create(&self) -> Result<C>;
}

/// Function-pointer or closure based connection factory wrapper.
pub struct FnConnectionFactory<F, Fut, C>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C>> + Send + 'static,
    C: AsyncConnection + 'static,
{
    factory_fn: F,
    _phantom: std::marker::PhantomData<fn() -> (Fut, C)>,
}

impl<F, Fut, C> FnConnectionFactory<F, Fut, C>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C>> + Send + 'static,
    C: AsyncConnection + 'static,
{
    /// Creates a new connection factory from an asynchronous closure.
    pub fn new(factory_fn: F) -> Self {
        Self {
            factory_fn,
            _phantom: std::marker::PhantomData,
        }
    }
}

#[async_trait]
impl<F, Fut, C> ConnectionFactory<C> for FnConnectionFactory<F, Fut, C>
where
    F: Fn() -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C>> + Send + 'static,
    C: AsyncConnection + 'static,
{
    async fn create(&self) -> Result<C> {
        (self.factory_fn)().await
    }
}

/// Resolves the effective read-only mode for one operation.
///
/// A caller may only make an operation stricter: requesting read-only inside an
/// existing read-write transaction cannot be enforced by the wire protocol, so it
/// is rejected instead of silently ignored. Requesting read-write on a read-only
/// connection is ignored and the connection stays read-only.
pub fn resolve_read_only_mode(
    connection_read_only: bool,
    in_transaction: bool,
    requested: Option<bool>,
) -> Result<bool> {
    if requested == Some(true) && in_transaction && !connection_read_only {
        return Err(NetError::ReadOnlyViolation(
            "cannot enforce per-call read-only mode inside an existing read-write transaction"
                .to_string(),
        ));
    }
    Ok(connection_read_only || requested == Some(true))
}

/// High-level asynchronous database engine interface.
#[async_trait]
pub trait AsyncEngine: Send + Sync {
    /// Executes a parameterized query using an automatically leased connection from the engine's pool.
    async fn execute(
        &self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult>;

    /// Returns the engine's health status and connection pool statistics.
    async fn ping(&self) -> Result<()>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::arrow::EmptyColumnKind;
    use arrow_array::cast::AsArray;
    use arrow_schema::DataType;

    #[test]
    fn result_mode_default_is_arrow() {
        assert_eq!(ResultMode::default(), ResultMode::Arrow);
    }

    #[test]
    fn per_call_read_only_can_only_tighten() {
        assert!(!resolve_read_only_mode(false, false, None).unwrap());
        assert!(resolve_read_only_mode(false, false, Some(true)).unwrap());
        assert!(resolve_read_only_mode(true, false, Some(false)).unwrap());
        assert!(resolve_read_only_mode(true, true, Some(true)).unwrap());
        let err = resolve_read_only_mode(false, true, Some(true)).unwrap_err();
        assert!(matches!(err, NetError::ReadOnlyViolation(_)));
    }

    #[test]
    fn query_result_from_rows_tracks_row_count_and_materializes_lazily() {
        let res = QueryResult::from_rows(
            vec!["id".to_string(), "name".to_string()],
            vec![
                vec![ResultValue::Int(1), ResultValue::Str("a".into())],
                vec![ResultValue::Int(2), ResultValue::Str("b".into())],
            ],
            vec![
                ColumnHint::PgEmptyTyped(EmptyColumnKind::Int),
                ColumnHint::PgEmptyTyped(EmptyColumnKind::Str),
            ],
            QuerySummary::empty(),
        );
        assert!(res.batches.is_empty());
        assert_eq!(res.row_count(), 2);
        assert!(!res.is_empty());

        let batch = res.to_record_batch().unwrap().expect("lazy batch");
        assert_eq!(batch.num_rows(), 2);
        assert_eq!(
            batch
                .column(0)
                .as_primitive::<arrow_array::types::Int64Type>()
                .value(1),
            2
        );
        assert_eq!(batch.column(1).as_string::<i32>().value(0), "a");

        #[cfg(feature = "arrow")]
        {
            let via_into = res.into_single_batch().unwrap().expect("into_single_batch");
            assert_eq!(via_into, batch);
        }
    }

    #[test]
    fn query_result_from_rows_preserves_zero_row_typed_pg_schema() {
        let typmod_10_2 = ((10 << 16) | 2) + 4;
        let res = QueryResult::from_rows(
            vec!["id".to_string(), "price".to_string(), "tags".to_string()],
            Vec::new(),
            vec![
                ColumnHint::PgEmptyTyped(EmptyColumnKind::Uuid),
                ColumnHint::PgDecimal {
                    typmod: Some(typmod_10_2),
                },
                ColumnHint::PgArray {
                    depth: 1,
                    elem_hint: Box::new(ColumnHint::PgEmptyTyped(EmptyColumnKind::Int)),
                },
            ],
            QuerySummary::empty(),
        );
        assert_eq!(res.row_count(), 0);
        assert!(res.is_empty());
        let batch = res.to_record_batch().unwrap().expect("typed empty batch");
        assert_eq!(batch.num_rows(), 0);
        let schema = batch.schema();
        assert_eq!(schema.field(0).data_type(), &DataType::FixedSizeBinary(16));
        assert_eq!(schema.field(1).data_type(), &DataType::Decimal128(38, 2));
        assert!(matches!(schema.field(2).data_type(), DataType::List(_)));
    }

    #[test]
    fn query_result_from_rows_empty_columns_returns_none_batch() {
        let res = QueryResult::from_rows(Vec::new(), Vec::new(), Vec::new(), QuerySummary::empty());
        assert_eq!(res.row_count(), 0);
        assert!(res.to_record_batch().unwrap().is_none());
        #[cfg(feature = "arrow")]
        assert!(res.into_single_batch().unwrap().is_none());
    }
}
