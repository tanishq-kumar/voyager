//! PostgreSQL physical asynchronous connection engine implementing [`AsyncConnection`].

use arrow_array::Array;
use async_trait::async_trait;
use bytes::BytesMut;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tracing::debug;

use crate::cancel::CancelHandle;
use crate::config::Auth;
use crate::engine::{
    AsyncConnection, DriverWarning, ExecuteOptions, NotificationPosition, QueryNotification,
    QueryResult, QuerySummary, ResultMode, ServerInfo,
};
use crate::error::{DatabaseErrorDetails, NetError, Result};
use crate::params::ParamValue;
use crate::postgres::agtype::{
    PgRowDecoder, pg_column_needs_type_name,
    rows_to_record_batch_with_column_metadata_types_and_bolt_rows,
};
use crate::postgres::auth::{ScramClient, compute_md5_password};
use crate::postgres::codec::{
    DEFAULT_READ_BUFFER_CAPACITY, read_backend_message, write_execute_flush,
    write_frontend_message, write_frontend_messages, write_startup_message,
};
use crate::postgres::message::{
    AuthenticationRequest, BackendMessage, FrontendMessage, PgDiagnostic, StartupMessage,
    TransactionStatus,
};
use crate::postgres::params::{
    PreparedPostgresStatement, SqlGuardViolation, prepare_postgres_statement_with_scs,
};
use crate::stream::{ResultChunk, StreamCursor, StreamOptions};
use crate::tls::{NetStream, SslMode, SslNegotiation, TlsOptions};
use crate::uri::ParsedUri;
use crate::value::arrow::ColumnHint;

/// Default number of named prepared statements cached per connection.
pub const DEFAULT_PREPARED_STATEMENT_CACHE_SIZE: usize = 128;

/// URI parameter that overrides [`DEFAULT_PREPARED_STATEMENT_CACHE_SIZE`].
pub const PREPARED_STATEMENT_CACHE_SIZE_PARAM: &str = "prepared_statement_cache_size";

/// SQLSTATE returned when a named statement is no longer known to the server.
const SQLSTATE_INVALID_STATEMENT_NAME: &str = "26000";
/// SQLSTATE returned when a re-planned statement would change its result type.
const SQLSTATE_CACHED_PLAN_RESULT_TYPE_CHANGED: &str = "0A000";
/// SQLSTATE returned for syntax errors or multi-statement strings in `Parse`.
const SQLSTATE_SYNTAX_ERROR: &str = "42601";

/// Cache key for a named prepared statement: its SQL text and parameter type OIDs.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct StatementKey {
    sql: String,
    parameter_oids: Vec<i32>,
}

impl StatementKey {
    fn new(prepared: &PreparedPostgresStatement) -> Self {
        Self {
            sql: prepared.statement.clone(),
            parameter_oids: prepared.parameter_oids.clone(),
        }
    }
}

/// One cached named statement plus its LRU bookkeeping.
struct PreparedStatementCache {
    capacity: usize,
    next_name: u64,
    entries: HashMap<StatementKey, String>,
    order: VecDeque<StatementKey>,
}

/// Outcome of looking a statement up in the cache.
struct CachedStatementPlan {
    /// Server-side statement name (`""` for the unnamed statement).
    name: String,
    /// Whether `Parse` must be sent for this request.
    needs_parse: bool,
    /// A cached statement that was evicted and must be closed.
    evicted: Option<String>,
}

impl PreparedStatementCache {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            next_name: 0,
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn next_cached_name(&mut self) -> String {
        let name = format!("voyager_stmt_{}", self.next_name);
        self.next_name += 1;
        name
    }

    fn touch(&mut self, key: &StatementKey) {
        if let Some(position) = self.order.iter().position(|candidate| candidate == key) {
            self.order.remove(position);
        }
        self.order.push_back(key.clone());
    }

    /// Looks up `key`, inserting a freshly named statement on a miss.
    fn acquire(&mut self, key: &StatementKey) -> CachedStatementPlan {
        if self.capacity == 0 {
            return CachedStatementPlan {
                name: String::new(),
                needs_parse: true,
                evicted: None,
            };
        }
        if let Some(name) = self.entries.get(key).cloned() {
            self.touch(key);
            return CachedStatementPlan {
                name,
                needs_parse: false,
                evicted: None,
            };
        }
        self.insert_fresh(key)
    }

    /// Removes any entry for `key` and inserts a new named statement (used after invalidation).
    fn acquire_fresh(&mut self, key: &StatementKey) -> CachedStatementPlan {
        self.remove(key);
        if self.capacity == 0 {
            return CachedStatementPlan {
                name: String::new(),
                needs_parse: true,
                evicted: None,
            };
        }
        self.insert_fresh(key)
    }

    fn insert_fresh(&mut self, key: &StatementKey) -> CachedStatementPlan {
        let mut evicted = None;
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(name) = self.entries.remove(&oldest) {
                evicted = Some(name);
                break;
            }
        }
        let name = self.next_cached_name();
        self.entries.insert(key.clone(), name.clone());
        self.order.push_back(key.clone());
        CachedStatementPlan {
            name,
            needs_parse: true,
            evicted,
        }
    }

    fn remove(&mut self, key: &StatementKey) -> Option<String> {
        let removed = self.entries.remove(key);
        if removed.is_some()
            && let Some(position) = self.order.iter().position(|candidate| candidate == key)
        {
            self.order.remove(position);
        }
        removed
    }
}

/// Batched declared-type-name lookup (`pg_catalog.format_type`) shared by the
/// simple-query and streaming paths.
struct PgTypeLookup {
    oids: Vec<u32>,
}

impl PgTypeLookup {
    /// Selects the deduplicated OIDs that are not already cached.
    fn missing(cache: &HashMap<u32, Arc<str>>, oids: &[u32]) -> Option<Self> {
        let mut missing: Vec<u32> = oids
            .iter()
            .copied()
            .filter(|oid| !cache.contains_key(oid))
            .collect();
        missing.sort_unstable();
        missing.dedup();
        (!missing.is_empty()).then_some(Self { oids: missing })
    }

    /// Builds the one-shot catalog query; `format_type` needs no table privilege,
    /// accepts any OID (including above `i32::MAX`), and returns `???` for an
    /// unknown OID.
    fn sql(&self) -> String {
        let oid_list = self
            .oids
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "SELECT o::bigint, pg_catalog.format_type(o, NULL) FROM unnest('{{{oid_list}}}'::oid[]) AS t(o)"
        )
    }

    /// Stores one looked-up name, ignoring `???` and out-of-range OIDs.
    fn record_row(&self, names: &mut HashMap<u32, Arc<str>>, oid: i64, name: &str) {
        if name == "???" {
            return;
        }
        if let Ok(oid) = u32::try_from(oid) {
            names.insert(oid, Arc::from(name));
        }
    }

    fn record_batch(&self, names: &mut HashMap<u32, Arc<str>>, batch: &arrow_array::RecordBatch) {
        let Some(oid_col) = batch
            .column(0)
            .as_any()
            .downcast_ref::<arrow_array::Int64Array>()
        else {
            return;
        };
        let Some(name_col) = batch
            .column(1)
            .as_any()
            .downcast_ref::<arrow_array::StringArray>()
        else {
            return;
        };
        for row in 0..batch.num_rows() {
            if oid_col.is_null(row) || name_col.is_null(row) {
                continue;
            }
            self.record_row(names, oid_col.value(row), name_col.value(row));
        }
    }

    fn record_text_row(
        &self,
        names: &mut HashMap<u32, Arc<str>>,
        oid_text: Option<&str>,
        name_text: Option<&str>,
    ) {
        if let (Some(oid_text), Some(name)) = (oid_text, name_text)
            && let Ok(oid) = oid_text.parse::<i64>()
        {
            self.record_row(names, oid, name);
        }
    }

    fn commit(&self, cache: &mut HashMap<u32, Arc<str>>, names: HashMap<u32, Arc<str>>) {
        cache.extend(names);
    }
}

/// PostgreSQL / Apache AGE wire-protocol cursor state for an active named-portal stream.
#[derive(Debug)]
pub struct PostgresStreamCursor {
    pub(crate) portal_name: String,
    pub(crate) columns: Arc<[String]>,
    pub(crate) column_hints: Arc<[ColumnHint]>,
    pub(crate) summary: QuerySummary,
    pub(crate) decoder: PgRowDecoder,
    pub(crate) fetch_size: i32,
    pub(crate) execute_in_flight: bool,
    pub(crate) has_more: bool,
    pub(crate) finished: bool,
    pub(crate) failed: bool,
    pub(crate) wire_clean: bool,
    pub(crate) cancelled_mid_read: bool,
    pub(crate) prefetched_chunk: Option<Box<ResultChunk>>,
    pub(crate) start_time: Instant,
    pub(crate) query_timeout: Option<Duration>,
    pub(crate) read_only_tx: bool,
    pub(crate) statement: String,
    pub(crate) sent_statement: String,
}

impl PostgresStreamCursor {
    /// Returns `true` when no wire frames or open server portal remain pending.
    pub fn is_wire_clean(&self) -> bool {
        self.wire_clean
    }

    /// Returns `true` once the stream reached completion, close, or failure.
    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Returns the projected column names for this stream.
    pub fn columns(&self) -> &Arc<[String]> {
        &self.columns
    }

    /// Returns per-column Arrow conversion hints for this stream.
    pub fn column_hints(&self) -> &Arc<[ColumnHint]> {
        &self.column_hints
    }

    /// Returns the query execution summary accumulated so far.
    pub fn summary(&self) -> &QuerySummary {
        &self.summary
    }

    fn new(
        portal_name: String,
        decoder: PgRowDecoder,
        summary: QuerySummary,
        fetch_size: i32,
        start_time: Instant,
        query_timeout: Option<Duration>,
        statement: String,
    ) -> Self {
        let columns = decoder.columns_arc();
        let column_hints = decoder.column_hints_arc();
        Self {
            portal_name,
            columns,
            column_hints,
            summary,
            decoder,
            fetch_size,
            execute_in_flight: false,
            has_more: false,
            finished: false,
            failed: false,
            wire_clean: false,
            cancelled_mid_read: false,
            prefetched_chunk: None,
            start_time,
            query_timeout,
            read_only_tx: false,
            statement,
            sent_statement: String::new(),
        }
    }

    fn with_sent_statement(mut self, sent_statement: String) -> Self {
        self.sent_statement = sent_statement;
        self
    }

    fn streaming(mut self, execute_in_flight: bool) -> Self {
        self.execute_in_flight = execute_in_flight;
        self.has_more = true;
        self
    }

    fn completed(mut self, wire_clean: bool) -> Self {
        self.finished = true;
        self.wire_clean = wire_clean;
        self
    }

    fn prefetch(mut self) -> Self {
        self.prefetched_chunk = self.decoder.take_chunk().map(Box::new);
        self
    }

    fn refresh_metadata(&mut self) {
        self.columns = self.decoder.columns_arc();
        self.column_hints = self.decoder.column_hints_arc();
    }

    fn mark_failed_broken(&mut self) {
        self.execute_in_flight = false;
        self.has_more = false;
        self.finished = true;
        self.failed = true;
        self.wire_clean = false;
        self.cancelled_mid_read = false;
    }
}

/// Asynchronous physical connection to a PostgreSQL database server or Apache AGE instance.
pub struct PostgresConnection {
    stream: NetStream,
    socket_probe: Option<std::net::TcpStream>,
    read_buf: BytesMut,
    write_buf: BytesMut,
    uri: ParsedUri,
    server_parameters: HashMap<String, String>,
    backend_pid: i32,
    secret_key: i32,
    transaction_status: TransactionStatus,
    is_broken: bool,
    has_active_portal: bool,
    next_portal_id: u64,
    is_age_initialized: bool,
    agtype_oid: Option<i32>,
    /// Declared PostgreSQL type names cached per connection for unrecognised OIDs.
    pg_type_names: HashMap<u32, Arc<str>>,
    query_timeout: Option<std::time::Duration>,
    last_command_tag: Option<String>,
    prepared_statements: PreparedStatementCache,
    /// Enforce wire-level read-only transactions (`default_transaction_read_only=on` and `BEGIN TRANSACTION READ ONLY`).
    read_only: bool,
    pgq_supported: Option<bool>,
}

/// Rejects semicolon-separated statements on the public `execute()` paths.
///
/// The extended query protocol already rejects multi-statement strings, but the
/// simple-query path used for parameterless SQL does not. Checking the same
/// PostgreSQL lexical rules before dispatch keeps both result modes consistent
/// without trying to merge or return several result sets. The connection's
/// `standard_conforming_strings` setting decides whether a backslash escapes a
/// quote, so a single string containing `\';` is not split into two statements
/// on a server that reports `off`.
fn reject_multiple_statements(
    query: &str,
    operation: &str,
    standard_conforming_strings: bool,
) -> Result<()> {
    let mut statements = 0usize;
    let mut has_error = false;
    for statement in voyager_lex::split_statements(
        query,
        voyager_lex::DialectConfig::sql_postgres(standard_conforming_strings),
    ) {
        has_error |= statement.has_error;
        if statement.has_code {
            statements += 1;
        }
    }
    if has_error
        && let Some(message) = crate::postgres::params::unterminated_query_text_message(
            query,
            standard_conforming_strings,
        )
    {
        return Err(NetError::UnterminatedQueryText(message));
    }
    if statements <= 1 {
        return Ok(());
    }
    let message = format!(
        "ERROR: cannot insert multiple commands into a prepared statement (SQLSTATE 42601) ({operation} accepts a single SQL statement)"
    );
    let details = DatabaseErrorDetails::new(message)
        .with_statement(query)
        .with_hint(
            "Split the SQL into one execute() call per statement, or run multi-statement scripts through the migration runner".to_string(),
        );
    Err(NetError::DatabaseError(Box::new(details)))
}

fn pg_diag_to_error(diag: &PgDiagnostic, statement: Option<&str>) -> NetError {
    pg_diag_to_error_remapped(diag, statement, None, true)
}

fn pg_diag_to_error_remapped(
    diag: &PgDiagnostic,
    statement: Option<&str>,
    sent_statement: Option<&str>,
    standard_conforming_strings: bool,
) -> NetError {
    if diag.code == "25006"
        || crate::circuit::is_read_only_rejection(Some(diag.code.as_str()), &diag.message)
    {
        return NetError::ReadOnlyViolation(diag.format_error());
    }
    let Some(statement) = statement else {
        return NetError::ProtocolError(diag.format_error());
    };
    let mut details = DatabaseErrorDetails::new(diag.format_error()).with_statement(statement);
    if let Some(hint) = diag.hint.as_deref().filter(|hint| !hint.is_empty()) {
        details = details.with_hint(hint);
    }
    if let Some(raw_offset) = diag
        .position
        .as_deref()
        .and_then(|position| position.parse::<u64>().ok())
        .map(|offset| offset.saturating_sub(1))
    {
        let remapped = match sent_statement {
            Some(sent) if sent != statement => crate::postgres::params::remap_offset_to_original(
                statement,
                sent,
                raw_offset,
                standard_conforming_strings,
            ),
            _ => Some(raw_offset),
        };
        if let Some(offset) = remapped {
            details = details.with_position(NotificationPosition {
                offset: Some(offset),
                line: None,
                column: None,
            });
        }
    }
    NetError::DatabaseError(Box::new(details))
}

/// The 8-byte SSLRequest packet: length 8 and the request code 80877103.
const SSL_REQUEST: [u8; 8] = [0, 0, 0, 8, 0x04, 0xD2, 0x16, 0x2F];
const PG_CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
struct PgWireCancelState {
    write_started: bool,
    write_finished: bool,
    needs_sync: bool,
    active_portal: Option<String>,
    pending_statement_key: Option<StatementKey>,
}

/// Sends a plaintext PostgreSQL out-of-band `CancelRequest` packet (`16` bytes:
/// length `16`, request code `80877102`, `backend_pid`, `secret_key`) on a new TCP socket.
pub(crate) async fn send_pg_cancel_request(
    addr: &str,
    backend_pid: i32,
    secret_key: i32,
) -> Result<()> {
    if backend_pid == 0 {
        return Ok(());
    }
    let mut pkt = [0u8; 16];
    pkt[0..4].copy_from_slice(&16i32.to_be_bytes());
    pkt[4..8].copy_from_slice(&80877102i32.to_be_bytes());
    pkt[8..12].copy_from_slice(&backend_pid.to_be_bytes());
    pkt[12..16].copy_from_slice(&secret_key.to_be_bytes());

    let mut tcp = tokio::time::timeout(Duration::from_secs(2), TcpStream::connect(addr))
        .await
        .map_err(|_| {
            NetError::Timeout(format!("Timed out connecting to {addr} for CancelRequest"))
        })?
        .map_err(|e| NetError::ConnectionFailed(format!("CancelRequest connect failed: {e}")))?;
    tcp.write_all(&pkt).await.map_err(NetError::IoError)?;
    tcp.flush().await.map_err(NetError::IoError)?;
    let _ = tcp.shutdown().await;
    Ok(())
}

macro_rules! await_pg_cancellable {
    ($cancel:expr, $effective_timeout:expr, $label:expr, $io_expr:expr) => {{
        let deadline = $effective_timeout.map(|d| tokio::time::Instant::now() + d);
        enum RaceBreak {
            Cancelled,
            TimedOut,
            Done,
        }
        let mut io_res = None;
        let race_break = {
            let io_fut = $io_expr;
            tokio::pin!(io_fut);
            let cancel_fut = async {
                match $cancel {
                    Some(c) => c.cancelled().await,
                    None => std::future::pending().await,
                }
            };
            let sleep_fut = async {
                match deadline {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                biased;
                _ = cancel_fut => RaceBreak::Cancelled,
                _ = sleep_fut => RaceBreak::TimedOut,
                res = &mut io_fut => {
                    io_res = Some(res);
                    RaceBreak::Done
                }
            }
        };
        match race_break {
            RaceBreak::Done => Ok(io_res.expect("io_fut resolved")),
            RaceBreak::Cancelled => Err(NetError::Cancelled(format!("{} cancelled", $label))),
            RaceBreak::TimedOut => Err(NetError::Timeout(format!(
                "{} timed out after {:?}",
                $label,
                $effective_timeout.expect("timeout present")
            ))),
        }
    }};
}

/// Whether bytes are already waiting on the socket. The check is a non-blocking `peek` on the
/// socket itself, so it does not depend on the runtime's cached readiness.
fn has_pending_data(tcp: TcpStream) -> Result<(TcpStream, bool)> {
    let socket = tcp.into_std()?;
    let pending = matches!(socket.peek(&mut [0u8; 1]), Ok(n) if n > 0);
    Ok((TcpStream::from_std(socket)?, pending))
}

/// Appends `detail` to the message of an error.
fn append_detail(error: NetError, detail: &str) -> NetError {
    match error {
        NetError::ConnectionFailed(m) => NetError::ConnectionFailed(format!("{m} {detail}")),
        NetError::AuthenticationFailed(m) => {
            NetError::AuthenticationFailed(format!("{m} {detail}"))
        }
        NetError::Timeout(m) => NetError::Timeout(format!("{m} {detail}")),
        NetError::ProtocolError(m) => NetError::ProtocolError(format!("{m} {detail}")),
        NetError::TlsError(m) => NetError::TlsError(format!("{m} {detail}")),
        NetError::Closed(m) => NetError::Closed(format!("{m} {detail}")),
        NetError::ExecutionError(m) => NetError::ExecutionError(format!("{m} {detail}")),
        NetError::IoError(e) => NetError::ConnectionFailed(format!(
            "Failed to connect to PostgreSQL host: {e} {detail}"
        )),
        other => other,
    }
}

impl PostgresConnection {
    /// Asynchronously establishes a new connection to PostgreSQL / Apache AGE based on the parsed URI.
    ///
    /// TLS follows libpq's `sslmode` (see [`SslMode`]): `disable`, `allow`, `prefer`,
    /// `require`, `verify-ca`, `verify-full`, with `sslrootcert`, `sslcert` and `sslkey`.
    /// Only `prefer` continues in plaintext when the server answers the SSLRequest with `N`.
    /// `sslnegotiation=direct` (PostgreSQL 17+) starts TLS without an SSLRequest.
    pub async fn connect(uri: &ParsedUri) -> Result<Self> {
        Self::connect_with_tls(uri, &TlsOptions::new()).await
    }

    /// Like [`connect`](Self::connect), with explicit Apache AGE intent carried
    /// separately from the URI.
    pub async fn connect_with_age(uri: &ParsedUri, age: bool) -> Result<Self> {
        Self::connect_with_tls_and_age(uri, &TlsOptions::new(), age).await
    }

    /// Like [`connect`](Self::connect), with TLS options that win over the URI parameters.
    pub async fn connect_with_tls(uri: &ParsedUri, tls_options: &TlsOptions) -> Result<Self> {
        Self::connect_with_tls_and_age(uri, tls_options, false).await
    }

    /// Like [`connect_with_tls`](Self::connect_with_tls), with explicit Apache AGE intent
    /// carried separately from the URI.
    pub async fn connect_with_tls_and_age(
        uri: &ParsedUri,
        tls_options: &TlsOptions,
        age: bool,
    ) -> Result<Self> {
        Self::connect_with_tls_age_and_read_only(uri, tls_options, age, false).await
    }

    /// Like [`connect_with_tls_and_age`](Self::connect_with_tls_and_age), with wire-level
    /// read-only enforcement via startup parameter `default_transaction_read_only=on`.
    pub async fn connect_with_tls_age_and_read_only(
        uri: &ParsedUri,
        tls_options: &TlsOptions,
        age: bool,
        read_only: bool,
    ) -> Result<Self> {
        let ssl_mode = SslMode::from_uri(uri)?;
        let negotiation = SslNegotiation::from_uri(uri, ssl_mode)?;
        if ssl_mode.may_use_tls() && !crate::tls::TLS_AVAILABLE {
            return Err(crate::tls::tls_unavailable(uri.protocol, &uri.host));
        }
        let tls_options = tls_options.clone().or(TlsOptions::from_params(&uri.params));
        let timeout_secs = uri
            .params
            .get("connect_timeout")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5);
        let timeout_dur = std::time::Duration::from_secs(timeout_secs);
        match tokio::time::timeout(
            timeout_dur,
            Self::connect_raw(uri, ssl_mode, negotiation, &tls_options, age, read_only),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(NetError::Timeout(format!(
                "Connection or handshake to PostgreSQL host at {} timed out after {:?}",
                uri.socket_addr(),
                timeout_dur
            ))),
        }
    }

    /// Returns whether the connection is encrypted with TLS.
    pub fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    async fn connect_raw(
        uri: &ParsedUri,
        ssl_mode: SslMode,
        negotiation: SslNegotiation,
        tls: &TlsOptions,
        age: bool,
        read_only: bool,
    ) -> Result<Self> {
        if ssl_mode == SslMode::Allow {
            // libpq `allow`: plaintext first; any failure of that attempt (rejected
            // startup, closed or reset connection, ...) retries with TLS.
            return match Self::connect_once(uri, ssl_mode, negotiation, tls, false, age, read_only)
                .await
            {
                Err(plaintext_error) => {
                    debug!(
                        "plaintext attempt failed ({plaintext_error}); retrying with TLS (sslmode=allow)"
                    );
                    Self::connect_once(uri, ssl_mode, negotiation, tls, true, age, read_only)
                        .await
                        .map_err(|tls_error| {
                            append_detail(
                                tls_error,
                                &format!(
                                    "after the plaintext attempt failed (sslmode=allow): {plaintext_error}"
                                ),
                            )
                        })
                }
                ok => ok,
            };
        }
        Self::connect_once(
            uri,
            ssl_mode,
            negotiation,
            tls,
            ssl_mode.requests_tls_first(),
            age,
            read_only,
        )
        .await
    }

    /// Starts TLS right away, without an SSLRequest (`sslnegotiation=direct`, PostgreSQL 17+),
    /// offering the ALPN protocol `postgresql` and requiring the server to select it.
    async fn direct_tls(
        tcp: TcpStream,
        uri: &ParsedUri,
        ssl_mode: SslMode,
        tls: &TlsOptions,
    ) -> Result<NetStream> {
        let verification = ssl_mode.verification(tls.ca_file.is_some());
        crate::tls::upgrade_with_alpn(
            tcp,
            uri.protocol,
            &uri.host,
            verification,
            tls,
            Some(SslNegotiation::ALPN),
        )
        .await
        .map_err(|error| {
            append_detail(
                error,
                "(sslnegotiation=direct needs PostgreSQL 17 or later; older servers need sslnegotiation=postgres)",
            )
        })
    }

    /// Sends an SSLRequest and starts TLS on `S`, continues in plaintext on `N` for `prefer`,
    /// and fails otherwise.
    async fn negotiate_tls(
        mut tcp: TcpStream,
        uri: &ParsedUri,
        ssl_mode: SslMode,
        tls: &TlsOptions,
    ) -> Result<NetStream> {
        tcp.write_all(&SSL_REQUEST).await?;
        tcp.flush().await?;
        // Read whatever has arrived: the reply is one byte, and anything after it that the
        // server sent before the TLS handshake (or the plaintext startup) is rejected, as
        // libpq does, so injected bytes are never taken as part of the session.
        let mut reply = [0u8; 64];
        let received = tcp.read(&mut reply).await.map_err(|e| {
            NetError::ConnectionFailed(format!(
                "PostgreSQL host at {} closed the connection after SSLRequest: {e}",
                uri.socket_addr()
            ))
        })?;
        if received == 0 {
            return Err(NetError::ConnectionFailed(format!(
                "PostgreSQL host at {} closed the connection after SSLRequest: early eof",
                uri.socket_addr()
            )));
        }
        let (tcp, pending) = has_pending_data(tcp)?;
        if matches!(reply[0], b'S' | b'N') && (received > 1 || pending) {
            return Err(NetError::ProtocolError(format!(
                "PostgreSQL host at {} sent unexpected data after its SSLRequest reply '{}' (before the TLS handshake); refusing the connection, it may have been tampered with",
                uri.socket_addr(),
                char::from(reply[0])
            )));
        }
        match reply[0] {
            b'S' => {
                let verification = ssl_mode.verification(tls.ca_file.is_some());
                crate::tls::upgrade(tcp, uri.protocol, &uri.host, verification, tls).await
            }
            b'N' if ssl_mode.accepts_plaintext_fallback() => {
                debug!(
                    "PostgreSQL host at {} does not support TLS; continuing in plaintext (sslmode=prefer)",
                    uri.socket_addr()
                );
                Ok(NetStream::Plain(tcp))
            }
            b'N' => Err(NetError::TlsError(format!(
                "PostgreSQL host at {} does not support TLS (it answered the SSLRequest with 'N'), but sslmode={} requires it",
                uri.socket_addr(),
                ssl_mode.as_str()
            ))),
            other => Err(NetError::ProtocolError(format!(
                "unexpected reply 0x{other:02x} to SSLRequest from PostgreSQL host at {}",
                uri.socket_addr()
            ))),
        }
    }

    async fn connect_once(
        uri: &ParsedUri,
        ssl_mode: SslMode,
        negotiation: SslNegotiation,
        tls: &TlsOptions,
        use_tls: bool,
        age: bool,
        read_only: bool,
    ) -> Result<Self> {
        let socket_addr = uri.socket_addr();
        let (stream, socket_probe) = crate::tls::connect_tcp(&socket_addr).await.map_err(|e| {
            NetError::ConnectionFailed(format!(
                "Failed to connect to PostgreSQL host at {}: {}",
                socket_addr, e
            ))
        })?;

        let stream = if use_tls && negotiation == SslNegotiation::Direct {
            Self::direct_tls(stream, uri, ssl_mode, tls).await?
        } else if use_tls {
            Self::negotiate_tls(stream, uri, ssl_mode, tls).await?
        } else {
            NetStream::Plain(stream)
        };

        let query_timeout = uri
            .params
            .get("query_timeout")
            .and_then(|s| s.parse::<u64>().ok())
            .map(std::time::Duration::from_secs)
            .or(Some(std::time::Duration::from_secs(30)));

        let prepared_statement_cache_size = uri
            .params
            .get(PREPARED_STATEMENT_CACHE_SIZE_PARAM)
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_PREPARED_STATEMENT_CACHE_SIZE);

        let mut conn = Self {
            stream,
            socket_probe: Some(socket_probe),
            read_buf: BytesMut::with_capacity(DEFAULT_READ_BUFFER_CAPACITY),
            write_buf: BytesMut::with_capacity(256),
            uri: uri.clone(),
            server_parameters: HashMap::new(),
            backend_pid: 0,
            secret_key: 0,
            transaction_status: TransactionStatus::Idle,
            is_broken: false,
            has_active_portal: false,
            next_portal_id: 0,
            is_age_initialized: false,
            agtype_oid: None,
            pg_type_names: HashMap::new(),
            query_timeout,
            last_command_tag: None,
            prepared_statements: PreparedStatementCache::new(prepared_statement_cache_size),
            read_only,
            pgq_supported: None,
        };

        // Perform protocol handshake & authentication
        conn.handshake().await?;

        // If the caller, target protocol or parameters indicate Apache AGE, initialize AGE extension
        if age || uri.uses_age() {
            conn.init_age().await?;
        }

        Ok(conn)
    }

    /// Performs PostgreSQL Frontend/Backend Protocol v3.0 startup and authentication handshake.
    async fn handshake(&mut self) -> Result<()> {
        let username = match &self.uri.auth {
            Auth::Basic { username, .. } => username.clone(),
            _ => "postgres".to_string(),
        };

        let password = match &self.uri.auth {
            Auth::Basic { password, .. } => password.clone(),
            _ => String::new(),
        };

        let database = self.uri.database.as_deref().unwrap_or("postgres");
        let mut startup = StartupMessage::new(&username, Some(database));
        if self.read_only {
            startup.parameters.insert(
                "default_transaction_read_only".to_string(),
                "on".to_string(),
            );
        }

        write_startup_message(&mut self.stream, &startup).await?;

        let mut scram_client: Option<ScramClient> = None;
        let mut scram_verified = false;
        let mut auth_ok = false;

        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::Authentication(auth_req) => match auth_req {
                    AuthenticationRequest::Ok => {
                        if scram_client.is_some() && !scram_verified {
                            return Err(NetError::AuthenticationFailed(
                                "PostgreSQL server sent AuthenticationOk before completing SCRAM-SHA-256 SASLFinal verification".to_string(),
                            ));
                        }
                        auth_ok = true;
                    }
                    AuthenticationRequest::CleartextPassword => {
                        if password.as_bytes().contains(&0) {
                            return Err(NetError::AuthenticationFailed(
                                "PostgreSQL password must not contain interior NUL bytes"
                                    .to_string(),
                            ));
                        }
                        let mut pwd_bytes = password.as_bytes().to_vec();
                        pwd_bytes.push(0);
                        write_frontend_message(
                            &mut self.stream,
                            &FrontendMessage::Password(pwd_bytes),
                        )
                        .await?;
                    }
                    AuthenticationRequest::MD5Password { salt } => {
                        let md5_bytes = compute_md5_password(&username, &password, &salt);
                        write_frontend_message(
                            &mut self.stream,
                            &FrontendMessage::Password(md5_bytes),
                        )
                        .await?;
                    }
                    AuthenticationRequest::SASL { mechanisms } => {
                        if !mechanisms.iter().any(|m| m == "SCRAM-SHA-256") {
                            return Err(NetError::AuthenticationFailed(format!(
                                "No supported SASL mechanism offered by server: {:?}",
                                mechanisms
                            )));
                        }
                        let client = ScramClient::try_new()?;
                        let first_msg = client.client_first_message();
                        scram_client = Some(client);
                        scram_verified = false;

                        write_frontend_message(
                            &mut self.stream,
                            &FrontendMessage::SASLInitialResponse {
                                mechanism: "SCRAM-SHA-256".to_string(),
                                data: Some(first_msg),
                            },
                        )
                        .await?;
                    }
                    AuthenticationRequest::SASLContinue(challenge) => {
                        let client = scram_client.as_mut().ok_or_else(|| {
                            NetError::AuthenticationFailed("SCRAM client state missing".to_string())
                        })?;
                        let response = client.process_challenge(&challenge, &password)?;
                        write_frontend_message(
                            &mut self.stream,
                            &FrontendMessage::SASLResponse(response),
                        )
                        .await?;
                    }
                    AuthenticationRequest::SASLFinal(final_data) => {
                        let client = scram_client.as_ref().ok_or_else(|| {
                            NetError::AuthenticationFailed("SCRAM client state missing".to_string())
                        })?;
                        client.verify_server_final(&final_data)?;
                        scram_verified = true;
                    }
                    other => {
                        return Err(NetError::AuthenticationFailed(format!(
                            "Unsupported authentication request: {:?}",
                            other
                        )));
                    }
                },
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                BackendMessage::BackendKeyData {
                    process_id,
                    secret_key,
                } => {
                    self.backend_pid = process_id;
                    self.secret_key = secret_key;
                }
                BackendMessage::ReadyForQuery(status) => {
                    if !auth_ok || (scram_client.is_some() && !scram_verified) {
                        return Err(NetError::AuthenticationFailed(
                            "PostgreSQL server sent ReadyForQuery before completing authentication"
                                .to_string(),
                        ));
                    }
                    self.transaction_status = status;
                    break;
                }
                BackendMessage::ErrorResponse(diag) => {
                    // A missing database is a deterministic configuration error, not an
                    // authentication failure, so keep its semantic diagnostic code.
                    if diag.code == "3D000" {
                        return Err(NetError::ExecutionError(diag.format_error()));
                    }
                    return Err(NetError::AuthenticationFailed(diag.format_error()));
                }
                BackendMessage::NoticeResponse(_) => {
                    // Ignore notices during handshake
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected backend message during startup handshake: {:?}",
                        other
                    )));
                }
            }
        }

        Ok(())
    }

    /// Initializes Apache AGE extension and search path if not already loaded.
    pub async fn init_age(&mut self) -> Result<()> {
        if self.is_age_initialized {
            return Ok(());
        }

        // Execute LOAD 'age'; SET search_path = ag_catalog, "$user", public;
        self.execute_simple("LOAD 'age'; SET search_path = ag_catalog, \"$user\", public;")
            .await?;
        self.is_age_initialized = true;
        self.agtype_oid = self.resolve_agtype_oid().await?;
        Ok(())
    }

    /// Looks up the Apache AGE `agtype` type OID on this server.
    ///
    /// The OID is installation-specific, so it is read from the catalog instead
    /// of hard-coded. Failure to resolve it leaves decoding disabled rather than
    /// failing the connection.
    async fn resolve_agtype_oid(&mut self) -> Result<Option<i32>> {
        let result = self
            .execute_simple_inner(
                "SELECT oid::bigint FROM pg_catalog.pg_type WHERE typname = 'agtype' AND typnamespace = 'ag_catalog'::regnamespace;",
                None,
                &mut PgWireCancelState::default(),
                false,
            )
            .await?;
        let Some(batch) = result.batches.first() else {
            return Ok(None);
        };
        let column = batch.column(0);
        if let Some(array) = column.as_any().downcast_ref::<arrow_array::Int64Array>() {
            if array.is_empty() || array.is_null(0) {
                return Ok(None);
            }
            return Ok(Some(array.value(0) as i32));
        }
        if let Some(array) = column.as_any().downcast_ref::<arrow_array::StringArray>() {
            if array.is_empty() || array.is_null(0) {
                return Ok(None);
            }
            return Ok(array.value(0).parse::<i32>().ok());
        }
        Ok(None)
    }

    /// Marks result columns whose PostgreSQL type is `agtype`.
    fn age_columns(&self, field_types: &[i32]) -> Vec<bool> {
        match self.agtype_oid {
            Some(oid) => field_types.iter().map(|oid_i| *oid_i == oid).collect(),
            None => Vec::new(),
        }
    }

    /// Returns the unrecognised column OIDs that still need a declared type-name lookup.
    fn unknown_column_oids(
        &self,
        field_types: &[i32],
        field_type_modifiers: &[i32],
        age_columns: &[bool],
    ) -> Vec<u32> {
        let mut oids = Vec::new();
        for (idx, &raw_oid) in field_types.iter().enumerate() {
            if age_columns.get(idx).copied().unwrap_or(false) {
                continue;
            }
            let typmod = field_type_modifiers.get(idx).copied();
            let oid = raw_oid as u32;
            if pg_column_needs_type_name(raw_oid, typmod)
                && !self.pg_type_names.contains_key(&oid)
                && !oids.contains(&oid)
            {
                oids.push(oid);
            }
        }
        oids
    }

    /// Builds the per-column declared type-name list for the raw-text fallback.
    fn column_type_names(
        &self,
        field_types: &[i32],
        age_columns: &[bool],
    ) -> Vec<Option<Arc<str>>> {
        field_types
            .iter()
            .enumerate()
            .map(|(idx, oid)| {
                if age_columns.get(idx).copied().unwrap_or(false) {
                    None
                } else {
                    self.pg_type_names.get(&(*oid as u32)).cloned()
                }
            })
            .collect()
    }

    /// Runs a simple Query used only by internal type-name resolution; unlike the
    /// public paths it tolerates an already open or suspended named portal.
    async fn internal_simple_query(&mut self, query: &str) -> Result<()> {
        self.is_broken = true;
        write_frontend_message(&mut self.stream, &FrontendMessage::Query(query.to_string()))
            .await?;
        let mut query_error = None;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.is_broken = false;
                    break;
                }
                BackendMessage::ErrorResponse(diag) => {
                    if query_error.is_none() {
                        query_error = Some(pg_diag_to_error(&diag, Some(query)));
                    }
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                _ => {}
            }
        }
        match query_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// Wraps a type-name lookup in a savepoint inside explicit transactions so a
    /// lookup failure never aborts the user's transaction.
    async fn begin_type_name_savepoint(&mut self, wrap_read_only: bool) -> Result<bool> {
        if self.transaction_status != TransactionStatus::InTransaction
            && !(wrap_read_only && self.transaction_status == TransactionStatus::Idle)
        {
            return Ok(false);
        }
        self.internal_simple_query("SAVEPOINT voyager_ty").await?;
        Ok(true)
    }

    async fn finish_type_name_savepoint(&mut self, active: bool, succeeded: bool) -> Result<()> {
        if !active {
            return Ok(());
        }
        if succeeded {
            self.internal_simple_query("RELEASE SAVEPOINT voyager_ty")
                .await
        } else {
            self.internal_simple_query(
                "ROLLBACK TO SAVEPOINT voyager_ty; RELEASE SAVEPOINT voyager_ty",
            )
            .await
        }
    }

    /// Looks up declared type names for unrecognised OIDs in one catalog query.
    ///
    /// Names are cached per connection. A failed lookup keeps the raw text and
    /// uses a neutral label; inside an explicit transaction the lookup runs in a
    /// savepoint so the user's transaction stays usable. Wire-level lookup
    /// failures are returned so callers do not report success on a broken
    /// connection.
    async fn lookup_pg_type_names(&mut self, oids: &[u32]) -> Result<()> {
        let Some(lookup) = PgTypeLookup::missing(&self.pg_type_names, oids) else {
            return Ok(());
        };
        let sql = lookup.sql();
        let saved_tag = self.last_command_tag.clone();
        let savepoint = self.begin_type_name_savepoint(false).await?;
        let mut wire_state = PgWireCancelState::default();
        let result = Box::pin(self.execute_simple_inner(&sql, None, &mut wire_state, false)).await;
        self.last_command_tag = saved_tag;
        match result {
            Ok(result) => {
                let mut names = HashMap::new();
                if let Some(batch) = result.batches.first() {
                    lookup.record_batch(&mut names, batch);
                }
                self.finish_type_name_savepoint(savepoint, true).await?;
                lookup.commit(&mut self.pg_type_names, names);
                Ok(())
            }
            Err(error @ NetError::DatabaseError(_)) => {
                debug!("PostgreSQL declared type-name lookup failed: {error}");
                self.finish_type_name_savepoint(savepoint, false).await?;
                Ok(())
            }
            Err(error) => {
                debug!("PostgreSQL declared type-name lookup failed: {error}");
                if savepoint {
                    let _ = self.finish_type_name_savepoint(savepoint, false).await;
                }
                Err(error)
            }
        }
    }

    fn engine_name(&self) -> &'static str {
        if self.is_age_initialized {
            "age"
        } else {
            "postgres"
        }
    }

    fn validate_execute_options(&self, options: &ExecuteOptions) -> Result<Vec<DriverWarning>> {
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
        let engine = self.engine_name();
        if let Some(ref db) = options.database {
            let connected_db = self.uri.database.as_deref().unwrap_or("postgres");
            if db != connected_db {
                return Err(NetError::UnsupportedOption(format!(
                    "{engine} connections cannot switch database after startup (connected to '{connected_db}', requested '{db}')"
                )));
            }
        }

        if options.bookmarks.is_some() {
            return Err(NetError::UnsupportedOption(format!(
                "{engine} does not support Neo4j causal bookmarks"
            )));
        }

        if options
            .tx_metadata
            .as_ref()
            .is_some_and(|meta| !meta.is_empty())
        {
            warnings.push(DriverWarning::option_ignored(
                "tx_metadata",
                engine,
                "PostgreSQL wire protocol has no per-query transaction metadata field",
            ));
        }

        Ok(warnings)
    }

    /// Sends an out-of-band PostgreSQL `CancelRequest` and drains the wire until
    /// `ReadyForQuery` (plus optional portal close), keeping the connection reusable when healthy.
    async fn recover_after_cancel(
        &mut self,
        wire_state: PgWireCancelState,
        reason: NetError,
    ) -> NetError {
        if !wire_state.write_started {
            return reason;
        }
        if !wire_state.write_finished {
            self.is_broken = true;
            self.has_active_portal = false;
            return reason;
        }

        if let Some(ref key) = wire_state.pending_statement_key {
            self.prepared_statements.remove(key);
        }

        self.is_broken = true;
        let cancel_addr = self.uri.socket_addr();
        let pid = self.backend_pid;
        let secret = self.secret_key;
        let cancel_res = send_pg_cancel_request(&cancel_addr, pid, secret).await;
        if cancel_res.is_err() && pid != 0 {
            self.has_active_portal = false;
            return reason;
        }

        let drain_res = tokio::time::timeout(PG_CANCEL_DRAIN_TIMEOUT, async {
            if wire_state.needs_sync {
                write_frontend_message(&mut self.stream, &FrontendMessage::Sync).await?;
            }
            loop {
                let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
                match msg {
                    BackendMessage::ReadyForQuery(status) => {
                        self.transaction_status = status;
                        self.has_active_portal = false;
                        self.is_broken = false;
                        return Ok::<TransactionStatus, NetError>(status);
                    }
                    BackendMessage::ParameterStatus { name, value } => {
                        self.server_parameters.insert(name, value);
                    }
                    _ => {}
                }
            }
        })
        .await;

        match drain_res {
            Ok(Ok(status)) => {
                if let Some(portal_name) = wire_state.active_portal
                    && status != TransactionStatus::FailedTransaction
                    && let Err(_close_err) = tokio::time::timeout(
                        PG_CANCEL_DRAIN_TIMEOUT,
                        self.close_portal_and_sync(&portal_name, None),
                    )
                    .await
                {
                    self.is_broken = true;
                }
            }
            _ => {
                self.is_broken = true;
                self.has_active_portal = false;
            }
        }

        reason
    }

    /// Executes a simple query string via PostgreSQL Simple Query Protocol (`'Q'`).
    pub async fn execute_simple(&mut self, query: &str) -> Result<QueryResult> {
        let options = ExecuteOptions::default();
        let standard_conforming_strings = self.standard_conforming_strings();
        enforce_sql_guards(
            self.read_only,
            self.transaction_status != TransactionStatus::Idle,
            &options,
            query,
            standard_conforming_strings,
        )?;
        self.execute_simple_with_timeout(query, None, &options)
            .await
    }

    async fn execute_simple_with_timeout(
        &mut self,
        query: &str,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let mut wire_state = PgWireCancelState::default();
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Query execution",
            self.execute_simple_inner(query, mode, &mut wire_state, true)
        );
        match outcome {
            Ok(res) => res,
            Err(reason) => Err(self.recover_after_cancel(wire_state, reason).await),
        }
    }

    /// Executes a control statement (transaction commands, savepoints, pings) through the
    /// Simple Query Protocol without building row vectors or an Arrow `RecordBatch`.
    ///
    /// Only `CommandComplete` and `ReadyForQuery` matter for these statements; any
    /// `DataRow` frames are drained and discarded.
    async fn execute_simple_command(&mut self, query: &str) -> Result<()> {
        self.execute_simple_command_with_options(query, &ExecuteOptions::default())
            .await
    }

    async fn execute_simple_command_with_options(
        &mut self,
        query: &str,
        options: &ExecuteOptions,
    ) -> Result<()> {
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let mut wire_state = PgWireCancelState::default();
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Command execution",
            self.execute_simple_command_inner(query, &mut wire_state)
        );
        match outcome {
            Ok(res) => res,
            Err(reason) => Err(self.recover_after_cancel(wire_state, reason).await),
        }
    }

    async fn execute_simple_command_inner(
        &mut self,
        query: &str,
        wire_state: &mut PgWireCancelState,
    ) -> Result<()> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }
        self.is_broken = true;
        wire_state.write_started = true;
        write_frontend_message(&mut self.stream, &FrontendMessage::Query(query.to_string()))
            .await?;
        wire_state.write_finished = true;

        let mut query_error = None;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::CommandComplete(tag) => {
                    self.last_command_tag = Some(tag);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.is_broken = false;
                    break;
                }
                BackendMessage::ErrorResponse(diag) => {
                    if query_error.is_none() {
                        query_error = Some(pg_diag_to_error(&diag, Some(query)));
                    }
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                _ => {}
            }
        }

        match query_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    async fn execute_simple_inner(
        &mut self,
        query: &str,
        mode: Option<ResultMode>,
        wire_state: &mut PgWireCancelState,
        resolve_type_names: bool,
    ) -> Result<QueryResult> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }
        self.is_broken = true;

        let start_time = Instant::now();
        wire_state.write_started = true;
        write_frontend_message(&mut self.stream, &FrontendMessage::Query(query.to_string()))
            .await?;
        wire_state.write_finished = true;

        let mut summary = QuerySummary::empty();
        let mut query_error = None;
        let mut decode_error: Option<NetError> = None;

        enum SimpleCollector {
            Legacy {
                columns: Vec<String>,
                field_types: Vec<i32>,
                field_type_modifiers: Vec<i32>,
                rows: Vec<Vec<Option<String>>>,
            },
            Direct(PgRowDecoder),
        }

        let mut collector = match mode {
            Some(m) => SimpleCollector::Direct(PgRowDecoder::new(m)),
            None => SimpleCollector::Legacy {
                columns: Vec::new(),
                field_types: Vec::new(),
                field_type_modifiers: Vec::new(),
                rows: Vec::new(),
            },
        };

        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::RowDescription(fields) => match &mut collector {
                    SimpleCollector::Legacy {
                        columns,
                        field_types,
                        field_type_modifiers,
                        ..
                    } => {
                        *field_types = fields.iter().map(|f| f.type_oid).collect();
                        *field_type_modifiers = fields.iter().map(|f| f.type_modifier).collect();
                        *columns = fields.into_iter().map(|f| f.name).collect();
                    }
                    SimpleCollector::Direct(decoder) => {
                        let field_types: Vec<i32> = fields.iter().map(|f| f.type_oid).collect();
                        let field_type_modifiers: Vec<i32> =
                            fields.iter().map(|f| f.type_modifier).collect();
                        let columns: Vec<String> = fields.into_iter().map(|f| f.name).collect();
                        let age_cols = self.age_columns(&field_types);
                        decoder.set_schema(columns, &field_types, &field_type_modifiers, &age_cols);
                    }
                },
                BackendMessage::DataRow(vals) => match &mut collector {
                    SimpleCollector::Legacy { rows, .. } => {
                        let mut row = Vec::with_capacity(vals.len());
                        for val in vals {
                            match val {
                                Some(bytes) => {
                                    let s = String::from_utf8_lossy(&bytes).into_owned();
                                    row.push(Some(s));
                                }
                                None => row.push(None),
                            }
                        }
                        rows.push(row);
                    }
                    SimpleCollector::Direct(decoder) => {
                        if decode_error.is_none()
                            && let Err(err) = decoder.push_row(vals)
                        {
                            decode_error = Some(err);
                        }
                    }
                },
                BackendMessage::CommandComplete(tag) => {
                    self.last_command_tag = Some(tag.clone());
                    parse_command_tag(&tag, &mut summary);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.is_broken = false;
                    break;
                }
                BackendMessage::ErrorResponse(diag) => {
                    if query_error.is_none() {
                        query_error = Some(pg_diag_to_error(&diag, Some(query)));
                    }
                }
                BackendMessage::EmptyQueryResponse => {}
                BackendMessage::NoticeResponse(diag) => {
                    summary.notifications.push(diag.to_query_notification());
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                other => {
                    tracing::trace!("Ignored message during simple query: {:?}", other);
                }
            }
        }

        if let Some(err) = query_error {
            return Err(err);
        }
        if let Some(err) = decode_error {
            return Err(err);
        }

        summary.execution_time_ms = start_time.elapsed().as_millis() as u64;

        match collector {
            SimpleCollector::Legacy {
                columns,
                field_types,
                field_type_modifiers,
                rows,
            } => {
                let age_cols = self.age_columns(&field_types);
                if resolve_type_names {
                    let unknown =
                        self.unknown_column_oids(&field_types, &field_type_modifiers, &age_cols);
                    if !unknown.is_empty() {
                        self.lookup_pg_type_names(&unknown).await?;
                    }
                }
                let type_names = if resolve_type_names {
                    self.column_type_names(&field_types, &age_cols)
                } else {
                    Vec::new()
                };
                let (batch, bolt_rows) =
                    rows_to_record_batch_with_column_metadata_types_and_bolt_rows(
                        &columns,
                        &rows,
                        &age_cols,
                        &field_types,
                        &field_type_modifiers,
                        &type_names,
                        true,
                    )?;
                let batches = if batch.num_rows() > 0 || !columns.is_empty() {
                    vec![batch]
                } else {
                    Vec::new()
                };

                let mut result = QueryResult::new(columns, batches, summary);
                if let Some(rows) = bolt_rows {
                    result = result.with_bolt_rows(rows);
                }
                Ok(result)
            }
            SimpleCollector::Direct(mut decoder) => {
                if resolve_type_names {
                    let unknown = decoder.unknown_type_oids();
                    if !unknown.is_empty() {
                        self.lookup_pg_type_names(&unknown).await?;
                    }
                    decoder.apply_type_names(&self.pg_type_names);
                }
                decoder.finish(summary)
            }
        }
    }

    /// Executes a parameterized statement via the PostgreSQL extended query protocol.
    ///
    /// Reuses a bounded per-connection cache of named prepared statements keyed by
    /// SQL text and parameter type OIDs. A cache miss sends `Parse` for a fresh
    /// name; an eviction sends `Close(Statement)` for the oldest name. When the
    /// server reports that a cached statement is unknown (`26000`) or that a
    /// re-plan would change the result type (`0A000`, e.g. after `ALTER TABLE`),
    /// the entry is dropped and the statement is parsed once more. That retry is
    /// skipped inside an explicit transaction, where the first error already
    /// aborted it, so the original error is returned and the entry is still dropped.
    async fn execute_extended_inner(
        &mut self,
        prepared: &PreparedPostgresStatement,
        statement: &str,
        mode: Option<ResultMode>,
        wire_state: &mut PgWireCancelState,
    ) -> Result<QueryResult> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }
        self.is_broken = true;
        let standard_conforming_strings = self.standard_conforming_strings();

        let start_time = Instant::now();
        let parameter_count = prepared.parameter_values.len();
        let key = StatementKey::new(prepared);
        let mut retried_invalid_statement = false;
        let mut force_fresh = false;
        let mut close_statement: Option<String> = None;

        loop {
            wire_state.write_started = false;
            wire_state.write_finished = false;
            wire_state.pending_statement_key = None;
            let plan = if std::mem::take(&mut force_fresh) {
                self.prepared_statements.acquire_fresh(&key)
            } else {
                self.prepared_statements.acquire(&key)
            };
            if plan.needs_parse {
                wire_state.pending_statement_key = Some(key.clone());
            }
            // Retrying a stale statement only works outside an explicit transaction:
            // inside one the first error aborts it, so a second Parse would fail with
            // 25P02 and hide the original 26000/0A000 error.
            let was_idle = self.transaction_status == TransactionStatus::Idle;

            let mut messages: Vec<FrontendMessage> = Vec::with_capacity(6);
            if let Some(name) = close_statement.take() {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name,
                });
            }
            if let Some(evicted) = plan.evicted {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name: evicted,
                });
            }
            if plan.needs_parse {
                messages.push(FrontendMessage::Parse {
                    name: plan.name.clone(),
                    query: prepared.statement.clone(),
                    param_types: prepared.parameter_oids.clone(),
                });
            }
            messages.push(FrontendMessage::Bind {
                portal: String::new(),
                statement: plan.name.clone(),
                param_formats: vec![0; parameter_count],
                params: prepared.parameter_values.clone(),
                result_formats: vec![0],
            });
            messages.push(FrontendMessage::Describe {
                target_type: b'P',
                name: String::new(),
            });
            messages.push(FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            });
            messages.push(FrontendMessage::Sync);
            wire_state.write_started = true;
            write_frontend_messages(&mut self.stream, &messages).await?;
            wire_state.write_finished = true;

            let response = read_extended_response(
                &mut self.stream,
                &mut self.read_buf,
                Some(statement),
                Some(&prepared.statement),
                standard_conforming_strings,
                mode,
                self.agtype_oid,
            )
            .await?;
            self.transaction_status = response.transaction_status;
            self.is_broken = false;
            for (name, value) in response.parameter_status {
                self.server_parameters.insert(name, value);
            }
            if let Some(tag) = response.command_tag {
                self.last_command_tag = Some(tag);
            }

            if let Some(err) = response.error {
                if plan.needs_parse {
                    self.prepared_statements.remove(&key);
                }
                let code = response.error_code.as_deref();
                let invalid_statement = code == Some(SQLSTATE_INVALID_STATEMENT_NAME);
                let plan_changed = code == Some(SQLSTATE_CACHED_PLAN_RESULT_TYPE_CHANGED);
                if !retried_invalid_statement && (invalid_statement || plan_changed) {
                    // The cached name is stale either way; forget it so the next
                    // statement after ROLLBACK re-parses from scratch.
                    self.prepared_statements.remove(&key);
                    if was_idle {
                        retried_invalid_statement = true;
                        if plan_changed && !plan.name.is_empty() {
                            close_statement = Some(plan.name);
                        }
                        force_fresh = true;
                        continue;
                    }
                    // Inside a transaction the error already aborted it. Return the
                    // original error instead of masking it with 25P02.
                    return Err(err);
                }
                return Err(err);
            }
            if let Some(err) = response.decode_error {
                return Err(err);
            }

            return self
                .finish_extended_result(response.payload, response.summary, start_time)
                .await;
        }
    }

    /// Converts a fully drained extended-query payload into a [`QueryResult`].
    async fn finish_extended_result(
        &mut self,
        payload: ExtendedPayload,
        mut summary: QuerySummary,
        start_time: Instant,
    ) -> Result<QueryResult> {
        summary.execution_time_ms = start_time.elapsed().as_millis() as u64;
        match payload {
            ExtendedPayload::Legacy {
                columns,
                field_types,
                field_type_modifiers,
                rows,
            } => {
                let age_cols = self.age_columns(&field_types);
                let unknown =
                    self.unknown_column_oids(&field_types, &field_type_modifiers, &age_cols);
                if !unknown.is_empty() {
                    self.lookup_pg_type_names(&unknown).await?;
                }
                let type_names = self.column_type_names(&field_types, &age_cols);
                let (batch, bolt_rows) =
                    rows_to_record_batch_with_column_metadata_types_and_bolt_rows(
                        &columns,
                        &rows,
                        &age_cols,
                        &field_types,
                        &field_type_modifiers,
                        &type_names,
                        true,
                    )?;
                let batches = if batch.num_rows() > 0 || !columns.is_empty() {
                    vec![batch]
                } else {
                    Vec::new()
                };

                let mut result = QueryResult::new(columns, batches, summary);
                if let Some(rows) = bolt_rows {
                    result = result.with_bolt_rows(rows);
                }
                Ok(result)
            }
            ExtendedPayload::Direct(mut decoder) => {
                let unknown = decoder.unknown_type_oids();
                if !unknown.is_empty() {
                    self.lookup_pg_type_names(&unknown).await?;
                }
                decoder.apply_type_names(&self.pg_type_names);
                decoder.finish(summary)
            }
        }
    }

    /// Executes a prepared statement with caller [`ExecuteOptions`], query timeout, and cancellation.
    async fn execute_extended_with_timeout(
        &mut self,
        prepared: &PreparedPostgresStatement,
        statement: &str,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let mut wire_state = PgWireCancelState::default();
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Query execution",
            self.execute_extended_inner(prepared, statement, mode, &mut wire_state)
        );
        match outcome {
            Ok(res) => res,
            Err(reason) => Err(self.recover_after_cancel(wire_state, reason).await),
        }
    }

    /// Executes one autocommit statement as a single pipelined wire cycle:
    /// `BEGIN TRANSACTION READ ONLY`, the statement, `COMMIT`, then one `Sync`.
    ///
    /// The user statement always goes through `Parse`/`Bind`/`Execute`, so a
    /// semicolon-separated string cannot escape the transaction. If the server
    /// rejects a statement, it skips to `Sync` and leaves the transaction aborted;
    /// that error path sends `ROLLBACK` and returns the original error.
    async fn execute_extended_read_only_autocommit_inner(
        &mut self,
        prepared: &PreparedPostgresStatement,
        statement: &str,
        mode: Option<ResultMode>,
        wire_state: &mut PgWireCancelState,
    ) -> Result<QueryResult> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }
        let standard_conforming_strings = self.standard_conforming_strings();

        let start_time = Instant::now();
        let parameter_count = prepared.parameter_values.len();
        let key = StatementKey::new(prepared);
        let mut retried_invalid_statement = false;
        let mut force_fresh = false;
        let mut close_statement: Option<String> = None;

        loop {
            wire_state.write_started = false;
            wire_state.write_finished = false;
            wire_state.pending_statement_key = None;

            let plan = if std::mem::take(&mut force_fresh) {
                self.prepared_statements.acquire_fresh(&key)
            } else {
                self.prepared_statements.acquire(&key)
            };
            if plan.needs_parse {
                wire_state.pending_statement_key = Some(key.clone());
            }

            let mut messages: Vec<FrontendMessage> = Vec::with_capacity(12);
            if let Some(name) = close_statement.take() {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name,
                });
            }
            if let Some(evicted) = plan.evicted {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name: evicted,
                });
            }
            push_unnamed_statement(&mut messages, "BEGIN TRANSACTION READ ONLY");
            if plan.needs_parse {
                messages.push(FrontendMessage::Parse {
                    name: plan.name.clone(),
                    query: prepared.statement.clone(),
                    param_types: prepared.parameter_oids.clone(),
                });
            }
            messages.push(FrontendMessage::Bind {
                portal: String::new(),
                statement: plan.name.clone(),
                param_formats: vec![0; parameter_count],
                params: prepared.parameter_values.clone(),
                result_formats: vec![0],
            });
            messages.push(FrontendMessage::Describe {
                target_type: b'P',
                name: String::new(),
            });
            messages.push(FrontendMessage::Execute {
                portal: String::new(),
                max_rows: 0,
            });
            push_unnamed_statement(&mut messages, "COMMIT");
            messages.push(FrontendMessage::Sync);

            self.is_broken = true;
            wire_state.write_started = true;
            write_frontend_messages(&mut self.stream, &messages).await?;
            wire_state.write_finished = true;

            let response = read_extended_response(
                &mut self.stream,
                &mut self.read_buf,
                Some(statement),
                Some(&prepared.statement),
                standard_conforming_strings,
                mode,
                self.agtype_oid,
            )
            .await?;
            self.transaction_status = response.transaction_status;
            self.is_broken = false;
            for (name, value) in response.parameter_status {
                self.server_parameters.insert(name, value);
            }
            if let Some(tag) = user_command_tag(&response.command_tags) {
                self.last_command_tag = Some(tag);
            }

            if let Some(err) = response.error {
                if plan.needs_parse {
                    self.prepared_statements.remove(&key);
                }
                let code = response.error_code.as_deref();
                let invalid_statement = code == Some(SQLSTATE_INVALID_STATEMENT_NAME);
                let plan_changed = code == Some(SQLSTATE_CACHED_PLAN_RESULT_TYPE_CHANGED);
                if !retried_invalid_statement && (invalid_statement || plan_changed) {
                    self.prepared_statements.remove(&key);
                    // The pipelined BEGIN already ran, so the aborted transaction
                    // must be rolled back before retrying the whole cycle.
                    self.rollback_failed_autocommit_read_only().await;
                    retried_invalid_statement = true;
                    if plan_changed && !plan.name.is_empty() {
                        close_statement = Some(plan.name.clone());
                    }
                    force_fresh = true;
                    continue;
                }
                self.rollback_failed_autocommit_read_only().await;
                return Err(err);
            }
            if let Some(err) = response.decode_error {
                self.rollback_failed_autocommit_read_only().await;
                return Err(err);
            }

            return self
                .finish_extended_result(response.payload, response.summary, start_time)
                .await;
        }
    }

    /// Sends `ROLLBACK` after a failed pipelined read-only autocommit statement.
    ///
    /// The caller returns the original statement error; a rollback failure only
    /// marks the connection unusable.
    async fn rollback_failed_autocommit_read_only(&mut self) {
        if self.transaction_status == TransactionStatus::Idle {
            return;
        }
        if let Err(error) = self.rollback_transaction().await {
            debug!("ROLLBACK after failed read-only autocommit statement failed: {error}");
            self.is_broken = true;
        }
    }

    /// Executes a prepared statement in a pipelined read-only autocommit cycle.
    async fn execute_extended_read_only_autocommit_with_timeout(
        &mut self,
        prepared: &PreparedPostgresStatement,
        statement: &str,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let mut wire_state = PgWireCancelState::default();
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Query execution",
            self.execute_extended_read_only_autocommit_inner(
                prepared,
                statement,
                mode,
                &mut wire_state
            )
        );
        match outcome {
            Ok(res) => res,
            Err(reason) => {
                let reason = self.recover_after_cancel(wire_state, reason).await;
                // A cancel or timeout aborts the pipelined statement, so PostgreSQL
                // skips the queued COMMIT and leaves the transaction failed. Roll it
                // back so a standalone connection is reusable afterwards.
                self.rollback_failed_autocommit_read_only().await;
                Err(reason)
            }
        }
    }

    /// Returns the active query timeout.
    pub fn query_timeout(&self) -> Option<std::time::Duration> {
        self.query_timeout
    }

    /// Sets the query timeout for this connection.
    pub fn set_query_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.query_timeout = timeout;
    }

    /// Returns the active transaction status reported by PostgreSQL.
    pub fn transaction_status(&self) -> TransactionStatus {
        self.transaction_status
    }

    /// Returns the command tag of the most recently completed query.
    pub fn last_command_tag(&self) -> Option<&str> {
        self.last_command_tag.as_deref()
    }

    /// Returns the server parameters collected during handshake.
    pub fn server_parameters(&self) -> &HashMap<String, String> {
        &self.server_parameters
    }

    /// Returns the server-reported `standard_conforming_strings` setting.
    ///
    /// PostgreSQL defaults to `on`, and PostgreSQL 19 removed the `off` mode, so
    /// an absent parameter means `on`.
    pub fn standard_conforming_strings(&self) -> bool {
        self.server_parameters
            .get("standard_conforming_strings")
            .is_none_or(|value| !value.eq_ignore_ascii_case("off"))
    }

    /// Returns the backend process ID.
    pub fn backend_pid(&self) -> i32 {
        self.backend_pid
    }

    /// Returns the number of named prepared statements currently cached.
    pub fn prepared_statement_cache_len(&self) -> usize {
        self.prepared_statements.len()
    }

    /// Replaces the prepared-statement cache capacity (`0` disables caching).
    ///
    /// `0` is the safe setting behind a transaction-pooling PgBouncer: a named
    /// statement can be handed to a different backend between statements, so the
    /// server may not know it (SQLSTATE `26000`).
    pub fn set_prepared_statement_cache_size(&mut self, capacity: usize) {
        self.prepared_statements = PreparedStatementCache::new(capacity);
    }

    /// Returns the cached SQL/PGQ catalog capability for this connection, if probed.
    pub fn cached_pgq_support(&self) -> Option<bool> {
        self.pgq_supported
    }

    /// Caches the probed SQL/PGQ catalog capability on this connection.
    pub fn set_cached_pgq_support(&mut self, supported: bool) {
        self.pgq_supported = Some(supported);
    }

    /// Returns `true` if a named portal stream is currently open on this connection.
    pub fn has_active_portal(&self) -> bool {
        self.has_active_portal
    }

    async fn drain_sync_after_error(&mut self) -> Result<TransactionStatus> {
        write_frontend_message(&mut self.stream, &FrontendMessage::Sync).await?;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.has_active_portal = false;
                    self.is_broken = false;
                    return Ok(status);
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                _ => {}
            }
        }
    }

    /// Closes a named prepared statement after an error cycle has been drained
    /// to `ReadyForQuery`; the server discards queued `Close` messages that were
    /// sent before the error, so the cleanup has to happen in a fresh cycle.
    async fn close_named_statement(&mut self, statement_name: &str) -> Result<()> {
        write_frontend_messages(
            &mut self.stream,
            &[
                FrontendMessage::Close {
                    target_type: b'S',
                    name: statement_name.to_string(),
                },
                FrontendMessage::Sync,
            ],
        )
        .await?;
        let mut close_error = None;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::CloseComplete | BackendMessage::NoticeResponse(_) => {}
                BackendMessage::ErrorResponse(diag) => {
                    if close_error.is_none() {
                        close_error = Some(pg_diag_to_error(&diag, None));
                    }
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.has_active_portal = false;
                    self.is_broken = false;
                    return match close_error {
                        Some(error) => Err(error),
                        None => Ok(()),
                    };
                }
                _ => {}
            }
        }
    }

    async fn close_portal_and_sync(
        &mut self,
        portal_name: &str,
        statement: Option<&str>,
    ) -> Result<Option<NetError>> {
        write_frontend_messages(
            &mut self.stream,
            &[
                FrontendMessage::Close {
                    target_type: b'P',
                    name: portal_name.to_string(),
                },
                FrontendMessage::Sync,
            ],
        )
        .await?;

        let mut close_error = None;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::CloseComplete | BackendMessage::NoticeResponse(_) => {}
                BackendMessage::ErrorResponse(diag) => {
                    if close_error.is_none() {
                        close_error = Some(pg_diag_to_error(&diag, statement));
                    }
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                BackendMessage::ReadyForQuery(status) => {
                    self.transaction_status = status;
                    self.has_active_portal = false;
                    self.is_broken = false;
                    return Ok(close_error);
                }
                _ => {}
            }
        }
    }

    /// Consumes the pending first portal response for a result with unrecognised
    /// type OIDs, resolves declared type names with one catalog round trip on the
    /// same connection, and keeps streaming via a buffered first chunk so later
    /// chunks continue from the still-open portal.
    async fn resolve_open_stream_type_names(
        &mut self,
        mut cursor: PostgresStreamCursor,
        unknown_oids: &[u32],
        wrap_read_only: bool,
    ) -> Result<StreamCursor> {
        let mut decode_error: Option<NetError> = None;
        let mut command_complete = false;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::DataRow(vals) => {
                    if decode_error.is_none()
                        && let Err(err) = cursor.decoder.push_row(vals)
                    {
                        decode_error = Some(err);
                    }
                }
                BackendMessage::PortalSuspended => break,
                BackendMessage::CommandComplete(tag) => {
                    self.last_command_tag = Some(tag.clone());
                    parse_command_tag(&tag, &mut cursor.summary);
                    command_complete = true;
                    break;
                }
                BackendMessage::EmptyQueryResponse => {
                    command_complete = true;
                    break;
                }
                BackendMessage::NoticeResponse(diag) => {
                    cursor
                        .summary
                        .notifications
                        .push(diag.to_query_notification());
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                BackendMessage::ErrorResponse(diag) => {
                    cursor.decoder.discard_partial_chunk();
                    self.drain_sync_after_error().await?;
                    return Err(pg_diag_to_error_remapped(
                        &diag,
                        Some(&cursor.statement),
                        Some(&cursor.sent_statement),
                        self.standard_conforming_strings(),
                    ));
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected PostgreSQL message while reading stream first response: {:?}",
                        other
                    )));
                }
            }
        }
        if let Some(err) = decode_error {
            self.has_active_portal = true;
            self.is_broken = false;
            if self
                .close_portal_and_sync(&cursor.portal_name, Some(&cursor.statement))
                .await
                .is_err()
            {
                self.is_broken = true;
            }
            return Err(err);
        }

        let Some(lookup) = PgTypeLookup::missing(&self.pg_type_names, unknown_oids) else {
            cursor.decoder.apply_type_names(&self.pg_type_names);
            cursor.refresh_metadata();
            return self
                .finish_resolved_stream(cursor, command_complete, wrap_read_only)
                .await;
        };
        let savepoint = self.begin_type_name_savepoint(wrap_read_only).await?;

        let temp_id = self.next_portal_id;
        self.next_portal_id += 1;
        let statement_name = format!("voyager_ty_s_{temp_id}");
        let lookup_portal = format!("voyager_ty_p_{temp_id}");
        let messages = vec![
            FrontendMessage::Parse {
                name: statement_name.clone(),
                query: lookup.sql(),
                param_types: Vec::new(),
            },
            FrontendMessage::Bind {
                portal: lookup_portal.clone(),
                statement: statement_name.clone(),
                param_formats: Vec::new(),
                params: Vec::new(),
                result_formats: vec![0],
            },
            FrontendMessage::Describe {
                target_type: b'P',
                name: lookup_portal.clone(),
            },
            FrontendMessage::Execute {
                portal: lookup_portal.clone(),
                max_rows: 0,
            },
            FrontendMessage::Close {
                target_type: b'P',
                name: lookup_portal,
            },
            FrontendMessage::Close {
                target_type: b'S',
                name: statement_name.clone(),
            },
            FrontendMessage::Flush,
        ];
        self.is_broken = true;
        write_frontend_messages(&mut self.stream, &messages).await?;
        let mut lookup_names: HashMap<u32, Arc<str>> = HashMap::new();
        let mut lookup_error: Option<NetError> = None;
        let mut close_completes = 0usize;
        loop {
            let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
            match msg {
                BackendMessage::ParseComplete
                | BackendMessage::BindComplete
                | BackendMessage::RowDescription(_)
                | BackendMessage::CommandComplete(_)
                | BackendMessage::NoticeResponse(_) => {}
                BackendMessage::DataRow(vals) => {
                    let text = |idx: usize| {
                        vals.get(idx)
                            .and_then(|value| value.as_deref())
                            .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    };
                    lookup.record_text_row(&mut lookup_names, text(0), text(1));
                }
                BackendMessage::CloseComplete => {
                    close_completes += 1;
                    if close_completes >= 2 {
                        break;
                    }
                }
                BackendMessage::ParameterStatus { name, value } => {
                    self.server_parameters.insert(name, value);
                }
                BackendMessage::ErrorResponse(diag) => {
                    lookup_error = Some(pg_diag_to_error_remapped(
                        &diag,
                        Some(&cursor.statement),
                        Some(&cursor.sent_statement),
                        self.standard_conforming_strings(),
                    ));
                    break;
                }
                other => {
                    lookup_error = Some(NetError::ProtocolError(format!(
                        "Unexpected PostgreSQL message during stream type lookup: {:?}",
                        other
                    )));
                    break;
                }
            }
        }

        if let Some(err) = lookup_error {
            if let Err(drain_error) = self.drain_sync_after_error().await {
                debug!("PostgreSQL declared type-name lookup drain failed: {drain_error}");
                return Err(drain_error);
            }
            if let Err(close_error) = self.close_named_statement(&statement_name).await {
                debug!("PostgreSQL declared type-name statement close failed: {close_error}");
                return Err(close_error);
            }
            if savepoint {
                if let Err(cleanup_error) = self
                    .internal_simple_query(
                        "ROLLBACK TO SAVEPOINT voyager_ty; RELEASE SAVEPOINT voyager_ty",
                    )
                    .await
                {
                    debug!("PostgreSQL type-name savepoint rollback failed: {cleanup_error}");
                    return Err(cleanup_error);
                }
                cursor.decoder.apply_type_names(&self.pg_type_names);
                cursor.refresh_metadata();
                return self
                    .finish_resolved_stream(cursor, command_complete, wrap_read_only)
                    .await;
            }
            if command_complete {
                self.has_active_portal = false;
                let wire_clean = !self.is_broken && !self.has_active_portal;
                cursor.summary.execution_time_ms = cursor.start_time.elapsed().as_millis() as u64;
                return Ok(StreamCursor::Postgres(
                    cursor.completed(wire_clean).prefetch(),
                ));
            }
            return Err(err);
        }

        lookup.commit(&mut self.pg_type_names, lookup_names);
        cursor.decoder.apply_type_names(&self.pg_type_names);
        cursor.refresh_metadata();
        if savepoint
            && let Err(error) = self
                .internal_simple_query("RELEASE SAVEPOINT voyager_ty")
                .await
        {
            debug!("PostgreSQL type-name savepoint release failed: {error}");
            return Err(error);
        }
        self.finish_resolved_stream(cursor, command_complete, wrap_read_only)
            .await
    }

    /// Finishes a stream whose first portal response already arrived after the
    /// optional type-name lookup.
    async fn finish_resolved_stream(
        &mut self,
        mut cursor: PostgresStreamCursor,
        command_complete: bool,
        wrap_read_only: bool,
    ) -> Result<StreamCursor> {
        if command_complete {
            self.has_active_portal = true;
            self.is_broken = false;
            match self
                .close_portal_and_sync(&cursor.portal_name, Some(&cursor.statement))
                .await
            {
                Ok(Some(err)) => return Err(err),
                Ok(None) => {}
                Err(err) => {
                    self.is_broken = true;
                    return Err(err);
                }
            }
            if wrap_read_only {
                self.finish_autocommit_read_only(true).await?;
            }
            cursor.summary.execution_time_ms = cursor.start_time.elapsed().as_millis() as u64;
            Ok(StreamCursor::Postgres(cursor.completed(true).prefetch()))
        } else {
            self.has_active_portal = true;
            self.is_broken = false;
            Ok(StreamCursor::Postgres(cursor.streaming(false).prefetch()))
        }
    }

    async fn open_stream_inner(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        fetch_size: i32,
        stream_timeout: Option<Duration>,
        wrap_read_only: bool,
        wire_state: &mut PgWireCancelState,
    ) -> Result<StreamCursor> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }

        let start_time = Instant::now();
        let standard_conforming_strings = self.standard_conforming_strings();
        let prepared =
            prepare_postgres_statement_with_scs(query, params, standard_conforming_strings)?;
        let parameter_count = prepared.parameter_values.len();
        let key = StatementKey::new(&prepared);
        let mut retried_invalid_statement = false;
        let mut force_fresh = false;
        let mut close_statement: Option<String> = None;

        loop {
            wire_state.write_started = false;
            wire_state.write_finished = false;
            wire_state.needs_sync = true;
            wire_state.pending_statement_key = None;

            let portal_id = self.next_portal_id;
            self.next_portal_id += 1;
            let portal_name = format!("voyager_p_{portal_id}");
            wire_state.active_portal = Some(portal_name.clone());

            let plan = if std::mem::take(&mut force_fresh) {
                self.prepared_statements.acquire_fresh(&key)
            } else {
                self.prepared_statements.acquire(&key)
            };
            if plan.needs_parse {
                wire_state.pending_statement_key = Some(key.clone());
            }
            let was_idle = self.transaction_status == TransactionStatus::Idle;

            let mut messages: Vec<FrontendMessage> = Vec::with_capacity(10);
            if let Some(name) = close_statement.take() {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name,
                });
            }
            if let Some(evicted) = plan.evicted {
                messages.push(FrontendMessage::Close {
                    target_type: b'S',
                    name: evicted,
                });
            }
            if wrap_read_only {
                push_unnamed_statement(&mut messages, "BEGIN TRANSACTION READ ONLY");
            }
            if plan.needs_parse {
                messages.push(FrontendMessage::Parse {
                    name: plan.name.clone(),
                    query: prepared.statement.clone(),
                    param_types: prepared.parameter_oids.clone(),
                });
            }
            messages.push(FrontendMessage::Bind {
                portal: portal_name.clone(),
                statement: plan.name.clone(),
                param_formats: vec![0; parameter_count],
                params: prepared.parameter_values.clone(),
                result_formats: vec![0],
            });
            messages.push(FrontendMessage::Describe {
                target_type: b'P',
                name: portal_name.clone(),
            });
            messages.push(FrontendMessage::Execute {
                portal: portal_name.clone(),
                max_rows: fetch_size,
            });
            messages.push(FrontendMessage::Flush);

            self.is_broken = true;
            wire_state.write_started = true;
            write_frontend_messages(&mut self.stream, &messages).await?;
            wire_state.write_finished = true;

            let mut notices: Vec<QueryNotification> = Vec::new();
            loop {
                let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
                match msg {
                    BackendMessage::ParseComplete
                    | BackendMessage::BindComplete
                    | BackendMessage::CloseComplete => {}
                    BackendMessage::CommandComplete(tag) if wrap_read_only => {
                        // Completion of the pipelined `BEGIN`; the user statement's
                        // rows and completion are still read by the cursor.
                        self.last_command_tag = Some(tag);
                    }
                    BackendMessage::NoticeResponse(diag) => {
                        notices.push(diag.to_query_notification());
                    }
                    BackendMessage::ParameterStatus { name, value } => {
                        self.server_parameters.insert(name, value);
                    }
                    BackendMessage::RowDescription(fields) => {
                        let field_types: Vec<i32> = fields.iter().map(|f| f.type_oid).collect();
                        let field_type_modifiers: Vec<i32> =
                            fields.iter().map(|f| f.type_modifier).collect();
                        let columns: Vec<String> = fields.into_iter().map(|f| f.name).collect();
                        let age_cols = self.age_columns(&field_types);

                        let mut decoder = PgRowDecoder::new_stream();
                        decoder.set_schema(columns, &field_types, &field_type_modifiers, &age_cols);
                        let unknown_oids = self.unknown_column_oids(
                            &field_types,
                            &field_type_modifiers,
                            &age_cols,
                        );
                        if !unknown_oids.is_empty() {
                            let mut summary = QuerySummary::empty();
                            summary.notifications = notices;
                            let cursor = PostgresStreamCursor::new(
                                portal_name,
                                decoder,
                                summary,
                                fetch_size,
                                start_time,
                                stream_timeout,
                                query.to_string(),
                            )
                            .with_sent_statement(prepared.statement.clone());
                            let cursor = self
                                .resolve_open_stream_type_names(
                                    cursor,
                                    &unknown_oids,
                                    wrap_read_only,
                                )
                                .await?;
                            if cursor.is_wire_clean() {
                                wire_state.needs_sync = false;
                                wire_state.active_portal = None;
                                wire_state.pending_statement_key = None;
                            }
                            return Ok(cursor);
                        }
                        decoder.apply_type_names(&self.pg_type_names);

                        self.has_active_portal = true;
                        self.is_broken = false;
                        let mut summary = QuerySummary::empty();
                        summary.notifications = notices;
                        let cursor = PostgresStreamCursor::new(
                            portal_name,
                            decoder,
                            summary,
                            fetch_size,
                            start_time,
                            stream_timeout,
                            query.to_string(),
                        )
                        .with_sent_statement(prepared.statement.clone())
                        .streaming(true);
                        return Ok(StreamCursor::Postgres(cursor));
                    }
                    BackendMessage::NoData => {
                        let decoder = PgRowDecoder::new_stream();

                        self.has_active_portal = true;
                        self.is_broken = false;
                        let mut summary = QuerySummary::empty();
                        summary.notifications = notices;
                        let cursor = PostgresStreamCursor::new(
                            portal_name,
                            decoder,
                            summary,
                            fetch_size,
                            start_time,
                            stream_timeout,
                            query.to_string(),
                        )
                        .with_sent_statement(prepared.statement.clone())
                        .streaming(true);
                        return Ok(StreamCursor::Postgres(cursor));
                    }
                    BackendMessage::ErrorResponse(diag) => {
                        self.drain_sync_after_error().await?;
                        if plan.needs_parse {
                            self.prepared_statements.remove(&key);
                        }
                        let code = diag.code.as_str();
                        let invalid_statement = code == SQLSTATE_INVALID_STATEMENT_NAME;
                        let plan_changed = code == SQLSTATE_CACHED_PLAN_RESULT_TYPE_CHANGED;
                        if invalid_statement || plan_changed {
                            self.prepared_statements.remove(&key);
                            if !retried_invalid_statement && was_idle {
                                if wrap_read_only {
                                    // The pipelined BEGIN already ran and the failed
                                    // statement aborted it; start the retry from idle.
                                    self.rollback_transaction().await?;
                                }
                                retried_invalid_statement = true;
                                if plan_changed && !plan.name.is_empty() {
                                    close_statement = Some(plan.name);
                                }
                                force_fresh = true;
                                break;
                            }
                            return Err(pg_diag_to_error_remapped(
                                &diag,
                                Some(query),
                                Some(&prepared.statement),
                                standard_conforming_strings,
                            ));
                        }
                        if code == SQLSTATE_SYNTAX_ERROR {
                            let mut err = pg_diag_to_error_remapped(
                                &diag,
                                Some(query),
                                Some(&prepared.statement),
                                standard_conforming_strings,
                            );
                            if let NetError::DatabaseError(details) = &mut err {
                                details
                                    .message
                                    .push_str(" (stream() accepts a single SQL statement)");
                            } else {
                                err = NetError::ProtocolError(format!(
                                    "{} (stream() accepts a single SQL statement)",
                                    diag.format_error()
                                ));
                            }
                            return Err(err);
                        }
                        return Err(pg_diag_to_error_remapped(
                            &diag,
                            Some(query),
                            Some(&prepared.statement),
                            standard_conforming_strings,
                        ));
                    }
                    other => {
                        return Err(NetError::ProtocolError(format!(
                            "Unexpected PostgreSQL message during open_stream: {:?}",
                            other
                        )));
                    }
                }
            }
        }
    }

    async fn next_stream_chunk_io(
        &mut self,
        cursor: &mut PostgresStreamCursor,
        wire_state: &mut PgWireCancelState,
    ) -> Result<Option<ResultChunk>> {
        let mut empty_suspended_rounds = 0u8;
        loop {
            if !cursor.execute_in_flight {
                wire_state.write_started = true;
                wire_state.write_finished = false;
                write_execute_flush(
                    &mut self.stream,
                    &mut self.write_buf,
                    &cursor.portal_name,
                    cursor.fetch_size,
                )
                .await?;
                wire_state.write_finished = true;
                cursor.execute_in_flight = true;
            }

            let mut decode_error: Option<NetError> = None;
            loop {
                let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
                match msg {
                    BackendMessage::DataRow(vals) => {
                        if decode_error.is_none()
                            && let Err(err) = cursor.decoder.push_row(vals)
                        {
                            decode_error = Some(err);
                        }
                    }
                    BackendMessage::PortalSuspended => {
                        cursor.execute_in_flight = false;
                        cursor.has_more = true;
                        break;
                    }
                    BackendMessage::CommandComplete(tag) => {
                        self.last_command_tag = Some(tag.clone());
                        parse_command_tag(&tag, &mut cursor.summary);
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        break;
                    }
                    BackendMessage::EmptyQueryResponse => {
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        break;
                    }
                    BackendMessage::ErrorResponse(diag) => {
                        cursor.decoder.discard_partial_chunk();
                        self.drain_sync_after_error().await?;
                        wire_state.needs_sync = false;
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        cursor.finished = true;
                        cursor.failed = true;
                        cursor.wire_clean = true;
                        cursor.cancelled_mid_read = false;
                        return Err(pg_diag_to_error_remapped(
                            &diag,
                            Some(&cursor.statement),
                            Some(&cursor.sent_statement),
                            self.standard_conforming_strings(),
                        ));
                    }
                    BackendMessage::NoticeResponse(diag) => {
                        cursor
                            .summary
                            .notifications
                            .push(diag.to_query_notification());
                    }
                    BackendMessage::ParameterStatus { name, value } => {
                        self.server_parameters.insert(name, value);
                    }
                    other => {
                        return Err(NetError::ProtocolError(format!(
                            "Unexpected PostgreSQL message during stream chunk: {:?}",
                            other
                        )));
                    }
                }
            }

            if let Some(err) = decode_error {
                cursor.decoder.discard_partial_chunk();
                if self
                    .close_portal_and_sync(&cursor.portal_name, Some(&cursor.statement))
                    .await
                    .is_ok()
                {
                    wire_state.needs_sync = false;
                    cursor.has_more = false;
                    cursor.finished = true;
                    cursor.failed = true;
                    cursor.wire_clean = true;
                    cursor.cancelled_mid_read = false;
                }
                return Err(err);
            }

            if !cursor.has_more {
                let close_err = self
                    .close_portal_and_sync(&cursor.portal_name, Some(&cursor.statement))
                    .await?;
                wire_state.needs_sync = false;
                cursor.summary.execution_time_ms = cursor.start_time.elapsed().as_millis() as u64;
                cursor.finished = true;
                cursor.wire_clean = true;
                cursor.cancelled_mid_read = false;
                if let Some(err) = close_err {
                    cursor.decoder.discard_partial_chunk();
                    cursor.failed = true;
                    return Err(err);
                }
            } else {
                // Prefetch the next portal chunk while keeping at most one Execute in flight
                // so PostgreSQL streams the next batch while the client processes/hydrates this one.
                if !cursor.execute_in_flight {
                    wire_state.write_started = true;
                    wire_state.write_finished = false;
                    write_execute_flush(
                        &mut self.stream,
                        &mut self.write_buf,
                        &cursor.portal_name,
                        cursor.fetch_size,
                    )
                    .await?;
                    wire_state.write_finished = true;
                    cursor.execute_in_flight = true;
                }
                self.is_broken = false;
            }

            if let Some(chunk) = cursor.decoder.take_chunk() {
                return Ok(Some(chunk));
            }

            if !cursor.has_more {
                return Ok(None);
            }

            empty_suspended_rounds += 1;
            if empty_suspended_rounds > 1 {
                return Err(NetError::ProtocolError(
                    "PostgreSQL server returned consecutive empty PortalSuspended responses"
                        .to_string(),
                ));
            }
        }
    }

    async fn next_stream_chunk_inner(
        &mut self,
        cursor: &mut PostgresStreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            if !cursor.finished && !cursor.wire_clean {
                let wire_state = PgWireCancelState {
                    write_started: true,
                    write_finished: true,
                    needs_sync: true,
                    active_portal: Some(cursor.portal_name.clone()),
                    pending_statement_key: None,
                };
                let reason = self
                    .recover_after_cancel(
                        wire_state,
                        NetError::Cancelled("Stream cancelled".into()),
                    )
                    .await;
                let recovered = !self.is_broken && !self.has_active_portal;
                cursor.decoder.discard_partial_chunk();
                cursor.execute_in_flight = false;
                cursor.has_more = false;
                cursor.finished = true;
                cursor.failed = true;
                cursor.cancelled_mid_read = false;
                cursor.wire_clean = recovered;
                return Err(reason);
            }
            return Err(NetError::Cancelled(
                "Stream cancelled before next chunk".to_string(),
            ));
        }

        if let Some(chunk) = cursor.prefetched_chunk.take() {
            return Ok(Some(*chunk));
        }

        if cursor.finished || cursor.failed || !cursor.has_more {
            if cursor.read_only_tx {
                cursor.read_only_tx = false;
                if cursor.failed {
                    let _ = self.finish_autocommit_read_only(false).await;
                } else {
                    self.finish_autocommit_read_only(true).await?;
                }
            }
            return Ok(None);
        }
        if cursor.cancelled_mid_read || self.is_broken {
            self.is_broken = true;
            cursor.mark_failed_broken();
            return Err(NetError::Closed(
                "Stream was cancelled mid-flight; connection cannot be reused".to_string(),
            ));
        }

        let effective_timeout = cursor.query_timeout.or(self.query_timeout);
        let mut wire_state = PgWireCancelState {
            write_started: cursor.execute_in_flight,
            write_finished: cursor.execute_in_flight,
            needs_sync: true,
            active_portal: Some(cursor.portal_name.clone()),
            pending_statement_key: None,
        };
        cursor.cancelled_mid_read = true;
        self.is_broken = true;
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Streaming next chunk",
            self.next_stream_chunk_io(cursor, &mut wire_state)
        );
        match outcome {
            Ok(Ok(chunk)) => {
                cursor.cancelled_mid_read = false;
                Ok(chunk)
            }
            Ok(Err(err)) => {
                if !cursor.failed {
                    self.is_broken = true;
                    cursor.mark_failed_broken();
                }
                Err(err)
            }
            Err(reason) => {
                let reason = self.recover_after_cancel(wire_state, reason).await;
                let recovered = !self.is_broken && !self.has_active_portal;
                cursor.decoder.discard_partial_chunk();
                cursor.execute_in_flight = false;
                cursor.has_more = false;
                cursor.finished = true;
                cursor.failed = true;
                cursor.cancelled_mid_read = false;
                cursor.wire_clean = recovered;
                Err(reason)
            }
        }
    }

    async fn close_stream_io(&mut self, cursor: &mut PostgresStreamCursor) -> Result<()> {
        if cursor.execute_in_flight {
            loop {
                let msg = read_backend_message(&mut self.stream, &mut self.read_buf).await?;
                match msg {
                    BackendMessage::DataRow(_) => {}
                    BackendMessage::NoticeResponse(diag) => {
                        cursor
                            .summary
                            .notifications
                            .push(diag.to_query_notification());
                    }
                    BackendMessage::ParameterStatus { name, value } => {
                        self.server_parameters.insert(name, value);
                    }
                    BackendMessage::PortalSuspended => {
                        cursor.execute_in_flight = false;
                        cursor.has_more = true;
                        break;
                    }
                    BackendMessage::CommandComplete(tag) => {
                        self.last_command_tag = Some(tag.clone());
                        parse_command_tag(&tag, &mut cursor.summary);
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        break;
                    }
                    BackendMessage::EmptyQueryResponse => {
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        break;
                    }
                    BackendMessage::ErrorResponse(diag) => {
                        cursor.decoder.discard_partial_chunk();
                        self.drain_sync_after_error().await?;
                        cursor.execute_in_flight = false;
                        cursor.has_more = false;
                        cursor.finished = true;
                        cursor.failed = true;
                        cursor.wire_clean = true;
                        cursor.cancelled_mid_read = false;
                        return Err(pg_diag_to_error_remapped(
                            &diag,
                            Some(&cursor.statement),
                            Some(&cursor.sent_statement),
                            self.standard_conforming_strings(),
                        ));
                    }
                    other => {
                        return Err(NetError::ProtocolError(format!(
                            "Unexpected PostgreSQL message while draining stream: {:?}",
                            other
                        )));
                    }
                }
            }
        }

        let close_err = self
            .close_portal_and_sync(&cursor.portal_name, Some(&cursor.statement))
            .await?;
        cursor.summary.execution_time_ms = cursor.start_time.elapsed().as_millis() as u64;
        cursor.has_more = false;
        cursor.execute_in_flight = false;
        cursor.finished = true;
        cursor.wire_clean = true;
        cursor.cancelled_mid_read = false;
        cursor.decoder.discard_partial_chunk();
        if let Some(err) = close_err {
            cursor.failed = true;
            if cursor.read_only_tx {
                cursor.read_only_tx = false;
                let _ = self.finish_autocommit_read_only(false).await;
            }
            return Err(err);
        }
        if cursor.read_only_tx {
            cursor.read_only_tx = false;
            self.finish_autocommit_read_only(true).await?;
        }
        Ok(())
    }

    async fn close_stream_inner(&mut self, cursor: &mut PostgresStreamCursor) -> Result<()> {
        if cursor.wire_clean || cursor.finished {
            return Ok(());
        }
        if cursor.cancelled_mid_read || self.is_broken {
            self.is_broken = true;
            cursor.mark_failed_broken();
            return Err(NetError::Closed(
                "Stream was cancelled mid-flight; connection cannot be reused".to_string(),
            ));
        }

        cursor.cancelled_mid_read = true;
        self.is_broken = true;
        let res = self.close_stream_io(cursor).await;
        match res {
            Ok(()) => Ok(()),
            Err(err) => {
                if cursor.read_only_tx {
                    cursor.read_only_tx = false;
                    let _ = self.finish_autocommit_read_only(false).await;
                }
                if !cursor.failed {
                    self.is_broken = true;
                    cursor.mark_failed_broken();
                }
                Err(err)
            }
        }
    }
    /// Returns `true` when an autocommit statement must be wrapped in an explicit
    /// read-only transaction. Explicit transactions already carry their read-only
    /// mode from `BEGIN TRANSACTION READ ONLY`.
    fn needs_autocommit_read_only(&self, options: &ExecuteOptions) -> Result<bool> {
        let in_transaction = self.transaction_status != TransactionStatus::Idle;
        let effective_ro = crate::engine::resolve_read_only_mode(
            self.read_only,
            in_transaction,
            options.read_only,
        )?;
        Ok(effective_ro && !in_transaction)
    }

    /// Commits or rolls back the transaction opened for a read-only stream.
    async fn finish_autocommit_read_only(&mut self, commit: bool) -> Result<()> {
        if commit {
            self.commit_transaction().await
        } else {
            self.rollback_transaction().await
        }
    }
}

/// Refuses statements that cannot be safely sent on this PostgreSQL connection.
///
/// One lexical pass produces both the always-on COPY verdict and, when the connection
/// resolves to read-only, the read-only verdict. `COPY` streaming is still reported
/// before a read-only refusal so the error precedence is unchanged.
fn enforce_sql_guards(
    connection_read_only: bool,
    in_transaction: bool,
    options: &ExecuteOptions,
    statement: &str,
    standard_conforming_strings: bool,
) -> Result<bool> {
    let effective_read_only = crate::engine::resolve_read_only_mode(
        connection_read_only,
        in_transaction,
        options.read_only,
    )?;
    match crate::postgres::params::sql_guard_violation(
        statement,
        standard_conforming_strings,
        effective_read_only,
    ) {
        Some(SqlGuardViolation::UnterminatedQueryText(message)) => {
            Err(NetError::UnterminatedQueryText(message))
        }
        Some(SqlGuardViolation::CopyStreaming(feature)) => Err(NetError::CoreError(
            voyager_ogm::Error::UnsupportedFeature {
                dialect: "postgresql".to_string(),
                feature,
            },
        )),
        Some(SqlGuardViolation::ReadOnly(reason)) => Err(NetError::ReadOnlyViolation(reason)),
        None => Ok(effective_read_only),
    }
}

#[async_trait]
impl AsyncConnection for PostgresConnection {
    fn standard_conforming_strings(&self) -> bool {
        PostgresConnection::standard_conforming_strings(self)
    }

    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        let standard_conforming_strings = self.standard_conforming_strings();
        let prepared =
            prepare_postgres_statement_with_scs(query, params, standard_conforming_strings)?;
        reject_multiple_statements(
            &prepared.statement,
            "execute()",
            standard_conforming_strings,
        )?;
        let options = ExecuteOptions::default();
        let effective_ro = enforce_sql_guards(
            self.read_only,
            self.transaction_status != TransactionStatus::Idle,
            &options,
            &prepared.statement,
            standard_conforming_strings,
        )?;
        if self.needs_autocommit_read_only(&options)? {
            return self
                .execute_extended_read_only_autocommit_with_timeout(
                    &prepared, query, None, &options,
                )
                .await;
        }
        // Read-only connections always use the extended query protocol (even inside an
        // explicit transaction for non-parameterized input) so the server enforces single-statement
        // execution instead of running semicolon-separated commands.
        if !prepared.is_parameterized() && !effective_ro {
            return self
                .execute_simple_with_timeout(&prepared.statement, None, &options)
                .await;
        }
        self.execute_extended_with_timeout(&prepared, query, None, &options)
            .await
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
    ) -> Result<QueryResult> {
        self.execute_with_options(query, params, mode, &ExecuteOptions::default())
            .await
    }

    async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let warnings = self.validate_execute_options(options)?;
        let standard_conforming_strings = self.standard_conforming_strings();
        let prepared =
            prepare_postgres_statement_with_scs(query, params, standard_conforming_strings)?;
        reject_multiple_statements(
            &prepared.statement,
            "execute()",
            standard_conforming_strings,
        )?;
        let effective_ro = enforce_sql_guards(
            self.read_only,
            self.transaction_status != TransactionStatus::Idle,
            options,
            &prepared.statement,
            standard_conforming_strings,
        )?;
        let mut result = if self.needs_autocommit_read_only(options)? {
            // Non-parameterized statements also take the extended path: a simple
            // query string could carry `COMMIT; INSERT ...` past the transaction.
            self.execute_extended_read_only_autocommit_with_timeout(
                &prepared,
                query,
                Some(mode),
                options,
            )
            .await?
        } else if !prepared.is_parameterized() && !effective_ro {
            self.execute_simple_with_timeout(&prepared.statement, Some(mode), options)
                .await?
        } else {
            self.execute_extended_with_timeout(&prepared, query, Some(mode), options)
                .await?
        };
        if !warnings.is_empty() {
            result.warnings.extend(warnings);
        }
        Ok(result)
    }

    async fn execute_single_statement_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let warnings = self.validate_execute_options(options)?;
        let standard_conforming_strings = self.standard_conforming_strings();
        let prepared =
            prepare_postgres_statement_with_scs(query, params, standard_conforming_strings)?;
        enforce_sql_guards(
            self.read_only,
            self.transaction_status != TransactionStatus::Idle,
            options,
            &prepared.statement,
            standard_conforming_strings,
        )?;
        let mut result = if self.needs_autocommit_read_only(options)? {
            self.execute_extended_read_only_autocommit_with_timeout(
                &prepared,
                query,
                Some(mode),
                options,
            )
            .await?
        } else {
            self.execute_extended_with_timeout(&prepared, query, Some(mode), options)
                .await?
        };
        if !warnings.is_empty() {
            result.warnings.extend(warnings);
        }
        Ok(result)
    }

    async fn ping(&mut self) -> Result<()> {
        self.execute_simple_command("SELECT 1;").await
    }

    async fn reset(&mut self) -> Result<()> {
        if self.is_broken || self.has_active_portal {
            return Err(NetError::Closed(
                "PostgreSQL connection is closed, broken, or has an active portal".to_string(),
            ));
        }
        if self.transaction_status != TransactionStatus::Idle {
            self.execute_simple_command("ROLLBACK;").await?;
        }
        // A reset may have discarded server-side statements (for example after
        // `DEALLOCATE ALL`); re-parse rather than trust the cache.
        self.prepared_statements.clear();
        Ok(())
    }

    fn is_valid(&self) -> bool {
        !self.is_broken
            && !self.has_active_portal
            && self.transaction_status != TransactionStatus::FailedTransaction
    }

    fn protocol_version(&self) -> Option<String> {
        Some("3.0".to_string())
    }

    fn server_info(&self) -> ServerInfo {
        let product = if self.is_age_initialized {
            "Apache AGE"
        } else {
            "PostgreSQL"
        };
        let version = self
            .server_parameters
            .get("server_version")
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        ServerInfo {
            product: Some(product.to_string()),
            version,
            module_version: None,
            protocol_version: Some("3.0".to_string()),
            agent: None,
        }
    }

    async fn pgq_support(&mut self) -> Result<Option<crate::introspect::PgqSupport>> {
        crate::introspect::probe_pgq_support(self).await.map(Some)
    }

    fn cached_pgq_support(&self) -> Option<bool> {
        self.pgq_supported
    }

    fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    fn is_locally_alive(&self) -> bool {
        // Leftover buffered bytes mean a previous response was not fully consumed;
        // reusing the connection would read the next response out of sync.
        self.is_valid()
            && self.read_buf.is_empty()
            && crate::tls::is_stream_locally_alive(&self.stream, self.socket_probe.as_ref())
    }

    fn is_in_transaction(&self) -> bool {
        self.transaction_status == TransactionStatus::InTransaction
    }

    fn can_rollback(&self) -> bool {
        !self.is_broken
            && !self.has_active_portal
            && self.transaction_status != TransactionStatus::Idle
    }

    async fn close(&mut self) -> Result<()> {
        if !self.is_broken {
            let _ = write_frontend_message(&mut self.stream, &FrontendMessage::Terminate).await;
            self.is_broken = true;
        }
        self.prepared_statements.clear();
        Ok(())
    }

    async fn begin_transaction(&mut self) -> Result<()> {
        self.begin_transaction_with_options(&ExecuteOptions::default())
            .await
            .map(|_| ())
    }

    async fn begin_transaction_with_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        let warnings = self.validate_execute_options(options)?;
        // The AGE setup (`LOAD 'age'; SET search_path = ...`) is executed as a
        // separate simple query before this point, so it is committed and cannot
        // be undone by rolling back this explicit transaction.
        if self.is_age_initialized {
            self.init_age().await?;
        }
        let begin_sql = if self.read_only || options.read_only == Some(true) {
            "BEGIN TRANSACTION READ ONLY;"
        } else {
            "BEGIN;"
        };
        self.execute_simple_command_with_options(begin_sql, options)
            .await?;
        Ok(warnings)
    }

    async fn commit_transaction(&mut self) -> Result<()> {
        if self.transaction_status == TransactionStatus::FailedTransaction {
            return Err(NetError::TransactionError(
                "transaction is aborted; roll back instead of committing".to_string(),
            ));
        }
        self.last_command_tag = None;
        self.execute_simple_command("COMMIT;").await?;
        match self.last_command_tag.as_deref() {
            Some(tag) if tag.eq_ignore_ascii_case("COMMIT") => Ok(()),
            Some(tag) if tag.eq_ignore_ascii_case("ROLLBACK") => Err(NetError::TransactionError(
                "transaction is aborted; PostgreSQL converted COMMIT into ROLLBACK".to_string(),
            )),
            other => Err(NetError::ProtocolError(format!(
                "Unexpected command tag after COMMIT: {other:?}"
            ))),
        }
    }

    async fn rollback_transaction(&mut self) -> Result<()> {
        self.execute_simple_command("ROLLBACK;").await?;
        Ok(())
    }

    async fn create_savepoint(&mut self, name: &str) -> Result<()> {
        voyager_ogm::ident::validate_savepoint_name(name)
            .map_err(|_| savepoint_name_error(name))?;
        self.execute_simple_command(&format!("SAVEPOINT {};", name))
            .await?;
        Ok(())
    }

    async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        voyager_ogm::ident::validate_savepoint_name(name)
            .map_err(|_| savepoint_name_error(name))?;
        self.execute_simple_command(&format!("ROLLBACK TO SAVEPOINT {};", name))
            .await?;
        Ok(())
    }

    async fn release_savepoint(&mut self, name: &str) -> Result<()> {
        voyager_ogm::ident::validate_savepoint_name(name)
            .map_err(|_| savepoint_name_error(name))?;
        self.execute_simple_command(&format!("RELEASE SAVEPOINT {};", name))
            .await?;
        Ok(())
    }

    fn supports_savepoints(&self) -> bool {
        true
    }

    async fn open_stream(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &StreamOptions,
    ) -> Result<StreamCursor> {
        let (cursor, _) = self
            .open_stream_with_options(query, params, options, &ExecuteOptions::default())
            .await?;
        Ok(cursor)
    }

    async fn open_stream_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<(StreamCursor, Vec<DriverWarning>)> {
        let warnings = self.validate_execute_options(exec_options)?;
        let standard_conforming_strings = self.standard_conforming_strings();
        enforce_sql_guards(
            self.read_only,
            self.transaction_status != TransactionStatus::Idle,
            exec_options,
            query,
            standard_conforming_strings,
        )?;
        let fetch_size = i32::try_from(options.validate_fetch_size()?)
            .map_err(|_| NetError::ProtocolError("Stream fetch_size overflows i32".to_string()))?;

        let effective_timeout = exec_options.timeout.or(self.query_timeout);
        let cancel = exec_options.cancel.as_ref();
        let wrapped_read_only = self.needs_autocommit_read_only(exec_options)?;
        let mut wire_state = PgWireCancelState::default();
        let outcome = await_pg_cancellable!(
            cancel,
            effective_timeout,
            "Opening stream",
            self.open_stream_inner(
                query,
                params,
                fetch_size,
                exec_options.timeout,
                wrapped_read_only,
                &mut wire_state
            )
        );
        match outcome {
            Ok(Ok(mut cursor)) => {
                if wrapped_read_only
                    && let StreamCursor::Postgres(pg_cursor) = &mut cursor
                    && !pg_cursor.finished
                {
                    pg_cursor.read_only_tx = true;
                }
                Ok((cursor, warnings))
            }
            Ok(Err(err)) => {
                if wrapped_read_only {
                    let _ = self.finish_autocommit_read_only(false).await;
                }
                Err(err)
            }
            Err(reason) => {
                let err = self.recover_after_cancel(wire_state, reason).await;
                if wrapped_read_only {
                    let _ = self.finish_autocommit_read_only(false).await;
                }
                Err(err)
            }
        }
    }

    async fn next_stream_chunk(
        &mut self,
        cursor: &mut StreamCursor,
    ) -> Result<Option<ResultChunk>> {
        self.next_stream_chunk_with_cancel(cursor, None).await
    }

    async fn next_stream_chunk_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        match cursor {
            StreamCursor::Postgres(pg_cursor) => {
                self.next_stream_chunk_inner(pg_cursor, cancel).await
            }
            StreamCursor::Buffered(_) => {
                if cancel.is_some_and(CancelHandle::is_cancelled) {
                    cursor.close_buffered();
                    return Err(NetError::Cancelled(
                        "Stream cancelled before next chunk".to_string(),
                    ));
                }
                Ok(cursor.next_buffered_chunk())
            }
            #[cfg(feature = "bolt")]
            StreamCursor::Bolt(_) => Err(NetError::ProtocolError(
                "Bolt stream cursor passed to PostgreSQL connection".to_string(),
            )),
        }
    }

    async fn close_stream(&mut self, cursor: &mut StreamCursor) -> Result<()> {
        self.close_stream_with_cancel(cursor, None).await
    }

    async fn close_stream_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<()> {
        match cursor {
            StreamCursor::Postgres(pg_cursor) => {
                if cancel.is_some_and(CancelHandle::is_cancelled)
                    && !pg_cursor.wire_clean
                    && !pg_cursor.finished
                {
                    let wire_state = PgWireCancelState {
                        write_started: true,
                        write_finished: true,
                        needs_sync: true,
                        active_portal: Some(pg_cursor.portal_name.clone()),
                        pending_statement_key: None,
                    };
                    let _ = self
                        .recover_after_cancel(
                            wire_state,
                            NetError::Cancelled("Stream closed after cancel".into()),
                        )
                        .await;
                    pg_cursor.decoder.discard_partial_chunk();
                    pg_cursor.execute_in_flight = false;
                    pg_cursor.has_more = false;
                    pg_cursor.finished = true;
                    pg_cursor.failed = false;
                    pg_cursor.cancelled_mid_read = false;
                    pg_cursor.wire_clean = !self.is_broken && !self.has_active_portal;
                    return Ok(());
                }
                let to = pg_cursor.query_timeout.or(self.query_timeout);
                if let Some(to) = to {
                    match tokio::time::timeout(to, self.close_stream_inner(pg_cursor)).await {
                        Ok(res) => res,
                        Err(_) => {
                            let wire_state = PgWireCancelState {
                                write_started: true,
                                write_finished: true,
                                needs_sync: true,
                                active_portal: Some(pg_cursor.portal_name.clone()),
                                pending_statement_key: None,
                            };
                            let err = self
                                .recover_after_cancel(
                                    wire_state,
                                    NetError::Timeout(format!(
                                        "Closing stream timed out after {:?}",
                                        to
                                    )),
                                )
                                .await;
                            pg_cursor.decoder.discard_partial_chunk();
                            pg_cursor.mark_failed_broken();
                            pg_cursor.wire_clean = !self.is_broken && !self.has_active_portal;
                            Err(err)
                        }
                    }
                } else {
                    self.close_stream_inner(pg_cursor).await
                }
            }
            StreamCursor::Buffered(_) => {
                cursor.close_buffered();
                Ok(())
            }
            #[cfg(feature = "bolt")]
            StreamCursor::Bolt(_) => Err(NetError::ProtocolError(
                "Bolt stream cursor passed to PostgreSQL connection".to_string(),
            )),
        }
    }

    fn stream_close_timeout(&self) -> Duration {
        self.query_timeout.unwrap_or_else(|| Duration::from_secs(5))
    }
}

fn savepoint_name_error(name: &str) -> NetError {
    NetError::TransactionError(format!(
        "Invalid savepoint name '{name}'; expected an unquoted SQL identifier"
    ))
}

/// Appends an unnamed `Parse`/`Bind`/`Execute` cycle for a control statement.
fn push_unnamed_statement(messages: &mut Vec<FrontendMessage>, sql: &str) {
    messages.push(FrontendMessage::Parse {
        name: String::new(),
        query: sql.to_string(),
        param_types: Vec::new(),
    });
    messages.push(FrontendMessage::Bind {
        portal: String::new(),
        statement: String::new(),
        param_formats: Vec::new(),
        params: Vec::new(),
        result_formats: vec![0],
    });
    messages.push(FrontendMessage::Execute {
        portal: String::new(),
        max_rows: 0,
    });
}

/// Returns the user statement's command tag from a pipelined read-only cycle.
fn user_command_tag(tags: &[String]) -> Option<String> {
    tags.iter()
        .rev()
        .find(|tag| !tag.eq_ignore_ascii_case("BEGIN") && !tag.eq_ignore_ascii_case("COMMIT"))
        .cloned()
}

enum ExtendedPayload {
    Legacy {
        columns: Vec<String>,
        field_types: Vec<i32>,
        field_type_modifiers: Vec<i32>,
        rows: Vec<Vec<Option<String>>>,
    },
    Direct(PgRowDecoder),
}

/// Fully drained response to an extended-query cycle.
struct ExtendedResponse {
    payload: ExtendedPayload,
    summary: QuerySummary,
    command_tag: Option<String>,
    /// Every `CommandComplete` tag in wire order (a pipelined cycle can carry several).
    command_tags: Vec<String>,
    error: Option<NetError>,
    decode_error: Option<NetError>,
    /// SQLSTATE of the first `ErrorResponse`, used to invalidate prepared statements.
    error_code: Option<String>,
    transaction_status: TransactionStatus,
    parameter_status: Vec<(String, String)>,
}

/// Reads extended-query responses until `ReadyForQuery`, even after an error.
async fn read_extended_response<R>(
    reader: &mut R,
    read_buf: &mut BytesMut,
    statement: Option<&str>,
    sent_statement: Option<&str>,
    standard_conforming_strings: bool,
    mode: Option<ResultMode>,
    agtype_oid: Option<i32>,
) -> Result<ExtendedResponse>
where
    R: AsyncRead + Unpin,
{
    let payload = match mode {
        Some(m) => ExtendedPayload::Direct(PgRowDecoder::new(m)),
        None => ExtendedPayload::Legacy {
            columns: Vec::new(),
            field_types: Vec::new(),
            field_type_modifiers: Vec::new(),
            rows: Vec::new(),
        },
    };
    let mut response = ExtendedResponse {
        payload,
        summary: QuerySummary::empty(),
        command_tag: None,
        command_tags: Vec::new(),
        error: None,
        decode_error: None,
        error_code: None,
        transaction_status: TransactionStatus::Idle,
        parameter_status: Vec::new(),
    };

    loop {
        let msg = read_backend_message(reader, read_buf).await?;
        match msg {
            BackendMessage::ParseComplete
            | BackendMessage::BindComplete
            | BackendMessage::CloseComplete
            | BackendMessage::NoData
            | BackendMessage::EmptyQueryResponse => {}
            BackendMessage::RowDescription(fields) => match &mut response.payload {
                ExtendedPayload::Legacy {
                    columns,
                    field_types,
                    field_type_modifiers,
                    ..
                } => {
                    *field_types = fields.iter().map(|f| f.type_oid).collect();
                    *field_type_modifiers = fields.iter().map(|f| f.type_modifier).collect();
                    *columns = fields.into_iter().map(|f| f.name).collect();
                }
                ExtendedPayload::Direct(decoder) => {
                    let field_types: Vec<i32> = fields.iter().map(|f| f.type_oid).collect();
                    let field_type_modifiers: Vec<i32> =
                        fields.iter().map(|f| f.type_modifier).collect();
                    let columns: Vec<String> = fields.into_iter().map(|f| f.name).collect();
                    let age_cols: Vec<bool> = match agtype_oid {
                        Some(oid) => field_types.iter().map(|oid_i| *oid_i == oid).collect(),
                        None => Vec::new(),
                    };
                    decoder.set_schema(columns, &field_types, &field_type_modifiers, &age_cols);
                }
            },
            BackendMessage::DataRow(vals) => match &mut response.payload {
                ExtendedPayload::Legacy { rows, .. } => {
                    let mut row = Vec::with_capacity(vals.len());
                    for val in vals {
                        match val {
                            Some(bytes) => {
                                let s = String::from_utf8_lossy(&bytes).into_owned();
                                row.push(Some(s));
                            }
                            None => row.push(None),
                        }
                    }
                    rows.push(row);
                }
                ExtendedPayload::Direct(decoder) => {
                    if response.decode_error.is_none()
                        && let Err(err) = decoder.push_row(vals)
                    {
                        response.decode_error = Some(err);
                    }
                }
            },
            BackendMessage::CommandComplete(tag) => {
                parse_command_tag(&tag, &mut response.summary);
                response.command_tags.push(tag.clone());
                response.command_tag = Some(tag);
            }
            BackendMessage::ReadyForQuery(status) => {
                response.transaction_status = status;
                break;
            }
            BackendMessage::ErrorResponse(diag) => {
                // Keep draining until ReadyForQuery: the server discards the
                // rest of this extended-protocol cycle and reports the final
                // transaction state there.
                if response.error.is_none() {
                    response.error_code = Some(diag.code.clone());
                    response.error = Some(pg_diag_to_error_remapped(
                        &diag,
                        statement,
                        sent_statement,
                        standard_conforming_strings,
                    ));
                }
            }
            BackendMessage::NoticeResponse(diag) => {
                response
                    .summary
                    .notifications
                    .push(diag.to_query_notification());
            }
            BackendMessage::ParameterStatus { name, value } => {
                response.parameter_status.push((name, value));
            }
            other => {
                tracing::trace!("Ignored message during extended query: {:?}", other);
            }
        }
    }

    Ok(response)
}

/// Parses PostgreSQL command tag (e.g. `INSERT 0 1`, `DELETE 5`, `UPDATE 2`) into summary metrics.
fn parse_command_tag(tag: &str, summary: &mut QuerySummary) {
    let parts: Vec<&str> = tag.split_whitespace().collect();
    if parts.is_empty() {
        return;
    }

    match parts[0] {
        "INSERT" => {
            if let Some(count_str) = parts.get(2)
                && let Ok(c) = count_str.parse::<u64>()
            {
                summary.nodes_created += c;
            }
        }
        "DELETE" => {
            if let Some(count_str) = parts.get(1)
                && let Ok(c) = count_str.parse::<u64>()
            {
                summary.nodes_deleted += c;
            }
        }
        "UPDATE" => {
            if let Some(count_str) = parts.get(1)
                && let Ok(c) = count_str.parse::<u64>()
            {
                summary.properties_set += c;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

    #[test]
    fn savepoint_name_validation_matches_main_rules_and_error_type() {
        assert!(voyager_ogm::ident::validate_savepoint_name(&"a".repeat(64)).is_ok());
        assert!(voyager_ogm::ident::validate_savepoint_name("spé").is_err());
        let error = savepoint_name_error("spé");
        assert!(matches!(error, NetError::TransactionError(_)));
        assert_eq!(
            error.to_string(),
            "Transaction error: Invalid savepoint name 'spé'; expected an unquoted SQL identifier"
        );
    }

    fn frame(msg_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(msg_type);
        out.extend_from_slice(&(4 + payload.len() as i32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn error_frame(message: &str) -> Vec<u8> {
        error_frame_with_code("42601", message)
    }

    fn error_frame_with_code(code: &str, message: &str) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"SERROR\0");
        payload.push(b'C');
        payload.extend_from_slice(code.as_bytes());
        payload.push(0);
        payload.push(b'M');
        payload.extend_from_slice(message.as_bytes());
        payload.push(0);
        payload.push(0);
        frame(b'E', &payload)
    }

    #[test]
    fn multiple_statement_guard_uses_postgres_lexical_rules() {
        for single in [
            "SELECT 1",
            "SELECT 1;",
            "SELECT ';' AS semi; -- trailing comment",
            "SELECT 1 /* ; nested /* ; */ still comment */;",
        ] {
            assert!(
                reject_multiple_statements(single, "execute()", true).is_ok(),
                "{single}"
            );
        }
        for multi in [
            "SELECT 1; SELECT 2",
            "SELECT $$a;b$$; SELECT 2",
            "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1;'; SELECT f()",
        ] {
            let error = reject_multiple_statements(multi, "execute()", true)
                .expect_err("multi-statement SQL must be rejected");
            assert_eq!(error.code(), voyager_ogm::ErrorCode::ExecutionError);
            assert!(error.to_string().contains("42601"), "{error}");
            assert!(
                error
                    .to_string()
                    .contains("execute() accepts a single SQL statement"),
                "{error}"
            );
        }

        // With standard_conforming_strings=off a backslash keeps the quote open,
        // so this is one statement and must not be split at the `;`.
        let scs_off_single = "SELECT 'a\\';b' AS s";
        assert!(reject_multiple_statements(scs_off_single, "execute()", false).is_ok());
        let scs_on_error = reject_multiple_statements(scs_off_single, "execute()", true)
            .expect_err("scs=on closes the string before the semicolon");
        assert_eq!(
            scs_on_error.code(),
            voyager_ogm::ErrorCode::UnterminatedQueryText
        );
        assert!(
            scs_on_error
                .to_string()
                .contains("unterminated string literal"),
            "{scs_on_error}"
        );
    }

    #[test]
    fn unterminated_text_is_reported_before_the_multi_statement_split() {
        for query in [
            "SELECT 1; SELECT 'x",
            "SELECT 1; SELECT \"x",
            "SELECT 1; SELECT /* x",
            "SELECT 1; DO $$ x",
        ] {
            let error = reject_multiple_statements(query, "execute()", true)
                .expect_err("unterminated text must be refused");
            assert_eq!(
                error.code(),
                voyager_ogm::ErrorCode::UnterminatedQueryText,
                "{query}: {error}"
            );
            assert!(
                error
                    .to_string()
                    .contains("the statement is refused before it is sent"),
                "{query}: {error}"
            );
            assert!(!error.to_string().contains("42601"), "{query}: {error}");
        }
    }

    /// One client-to-server flush, delimited by `Sync` or a simple `Query`.
    #[derive(Default)]
    struct FrontendBatch {
        parses: Vec<String>,
        queries: Vec<String>,
        closes: Vec<(u8, String)>,
        syncs: usize,
        flushes: usize,
    }

    async fn read_frontend_batch(stream: &mut TcpStream) -> std::io::Result<FrontendBatch> {
        let mut batch = FrontendBatch::default();
        loop {
            let mut header = [0u8; 5];
            stream.read_exact(&mut header).await?;
            let msg_type = header[0];
            let length = i32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
            let mut payload = vec![0u8; length.saturating_sub(4)];
            stream.read_exact(&mut payload).await?;
            match msg_type {
                b'P' => {
                    let name_end = payload
                        .iter()
                        .position(|b| *b == 0)
                        .unwrap_or(payload.len());
                    let query_start = name_end.saturating_add(1);
                    let query_end = payload[query_start..]
                        .iter()
                        .position(|b| *b == 0)
                        .map(|offset| query_start + offset)
                        .unwrap_or(payload.len());
                    batch.parses.push(
                        String::from_utf8_lossy(&payload[query_start..query_end]).into_owned(),
                    );
                }
                b'Q' => {
                    let query =
                        String::from_utf8_lossy(&payload[..payload.len().saturating_sub(1)])
                            .into_owned();
                    batch.queries.push(query);
                    return Ok(batch);
                }
                b'C' => {
                    let target_type = payload.first().copied().unwrap_or(b'P');
                    let name_start = 1.min(payload.len());
                    let name_end = payload[name_start..]
                        .iter()
                        .position(|b| *b == 0)
                        .map(|offset| name_start + offset)
                        .unwrap_or(payload.len());
                    batch.closes.push((
                        target_type,
                        String::from_utf8_lossy(&payload[name_start..name_end]).into_owned(),
                    ));
                }
                b'S' => {
                    batch.syncs += 1;
                    return Ok(batch);
                }
                b'H' => {
                    batch.flushes += 1;
                    return Ok(batch);
                }
                _ => {}
            }
        }
    }

    async fn fake_connection(stream: TcpStream, read_only: bool) -> PostgresConnection {
        let std_stream = stream.into_std().unwrap();
        let probe = std_stream.try_clone().unwrap();
        let stream = TcpStream::from_std(std_stream).unwrap();
        PostgresConnection {
            stream: NetStream::Plain(stream),
            socket_probe: Some(probe),
            read_buf: BytesMut::new(),
            write_buf: BytesMut::new(),
            uri: ParsedUri::parse("postgresql://user@127.0.0.1:1/postgres").unwrap(),
            server_parameters: HashMap::new(),
            backend_pid: 0,
            secret_key: 0,
            transaction_status: TransactionStatus::Idle,
            is_broken: false,
            has_active_portal: false,
            next_portal_id: 0,
            is_age_initialized: false,
            agtype_oid: None,
            pg_type_names: HashMap::new(),
            query_timeout: None,
            last_command_tag: None,
            prepared_statements: PreparedStatementCache::new(0),
            read_only,
            pgq_supported: None,
        }
    }

    fn ready_frame(status: u8) -> Vec<u8> {
        frame(b'Z', &[status])
    }

    fn test_row_description(fields: &[(&str, i32)]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(fields.len() as i16).to_be_bytes());
        for (name, oid) in fields {
            payload.extend_from_slice(name.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&0i32.to_be_bytes());
            payload.extend_from_slice(&0i16.to_be_bytes());
            payload.extend_from_slice(&oid.to_be_bytes());
            payload.extend_from_slice(&(-1i16).to_be_bytes());
            payload.extend_from_slice(&(-1i32).to_be_bytes());
            payload.extend_from_slice(&0i16.to_be_bytes());
        }
        frame(b'T', &payload)
    }

    fn test_data_row(values: &[Option<&str>]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&(values.len() as i16).to_be_bytes());
        for value in values {
            match value {
                Some(text) => {
                    payload.extend_from_slice(&(text.len() as i32).to_be_bytes());
                    payload.extend_from_slice(text.as_bytes());
                }
                None => payload.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        frame(b'D', &payload)
    }

    #[tokio::test]
    async fn recognized_types_send_no_type_name_lookup() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.queries, vec!["SELECT 1".to_string()]);
            let mut response = test_row_description(&[("n", 23)]);
            response.extend_from_slice(&test_data_row(&[Some("1")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
            let mut extra = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(200), socket.read(&mut extra))
                    .await
                    .is_err(),
                "a recognised column type must not trigger a declared type-name lookup round trip"
            );
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let result = conn
            .execute_with_mode("SELECT 1", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("recognised type execute");
        assert_eq!(result.row_count(), 1);
        assert_eq!(conn.last_command_tag(), Some("SELECT 1"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn unknown_type_lookup_is_batched_and_cached_per_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for step in 0..3 {
                let batch = read_frontend_batch(&mut socket).await.unwrap();
                assert_eq!(batch.queries.len(), 1, "step {step}: {:?}", batch.queries);
                let sql = &batch.queries[0];
                let mut response = Vec::new();
                if step == 1 {
                    assert!(sql.contains("format_type"), "step {step}: {sql}");
                    assert!(sql.contains("unnest"), "step {step}: {sql}");
                    assert!(sql.contains("1560"), "step {step}: {sql}");
                    response.extend_from_slice(&test_row_description(&[
                        ("o", 20),
                        ("format_type", 25),
                    ]));
                    response.extend_from_slice(&test_data_row(&[Some("1560"), Some("bit")]));
                    response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
                } else {
                    assert!(!sql.contains("format_type"), "step {step}: {sql}");
                    response.extend_from_slice(&test_row_description(&[("b", 1560)]));
                    response.extend_from_slice(&test_data_row(&[Some("0101")]));
                    response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
                }
                response.extend_from_slice(&ready_frame(b'I'));
                socket.write_all(&response).await.unwrap();
            }
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        for sql in ["SELECT '0101'::bit AS b", "SELECT '0000'::bit AS b"] {
            let result = conn
                .execute_with_mode(sql, &HashMap::new(), ResultMode::Rows)
                .await
                .expect("unrecognised type execute");
            assert_eq!(
                result.result_rows.as_deref().unwrap()[0][0],
                crate::value::ResultValue::Str("0101".into())
            );
            assert_eq!(result.column_hints.len(), 1);
            match &result.column_hints[0] {
                ColumnHint::PgUnknownText { type_name } => {
                    assert_eq!(type_name.as_deref(), Some("bit"));
                }
                other => panic!("expected PgUnknownText, got {other:?}"),
            }
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn failed_type_lookup_keeps_text_and_neutral_label() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let first = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(first.queries, vec!["SELECT '0101'::bit AS b".to_string()]);
            let mut response = test_row_description(&[("b", 1560)]);
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert!(lookup.queries[0].contains("format_type"));
            let mut failure =
                error_frame_with_code("42501", "permission denied for function format_type");
            failure.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&failure).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let result = conn
            .execute_with_mode("SELECT '0101'::bit AS b", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("lookup failure must not fail the query");
        assert_eq!(
            result.result_rows.as_deref().unwrap()[0][0],
            crate::value::ResultValue::Str("0101".into())
        );
        assert_eq!(
            result.column_hints[0],
            ColumnHint::PgUnknownText { type_name: None }
        );
        assert_eq!(conn.last_command_tag(), Some("SELECT 1"));
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn high_oid_lookup_uses_unnest_format_type_and_ignores_unknown_names() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let first = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(
                first.queries,
                vec!["SELECT 'x'::zz_high AS v, 1::zz_unknown AS u".to_string()]
            );
            let mut response = test_row_description(&[("v", -2147483647), ("u", 999999)]);
            response.extend_from_slice(&test_data_row(&[Some("x"), Some("1")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            let sql = &lookup.queries[0];
            assert!(
                sql.contains("unnest('{999999,2147483649}'::oid[])"),
                "{sql}"
            );
            assert!(sql.contains("format_type(o, NULL)"), "{sql}");
            assert!(!sql.contains("pg_type"), "{sql}");
            let mut response = test_row_description(&[("o", 20), ("format_type", 25)]);
            response.extend_from_slice(&test_data_row(&[Some("2147483649"), Some("zz_high")]));
            response.extend_from_slice(&test_data_row(&[Some("999999"), Some("???")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 2\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let result = conn
            .execute_with_mode(
                "SELECT 'x'::zz_high AS v, 1::zz_unknown AS u",
                &HashMap::new(),
                ResultMode::Rows,
            )
            .await
            .expect("high OID execute");
        assert_eq!(
            result.column_hints,
            vec![
                ColumnHint::PgUnknownText {
                    type_name: Some("zz_high".into()),
                },
                ColumnHint::PgUnknownText { type_name: None },
            ]
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn failed_type_lookup_in_transaction_keeps_transaction_usable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let first = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(first.queries, vec!["SELECT '0101'::bit AS b".to_string()]);
            let mut response = test_row_description(&[("b", 1560)]);
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let savepoint = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(savepoint.queries, vec!["SAVEPOINT voyager_ty".to_string()]);
            let mut response = frame(b'C', b"SAVEPOINT\0");
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert!(lookup.queries[0].contains("format_type"));
            let mut failure =
                error_frame_with_code("42501", "permission denied for function format_type");
            failure.extend_from_slice(&ready_frame(b'E'));
            socket.write_all(&failure).await.unwrap();

            let rollback = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(
                rollback.queries,
                vec!["ROLLBACK TO SAVEPOINT voyager_ty; RELEASE SAVEPOINT voyager_ty".to_string()]
            );
            let mut response = frame(b'C', b"ROLLBACK\0");
            response.extend_from_slice(&frame(b'C', b"RELEASE\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let next = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(next.queries, vec!["SELECT 1 AS ok".to_string()]);
            let mut response = test_row_description(&[("ok", 23)]);
            response.extend_from_slice(&test_data_row(&[Some("1")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        conn.transaction_status = TransactionStatus::InTransaction;
        let result = conn
            .execute_with_mode("SELECT '0101'::bit AS b", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("lookup failure in transaction must keep rows");
        assert_eq!(
            result.result_rows.as_deref().unwrap()[0][0],
            crate::value::ResultValue::Str("0101".into())
        );
        assert_eq!(
            result.column_hints[0],
            ColumnHint::PgUnknownText { type_name: None }
        );
        assert_eq!(conn.last_command_tag(), Some("SELECT 1"));
        assert_eq!(conn.transaction_status(), TransactionStatus::InTransaction);
        assert!(conn.is_valid());

        let next = conn
            .execute_with_mode("SELECT 1 AS ok", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("transaction must stay usable");
        assert_eq!(
            next.result_rows.as_deref().unwrap()[0][0],
            crate::value::ResultValue::Int(1)
        );
        assert_eq!(conn.transaction_status(), TransactionStatus::InTransaction);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_resolves_names_and_caches_for_next_query() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            assert_eq!(open.parses, vec!["SELECT b FROM t".to_string()]);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&test_data_row(&[Some("0000")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            let lookup_sql = lookup
                .parses
                .iter()
                .find(|sql| sql.contains("format_type"))
                .expect("lookup parse");
            assert!(
                lookup_sql.contains("unnest('{1560}'::oid[])"),
                "{lookup_sql}"
            );
            assert!(lookup_sql.contains("format_type(o, NULL)"), "{lookup_sql}");
            assert!(!lookup_sql.contains("pg_type"), "{lookup_sql}");
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("o", 20), ("format_type", 25)]));
            response.extend_from_slice(&test_data_row(&[Some("1560"), Some("bit")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&frame(b'3', &[]));
            response.extend_from_slice(&frame(b'3', &[]));
            socket.write_all(&response).await.unwrap();

            let exec = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(exec.flushes, 1);
            assert!(exec.parses.is_empty());
            let mut response = test_data_row(&[Some("1010")]);
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            socket.write_all(&response).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            assert!(close.queries.is_empty());
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();

            let second = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(second.queries, vec!["SELECT '1010'::bit AS b".to_string()]);
            let mut response = test_row_description(&[("b", 1560)]);
            response.extend_from_slice(&test_data_row(&[Some("1010")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
            let mut extra = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(200), socket.read(&mut extra))
                    .await
                    .is_err(),
                "cached OID must not trigger another lookup"
            );
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let mut cursor = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect("stream open");
        assert_eq!(
            cursor.column_hints()[0],
            ColumnHint::PgUnknownText {
                type_name: Some("bit".into()),
            }
        );
        let chunk1 = conn.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
        assert_eq!(chunk1.num_rows(), 2);
        assert_eq!(
            chunk1.rows[0][0],
            crate::value::ResultValue::Str("0101".into())
        );
        let chunk2 = conn.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
        assert_eq!(chunk2.num_rows(), 1);
        assert_eq!(
            chunk2.rows[0][0],
            crate::value::ResultValue::Str("1010".into())
        );
        assert!(conn.next_stream_chunk(&mut cursor).await.unwrap().is_none());

        let result = conn
            .execute_with_mode("SELECT '1010'::bit AS b", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("second query");
        assert_eq!(
            result.column_hints[0],
            ColumnHint::PgUnknownText {
                type_name: Some("bit".into()),
            }
        );
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_early_close_reuses_connection() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&test_data_row(&[Some("0000")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("o", 20), ("format_type", 25)]));
            response.extend_from_slice(&test_data_row(&[Some("1560"), Some("bit")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&frame(b'3', &[]));
            response.extend_from_slice(&frame(b'3', &[]));
            socket.write_all(&response).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            assert_eq!(close.flushes, 0);
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();

            let second = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(second.queries, vec!["SELECT '1010'::bit AS b".to_string()]);
            let mut response = test_row_description(&[("b", 1560)]);
            response.extend_from_slice(&test_data_row(&[Some("1010")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let mut cursor = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect("stream open");
        let chunk = conn.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
        assert_eq!(chunk.num_rows(), 2);
        conn.close_stream(&mut cursor).await.expect("early close");
        assert!(!conn.has_active_portal());
        assert!(conn.is_valid());

        let result = conn
            .execute_with_mode("SELECT '1010'::bit AS b", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("query after early close");
        assert_eq!(
            result.column_hints[0],
            ColumnHint::PgUnknownText {
                type_name: Some("bit".into()),
            }
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_error_in_transaction_rolls_back_savepoint() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let savepoint = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(savepoint.queries, vec!["SAVEPOINT voyager_ty".to_string()]);
            let mut response = frame(b'C', b"SAVEPOINT\0");
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            socket
                .write_all(&error_frame_with_code("42501", "permission denied"))
                .await
                .unwrap();

            let sync = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(sync.syncs, 1);
            socket.write_all(&ready_frame(b'E')).await.unwrap();

            let close_statement = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close_statement.syncs, 1);
            assert_eq!(
                close_statement.closes,
                vec![(b'S', "voyager_ty_s_1".to_string())]
            );
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'E'));
            socket.write_all(&response).await.unwrap();

            let rollback = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(
                rollback.queries,
                vec!["ROLLBACK TO SAVEPOINT voyager_ty; RELEASE SAVEPOINT voyager_ty".to_string()]
            );
            let mut response = frame(b'C', b"ROLLBACK\0");
            response.extend_from_slice(&frame(b'C', b"RELEASE\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();

            let next = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(next.queries, vec!["SELECT 1 AS ok".to_string()]);
            let mut response = test_row_description(&[("ok", 23)]);
            response.extend_from_slice(&test_data_row(&[Some("1")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        conn.transaction_status = TransactionStatus::InTransaction;
        let mut cursor = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect("stream open");
        assert_eq!(
            cursor.column_hints()[0],
            ColumnHint::PgUnknownText { type_name: None }
        );
        let chunk = conn.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
        assert_eq!(chunk.num_rows(), 1);
        assert_eq!(
            chunk.rows[0][0],
            crate::value::ResultValue::Str("0101".into())
        );
        conn.close_stream(&mut cursor).await.expect("close stream");
        assert_eq!(conn.transaction_status(), TransactionStatus::InTransaction);
        let next = conn
            .execute_with_mode("SELECT 1 AS ok", &HashMap::new(), ResultMode::Rows)
            .await
            .expect("transaction must stay usable");
        assert_eq!(
            next.result_rows.as_deref().unwrap()[0][0],
            crate::value::ResultValue::Int(1)
        );
        assert_eq!(conn.transaction_status(), TransactionStatus::InTransaction);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_error_closes_named_statement() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            socket
                .write_all(&error_frame_with_code(
                    "42501",
                    "permission denied for function format_type",
                ))
                .await
                .unwrap();

            let sync = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(sync.syncs, 1);
            socket.write_all(&ready_frame(b'I')).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            assert_eq!(close.closes, vec![(b'S', "voyager_ty_s_1".to_string())]);
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let error = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect_err("lookup failure on a suspended stream must fail");
        assert!(error.to_string().contains("42501"), "{error}");
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn completed_stream_lookup_error_closes_statement_and_sets_execution_time() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            socket
                .write_all(&error_frame_with_code(
                    "42501",
                    "permission denied for function format_type",
                ))
                .await
                .unwrap();

            let sync = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(sync.syncs, 1);
            socket.write_all(&ready_frame(b'I')).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            assert_eq!(close.closes, vec![(b'S', "voyager_ty_s_1".to_string())]);
            tokio::time::sleep(Duration::from_millis(10)).await;
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let mut cursor = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect("completed stream lookup failure must keep rows");
        assert_eq!(
            cursor.column_hints()[0],
            ColumnHint::PgUnknownText { type_name: None }
        );
        assert!(
            cursor.summary().execution_time_ms >= 5,
            "completed lookup-error stream summary must record execution time: {}",
            cursor.summary().execution_time_ms
        );
        let chunk = conn.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
        assert_eq!(chunk.num_rows(), 1);
        assert_eq!(
            chunk.rows[0][0],
            crate::value::ResultValue::Str("0101".into())
        );
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_connection_loss_fails_and_marks_broken() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            drop(socket);
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let error = conn
            .open_stream("SELECT b FROM t", &HashMap::new(), &StreamOptions::new(2))
            .await
            .expect_err("connection loss during lookup must fail");
        assert!(
            matches!(
                error,
                NetError::IoError(_) | NetError::ProtocolError(_) | NetError::Closed(_)
            ),
            "unexpected error: {error:?}"
        );
        assert!(!conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_timeout_fails_and_recovers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            let sync = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(sync.syncs, 1);
            socket.write_all(&ready_frame(b'I')).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let options = ExecuteOptions::default().with_timeout(Duration::from_millis(100));
        let error = conn
            .open_stream_with_options(
                "SELECT b FROM t",
                &HashMap::new(),
                &StreamOptions::new(2),
                &options,
            )
            .await
            .expect_err("timeout during lookup must fail");
        assert!(matches!(error, NetError::Timeout(_)), "got: {error:?}");
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn streaming_type_lookup_cancel_fails_and_recovers() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let open = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(open.flushes, 1);
            let mut response = frame(b'1', &[]);
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&test_row_description(&[("b", 1560)]));
            response.extend_from_slice(&test_data_row(&[Some("0101")]));
            response.extend_from_slice(&frame(b's', &[]));
            socket.write_all(&response).await.unwrap();

            let lookup = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(lookup.flushes, 1);
            let sync = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(sync.syncs, 1);
            socket.write_all(&ready_frame(b'I')).await.unwrap();

            let close = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(close.syncs, 1);
            let mut response = frame(b'3', &[]);
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        let cancel = CancelHandle::new();
        let canceller = cancel.clone();
        let cancelling = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            canceller.cancel();
        });
        let options = ExecuteOptions::default().with_cancel(cancel);
        let error = conn
            .open_stream_with_options(
                "SELECT b FROM t",
                &HashMap::new(),
                &StreamOptions::new(2),
                &options,
            )
            .await
            .expect_err("cancellation during lookup must fail");
        cancelling.await.unwrap();
        assert!(matches!(error, NetError::Cancelled(_)), "got: {error:?}");
        assert!(conn.is_valid());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn extended_error_drains_to_ready_for_query_and_recovers() {
        let (mut client, mut server) = duplex(4096);
        let mut read_buf = BytesMut::new();

        let mut first_cycle = Vec::new();
        first_cycle.extend_from_slice(&frame(b'1', &[])); // ParseComplete
        first_cycle.extend_from_slice(&frame(b'2', &[])); // BindComplete
        first_cycle.extend_from_slice(&error_frame("syntax error at or near \"%\""));
        first_cycle.extend_from_slice(&ready_frame(b'E')); // failed transaction
        server.write_all(&first_cycle).await.unwrap();

        let first = read_extended_response(
            &mut client,
            &mut read_buf,
            Some("SELECT 1"),
            None,
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(first.error.is_some());
        assert_eq!(first.error_code.as_deref(), Some("42601"));
        assert!(matches!(
            first.error.as_ref(),
            Some(NetError::DatabaseError(_))
        ));
        assert!(
            first
                .error
                .as_ref()
                .unwrap()
                .to_string()
                .contains("syntax error")
        );
        assert_eq!(
            first.transaction_status,
            TransactionStatus::FailedTransaction
        );
        match &first.payload {
            ExtendedPayload::Legacy { columns, .. } => assert!(columns.is_empty()),
            ExtendedPayload::Direct(_) => panic!("expected legacy payload"),
        }

        let mut second_cycle = Vec::new();
        // RowDescription with one text column "n"
        let mut row_desc = Vec::new();
        row_desc.extend_from_slice(&1i16.to_be_bytes());
        row_desc.extend_from_slice(b"n\0");
        row_desc.extend_from_slice(&0i32.to_be_bytes()); // table oid
        row_desc.extend_from_slice(&0i16.to_be_bytes()); // column attr
        row_desc.extend_from_slice(&25i32.to_be_bytes()); // text
        row_desc.extend_from_slice(&(-1i16).to_be_bytes()); // varlena
        row_desc.extend_from_slice(&(-1i32).to_be_bytes()); // typmod
        row_desc.extend_from_slice(&0i16.to_be_bytes()); // text format
        second_cycle.extend_from_slice(&frame(b'T', &row_desc));

        let mut data_row = Vec::new();
        data_row.extend_from_slice(&1i16.to_be_bytes());
        data_row.extend_from_slice(&3i32.to_be_bytes());
        data_row.extend_from_slice(b"one");
        second_cycle.extend_from_slice(&frame(b'D', &data_row));
        second_cycle.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
        second_cycle.extend_from_slice(&ready_frame(b'I'));
        server.write_all(&second_cycle).await.unwrap();

        let second = read_extended_response(
            &mut client,
            &mut read_buf,
            Some("SELECT 1"),
            None,
            true,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(second.error.is_none());
        assert_eq!(second.transaction_status, TransactionStatus::Idle);
        match &second.payload {
            ExtendedPayload::Legacy { columns, rows, .. } => {
                assert_eq!(columns, &vec!["n".to_string()]);
                assert_eq!(rows, &vec![vec![Some("one".to_string())]]);
            }
            ExtendedPayload::Direct(_) => panic!("expected legacy payload"),
        }
        assert_eq!(second.command_tag.as_deref(), Some("SELECT 1"));
    }

    #[tokio::test]
    async fn is_locally_alive_rejects_leftover_buffered_bytes() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let _server = listener.accept().await.unwrap().0;

        let std_client = client.into_std().unwrap();
        let probe = std_client.try_clone().unwrap();
        let stream = TcpStream::from_std(std_client).unwrap();
        let mut conn = PostgresConnection {
            stream: NetStream::Plain(stream),
            socket_probe: Some(probe),
            read_buf: BytesMut::new(),
            write_buf: BytesMut::new(),
            uri: ParsedUri::parse("postgresql://user@127.0.0.1:1/postgres").unwrap(),
            server_parameters: HashMap::new(),
            backend_pid: 0,
            secret_key: 0,
            transaction_status: TransactionStatus::Idle,
            is_broken: false,
            has_active_portal: false,
            next_portal_id: 0,
            is_age_initialized: false,
            agtype_oid: None,
            pg_type_names: HashMap::new(),
            query_timeout: None,
            last_command_tag: None,
            prepared_statements: PreparedStatementCache::new(0),
            read_only: false,
            pgq_supported: None,
        };

        assert!(conn.is_locally_alive());
        conn.read_buf.extend_from_slice(b"\x00");
        assert!(
            !conn.is_locally_alive(),
            "an idle connection with unread buffered bytes must not be reused"
        );
    }

    fn statement_key(sql: &str, oids: &[i32]) -> StatementKey {
        StatementKey {
            sql: sql.to_string(),
            parameter_oids: oids.to_vec(),
        }
    }

    #[test]
    fn prepared_statement_cache_is_bounded_lru_and_closes_evictions() {
        let mut cache = PreparedStatementCache::new(2);
        let first = statement_key("SELECT $1::int", &[20]);
        let second = statement_key("SELECT $1::text", &[0]);
        let third = statement_key("SELECT $1::bool", &[16]);

        let plan = cache.acquire(&first);
        assert!(plan.needs_parse);
        assert!(plan.evicted.is_none());
        let first_name = plan.name;
        assert_eq!(cache.len(), 1);

        // A hit reuses the same server-side name and does not re-parse.
        let hit = cache.acquire(&first);
        assert!(!hit.needs_parse);
        assert_eq!(hit.name, first_name);

        cache.acquire(&second);
        assert_eq!(cache.len(), 2);

        // Touch `first` so `second` is the least recently used entry.
        let hit = cache.acquire(&first);
        assert!(!hit.needs_parse);
        assert_eq!(hit.name, first_name);

        // Inserting a third statement evicts the least recently used (`second`).
        let plan = cache.acquire(&third);
        assert!(plan.needs_parse);
        assert!(plan.evicted.is_some());
        assert_ne!(plan.evicted.as_deref(), Some(first_name.as_str()));
        assert_eq!(cache.len(), 2);

        // The still-cached `first` is a hit again.
        let hit = cache.acquire(&first);
        assert!(!hit.needs_parse);
        assert_eq!(hit.name, first_name);
    }

    #[test]
    fn prepared_statement_cache_zero_capacity_uses_unnamed_statements() {
        let mut cache = PreparedStatementCache::new(0);
        let key = statement_key("SELECT $1::int", &[20]);
        for _ in 0..3 {
            let plan = cache.acquire(&key);
            assert!(plan.needs_parse);
            assert!(plan.name.is_empty());
            assert!(plan.evicted.is_none());
            assert_eq!(cache.len(), 0);
        }
    }

    #[test]
    fn prepared_statement_cache_key_separates_parameter_types() {
        let mut cache = PreparedStatementCache::new(8);
        let as_int = statement_key("SELECT $1", &[20]);
        let as_text = statement_key("SELECT $1", &[0]);
        let first = cache.acquire(&as_int).name;
        let second = cache.acquire(&as_text).name;
        assert_ne!(first, second);
        assert_eq!(cache.len(), 2);
    }

    #[tokio::test]
    async fn extended_query_collects_notice_responses_into_summary() {
        let (mut client, mut server) = duplex(4096);
        let mut read_buf = BytesMut::new();

        let mut notice_payload = Vec::new();
        notice_payload.extend_from_slice(b"SNOTICE\0");
        notice_payload.extend_from_slice(b"C00000\0");
        notice_payload.extend_from_slice(b"Mzz_drv399 notice\0");
        notice_payload.extend_from_slice(b"Dextra detail\0");
        notice_payload.extend_from_slice(b"Htry again\0");
        notice_payload.extend_from_slice(b"P5\0");
        notice_payload.push(0);

        let mut cycle = Vec::new();
        cycle.extend_from_slice(&frame(b'1', &[]));
        cycle.extend_from_slice(&frame(b'2', &[]));
        cycle.extend_from_slice(&frame(b'n', &[]));
        cycle.extend_from_slice(&frame(b'N', &notice_payload));
        cycle.extend_from_slice(&frame(b'C', b"DO\0"));
        cycle.extend_from_slice(&ready_frame(b'I'));
        server.write_all(&cycle).await.unwrap();

        let res = read_extended_response(
            &mut client,
            &mut read_buf,
            Some("DO $$ BEGIN RAISE NOTICE 'zz_drv399 notice'; END $$"),
            None,
            true,
            Some(ResultMode::Rows),
            None,
        )
        .await
        .unwrap();
        assert!(res.error.is_none());
        assert_eq!(res.summary.notifications.len(), 1);
        let n = &res.summary.notifications[0];
        assert_eq!(n.code, "00000");
        assert_eq!(n.severity, "NOTICE");
        assert_eq!(n.title, "NOTICE");
        assert!(n.description.contains("zz_drv399 notice"));
        assert!(n.description.contains("Detail: extra detail"));
        assert!(n.description.contains("Hint: try again"));
        assert_eq!(n.position.as_ref().and_then(|p| p.offset), Some(4));
    }

    #[tokio::test]
    async fn read_only_autocommit_execute_uses_one_pipelined_round_trip() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.syncs, 1, "one Sync closes the pipeline");
            assert!(
                batch.queries.is_empty(),
                "success path must never use a simple Query: {:?}",
                batch.queries
            );
            assert_eq!(
                batch.parses,
                vec![
                    "BEGIN TRANSACTION READ ONLY".to_string(),
                    "SELECT 1".to_string(),
                    "COMMIT".to_string(),
                ]
            );

            let mut response = Vec::new();
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'C', b"BEGIN\0"));
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'n', &[]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'C', b"COMMIT\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();

            let mut extra = [0u8; 1];
            assert!(
                tokio::time::timeout(Duration::from_millis(200), socket.read(&mut extra))
                    .await
                    .is_err(),
                "a successful read-only execute must not need a second round trip"
            );
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, true).await;
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            conn.execute_with_options(
                "SELECT 1",
                &HashMap::new(),
                ResultMode::Rows,
                &ExecuteOptions::default(),
            ),
        )
        .await
        .expect("execute timed out")
        .expect("execute failed");
        assert_eq!(conn.transaction_status(), TransactionStatus::Idle);
        assert_eq!(conn.last_command_tag(), Some("SELECT 1"));
        assert!(result.columns.is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_only_autocommit_execute_rolls_back_with_one_extra_round_trip_on_error() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let statement = "INSERT INTO t VALUES (1)";
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.syncs, 1, "one Sync closes the pipeline");
            assert!(batch.queries.is_empty());
            assert_eq!(
                batch.parses,
                vec![
                    "BEGIN TRANSACTION READ ONLY".to_string(),
                    statement.to_string(),
                    "COMMIT".to_string(),
                ]
            );

            let mut response = Vec::new();
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'C', b"BEGIN\0"));
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&error_frame_with_code(
                "25006",
                "cannot execute INSERT in a read-only transaction",
            ));
            response.extend_from_slice(&ready_frame(b'E'));
            socket.write_all(&response).await.unwrap();

            let rollback = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(rollback.syncs, 0);
            assert_eq!(rollback.parses.len(), 0);
            assert_eq!(rollback.queries, vec!["ROLLBACK;".to_string()]);

            let mut rollback_response = Vec::new();
            rollback_response.extend_from_slice(&frame(b'C', b"ROLLBACK\0"));
            rollback_response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&rollback_response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, true).await;
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            conn.execute_with_options(
                statement,
                &HashMap::new(),
                ResultMode::Rows,
                &ExecuteOptions::default(),
            ),
        )
        .await
        .expect("execute timed out")
        .expect_err("a read-only write must fail");
        assert!(matches!(error, NetError::ReadOnlyViolation(_)));
        assert_eq!(conn.transaction_status(), TransactionStatus::Idle);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_only_autocommit_execute_rolls_back_after_cancel_and_is_reusable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.syncs, 1, "one Sync closes the pipeline");
            assert_eq!(
                batch.parses,
                vec![
                    "BEGIN TRANSACTION READ ONLY".to_string(),
                    "SELECT pg_sleep(10)".to_string(),
                    "COMMIT".to_string(),
                ]
            );

            // The client cancels while the server is still executing the statement.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut response = Vec::new();
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'C', b"BEGIN\0"));
            response.extend_from_slice(&error_frame_with_code(
                "57014",
                "canceling statement due to user request",
            ));
            response.extend_from_slice(&ready_frame(b'E'));
            socket.write_all(&response).await.unwrap();

            let rollback = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(rollback.queries, vec!["ROLLBACK;".to_string()]);
            let mut rollback_response = Vec::new();
            rollback_response.extend_from_slice(&frame(b'C', b"ROLLBACK\0"));
            rollback_response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&rollback_response).await.unwrap();

            let retry = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(
                retry.parses,
                vec![
                    "BEGIN TRANSACTION READ ONLY".to_string(),
                    "SELECT 1".to_string(),
                    "COMMIT".to_string(),
                ]
            );
            let mut retry_response = Vec::new();
            retry_response.extend_from_slice(&frame(b'1', &[]));
            retry_response.extend_from_slice(&frame(b'2', &[]));
            retry_response.extend_from_slice(&frame(b'C', b"BEGIN\0"));
            retry_response.extend_from_slice(&frame(b'1', &[]));
            retry_response.extend_from_slice(&frame(b'2', &[]));
            retry_response.extend_from_slice(&frame(b'n', &[]));
            retry_response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            retry_response.extend_from_slice(&frame(b'1', &[]));
            retry_response.extend_from_slice(&frame(b'2', &[]));
            retry_response.extend_from_slice(&frame(b'C', b"COMMIT\0"));
            retry_response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&retry_response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, true).await;
        let cancel = CancelHandle::new();
        let trigger = cancel.clone();
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            trigger.cancel();
        });
        let options = ExecuteOptions {
            cancel: Some(cancel),
            ..ExecuteOptions::default()
        };
        let error = tokio::time::timeout(
            Duration::from_secs(2),
            conn.execute_with_options(
                "SELECT pg_sleep(10)",
                &HashMap::new(),
                ResultMode::Rows,
                &options,
            ),
        )
        .await
        .expect("execute timed out")
        .expect_err("a cancelled statement must fail");
        canceller.await.unwrap();
        assert!(matches!(error, NetError::Cancelled(_)), "{error:?}");
        assert_eq!(conn.transaction_status(), TransactionStatus::Idle);
        assert!(conn.is_valid(), "the cancelled connection must be reusable");

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            conn.execute_with_options(
                "SELECT 1",
                &HashMap::new(),
                ResultMode::Rows,
                &ExecuteOptions::default(),
            ),
        )
        .await
        .expect("retry timed out")
        .expect("the connection must be reusable after a cancelled read-only execute");
        assert!(result.columns.is_empty());
        assert_eq!(conn.last_command_tag(), Some("SELECT 1"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn read_only_in_transaction_execute_uses_extended_protocol() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.syncs, 1);
            assert!(
                batch.queries.is_empty(),
                "read-only in-transaction execute must never use simple query: {:?}",
                batch.queries
            );
            assert_eq!(batch.parses, vec!["SELECT 1".to_string()]);

            let mut response = Vec::new();
            response.extend_from_slice(&frame(b'1', &[]));
            response.extend_from_slice(&frame(b'2', &[]));
            response.extend_from_slice(&frame(b'n', &[]));
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'T'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, true).await;
        conn.transaction_status = TransactionStatus::InTransaction;
        let result = conn
            .execute("SELECT 1", &HashMap::new())
            .await
            .expect("in-tx extended select");
        assert!(result.columns.is_empty());
        assert_eq!(conn.transaction_status(), TransactionStatus::InTransaction);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn copy_stdout_and_stdin_refused_before_wire_and_connection_stays_usable() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            // Only the final `SELECT 1` should reach the wire!
            let batch = read_frontend_batch(&mut socket).await.unwrap();
            assert_eq!(batch.queries, vec!["SELECT 1".to_string()]);
            let mut response = Vec::new();
            response.extend_from_slice(&frame(b'C', b"SELECT 1\0"));
            response.extend_from_slice(&ready_frame(b'I'));
            socket.write_all(&response).await.unwrap();
        });

        let client = TcpStream::connect(addr).await.unwrap();
        let mut conn = fake_connection(client, false).await;
        for copy_sql in ["COPY (SELECT 1) TO STDOUT", "COPY t FROM STDIN"] {
            let err_exec = conn
                .execute(copy_sql, &HashMap::new())
                .await
                .expect_err("COPY streaming must fail");
            assert_eq!(
                err_exec.code(),
                voyager_ogm::ErrorCode::UnsupportedFeature,
                "{err_exec:?}"
            );
            assert!(err_exec.to_string().contains("SELECT"), "{err_exec}");
            let err_stream = conn
                .open_stream(copy_sql, &HashMap::new(), &StreamOptions::default())
                .await
                .expect_err("COPY streaming in open_stream must fail");
            assert_eq!(
                err_stream.code(),
                voyager_ogm::ErrorCode::UnsupportedFeature,
                "{err_stream:?}"
            );
        }

        conn.execute("SELECT 1", &HashMap::new())
            .await
            .expect("connection stays usable after client-side COPY refusal");
        server.await.unwrap();
    }
}
