//! Bolt asynchronous connection implementation over TCP or TLS streams.

use arrow_array::RecordBatch;
use async_trait::async_trait;
use bytes::BytesMut;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;
use tracing::debug;

use super::decode_result::{
    BoltResultDecoder, PullSuccessMeta, bolt_seconds_to_ms, decode_pull_success_metadata,
    decode_run_success_metadata, peek_bolt_message_tag,
};
use super::messages::{
    BoltRequest, BoltResponse, BoltRunExtra, encode_begin_message, encode_discard_message,
    encode_pull_all_message, encode_pull_message, encode_run_message,
};
use super::packstream::BoltValue;
use super::stream::{
    encode_chunks, read_message_frame_borrowed, read_message_frame_buffered, write_message_frame,
};
use crate::cancel::CancelHandle;
use crate::config::{Auth, ConnectionConfig};
use crate::engine::{
    AsyncConnection, DriverWarning, ExecuteOptions, NotificationPosition, QueryNotification,
    QueryResult, QuerySummary, ResultMode, ServerInfo,
};
use crate::error::{DatabaseErrorDetails, NetError, Result};
use crate::params::ParamValue;
use crate::stream::{ResultChunk, StreamCursor, StreamOptions};
use crate::tls::{NetStream, TlsVerification};
use crate::uri::ParsedUri;
use crate::value::arrow::ColumnHint;

/// Magic 4-byte header sent at the start of every Bolt TCP connection (`0x60 0x60 0xB0 0x17`).
pub const BOLT_MAGIC_PREAMBLE: [u8; 4] = [0x60, 0x60, 0xB0, 0x17];

/// Default version proposals sent during handshake negotiation (v5.4..=5.0, v4.4..=4.2).
pub const BOLT_PROPOSED_VERSIONS: [u8; 16] = [
    0x00, 0x04, 0x04, 0x05, // v5.4 down to v5.0 (5.4, 5.3, 5.2, 5.1, 5.0)
    0x00, 0x02, 0x04, 0x04, // v4.4 down to v4.2 (4.4, 4.3, 4.2)
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Negotiated Bolt protocol version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoltVersion {
    /// Major protocol version (e.g. 5).
    pub major: u8,
    /// Minor protocol version (e.g. 4).
    pub minor: u8,
}

/// Bolt wire-protocol cursor state for an active `PULL` / `DISCARD` stream.
#[derive(Debug)]
pub struct BoltStreamCursor {
    pub(crate) columns: Arc<[String]>,
    pub(crate) column_hints: Arc<[ColumnHint]>,
    pub(crate) summary: QuerySummary,
    pub(crate) fetch_size: i64,
    pub(crate) qid: Option<i64>,
    pub(crate) pull_in_flight: bool,
    pub(crate) has_more: bool,
    pub(crate) finished: bool,
    pub(crate) failed: bool,
    pub(crate) wire_clean: bool,
    pub(crate) cancelled_mid_read: bool,
    pub(crate) query_timeout: Option<Duration>,
    pub(crate) read_only_tx: bool,
    pub(crate) statement: String,
}

impl BoltStreamCursor {
    /// Returns `true` when no wire frames or open server cursor remain pending.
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

    /// Returns per-column Arrow conversion hints (always empty for dynamic Bolt).
    pub fn column_hints(&self) -> &Arc<[ColumnHint]> {
        &self.column_hints
    }

    /// Returns the query execution summary accumulated so far.
    pub fn summary(&self) -> &QuerySummary {
        &self.summary
    }

    fn mark_failed_broken(&mut self) {
        self.pull_in_flight = false;
        self.has_more = false;
        self.finished = true;
        self.failed = true;
        self.wire_clean = false;
        self.cancelled_mid_read = false;
    }

    fn apply_summary(&mut self, summary: &QuerySummary, server_time_reported: bool) {
        self.summary.nodes_created += summary.nodes_created;
        self.summary.nodes_deleted += summary.nodes_deleted;
        self.summary.relationships_created += summary.relationships_created;
        self.summary.relationships_deleted += summary.relationships_deleted;
        self.summary.properties_set += summary.properties_set;
        self.summary.labels_added += summary.labels_added;
        self.summary.labels_removed += summary.labels_removed;
        self.summary.indexes_added += summary.indexes_added;
        self.summary.constraints_added += summary.constraints_added;
        if server_time_reported
            || (self.summary.execution_time_ms == 0 && summary.execution_time_ms > 0)
        {
            self.summary.execution_time_ms = summary.execution_time_ms;
        }
        self.summary
            .notifications
            .extend(summary.notifications.iter().cloned());
    }

    fn apply_pull_meta(&mut self, meta: &PullSuccessMeta) {
        self.apply_summary(&meta.summary, meta.server_time_reported);
    }

    fn apply_fallback_success_meta(&mut self, metadata: &HashMap<String, BoltValue>) {
        let (parsed, server_time_reported) =
            BoltConnection::<NetStream>::parse_summary_metrics(metadata);
        self.apply_summary(&parsed, server_time_reported);
    }
}

const MAX_RETAINED_WRITE_BUF_CAPACITY: usize = 64 * 1024;
const BOLT_CANCEL_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Default, Clone, Copy)]
struct BoltWireCancelState {
    write_started: bool,
    write_finished: bool,
    pending_replies: usize,
}

fn bolt_failure_is_timeout(code: &str, msg: &str) -> bool {
    let lc = code.to_ascii_lowercase();
    let lm = msg.to_ascii_lowercase();
    lc.contains("timedout")
        || lc.contains("timeout")
        || lm.contains("transaction timeout")
        || lm.contains("execution timeout")
        || lm.contains("timed out")
}

fn bolt_failure_to_error(code: &str, msg: &str) -> NetError {
    if crate::circuit::is_read_only_rejection(Some(code), msg) {
        NetError::ReadOnlyViolation(format!("{code}: {msg}"))
    } else if bolt_failure_is_timeout(code, msg) {
        NetError::Timeout(format!("{code}: {msg}"))
    } else {
        NetError::ProtocolError(format!("{code}: {msg}"))
    }
}

fn parse_bolt_failure_position(map: &HashMap<String, BoltValue>) -> NotificationPosition {
    let read_u64 = |key: &str| match map.get(key) {
        Some(BoltValue::Integer(n)) => Some((*n).max(0) as u64),
        _ => None,
    };
    NotificationPosition {
        offset: read_u64("offset"),
        line: read_u64("line"),
        column: read_u64("column"),
    }
}

/// Converts a Bolt `FAILURE` metadata map into a structured database error.
///
/// Neo4j and Memgraph report the status code in `code`/`neo4j_code`/`gql_status`
/// and may attach a `diagnostic_record` with a `_position` map.
fn bolt_failure_metadata_to_error(
    metadata: &HashMap<String, BoltValue>,
    statement: Option<&str>,
) -> NetError {
    let code = metadata
        .get("code")
        .and_then(BoltValue::as_str)
        .or_else(|| metadata.get("neo4j_code").and_then(BoltValue::as_str))
        .or_else(|| metadata.get("gql_status").and_then(BoltValue::as_str))
        .unwrap_or("Neo.ClientError.Statement.SyntaxError");
    let msg = metadata
        .get("message")
        .and_then(BoltValue::as_str)
        .or_else(|| metadata.get("description").and_then(BoltValue::as_str))
        .or_else(|| {
            metadata
                .get("status_description")
                .and_then(BoltValue::as_str)
        })
        .unwrap_or("Query failed");
    if crate::circuit::is_read_only_rejection(Some(code), msg) {
        return NetError::ReadOnlyViolation(format!("{code}: {msg}"));
    }
    if bolt_failure_is_timeout(code, msg) {
        return NetError::Timeout(format!("{code}: {msg}"));
    }
    let diag = match metadata.get("diagnostic_record") {
        Some(BoltValue::Map(map)) => Some(map),
        _ => None,
    };
    let hint = metadata
        .get("hint")
        .and_then(BoltValue::as_str)
        .or_else(|| {
            diag.and_then(|d| d.get("_hint"))
                .and_then(BoltValue::as_str)
        });
    let position = diag
        .and_then(|d| d.get("_position"))
        .and_then(|value| match value {
            BoltValue::Map(map) => Some(parse_bolt_failure_position(map)),
            _ => None,
        })
        .or_else(|| crate::error::position_from_error_message(msg));
    let mut details = DatabaseErrorDetails::new(format!("{code}: {msg}"));
    if let Some(statement) = statement {
        details = details.with_statement(statement);
    }
    if let Some(hint) = hint {
        details = details.with_hint(hint);
    }
    if let Some(position) = position {
        details = details.with_position(position);
    }
    NetError::DatabaseError(Box::new(details))
}

macro_rules! await_bolt_cancellable {
    ($self:ident, $wire_state:ident, $cancel:expr, $effective_timeout:expr, $label:expr, $io_expr:expr) => {{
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

#[inline]
fn clear_reusable_buf(buf: &mut BytesMut, default_cap: usize) {
    buf.clear();
    if buf.capacity() > MAX_RETAINED_WRITE_BUF_CAPACITY {
        *buf = BytesMut::with_capacity(default_cap);
    }
}

/// Physical asynchronous Bolt connection managing socket I/O, PackStream framing, and state.
pub struct BoltConnection<S: AsyncRead + AsyncWrite + Unpin + Send + Sync = NetStream> {
    stream: S,
    socket_probe: Option<std::net::TcpStream>,
    local_alive_check: fn(&S, Option<&std::net::TcpStream>) -> bool,
    read_buf: BytesMut,
    frame_buf: Vec<u8>,
    write_buf: BytesMut,
    msg_buf: BytesMut,
    decoder: BoltResultDecoder,
    version: BoltVersion,
    /// True when Bolt 4.4 negotiated the `"utc"` patch via `patch_bolt`.
    utc_patched: bool,
    /// Database selected in the URI or connection config, sent in `RUN` and `BEGIN` on Bolt 4.0+.
    database: Option<String>,
    /// Database bound to the active explicit transaction, if one is open.
    tx_database: Option<String>,
    is_valid: bool,
    is_tls: bool,
    in_transaction: bool,
    /// The active explicit transaction was opened in read-only mode, including a
    /// per-transaction `read_only` option on a writable connection.
    tx_read_only: bool,
    /// A `RESET` was written after a failure and its `SUCCESS` is still unread.
    pending_reset: bool,
    server_agent: Option<String>,
    /// Connection id reported by the Bolt `HELLO` response, when present.
    server_connection_id: Option<String>,
    /// Last bookmark string received from the server.
    pub last_bookmark: Option<String>,
    /// Last execution metadata received from RUN and PULL responses.
    pub last_metadata: Option<HashMap<String, BoltValue>>,
    /// Client-side execution timeout for individual queries.
    pub query_timeout: Option<Duration>,
    /// Enforce wire-level read-only access mode (`mode: "r"`) on `RUN` and `BEGIN`.
    read_only: bool,
}

impl BoltConnection<NetStream> {
    /// Establishes a new connection to the target Bolt endpoint and performs handshake/auth.
    ///
    /// TLS is used when the URI scheme (`bolt+s`, `neo4j+ssc`, ...) or `config.tls` asks for
    /// it; a TLS request is never downgraded to plaintext. Without the `tls` Cargo feature a
    /// TLS request fails with [`NetError::TlsError`].
    pub async fn connect(config: &ConnectionConfig) -> Result<Self> {
        use crate::config::TlsMode;
        let uri = ParsedUri::parse(&config.uri)?;
        let mode = match (config.tls, uri.tls) {
            (TlsMode::Disabled, uri_mode) => uri_mode,
            (TlsMode::SelfSigned, TlsMode::Required) => {
                return Err(NetError::TlsError(format!(
                    "ConnectionConfig asks for TlsMode::SelfSigned, which would weaken the verified TLS that the URI for '{}' requires",
                    uri.host
                )));
            }
            (config_mode, _) => config_mode,
        };
        if mode != TlsMode::Disabled && !crate::tls::TLS_AVAILABLE {
            return Err(crate::tls::tls_unavailable(uri.protocol, &uri.host));
        }
        let addr = uri.socket_addr();

        debug!("Connecting to Bolt server at {}", addr);
        match timeout(
            config.connect_timeout,
            Self::connect_raw(config, &uri, mode),
        )
        .await
        {
            Ok(res) => res,
            Err(_) => Err(NetError::Timeout(format!(
                "Connection or handshake to Bolt server at {} timed out after {:?}",
                addr, config.connect_timeout
            ))),
        }
    }

    /// Returns whether the connection is encrypted with TLS.
    pub fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    async fn connect_raw(
        config: &ConnectionConfig,
        uri: &ParsedUri,
        mode: crate::config::TlsMode,
    ) -> Result<Self> {
        let addr = uri.socket_addr();
        let (stream, socket_probe) = crate::tls::connect_tcp(&addr).await.map_err(|e| {
            NetError::ConnectionFailed(format!("Failed to connect to {}: {}", addr, e))
        })?;

        // Bolt starts TLS before the handshake preamble.
        let mut stream = match TlsVerification::for_mode(mode) {
            Some(verification) => {
                let options = config
                    .tls_options
                    .clone()
                    .or(crate::tls::TlsOptions::from_params(&uri.params));
                crate::tls::upgrade(stream, uri.protocol, &uri.host, verification, &options).await?
            }
            None => NetStream::Plain(stream),
        };

        // 1. Send Handshake
        let mut handshake_bytes = Vec::with_capacity(20);
        handshake_bytes.extend_from_slice(&BOLT_MAGIC_PREAMBLE);
        handshake_bytes.extend_from_slice(&BOLT_PROPOSED_VERSIONS);

        stream.write_all(&handshake_bytes).await.map_err(|e| {
            NetError::ConnectionFailed(format!("Failed to write Bolt handshake: {}", e))
        })?;
        stream.flush().await.map_err(|e| {
            NetError::ConnectionFailed(format!("Failed to flush Bolt handshake: {}", e))
        })?;

        // 2. Read Server Version Response (4 bytes)
        let mut version_resp = [0u8; 4];
        stream.read_exact(&mut version_resp).await.map_err(|e| {
            NetError::ConnectionFailed(format!("Failed to read Bolt version response: {}", e))
        })?;

        if version_resp == [0, 0, 0, 0] {
            return Err(NetError::ProtocolError(
                "Bolt server rejected proposed protocol versions".to_string(),
            ));
        }

        let major = version_resp[3];
        let minor = version_resp[2];
        let is_proposed = version_resp[0] == 0
            && version_resp[1] == 0
            && ((major == 5 && (0..=4).contains(&minor))
                || (major == 4 && (2..=4).contains(&minor)));
        if !is_proposed {
            return Err(NetError::ProtocolError(format!(
                "Bolt server returned invalid or unproposed protocol version bytes: {:02x?}",
                version_resp
            )));
        }
        let version = BoltVersion { major, minor };
        debug!("Negotiated Bolt protocol version v{}.{}", major, minor);

        // 3. Send HELLO / Auth Handshake
        let auth: &Auth = match &config.auth {
            Auth::None => &uri.auth,
            other => other,
        };

        let db = config.database.as_deref().or(uri.database.as_deref());

        let is_tls = stream.is_tls();
        let mut conn = Self {
            stream,
            socket_probe: Some(socket_probe),
            local_alive_check: crate::tls::is_stream_locally_alive,
            read_buf: BytesMut::with_capacity(65536),
            frame_buf: Vec::new(),
            write_buf: BytesMut::with_capacity(1024),
            msg_buf: BytesMut::with_capacity(512),
            decoder: BoltResultDecoder::new(),
            version,
            utc_patched: false,
            database: db.map(str::to_string),
            tx_database: None,
            is_valid: true,
            is_tls,
            in_transaction: false,
            tx_read_only: false,
            pending_reset: false,
            server_agent: None,
            server_connection_id: None,
            last_bookmark: None,
            last_metadata: None,
            query_timeout: config.query_timeout,
            read_only: config.read_only,
        };

        let is_v51_or_higher = version.major > 5 || (version.major == 5 && version.minor >= 1);
        let is_v53_or_higher = version.major > 5 || (version.major == 5 && version.minor >= 3);

        if is_v51_or_higher {
            // 3a. Bolt 5.1+: HELLO without auth, followed by LOGON
            let user_agent = concat!("Voyager-OGM/", env!("CARGO_PKG_VERSION"));
            let hello_req = if is_v53_or_higher {
                BoltRequest::hello_v53(user_agent, None)
            } else {
                BoltRequest::hello_v51(user_agent, None)
            };
            conn.send_request(&hello_req).await?;
            let resp = conn.receive_response().await?;

            match resp {
                BoltResponse::Success { metadata } => {
                    conn.record_server_metadata(&metadata);
                }
                BoltResponse::Failure { metadata } => {
                    let code = metadata
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("HelloError");
                    let msg = metadata
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Handshake failed");
                    conn.is_valid = false;
                    return Err(NetError::ProtocolError(format!("{}: {}", code, msg)));
                }
                other => {
                    conn.is_valid = false;
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected response to HELLO: {:?}",
                        other
                    )));
                }
            }

            // 3b. Send LOGON
            let logon_req = BoltRequest::logon_with_auth(auth);
            conn.send_request(&logon_req).await?;
            let resp = conn.receive_response().await?;

            match resp {
                BoltResponse::Success { .. } => {}
                BoltResponse::Failure { metadata } => {
                    let code = metadata
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("AuthError");
                    let msg = metadata
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Authentication failed");
                    conn.is_valid = false;
                    return Err(NetError::AuthenticationFailed(format!("{}: {}", code, msg)));
                }
                other => {
                    conn.is_valid = false;
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected response to LOGON: {:?}",
                        other
                    )));
                }
            }
        } else {
            // 3. Legacy Bolt <= 5.0: HELLO with inline auth (and utc patch on 4.4)
            let patches: &[&str] = if version.major == 4 && version.minor == 4 {
                &["utc"]
            } else {
                &[]
            };
            let hello_req = BoltRequest::hello_legacy_with_auth(
                concat!("Voyager-OGM/", env!("CARGO_PKG_VERSION")),
                auth,
                db,
                patches,
            );
            conn.send_request(&hello_req).await?;
            let resp = conn.receive_response().await?;

            match resp {
                BoltResponse::Success { metadata } => {
                    conn.record_server_metadata(&metadata);
                    if let Some(applied) = metadata.get("patch_bolt").and_then(BoltValue::as_list)
                        && applied.iter().any(|v| v.as_str() == Some("utc"))
                    {
                        conn.utc_patched = true;
                        debug!("Negotiated Bolt 4.4 utc patch");
                    }
                }
                BoltResponse::Failure { metadata } => {
                    let code = metadata
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("AuthError");
                    let msg = metadata
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Authentication failed");
                    conn.is_valid = false;
                    return Err(NetError::AuthenticationFailed(format!("{}: {}", code, msg)));
                }
                other => {
                    conn.is_valid = false;
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected response to HELLO: {:?}",
                        other
                    )));
                }
            }
        }

        Ok(conn)
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + Sync> BoltConnection<S> {
    /// Creates a `BoltConnection` from an existing stream and negotiated version (useful for tests/stubs).
    pub fn from_stream(stream: S, version: BoltVersion) -> Self {
        Self {
            stream,
            socket_probe: None,
            local_alive_check: |_, _| true,
            read_buf: BytesMut::with_capacity(65536),
            frame_buf: Vec::new(),
            write_buf: BytesMut::with_capacity(1024),
            msg_buf: BytesMut::with_capacity(512),
            decoder: BoltResultDecoder::new(),
            version,
            utc_patched: false,
            database: None,
            tx_database: None,
            is_valid: true,
            is_tls: false,
            in_transaction: false,
            tx_read_only: false,
            pending_reset: false,
            server_agent: None,
            server_connection_id: None,
            last_bookmark: None,
            last_metadata: None,
            query_timeout: None,
            read_only: false,
        }
    }

    /// Returns `true` when this connection enforces wire-level read-only mode.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Enables or disables wire-level read-only mode (`mode: "r"`).
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Returns the negotiated Bolt protocol version.
    pub fn version(&self) -> BoltVersion {
        self.version
    }

    /// Returns `true` when zoned datetimes use UTC epoch seconds (`Bolt >= 5.0` or Bolt 4.4 `utc` patch).
    pub fn uses_utc_datetimes(&self) -> bool {
        self.version.major >= 5 || self.utc_patched
    }

    /// Returns the database selected in the URI or connection config, if any.
    pub fn database(&self) -> Option<&str> {
        self.database.as_deref()
    }

    /// Returns the server agent string if reported by the database server.
    pub fn server_agent(&self) -> Option<&str> {
        self.server_agent.as_deref()
    }

    fn record_server_metadata(&mut self, metadata: &HashMap<String, BoltValue>) {
        if let Some(agent) = metadata.get("server").and_then(|v| v.as_str()) {
            self.server_agent = Some(agent.to_string());
            debug!("Connected to Bolt server agent: {}", agent);
        }
        if let Some(connection_id) = metadata.get("connection_id").and_then(|v| v.as_str()) {
            self.server_connection_id = Some(connection_id.to_string());
        }
    }

    /// Returns the active query timeout.
    pub fn query_timeout(&self) -> Option<Duration> {
        self.query_timeout
    }

    /// Sets the query timeout for this connection.
    pub fn set_query_timeout(&mut self, timeout: Option<Duration>) {
        self.query_timeout = timeout;
    }

    /// Sends an encoded `BoltRequest` message frame over the stream.
    pub async fn send_request(&mut self, request: &BoltRequest) -> Result<()> {
        clear_reusable_buf(&mut self.msg_buf, 512);
        clear_reusable_buf(&mut self.write_buf, 1024);
        request.encode(&mut self.msg_buf);
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        write_message_frame(&mut self.stream, &self.write_buf).await
    }

    /// Receives and decodes a single `BoltResponse` message from the stream.
    pub async fn receive_response(&mut self) -> Result<BoltResponse> {
        let mut frame_bytes =
            read_message_frame_buffered(&mut self.stream, &mut self.read_buf).await?;
        BoltResponse::decode(&mut frame_bytes)
    }

    /// Converts raw records and column names into an Apache Arrow `RecordBatch`.
    pub fn build_record_batch(
        columns: &[String],
        records: &[Vec<BoltValue>],
    ) -> Result<RecordBatch> {
        crate::bolt::canonical::build_bolt_record_batch(columns, records)
    }

    /// Parses execution mutation metrics from a `SUCCESS` response metadata map.
    fn parse_summary_metrics(metadata: &HashMap<String, BoltValue>) -> (QuerySummary, bool) {
        let mut summary = QuerySummary::empty();
        let mut server_time_reported = false;

        if let Some(BoltValue::Map(stats)) = metadata.get("stats") {
            if let Some(BoltValue::Integer(n)) = stats.get("nodes-created") {
                summary.nodes_created = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("nodes-deleted") {
                summary.nodes_deleted = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("relationships-created") {
                summary.relationships_created = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("relationships-deleted") {
                summary.relationships_deleted = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("properties-set") {
                summary.properties_set = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("labels-added") {
                summary.labels_added = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("labels-removed") {
                summary.labels_removed = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("indexes-added") {
                summary.indexes_added = *n as u64;
            }
            if let Some(BoltValue::Integer(n)) = stats.get("constraints-added") {
                summary.constraints_added = *n as u64;
            }
        }

        if let Some(BoltValue::Integer(time)) =
            metadata.get("t_last").or_else(|| metadata.get("t_first"))
        {
            summary.execution_time_ms = (*time).max(0) as u64;
            server_time_reported = true;
        }
        if !server_time_reported
            && let Some(seconds) = metadata
                .get("plan_execution_time")
                .and_then(|value| match value {
                    BoltValue::Float(seconds) => Some(*seconds),
                    BoltValue::Integer(seconds) => Some(*seconds as f64),
                    _ => None,
                })
        {
            summary.execution_time_ms = bolt_seconds_to_ms(seconds);
            server_time_reported = true;
        }

        if let Some(plan) = metadata.get("plan").or_else(|| metadata.get("profile")) {
            summary.plan = Some(
                serde_json::to_string(&crate::bolt::bolt_value_to_canonical_json(plan))
                    .unwrap_or_default(),
            );
        }

        if let Some(BoltValue::List(notifs)) = metadata.get("notifications") {
            for item in notifs {
                if let BoltValue::Map(map) = item {
                    summary
                        .notifications
                        .push(Self::parse_bolt_notification(map));
                }
            }
        } else if let Some(BoltValue::List(statuses)) = metadata.get("statuses") {
            for item in statuses {
                if let BoltValue::Map(map) = item
                    && let Some(notif) = Self::parse_bolt_gql_status(map)
                {
                    summary.notifications.push(notif);
                }
            }
        }

        (summary, server_time_reported)
    }

    fn parse_bolt_position(map: &HashMap<String, BoltValue>) -> NotificationPosition {
        let read_u64 = |key: &str| match map.get(key) {
            Some(BoltValue::Integer(n)) => Some((*n).max(0) as u64),
            _ => None,
        };
        NotificationPosition {
            offset: read_u64("offset"),
            line: read_u64("line"),
            column: read_u64("column"),
        }
    }

    fn parse_bolt_notification(map: &HashMap<String, BoltValue>) -> QueryNotification {
        let position = match map.get("position") {
            Some(BoltValue::Map(pos)) => Some(Self::parse_bolt_position(pos)),
            _ => None,
        };
        QueryNotification {
            code: map
                .get("code")
                .and_then(BoltValue::as_str)
                .unwrap_or_default()
                .to_string(),
            title: map
                .get("title")
                .and_then(BoltValue::as_str)
                .unwrap_or_default()
                .to_string(),
            description: map
                .get("description")
                .and_then(BoltValue::as_str)
                .unwrap_or_default()
                .to_string(),
            severity: map
                .get("severity")
                .and_then(BoltValue::as_str)
                .unwrap_or_default()
                .to_string(),
            position,
            category: map
                .get("category")
                .and_then(BoltValue::as_str)
                .map(str::to_string),
            gql_status: None,
        }
    }

    fn parse_bolt_gql_status(map: &HashMap<String, BoltValue>) -> Option<QueryNotification> {
        let gql_status = map
            .get("gql_status")
            .and_then(BoltValue::as_str)
            .unwrap_or_default()
            .to_string();
        let neo4j_code = map
            .get("neo4j_code")
            .and_then(BoltValue::as_str)
            .map(str::to_string);
        if matches!(gql_status.as_str(), "00000" | "00001" | "02000") && neo4j_code.is_none() {
            return None;
        }
        let diag = match map.get("diagnostic_record") {
            Some(BoltValue::Map(m)) => Some(m),
            _ => None,
        };
        let severity = diag
            .and_then(|d| d.get("_severity"))
            .and_then(BoltValue::as_str)
            .unwrap_or_default()
            .to_string();
        let category = diag
            .and_then(|d| d.get("_classification"))
            .and_then(BoltValue::as_str)
            .map(str::to_string);
        let position = diag.and_then(|d| match d.get("_position") {
            Some(BoltValue::Map(pos)) => Some(Self::parse_bolt_position(pos)),
            _ => None,
        });
        let title = map
            .get("title")
            .and_then(BoltValue::as_str)
            .map(str::to_string)
            .or_else(|| category.clone())
            .unwrap_or_else(|| gql_status.clone());
        let description = map
            .get("description")
            .and_then(BoltValue::as_str)
            .or_else(|| map.get("status_description").and_then(BoltValue::as_str))
            .unwrap_or_default()
            .to_string();
        let code = neo4j_code.unwrap_or_else(|| gql_status.clone());
        Some(QueryNotification {
            code,
            title,
            description,
            severity,
            position,
            category,
            gql_status: (!gql_status.is_empty()).then_some(gql_status),
        })
    }

    /// Executes a parameterized query returning raw BoltValue records, projected columns, and summary.
    pub async fn execute_raw_records(
        &mut self,
        query: &str,
        params: &HashMap<String, BoltValue>,
    ) -> Result<(Vec<String>, Vec<Vec<BoltValue>>, QuerySummary)> {
        let (columns, records, summary, stream_err) = self
            .execute_raw_records_with_options(query, params, None, None, None, None)
            .await?;
        if let Some((code, msg)) = stream_err {
            return Err(NetError::ProtocolError(format!("{}: {}", code, msg)));
        }
        Ok((columns, records, summary))
    }

    /// Executes a parameterized query with advanced metadata options, returning records and stream errors.
    pub async fn execute_raw_records_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, BoltValue>,
        database: Option<&str>,
        tx_meta: Option<HashMap<String, BoltValue>>,
        timeout_ms: Option<i64>,
        bookmarks: Option<Vec<String>>,
    ) -> Result<(
        Vec<String>,
        Vec<Vec<BoltValue>>,
        QuerySummary,
        Option<(String, String)>,
    )> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.check_read_only_mutation(query, self.read_only || self.tx_read_only)?;

        let include_extra = self.allows_bolt_extra();
        let mut extra = HashMap::new();
        if include_extra {
            if let Some(db) = database {
                extra.insert("db".to_string(), BoltValue::String(db.to_string()));
            }
            if let Some(meta) = tx_meta {
                extra.insert("tx_metadata".to_string(), BoltValue::Map(meta));
            }
        }
        let effective_timeout = match timeout_ms {
            Some(timeout) if timeout > 0 => {
                if include_extra {
                    extra.insert("tx_timeout".to_string(), BoltValue::Integer(timeout));
                }
                Some(Duration::from_millis(timeout as u64))
            }
            _ => {
                if let Some(to) = self.query_timeout {
                    if include_extra {
                        extra.insert(
                            "tx_timeout".to_string(),
                            BoltValue::Integer(to.as_millis() as i64),
                        );
                    }
                    Some(to)
                } else {
                    None
                }
            }
        };
        if include_extra && let Some(bms) = bookmarks {
            let bm_vals: Vec<BoltValue> = bms.into_iter().map(BoltValue::String).collect();
            extra.insert("bookmarks".to_string(), BoltValue::List(bm_vals));
        }

        if let Some(to) = effective_timeout {
            match timeout(to, self.execute_raw_records_inner(query, params, extra)).await {
                Ok(res) => res,
                Err(_) => {
                    self.is_valid = false;
                    Err(NetError::Timeout(format!(
                        "Query execution timed out after {:?}",
                        to
                    )))
                }
            }
        } else {
            self.execute_raw_records_inner(query, params, extra).await
        }
    }

    async fn execute_raw_records_inner(
        &mut self,
        query: &str,
        params: &HashMap<String, BoltValue>,
        extra: HashMap<String, BoltValue>,
    ) -> Result<(
        Vec<String>,
        Vec<Vec<BoltValue>>,
        QuerySummary,
        Option<(String, String)>,
    )> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }

        // 1. Pipeline RUN + PULL
        let run_req = BoltRequest::Run {
            query: query.to_string(),
            params: params.clone(),
            extra,
        };
        let pull_req = BoltRequest::pull_all();

        let mut write_buf = BytesMut::with_capacity(1024);
        let mut run_payload = BytesMut::with_capacity(512);
        run_req.encode(&mut run_payload);
        encode_chunks(&run_payload, &mut write_buf);

        let mut pull_payload = BytesMut::with_capacity(64);
        pull_req.encode(&mut pull_payload);
        encode_chunks(&pull_payload, &mut write_buf);

        self.is_valid = false;
        write_message_frame(&mut self.stream, &write_buf).await?;
        self.consume_pending_reset().await?;

        let mut collected_metadata = HashMap::new();

        // 2. Receive RUN response
        let run_resp = self.receive_response().await?;
        let columns: Vec<String> = match run_resp {
            BoltResponse::Success { ref metadata } => {
                collected_metadata.extend(metadata.clone());
                metadata
                    .get("fields")
                    .and_then(|v| v.as_list())
                    .map(|l| {
                        l.iter()
                            .filter_map(|v| v.as_str().map(|s| s.to_string()))
                            .collect::<Vec<String>>()
                    })
                    .unwrap_or_default()
            }
            BoltResponse::Failure { metadata } => {
                let code = metadata
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Neo.ClientError.Statement.SyntaxError");
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Query failed");
                self.receive_response().await?;
                self.send_deferred_reset().await?;
                return Err(NetError::ProtocolError(format!("{}: {}", code, msg)));
            }
            other => {
                return Err(NetError::ProtocolError(format!(
                    "Unexpected RUN response: {:?}",
                    other
                )));
            }
        };

        // 3. Receive stream of RECORDs
        let mut records = Vec::new();
        let mut stream_err = None;
        let summary = loop {
            let resp = self.receive_response().await?;
            match resp {
                BoltResponse::Record { fields } => {
                    records.push(fields);
                }
                BoltResponse::Success { metadata } => {
                    if let Some(BoltValue::String(bm)) = metadata.get("bookmark") {
                        self.last_bookmark = Some(bm.clone());
                    } else if let Some(BoltValue::List(bms)) = metadata.get("bookmarks")
                        && let Some(BoltValue::String(bm)) = bms.last()
                    {
                        self.last_bookmark = Some(bm.clone());
                    }
                    collected_metadata.extend(metadata.clone());
                    self.last_metadata = Some(collected_metadata);
                    self.is_valid = true;
                    let (summary, _) = Self::parse_summary_metrics(&metadata);
                    break summary;
                }
                BoltResponse::Failure { metadata } => {
                    let code = metadata
                        .get("code")
                        .and_then(|v| v.as_str())
                        .unwrap_or("StreamError");
                    let msg = metadata
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("Stream record failed");
                    self.send_deferred_reset().await?;
                    stream_err = Some((code.to_string(), msg.to_string()));
                    break QuerySummary::default();
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected stream response: {:?}",
                        other
                    )));
                }
            }
        };

        Ok((columns, records, summary, stream_err))
    }

    /// Begins an explicit transaction block.
    pub async fn begin_tx(&mut self, database: Option<&str>) -> Result<()> {
        self.begin_tx_with_options(database, None, None, None).await
    }

    /// Returns `true` when the connected peer identifies as Memgraph.
    fn is_memgraph(&self) -> bool {
        self.server_agent
            .as_deref()
            .is_some_and(|a| a.to_ascii_lowercase().contains("memgraph"))
    }

    fn is_falkordb(&self) -> bool {
        server_product_and_version(
            self.server_agent.as_deref(),
            self.server_connection_id.as_deref(),
        )
        .0
        .as_deref()
        .is_some_and(|product| product.eq_ignore_ascii_case("FalkorDB"))
    }

    /// Returns `true` when this connection sends Bolt `RUN`/`BEGIN` extra maps.
    ///
    /// FalkorDB 4.x over Bolt serves queries with an empty extra map from the
    /// default graph, while a non-empty extra map (for example a `tx_timeout`)
    /// reads and writes separate graph state that explicit transactions never
    /// see. Keep the extra map empty on detected FalkorDB-over-Bolt connections;
    /// query timeouts and read-only enforcement stay client-side.
    fn allows_bolt_extra(&self) -> bool {
        !self.is_falkordb()
    }

    /// Refuses explicit transactions on FalkorDB over Bolt, which ignores
    /// `ROLLBACK`.
    fn ensure_bolt_transaction_supported(&self) -> Result<()> {
        if self.is_falkordb() {
            return Err(falkordb_bolt_transaction_error());
        }
        Ok(())
    }

    /// Only Neo4j and Memgraph positively enforce Bolt read mode. FalkorDB over
    /// Bolt, an unrecognised product, and a missing or blank product need the
    /// client-side mutation check instead of trusting server enforcement.
    fn needs_client_read_only_check(&self) -> bool {
        match server_product_and_version(
            self.server_agent.as_deref(),
            self.server_connection_id.as_deref(),
        )
        .0
        .as_deref()
        {
            Some(product) => {
                !(product.eq_ignore_ascii_case("Neo4j") || product.eq_ignore_ascii_case("Memgraph"))
            }
            None => true,
        }
    }

    /// Rejects client-side when the server product does not positively enforce
    /// Bolt read mode: recognized mutations, destructive statements, and
    /// statements the classifier cannot prove are reads fail closed.
    fn check_read_only_mutation(&self, query: &str, effective_ro: bool) -> Result<()> {
        if !effective_ro || !self.needs_client_read_only_check() {
            return Ok(());
        }
        use voyager_ogm::governance::{
            GovernanceTarget, Strictness, classify_statement, evaluate_policy,
        };
        let target = if self.is_falkordb() {
            GovernanceTarget::CypherFalkorDb
        } else {
            GovernanceTarget::CypherBoltAmbiguous
        };
        let mut verdict = classify_statement(query, target);
        let dual = classify_statement(query, GovernanceTarget::Unknown);
        verdict.merge_flag_only_verdict(&dual);
        if let Err(refusal) = evaluate_policy(
            &verdict,
            Strictness::ReadOnly {
                server_enforced: false,
            },
        ) {
            let clause = refusal
                .clause
                .or(verdict.destructive_clause)
                .or(verdict.mutation_clause)
                .or(verdict.read_only_disallowed)
                .unwrap_or("statement");
            let message = if self.is_falkordb() {
                format!(
                    "FalkorDB over Bolt ignores Bolt read mode; query ({clause}) cannot be proven read-only and is refused on a read-only connection"
                )
            } else {
                format!(
                    "read-only connection could not confirm server-enforced read mode; query ({clause}) cannot be proven read-only and is refused client-side"
                )
            };
            return Err(NetError::ReadOnlyViolation(message));
        }
        Ok(())
    }

    fn engine_name(&self) -> &'static str {
        if self.is_memgraph() {
            "memgraph"
        } else {
            "neo4j"
        }
    }

    fn validate_execute_options(
        &self,
        options: &ExecuteOptions,
        allow_tx_controls: bool,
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
        if self.is_memgraph()
            && let Some(db) = options.database.as_deref().or(self.database.as_deref())
            && db != "memgraph"
        {
            return Err(NetError::UnsupportedOption(format!(
                "Memgraph supports only the 'memgraph' database; got '{db}'"
            )));
        }
        if let Some(ref db) = options.database {
            if self.version.major < 4 {
                return Err(NetError::UnsupportedOption(format!(
                    "Per-call 'database' override requires Bolt v4.0+ (negotiated v{}.{})",
                    self.version.major, self.version.minor
                )));
            }
            if self.in_transaction && !allow_tx_controls {
                let active_db = self
                    .tx_database
                    .as_deref()
                    .or(self.database.as_deref())
                    .or_else(|| self.is_memgraph().then_some("memgraph"));
                if active_db != Some(db.as_str()) {
                    return Err(NetError::UnsupportedOption(
                        "Per-call 'database' cannot be changed inside an active Bolt transaction"
                            .to_string(),
                    ));
                }
            }
        }

        if options.bookmarks.is_some() {
            if self.is_memgraph() {
                return Err(NetError::UnsupportedOption(
                    "Memgraph does not support causal consistency bookmarks".to_string(),
                ));
            }
            if self.in_transaction && !allow_tx_controls {
                return Err(NetError::UnsupportedOption(
                    "Bookmarks cannot be supplied to statements inside an active transaction; pass them to transaction()".to_string(),
                ));
            }
        }

        if self.in_transaction
            && !allow_tx_controls
            && options
                .tx_metadata
                .as_ref()
                .is_some_and(|meta| !meta.is_empty())
        {
            warnings.push(DriverWarning::option_ignored(
                "tx_metadata",
                self.engine_name(),
                "ignored on individual statements inside an active transaction; pass tx_metadata to transaction()",
            ));
        }

        Ok(warnings)
    }

    /// Sends an in-band Bolt `RESET` after client cancellation or timeout and drains all
    /// outstanding server frames so the socket returns cleanly to the pool when possible.
    async fn recover_after_cancel(
        &mut self,
        wire_state: BoltWireCancelState,
        reason: NetError,
    ) -> NetError {
        if !wire_state.write_started {
            return reason;
        }
        if !wire_state.write_finished {
            self.is_valid = false;
            self.pending_reset = false;
            return reason;
        }

        self.is_valid = false;
        let drain_res = timeout(BOLT_CANCEL_DRAIN_TIMEOUT, async {
            self.send_request(&BoltRequest::Reset).await?;
            let mut remaining = wire_state.pending_replies;
            loop {
                let frame = read_message_frame_borrowed(
                    &mut self.stream,
                    &mut self.read_buf,
                    &mut self.frame_buf,
                )
                .await?;
                match peek_bolt_message_tag(&frame) {
                    Some(0x71) => {
                        // Record from cancelled PULL; discard without PackStream decoding.
                        continue;
                    }
                    Some(0x70) | Some(0x7F) | Some(0x7E) => {
                        if remaining > 0 {
                            remaining -= 1;
                            continue;
                        }
                        let is_success = peek_bolt_message_tag(&frame) == Some(0x70);
                        return Ok::<bool, NetError>(is_success);
                    }
                    _ => {
                        let mut owned = bytes::Bytes::copy_from_slice(&frame);
                        drop(frame);
                        match BoltResponse::decode(&mut owned)? {
                            BoltResponse::Record { .. } => continue,
                            BoltResponse::Success { .. } => {
                                if remaining > 0 {
                                    remaining -= 1;
                                    continue;
                                }
                                return Ok(true);
                            }
                            BoltResponse::Failure { .. } | BoltResponse::Ignored { .. } => {
                                if remaining > 0 {
                                    remaining -= 1;
                                    continue;
                                }
                                return Ok(false);
                            }
                        }
                    }
                }
            }
        })
        .await;

        match drain_res {
            Ok(Ok(true)) => {
                self.pending_reset = false;
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                self.is_valid = true;
                if self.frame_buf.capacity() > MAX_RETAINED_WRITE_BUF_CAPACITY {
                    self.frame_buf = Vec::new();
                }
            }
            _ => {
                self.pending_reset = false;
                self.tx_read_only = false;
                self.tx_database = None;
                self.is_valid = false;
            }
        }

        reason
    }

    /// Begins an explicit transaction block with optional [`ExecuteOptions`] and cancel/timeout handling.
    pub async fn begin_tx_with_execute_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        let warnings = self.validate_execute_options(options, true)?;
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.ensure_bolt_transaction_supported()?;

        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let temporal_major = if self.uses_utc_datetimes() {
            5
        } else {
            self.version.major
        };
        let db = if self.version.major >= 4 {
            options.database.as_deref().or(self.database.as_deref())
        } else {
            None
        };
        let resolved_tx_db = db.map(str::to_string);
        let tx_timeout_ms = effective_timeout.and_then(ExecuteOptions::duration_to_ms_ceil);
        let effective_ro = self.read_only || options.read_only == Some(true);
        let extra = if self.allows_bolt_extra() {
            BoltRunExtra {
                db,
                tx_timeout_ms,
                tx_metadata: options.tx_metadata.as_ref(),
                bookmarks: options.bookmarks.as_deref(),
                mode: effective_ro.then_some("r"),
            }
        } else {
            BoltRunExtra::default()
        };

        clear_reusable_buf(&mut self.write_buf, 256);
        clear_reusable_buf(&mut self.msg_buf, 128);
        encode_begin_message(temporal_major, extra, &mut self.msg_buf)?;
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        let mut wire_state = BoltWireCancelState::default();
        let outcome = await_bolt_cancellable!(
            self,
            wire_state,
            cancel,
            effective_timeout,
            "Bolt transaction begin",
            self.begin_tx_encoded_io(&mut wire_state, resolved_tx_db)
        );
        match outcome {
            Ok(Ok(())) => {
                self.tx_read_only = effective_ro;
                Ok(warnings)
            }
            Ok(Err(error)) => Err(error),
            Err(reason) => Err(self.recover_after_cancel(wire_state, reason).await),
        }
    }

    async fn begin_tx_encoded_io(
        &mut self,
        wire_state: &mut BoltWireCancelState,
        tx_database: Option<String>,
    ) -> Result<()> {
        let initial_reset = usize::from(self.pending_reset);
        self.is_valid = false;
        wire_state.write_started = true;
        write_message_frame(&mut self.stream, &self.write_buf).await?;
        wire_state.write_finished = true;
        wire_state.pending_replies = 1 + initial_reset;

        if self.pending_reset {
            self.consume_pending_reset().await?;
            wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
        }

        let resp = self.receive_response().await?;
        wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
        match resp {
            BoltResponse::Success { .. } => {
                self.in_transaction = true;
                self.tx_database = tx_database;
                self.is_valid = true;
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                let code = metadata
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Neo.ClientError.Transaction.InvalidBookmark");
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Begin transaction failed");
                self.send_deferred_reset().await?;
                Err(bolt_failure_to_error(code, msg))
            }
            other => Err(NetError::ProtocolError(format!(
                "Unexpected BEGIN response: {:?}",
                other
            ))),
        }
    }

    /// Begins an explicit transaction block with optional configuration (bookmarks, metadata, timeout).
    ///
    /// `timeout_ms` (or the connection's `query_timeout` when `timeout_ms` is
    /// absent or non-positive) also bounds the `BEGIN` request/response wait
    /// client-side: a stalled server returns `NetError::Timeout` and marks the
    /// connection invalid. This method is refused before sending `BEGIN` on a
    /// connection detected as FalkorDB over Bolt.
    pub async fn begin_tx_with_options(
        &mut self,
        database: Option<&str>,
        tx_meta: Option<HashMap<String, BoltValue>>,
        timeout_ms: Option<i64>,
        bookmarks: Option<Vec<String>>,
    ) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.ensure_bolt_transaction_supported()?;

        let mut extra = HashMap::new();
        if self.allows_bolt_extra() {
            if let Some(db) = database {
                extra.insert("db".to_string(), BoltValue::String(db.to_string()));
            }
            if let Some(meta) = tx_meta {
                extra.insert("tx_metadata".to_string(), BoltValue::Map(meta));
            }
            if let Some(timeout) = timeout_ms {
                extra.insert("tx_timeout".to_string(), BoltValue::Integer(timeout));
            }
            if let Some(bms) = bookmarks {
                let bm_vals: Vec<BoltValue> = bms.into_iter().map(BoltValue::String).collect();
                extra.insert("bookmarks".to_string(), BoltValue::List(bm_vals));
            }
            if self.read_only {
                extra.insert("mode".to_string(), BoltValue::String("r".to_string()));
            }
        }
        let effective_timeout = timeout_ms
            .filter(|ms| *ms > 0)
            .map(|ms| Duration::from_millis(ms as u64))
            .or(self.query_timeout);
        let begin = async {
            self.is_valid = false;
            self.send_request(&BoltRequest::Begin { extra }).await?;
            self.consume_pending_reset().await?;
            self.receive_response().await
        };
        let resp = if let Some(to) = effective_timeout {
            match timeout(to, begin).await {
                Ok(result) => result?,
                Err(_) => {
                    self.is_valid = false;
                    return Err(NetError::Timeout(format!(
                        "Bolt transaction begin timed out after {:?}",
                        to
                    )));
                }
            }
        } else {
            begin.await?
        };
        match resp {
            BoltResponse::Success { .. } => {
                self.in_transaction = true;
                self.tx_read_only = self.read_only;
                self.tx_database = database.or(self.database.as_deref()).map(str::to_string);
                self.is_valid = true;
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                let code = metadata
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Neo.ClientError.Transaction.InvalidBookmark");
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Begin transaction failed");
                self.send_deferred_reset().await?;
                Err(bolt_failure_to_error(code, msg))
            }
            other => Err(NetError::ProtocolError(format!(
                "Unexpected BEGIN response: {:?}",
                other
            ))),
        }
    }

    /// Commits an open explicit transaction.
    pub async fn commit_tx(&mut self) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.ensure_bolt_transaction_supported()?;

        self.is_valid = false;
        self.send_request(&BoltRequest::Commit).await?;
        self.consume_pending_reset().await?;
        let resp = self.receive_response().await?;
        match resp {
            BoltResponse::Success { metadata } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                self.is_valid = true;
                if let Some(BoltValue::String(bm)) = metadata.get("bookmark") {
                    self.last_bookmark = Some(bm.clone());
                } else if let Some(BoltValue::List(bms)) = metadata.get("bookmarks")
                    && let Some(BoltValue::String(bm)) = bms.last()
                {
                    self.last_bookmark = Some(bm.clone());
                }
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                let code = metadata
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Neo.ClientError.Transaction.TransactionHookFailed");
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Commit transaction failed");
                self.send_deferred_reset().await?;
                Err(NetError::ProtocolError(format!("{}: {}", code, msg)))
            }
            other => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                Err(NetError::ProtocolError(format!(
                    "Unexpected COMMIT response: {:?}",
                    other
                )))
            }
        }
    }

    /// Aborts and rolls back an open explicit transaction.
    pub async fn rollback_tx(&mut self) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.ensure_bolt_transaction_supported()?;

        self.is_valid = false;
        self.send_request(&BoltRequest::Rollback).await?;
        self.consume_pending_reset().await?;
        let resp = self.receive_response().await?;
        match resp {
            BoltResponse::Success { .. } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                self.is_valid = true;
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                let code = metadata
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Neo.ClientError.Transaction.TransactionHookFailed");
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Rollback transaction failed");
                self.send_deferred_reset().await?;
                Err(NetError::ProtocolError(format!("{}: {}", code, msg)))
            }
            other => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                Err(NetError::ProtocolError(format!(
                    "Unexpected ROLLBACK response: {:?}",
                    other
                )))
            }
        }
    }

    /// Inner execution routine for `AsyncConnection::execute` / `execute_with_mode` /
    /// `execute_with_options` with reused buffers and cancellable I/O.
    async fn execute_inner_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let effective_ro = crate::engine::resolve_read_only_mode(
            self.read_only || self.tx_read_only,
            self.in_transaction,
            options.read_only,
        )?;
        self.check_read_only_mutation(query, effective_ro)?;
        // Memgraph only enforces Bolt `mode: "r"` on explicit `BEGIN` transactions,
        // silently allowing writes on auto-commit `RUN` frames even with `mode: "r"`.
        if effective_ro && !self.in_transaction && self.is_memgraph() {
            let mut tx_warnings = self.begin_tx_with_execute_options(options).await?;
            let exec_res = self
                .execute_run_pull_with_options(query, params, mode, options)
                .await;
            return match exec_res {
                Ok(mut res) => {
                    if !tx_warnings.is_empty() {
                        let mut combined = std::mem::take(&mut tx_warnings);
                        combined.append(&mut res.warnings);
                        res.warnings = combined;
                    }
                    self.commit_tx().await?;
                    Ok(res)
                }
                Err(err) => {
                    if self.in_transaction {
                        let _ = self.rollback_tx().await;
                    }
                    Err(err)
                }
            };
        }
        self.execute_run_pull_with_options(query, params, mode, options)
            .await
    }

    async fn execute_run_pull_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let warnings = self.validate_execute_options(options, false)?;
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }

        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();

        // Convert typed ParamValue params to BoltValue matching the negotiated Bolt version.
        let temporal_major = if self.uses_utc_datetimes() {
            5
        } else {
            self.version.major
        };
        let db = if self.version.major >= 4 && !self.in_transaction {
            options.database.as_deref().or(self.database.as_deref())
        } else {
            None
        };
        let tx_timeout_ms = if !self.in_transaction {
            effective_timeout.and_then(ExecuteOptions::duration_to_ms_ceil)
        } else {
            None
        };
        let tx_metadata = if !self.in_transaction {
            options.tx_metadata.as_ref()
        } else {
            None
        };
        let bookmarks = if !self.in_transaction {
            options.bookmarks.as_deref()
        } else {
            None
        };
        let effective_ro =
            !self.in_transaction && (self.read_only || options.read_only == Some(true));
        let extra = if self.allows_bolt_extra() {
            BoltRunExtra {
                db,
                tx_timeout_ms,
                tx_metadata,
                bookmarks,
                mode: effective_ro.then_some("r"),
            }
        } else {
            BoltRunExtra::default()
        };

        // 1. Pipeline RUN + PULL in reused buffers (zero intermediate HashMap/BoltValue/String allocs)
        clear_reusable_buf(&mut self.write_buf, 1024);
        clear_reusable_buf(&mut self.msg_buf, 512);
        encode_run_message(query, params, temporal_major, extra, &mut self.msg_buf)?;
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        self.msg_buf.clear();
        encode_pull_all_message(&mut self.msg_buf);
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        let mut wire_state = BoltWireCancelState::default();
        let outcome = await_bolt_cancellable!(
            self,
            wire_state,
            cancel,
            effective_timeout,
            "Query execution",
            self.execute_encoded_io(query, mode, &mut wire_state)
        );

        let mut result = match outcome {
            Ok(res) => res?,
            Err(reason) => return Err(self.recover_after_cancel(wire_state, reason).await),
        };
        if !warnings.is_empty() {
            result.warnings.extend(warnings);
        }
        Ok(result)
    }

    async fn execute_encoded_io(
        &mut self,
        query: &str,
        mode: Option<ResultMode>,
        wire_state: &mut BoltWireCancelState,
    ) -> Result<QueryResult> {
        let initial_reset = usize::from(self.pending_reset);
        // Send pipelined requests with sticky invalidation until terminal response.
        self.is_valid = false;
        wire_state.write_started = true;
        write_message_frame(&mut self.stream, &self.write_buf).await?;
        wire_state.write_finished = true;
        wire_state.pending_replies = 2 + initial_reset;

        // If the previous query failed, its RESET is already in flight; consume the
        // acknowledgement now that this request is on the wire, adding no round trip.
        if self.pending_reset {
            self.consume_pending_reset().await?;
            wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
        }

        // 2. Receive RUN response (Expect SUCCESS with column fields)
        let (columns, run_plan, run_time): (Vec<String>, Option<String>, Option<u64>) = {
            let run_frame = read_message_frame_borrowed(
                &mut self.stream,
                &mut self.read_buf,
                &mut self.frame_buf,
            )
            .await?;
            wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
            if let Some(meta) = decode_run_success_metadata(&run_frame)? {
                (meta.columns, meta.plan, meta.t_last.or(meta.t_first))
            } else {
                let mut owned_frame = bytes::Bytes::copy_from_slice(&run_frame);
                drop(run_frame);
                let run_resp = BoltResponse::decode(&mut owned_frame)?;
                match run_resp {
                    BoltResponse::Success { ref metadata } => {
                        let columns = metadata
                            .get("fields")
                            .and_then(|v| v.as_list())
                            .map(|l| {
                                l.iter()
                                    .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                    .collect::<Vec<String>>()
                            })
                            .unwrap_or_default();
                        let t_last = metadata.get("t_last").and_then(|v| match v {
                            BoltValue::Integer(n) => Some((*n).max(0) as u64),
                            _ => None,
                        });
                        let t_first = metadata.get("t_first").and_then(|v| match v {
                            BoltValue::Integer(n) => Some((*n).max(0) as u64),
                            _ => None,
                        });
                        let plan = metadata
                            .get("plan")
                            .or_else(|| metadata.get("profile"))
                            .and_then(|value| {
                                serde_json::to_string(&crate::bolt::bolt_value_to_canonical_json(
                                    value,
                                ))
                                .ok()
                            });
                        (columns, plan, t_last.or(t_first))
                    }
                    BoltResponse::Failure { metadata } => {
                        // Consume in-flight IGNORED response from pipelined PULL
                        self.receive_response().await?;
                        wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
                        // Write RESET now; its acknowledgement is consumed by the next request.
                        self.send_deferred_reset().await?;
                        return Err(bolt_failure_metadata_to_error(&metadata, Some(query)));
                    }
                    other => {
                        return Err(NetError::ProtocolError(format!(
                            "Unexpected RUN response: {:?}",
                            other
                        )));
                    }
                }
            }
        };

        // 3. Receive stream of RECORD responses directly into ResultValue rows, followed by SUCCESS
        let mut result_rows = Vec::new();
        let mut query_bookmark: Option<String> = None;
        self.decoder.clear();

        let (mut summary, mut server_time_reported) = loop {
            let frame = read_message_frame_borrowed(
                &mut self.stream,
                &mut self.read_buf,
                &mut self.frame_buf,
            )
            .await?;

            if peek_bolt_message_tag(&frame) == Some(0x71) {
                let row = self.decoder.decode_record_frame(&frame)?;
                result_rows.push(row);
                continue;
            }

            if let Some(meta) = decode_pull_success_metadata(&frame)? {
                wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
                if let Some(bm) = meta.bookmark {
                    self.last_bookmark = Some(bm.clone());
                    query_bookmark = Some(bm);
                }
                self.is_valid = true;
                break (meta.summary, meta.server_time_reported);
            }

            let mut owned_frame = bytes::Bytes::copy_from_slice(&frame);
            drop(frame);
            let resp = BoltResponse::decode(&mut owned_frame)?;
            match resp {
                BoltResponse::Record { fields } => {
                    result_rows.push(
                        fields
                            .into_iter()
                            .map(crate::value::result::ResultValue::from)
                            .collect(),
                    );
                }
                BoltResponse::Success { metadata } => {
                    wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
                    let prev_bm = self.last_bookmark.clone();
                    self.update_bookmark_from_map(&metadata);
                    if self.last_bookmark != prev_bm {
                        query_bookmark = self.last_bookmark.clone();
                    }
                    self.is_valid = true;
                    break Self::parse_summary_metrics(&metadata);
                }
                BoltResponse::Failure { metadata } => {
                    wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
                    self.send_deferred_reset().await?;
                    return Err(bolt_failure_metadata_to_error(&metadata, Some(query)));
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected stream response: {:?}",
                        other
                    )));
                }
            }
        };
        if !server_time_reported && let Some(time) = run_time {
            summary.execution_time_ms = time;
            server_time_reported = true;
        }
        if summary.plan.is_none() {
            summary.plan = run_plan;
        }

        // 4. Produce ResultMode::Rows, ResultMode::Arrow, or legacy execute() output
        let mut result = match mode {
            Some(ResultMode::Rows) => {
                QueryResult::from_rows(columns, result_rows, Vec::new(), summary)
            }
            Some(ResultMode::Arrow) => {
                let batch = crate::value::arrow::values_to_record_batch(&columns, &result_rows)?;
                let batches = if batch.num_rows() > 0 || !columns.is_empty() {
                    vec![batch]
                } else {
                    Vec::new()
                };
                QueryResult::new(columns, batches, summary)
            }
            None => {
                let batch = crate::value::arrow::values_to_record_batch(&columns, &result_rows)?;
                let retained_rows =
                    crate::value::arrow::batch_needs_raw_rows(&batch).then_some(result_rows);
                let batches = if batch.num_rows() > 0 || !columns.is_empty() {
                    vec![batch]
                } else {
                    Vec::new()
                };

                let res = QueryResult::new(columns, batches, summary);
                if let Some(result_rows) = retained_rows {
                    res.with_result_rows(result_rows)
                } else {
                    res
                }
            }
        };
        result.last_bookmark = query_bookmark.or_else(|| self.last_bookmark.clone());
        Ok(result.with_server_time_reported(server_time_reported))
    }

    async fn execute_with_timeout(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: Option<ResultMode>,
    ) -> Result<QueryResult> {
        self.execute_inner_with_options(query, params, mode, &ExecuteOptions::default())
            .await
    }
    /// Writes `RESET` after a failure without waiting for its `SUCCESS`.
    ///
    /// The next request is pipelined behind this `RESET`; [`consume_pending_reset`]
    /// reads the acknowledgement just before the next response, so recovery does
    /// not cost an extra synchronous round trip. The connection is left usable.
    async fn send_deferred_reset(&mut self) -> Result<()> {
        self.send_request(&BoltRequest::Reset).await?;
        self.pending_reset = true;
        self.in_transaction = false;
        self.tx_read_only = false;
        self.tx_database = None;
        self.is_valid = true;
        Ok(())
    }

    /// Consumes the acknowledgement of a deferred `RESET`, if one is outstanding.
    async fn consume_pending_reset(&mut self) -> Result<()> {
        if !self.pending_reset {
            return Ok(());
        }
        self.pending_reset = false;
        let resp = match self.receive_response().await {
            Ok(resp) => resp,
            Err(error) => {
                self.is_valid = false;
                return Err(error);
            }
        };
        match resp {
            BoltResponse::Success { .. } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Reset failed");
                self.is_valid = false;
                Err(NetError::ProtocolError(format!("RESET failed: {}", msg)))
            }
            other => {
                self.is_valid = false;
                Err(NetError::ProtocolError(format!(
                    "Unexpected RESET response: {:?}",
                    other
                )))
            }
        }
    }

    /// Sends `RESET` without requiring `is_valid == true`, used for failure recovery inside
    /// an already-locked in-flight request while keeping `is_valid` false if recovery fails.
    async fn reset_inner(&mut self) -> Result<()> {
        // A deferred RESET already cleared the failure state; just collect its reply.
        if self.pending_reset {
            self.consume_pending_reset().await?;
            self.is_valid = true;
            return Ok(());
        }
        self.is_valid = false;
        self.send_request(&BoltRequest::Reset).await?;
        let resp = self.receive_response().await?;
        match resp {
            BoltResponse::Success { .. } => {
                self.in_transaction = false;
                self.tx_read_only = false;
                self.tx_database = None;
                self.is_valid = true;
                Ok(())
            }
            BoltResponse::Failure { metadata } => {
                let msg = metadata
                    .get("message")
                    .and_then(|v| v.as_str())
                    .unwrap_or("Reset failed");
                Err(NetError::ProtocolError(format!("RESET failed: {}", msg)))
            }
            other => Err(NetError::ProtocolError(format!(
                "Unexpected RESET response: {:?}",
                other
            ))),
        }
    }

    fn update_bookmark_from_map(&mut self, metadata: &HashMap<String, BoltValue>) {
        if let Some(BoltValue::String(bm)) = metadata.get("bookmark") {
            self.last_bookmark = Some(bm.clone());
        } else if let Some(BoltValue::List(bms)) = metadata.get("bookmarks")
            && let Some(BoltValue::String(bm)) = bms.last()
        {
            self.last_bookmark = Some(bm.clone());
        }
    }

    async fn open_stream_inner_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        fetch_size: i64,
        options: &ExecuteOptions,
    ) -> Result<(StreamCursor, Vec<DriverWarning>)> {
        let warnings = self.validate_execute_options(options, false)?;
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }

        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();
        let effective_ro = crate::engine::resolve_read_only_mode(
            self.read_only || self.tx_read_only,
            self.in_transaction,
            options.read_only,
        )?;
        self.check_read_only_mutation(query, effective_ro)?;
        // Memgraph only enforces Bolt `mode: "r"` on explicit `BEGIN` transactions, so
        // wrap an auto-commit read-only stream in a read-only transaction that is
        // committed or rolled back when the stream closes.
        let wrapped_read_only_tx = effective_ro && !self.in_transaction && self.is_memgraph();
        if wrapped_read_only_tx {
            self.begin_tx_with_execute_options(options).await?;
        }

        let temporal_major = if self.uses_utc_datetimes() {
            5
        } else {
            self.version.major
        };
        let db = if self.version.major >= 4 && !self.in_transaction {
            options.database.as_deref().or(self.database.as_deref())
        } else {
            None
        };
        let tx_timeout_ms = if !self.in_transaction {
            effective_timeout.and_then(ExecuteOptions::duration_to_ms_ceil)
        } else {
            None
        };
        let tx_metadata = if !self.in_transaction {
            options.tx_metadata.as_ref()
        } else {
            None
        };
        let bookmarks = if !self.in_transaction {
            options.bookmarks.as_deref()
        } else {
            None
        };
        let run_read_only = !self.in_transaction && effective_ro;
        let extra = if self.allows_bolt_extra() {
            BoltRunExtra {
                db,
                tx_timeout_ms,
                tx_metadata,
                bookmarks,
                mode: run_read_only.then_some("r"),
            }
        } else {
            BoltRunExtra::default()
        };

        clear_reusable_buf(&mut self.write_buf, 1024);
        clear_reusable_buf(&mut self.msg_buf, 512);
        encode_run_message(query, params, temporal_major, extra, &mut self.msg_buf)?;
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        self.msg_buf.clear();
        encode_pull_message(fetch_size, None, &mut self.msg_buf);
        encode_chunks(&self.msg_buf, &mut self.write_buf);

        let mut wire_state = BoltWireCancelState::default();
        let outcome = await_bolt_cancellable!(
            self,
            wire_state,
            cancel,
            effective_timeout,
            "Opening stream",
            self.open_stream_encoded_io(query, fetch_size, options.timeout, &mut wire_state)
        );
        match outcome {
            Ok(Ok(mut cursor)) => {
                if wrapped_read_only_tx && let StreamCursor::Bolt(bolt_cursor) = &mut cursor {
                    bolt_cursor.read_only_tx = true;
                }
                Ok((cursor, warnings))
            }
            Ok(Err(err)) => {
                if wrapped_read_only_tx && self.in_transaction {
                    let _ = self.rollback_tx().await;
                }
                Err(err)
            }
            Err(reason) => {
                let err = self.recover_after_cancel(wire_state, reason).await;
                if wrapped_read_only_tx && self.in_transaction {
                    let _ = self.rollback_tx().await;
                }
                Err(err)
            }
        }
    }

    async fn open_stream_encoded_io(
        &mut self,
        query: &str,
        fetch_size: i64,
        stream_timeout: Option<Duration>,
        wire_state: &mut BoltWireCancelState,
    ) -> Result<StreamCursor> {
        let initial_reset = usize::from(self.pending_reset);
        self.is_valid = false;
        wire_state.write_started = true;
        write_message_frame(&mut self.stream, &self.write_buf).await?;
        wire_state.write_finished = true;
        wire_state.pending_replies = 2 + initial_reset;

        if self.pending_reset {
            self.consume_pending_reset().await?;
            wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
        }

        let run_frame =
            read_message_frame_borrowed(&mut self.stream, &mut self.read_buf, &mut self.frame_buf)
                .await?;
        wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);

        let (columns, qid, run_time) = if let Some(meta) = decode_run_success_metadata(&run_frame)?
        {
            (meta.columns, meta.qid, meta.t_last.or(meta.t_first))
        } else {
            let mut owned_frame = bytes::Bytes::copy_from_slice(&run_frame);
            drop(run_frame);
            let run_resp = BoltResponse::decode(&mut owned_frame)?;
            match run_resp {
                BoltResponse::Success { ref metadata } => {
                    let cols = metadata
                        .get("fields")
                        .and_then(|v| v.as_list())
                        .map(|l| {
                            l.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect::<Vec<String>>()
                        })
                        .unwrap_or_default();
                    let qid = metadata.get("qid").and_then(|v| match v {
                        BoltValue::Integer(n) => Some(*n),
                        _ => None,
                    });
                    let t_last = metadata.get("t_last").and_then(|v| match v {
                        BoltValue::Integer(n) => Some((*n).max(0) as u64),
                        _ => None,
                    });
                    let t_first = metadata.get("t_first").and_then(|v| match v {
                        BoltValue::Integer(n) => Some((*n).max(0) as u64),
                        _ => None,
                    });
                    (cols, qid, t_last.or(t_first))
                }
                BoltResponse::Failure { metadata } => {
                    self.receive_response().await?;
                    wire_state.pending_replies = wire_state.pending_replies.saturating_sub(1);
                    self.send_deferred_reset().await?;
                    return Err(bolt_failure_metadata_to_error(&metadata, Some(query)));
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected RUN response: {:?}",
                        other
                    )));
                }
            }
        };

        let mut summary = QuerySummary::empty();
        if let Some(time) = run_time {
            summary.execution_time_ms = time;
        }

        Ok(StreamCursor::Bolt(BoltStreamCursor {
            columns: Arc::from(columns),
            column_hints: Arc::from(Vec::new()),
            summary,
            fetch_size,
            qid,
            pull_in_flight: true,
            has_more: true,
            finished: false,
            failed: false,
            wire_clean: false,
            cancelled_mid_read: false,
            query_timeout: stream_timeout,
            read_only_tx: false,
            statement: query.to_string(),
        }))
    }

    async fn send_pull(&mut self, fetch_size: i64, qid: Option<i64>) -> Result<()> {
        clear_reusable_buf(&mut self.write_buf, 128);
        clear_reusable_buf(&mut self.msg_buf, 64);
        encode_pull_message(fetch_size, qid, &mut self.msg_buf);
        encode_chunks(&self.msg_buf, &mut self.write_buf);
        write_message_frame(&mut self.stream, &self.write_buf).await
    }

    async fn next_stream_chunk_io(
        &mut self,
        cursor: &mut BoltStreamCursor,
        wire_state: &mut BoltWireCancelState,
    ) -> Result<Option<ResultChunk>> {
        let mut empty_has_more_rounds = 0u8;
        let row_cap = cursor.fetch_size.clamp(0, 4_096) as usize;
        loop {
            if !cursor.pull_in_flight {
                wire_state.write_started = true;
                wire_state.write_finished = false;
                self.send_pull(cursor.fetch_size, cursor.qid).await?;
                wire_state.write_finished = true;
                wire_state.pending_replies = 1;
                cursor.pull_in_flight = true;
            }

            let mut rows = Vec::with_capacity(row_cap);
            self.decoder.clear();

            loop {
                let frame = read_message_frame_borrowed(
                    &mut self.stream,
                    &mut self.read_buf,
                    &mut self.frame_buf,
                )
                .await?;

                if peek_bolt_message_tag(&frame) == Some(0x71) {
                    let row = self.decoder.decode_record_frame(&frame)?;
                    rows.push(row);
                    continue;
                }

                if let Some(meta) = decode_pull_success_metadata(&frame)? {
                    wire_state.pending_replies = 0;
                    cursor.pull_in_flight = false;
                    cursor.has_more = meta.has_more;
                    cursor.apply_pull_meta(&meta);
                    if let Some(bm) = meta.bookmark {
                        self.last_bookmark = Some(bm);
                    }
                    if !meta.has_more {
                        cursor.finished = true;
                        cursor.wire_clean = true;
                        self.is_valid = true;
                    }
                    break;
                }

                let mut owned_frame = bytes::Bytes::copy_from_slice(&frame);
                drop(frame);
                let resp = BoltResponse::decode(&mut owned_frame)?;
                match resp {
                    BoltResponse::Record { fields } => {
                        rows.push(
                            fields
                                .into_iter()
                                .map(crate::value::result::ResultValue::from)
                                .collect(),
                        );
                    }
                    BoltResponse::Success { metadata } => {
                        wire_state.pending_replies = 0;
                        cursor.pull_in_flight = false;
                        let has_more = metadata
                            .get("has_more")
                            .and_then(|v| match v {
                                BoltValue::Boolean(b) => Some(*b),
                                _ => None,
                            })
                            .unwrap_or(false);
                        cursor.has_more = has_more;
                        cursor.apply_fallback_success_meta(&metadata);
                        self.update_bookmark_from_map(&metadata);
                        if !has_more {
                            cursor.finished = true;
                            cursor.wire_clean = true;
                            self.is_valid = true;
                        }
                        break;
                    }
                    BoltResponse::Failure { metadata } => {
                        wire_state.pending_replies = 0;
                        cursor.pull_in_flight = false;
                        cursor.has_more = false;
                        cursor.finished = true;
                        cursor.failed = true;
                        cursor.cancelled_mid_read = false;
                        self.send_deferred_reset().await?;
                        cursor.wire_clean = true;
                        return Err(bolt_failure_metadata_to_error(
                            &metadata,
                            Some(&cursor.statement),
                        ));
                    }
                    BoltResponse::Ignored { .. } => {
                        return Err(NetError::ProtocolError(
                            "Unexpected IGNORED response during Bolt stream".to_string(),
                        ));
                    }
                }
            }

            if !rows.is_empty() {
                if cursor.has_more && !cursor.pull_in_flight {
                    // Prefetch the next chunk while keeping at most one PULL in flight so the
                    // server streams the next batch while the caller processes or hydrates this one.
                    wire_state.write_started = true;
                    wire_state.write_finished = false;
                    self.send_pull(cursor.fetch_size, cursor.qid).await?;
                    wire_state.write_finished = true;
                    wire_state.pending_replies = 1;
                    cursor.pull_in_flight = true;
                }
                if self.frame_buf.capacity() > MAX_RETAINED_WRITE_BUF_CAPACITY {
                    self.frame_buf = Vec::new();
                }
                return Ok(Some(ResultChunk::new(
                    cursor.columns.clone(),
                    rows,
                    cursor.column_hints.clone(),
                )));
            }

            if !cursor.has_more {
                if self.frame_buf.capacity() > MAX_RETAINED_WRITE_BUF_CAPACITY {
                    self.frame_buf = Vec::new();
                }
                if cursor.read_only_tx {
                    cursor.read_only_tx = false;
                    self.commit_tx().await?;
                }
                return Ok(None);
            }

            empty_has_more_rounds += 1;
            if empty_has_more_rounds > 1 {
                return Err(NetError::ProtocolError(
                    "Bolt server returned consecutive empty PULL responses with has_more=true"
                        .to_string(),
                ));
            }
        }
    }

    async fn next_stream_chunk_inner(
        &mut self,
        cursor: &mut BoltStreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            if !cursor.finished && !cursor.wire_clean {
                let wire_state = BoltWireCancelState {
                    write_started: true,
                    write_finished: true,
                    pending_replies: usize::from(cursor.pull_in_flight),
                };
                let reason = self
                    .recover_after_cancel(
                        wire_state,
                        NetError::Cancelled("Stream cancelled".into()),
                    )
                    .await;
                let recovered = self.is_valid;
                cursor.pull_in_flight = false;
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

        if cursor.finished || cursor.failed || !cursor.has_more {
            return Ok(None);
        }
        if cursor.cancelled_mid_read {
            self.is_valid = false;
            cursor.mark_failed_broken();
            return Err(NetError::Closed(
                "Stream was cancelled mid-flight; connection cannot be reused".to_string(),
            ));
        }

        let effective_timeout = cursor.query_timeout.or(self.query_timeout);
        let mut wire_state = BoltWireCancelState {
            write_started: cursor.pull_in_flight,
            write_finished: cursor.pull_in_flight,
            pending_replies: usize::from(cursor.pull_in_flight),
        };
        cursor.cancelled_mid_read = true;
        let outcome = await_bolt_cancellable!(
            self,
            wire_state,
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
                // Mid-stream DB Failure already called send_deferred_reset() and set
                // wire_clean=true / failed=true; preserve that recovery state.
                if !cursor.failed {
                    self.is_valid = false;
                    cursor.mark_failed_broken();
                }
                Err(err)
            }
            Err(reason) => {
                let reason = self.recover_after_cancel(wire_state, reason).await;
                let recovered = self.is_valid;
                cursor.pull_in_flight = false;
                cursor.has_more = false;
                cursor.finished = true;
                cursor.failed = true;
                cursor.cancelled_mid_read = false;
                cursor.wire_clean = recovered;
                Err(reason)
            }
        }
    }

    async fn close_stream_io(&mut self, cursor: &mut BoltStreamCursor) -> Result<()> {
        while cursor.pull_in_flight {
            let frame = read_message_frame_borrowed(
                &mut self.stream,
                &mut self.read_buf,
                &mut self.frame_buf,
            )
            .await?;

            let tag = peek_bolt_message_tag(&frame);
            if tag == Some(0x71) {
                // Skip unread RECORD frame without PackStream decoding.
                continue;
            }

            if let Some(meta) = decode_pull_success_metadata(&frame)? {
                cursor.pull_in_flight = false;
                cursor.has_more = meta.has_more;
                cursor.apply_pull_meta(&meta);
                if let Some(bm) = meta.bookmark {
                    self.last_bookmark = Some(bm);
                }
                break;
            }

            let mut owned_frame = bytes::Bytes::copy_from_slice(&frame);
            drop(frame);
            match BoltResponse::decode(&mut owned_frame)? {
                BoltResponse::Record { .. } => continue,
                BoltResponse::Success { metadata } => {
                    cursor.pull_in_flight = false;
                    cursor.has_more = metadata
                        .get("has_more")
                        .and_then(|v| match v {
                            BoltValue::Boolean(b) => Some(*b),
                            _ => None,
                        })
                        .unwrap_or(false);
                    cursor.apply_fallback_success_meta(&metadata);
                    self.update_bookmark_from_map(&metadata);
                    break;
                }
                BoltResponse::Failure { metadata } => {
                    cursor.pull_in_flight = false;
                    cursor.has_more = false;
                    cursor.finished = true;
                    cursor.failed = true;
                    cursor.cancelled_mid_read = false;
                    self.send_deferred_reset().await?;
                    cursor.wire_clean = true;
                    return Err(bolt_failure_metadata_to_error(
                        &metadata,
                        Some(&cursor.statement),
                    ));
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected response while draining Bolt stream: {:?}",
                        other
                    )));
                }
            }
        }

        if cursor.has_more {
            clear_reusable_buf(&mut self.write_buf, 128);
            clear_reusable_buf(&mut self.msg_buf, 64);
            encode_discard_message(-1, cursor.qid, &mut self.msg_buf);
            encode_chunks(&self.msg_buf, &mut self.write_buf);
            write_message_frame(&mut self.stream, &self.write_buf).await?;

            let frame = read_message_frame_borrowed(
                &mut self.stream,
                &mut self.read_buf,
                &mut self.frame_buf,
            )
            .await?;

            if let Some(meta) = decode_pull_success_metadata(&frame)? {
                // Memgraph DISCARD SUCCESS carries "has_more": false whereas Neo4j omits it.
                // Either way, DISCARD SUCCESS terminates the server-side result stream.
                cursor.apply_pull_meta(&meta);
                if let Some(bm) = meta.bookmark {
                    self.last_bookmark = Some(bm);
                }
            } else {
                let mut owned_frame = bytes::Bytes::copy_from_slice(&frame);
                drop(frame);
                match BoltResponse::decode(&mut owned_frame)? {
                    BoltResponse::Success { metadata } => {
                        cursor.apply_fallback_success_meta(&metadata);
                        self.update_bookmark_from_map(&metadata);
                    }
                    BoltResponse::Failure { metadata } => {
                        cursor.has_more = false;
                        cursor.finished = true;
                        cursor.failed = true;
                        cursor.cancelled_mid_read = false;
                        self.send_deferred_reset().await?;
                        cursor.wire_clean = true;
                        return Err(bolt_failure_metadata_to_error(
                            &metadata,
                            Some(&cursor.statement),
                        ));
                    }
                    other => {
                        return Err(NetError::ProtocolError(format!(
                            "Unexpected DISCARD response: {:?}",
                            other
                        )));
                    }
                }
            }
        }

        cursor.has_more = false;
        cursor.pull_in_flight = false;
        cursor.finished = true;
        cursor.wire_clean = true;
        cursor.cancelled_mid_read = false;
        self.is_valid = true;
        if cursor.read_only_tx {
            cursor.read_only_tx = false;
            self.commit_tx().await?;
        }
        if self.frame_buf.capacity() > MAX_RETAINED_WRITE_BUF_CAPACITY {
            self.frame_buf = Vec::new();
        }
        Ok(())
    }

    async fn close_stream_inner(&mut self, cursor: &mut BoltStreamCursor) -> Result<()> {
        if cursor.wire_clean || cursor.finished {
            return Ok(());
        }
        if cursor.cancelled_mid_read {
            self.is_valid = false;
            cursor.mark_failed_broken();
            return Err(NetError::Closed(
                "Stream was cancelled mid-flight; connection cannot be reused".to_string(),
            ));
        }

        cursor.cancelled_mid_read = true;
        let res = self.close_stream_io(cursor).await;
        match res {
            Ok(()) => Ok(()),
            Err(err) => {
                if cursor.read_only_tx && self.in_transaction {
                    cursor.read_only_tx = false;
                    let _ = self.rollback_tx().await;
                }
                if !cursor.failed {
                    self.is_valid = false;
                    cursor.mark_failed_broken();
                }
                Err(err)
            }
        }
    }
}

/// Error explaining why explicit transactions are refused on FalkorDB over Bolt.
fn falkordb_bolt_transaction_error() -> NetError {
    NetError::UnsupportedFeature(
        "FalkorDB does not support transactions over Bolt: Bolt ROLLBACK is not honoured; use auto-commit statements or a redis:// URI"
            .to_string(),
    )
}

/// Whether `value` is a canonical hyphenated UUID (36 characters, ASCII hex groups).
///
/// FalkorDB's Bolt listener reports a UUID connection id alongside a Neo4j
/// compatibility agent, while Neo4j and Memgraph use `bolt-<n>` ids.
fn is_uuid_connection_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(index, &byte)| {
        if matches!(index, 8 | 13 | 18 | 23) {
            byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    })
}

/// Whether `agent` is FalkorDB's Neo4j 5.13 compatibility agent.
fn is_falkordb_compatibility_agent(agent: Option<&str>) -> bool {
    let Some(raw) = agent else {
        return false;
    };
    let Some((prefix, version)) = raw.trim().split_once('/') else {
        return false;
    };
    prefix.trim().eq_ignore_ascii_case("neo4j")
        && version
            .trim()
            .strip_prefix("5.13.")
            .is_some_and(|patch| !patch.is_empty() && patch.bytes().all(|b| b.is_ascii_digit()))
}

/// Resolves the server product and version from the Bolt handshake metadata.
fn server_product_and_version(
    agent: Option<&str>,
    connection_id: Option<&str>,
) -> (Option<String>, Option<String>) {
    let agent_lower = agent.map(str::to_ascii_lowercase);
    let agent_memgraph = agent_lower
        .as_deref()
        .is_some_and(|value| value.contains("memgraph"));
    let agent_falkordb = agent_lower
        .as_deref()
        .is_some_and(|value| value.contains("falkor"));
    if agent_memgraph {
        // Memgraph reports e.g. "Neo4j/5.11.0 compatible graph database server - Memgraph"
        // or "Memgraph/2.20.0"; avoid reporting the Neo4j compatibility string as Memgraph's version.
        let ver = agent.and_then(|raw| {
            raw.split_once('/').and_then(|(prefix, rest)| {
                prefix
                    .trim()
                    .eq_ignore_ascii_case("memgraph")
                    .then(|| rest.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
        });
        return (Some("Memgraph".to_string()), ver);
    }
    if agent_falkordb {
        let version = agent.and_then(|raw| {
            raw.split_once('/')
                .map(|(_, ver)| ver.trim().to_string())
                .filter(|ver| !ver.is_empty())
        });
        return (Some("FalkorDB".to_string()), version);
    }
    if connection_id.is_some_and(is_uuid_connection_id) && is_falkordb_compatibility_agent(agent) {
        // FalkorDB 4.x over Bolt reports the Neo4j 5.13 compatibility agent
        // alongside a UUID connection id; its compatibility version is not a
        // FalkorDB version. Any other agent is trusted as reported.
        return (Some("FalkorDB".to_string()), None);
    }
    let (product, version) = match agent {
        Some(raw) => match raw.split_once('/') {
            Some((prod, ver)) => (
                (!prod.trim().is_empty()).then(|| prod.trim().to_string()),
                (!ver.trim().is_empty()).then(|| ver.trim().to_string()),
            ),
            None => (
                (!raw.trim().is_empty()).then(|| raw.trim().to_string()),
                None,
            ),
        },
        None => (None, None),
    };
    (product, version)
}

#[async_trait]
impl<S: AsyncRead + AsyncWrite + Unpin + Send + Sync> AsyncConnection for BoltConnection<S> {
    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        self.execute_with_timeout(query, params, None).await
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
    ) -> Result<QueryResult> {
        self.execute_with_timeout(query, params, Some(mode)).await
    }

    async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        self.execute_inner_with_options(query, params, Some(mode), options)
            .await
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
        if self.version.major < 4 {
            let fetch_size = options.validate_fetch_size()?;
            let mut result = self
                .execute_with_options(query, params, ResultMode::Rows, exec_options)
                .await?;
            let warnings = std::mem::take(&mut result.warnings);
            return Ok((
                StreamCursor::from_query_result(result, fetch_size),
                warnings,
            ));
        }

        let fetch_size = i64::try_from(options.validate_fetch_size()?)
            .map_err(|_| NetError::ProtocolError("Stream fetch_size overflows i64".to_string()))?;

        self.open_stream_inner_with_options(query, params, fetch_size, exec_options)
            .await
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
            StreamCursor::Bolt(bolt_cursor) => {
                self.next_stream_chunk_inner(bolt_cursor, cancel).await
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
            #[cfg(feature = "postgres")]
            StreamCursor::Postgres(_) => Err(NetError::ProtocolError(
                "PostgreSQL stream cursor passed to Bolt connection".to_string(),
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
            StreamCursor::Bolt(bolt_cursor) => {
                if cancel.is_some_and(CancelHandle::is_cancelled)
                    && !bolt_cursor.wire_clean
                    && !bolt_cursor.finished
                {
                    let wire_state = BoltWireCancelState {
                        write_started: true,
                        write_finished: true,
                        pending_replies: usize::from(bolt_cursor.pull_in_flight),
                    };
                    let _ = self
                        .recover_after_cancel(
                            wire_state,
                            NetError::Cancelled("Stream closed after cancel".into()),
                        )
                        .await;
                    bolt_cursor.pull_in_flight = false;
                    bolt_cursor.has_more = false;
                    bolt_cursor.finished = true;
                    bolt_cursor.failed = false;
                    bolt_cursor.cancelled_mid_read = false;
                    bolt_cursor.wire_clean = self.is_valid;
                    return Ok(());
                }
                let to = bolt_cursor.query_timeout.or(self.query_timeout);
                if let Some(to) = to {
                    match timeout(to, self.close_stream_inner(bolt_cursor)).await {
                        Ok(res) => res,
                        Err(_) => {
                            self.is_valid = false;
                            bolt_cursor.mark_failed_broken();
                            Err(NetError::Timeout(format!(
                                "Closing stream timed out after {:?}",
                                to
                            )))
                        }
                    }
                } else {
                    self.close_stream_inner(bolt_cursor).await
                }
            }
            StreamCursor::Buffered(_) => {
                cursor.close_buffered();
                Ok(())
            }
            #[cfg(feature = "postgres")]
            StreamCursor::Postgres(_) => Err(NetError::ProtocolError(
                "PostgreSQL stream cursor passed to Bolt connection".to_string(),
            )),
        }
    }

    fn last_bookmark(&self) -> Option<&str> {
        self.last_bookmark.as_deref()
    }

    fn stream_close_timeout(&self) -> Duration {
        self.query_timeout.unwrap_or_else(|| Duration::from_secs(5))
    }

    async fn ping(&mut self) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed("Connection is closed".to_string()));
        }
        self.reset().await
    }

    async fn reset(&mut self) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Bolt connection is closed or broken".to_string(),
            ));
        }
        self.reset_inner().await
    }

    async fn prepare_for_reuse(&mut self) -> Result<()> {
        // Consume the deferred RESET acknowledgement before the pool leases this
        // connection again. A failed RESET or a dead socket marks it invalid.
        self.consume_pending_reset().await
    }

    fn is_valid(&self) -> bool {
        self.is_valid
    }

    fn is_locally_alive(&self) -> bool {
        // A pending RESET reply is expected unread bytes, not stray data; the pool
        // consumes it through `prepare_for_reuse` and re-checks liveness afterwards.
        self.is_valid
            && self.read_buf.is_empty()
            && (self.pending_reset
                || (self.local_alive_check)(&self.stream, self.socket_probe.as_ref()))
    }

    fn protocol_version(&self) -> Option<String> {
        Some(format!("{}.{}", self.version.major, self.version.minor))
    }

    fn server_info(&self) -> ServerInfo {
        let protocol_version = Some(format!("{}.{}", self.version.major, self.version.minor));
        let agent = self.server_agent.clone();
        let (product, version) =
            server_product_and_version(agent.as_deref(), self.server_connection_id.as_deref());
        ServerInfo {
            product,
            version,
            module_version: None,
            protocol_version,
            agent,
        }
    }

    fn is_tls(&self) -> bool {
        self.is_tls
    }

    fn is_in_transaction(&self) -> bool {
        self.in_transaction
    }

    fn can_rollback(&self) -> bool {
        self.is_valid && self.in_transaction
    }

    async fn close(&mut self) -> Result<()> {
        if self.is_valid {
            // FalkorDB 4.x stops accepting new Bolt connections after GOODBYE;
            // closing the socket directly lets the next client handshake.
            if !self.is_falkordb() {
                let _ = self.send_request(&BoltRequest::Goodbye).await;
            }
            self.is_valid = false;
        }
        Ok(())
    }

    async fn begin_transaction(&mut self) -> Result<()> {
        // Bolt 4.0+ names the database on BEGIN; older versions only had it in HELLO.
        let database = if self.version.major >= 4 {
            self.database.clone()
        } else {
            None
        };
        self.begin_tx(database.as_deref()).await
    }

    async fn begin_transaction_with_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        self.begin_tx_with_execute_options(options).await
    }

    async fn commit_transaction(&mut self) -> Result<()> {
        self.commit_tx().await
    }

    async fn rollback_transaction(&mut self) -> Result<()> {
        self.rollback_tx().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn validate_execute_options_allows_equal_database_inside_tx_and_rejects_mismatch() {
        let (client_io, _server_io) = tokio::io::duplex(64);
        let mut conn = BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
        conn.database = Some("neo4j".to_string());
        conn.in_transaction = true;
        conn.tx_database = Some("analytics".to_string());

        let same_db = ExecuteOptions {
            database: Some("analytics".to_string()),
            ..Default::default()
        };
        let warnings = conn.validate_execute_options(&same_db, false).unwrap();
        assert!(warnings.is_empty());

        let diff_db = ExecuteOptions {
            database: Some("neo4j".to_string()),
            ..Default::default()
        };
        let err = conn.validate_execute_options(&diff_db, false).unwrap_err();
        assert!(matches!(err, NetError::UnsupportedOption(_)));

        // When tx_database matches connection default, equal database is also allowed.
        conn.tx_database = None;
        let conn_db = ExecuteOptions {
            database: Some("neo4j".to_string()),
            ..Default::default()
        };
        assert!(conn.validate_execute_options(&conn_db, false).is_ok());

        // Memgraph accepts "memgraph" and rejects others.
        conn.database = None;
        conn.tx_database = None;
        conn.server_agent = Some("Memgraph/2.20.0".to_string());
        let mg_db = ExecuteOptions {
            database: Some("memgraph".to_string()),
            ..Default::default()
        };
        assert!(conn.validate_execute_options(&mg_db, false).is_ok());
        let other_db = ExecuteOptions {
            database: Some("other".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            conn.validate_execute_options(&other_db, false),
            Err(NetError::UnsupportedOption(_))
        ));
    }

    #[test]
    fn bolt_run_extra_encodes_read_mode_and_maps_read_only_failures() {
        let mut buf = BytesMut::new();
        let params = HashMap::new();
        let extra = BoltRunExtra {
            mode: Some("r"),
            ..Default::default()
        };
        encode_run_message("RETURN 1", &params, 5, extra, &mut buf).unwrap();
        let decoded = crate::bolt::packstream::PackStream::decode(&mut buf.freeze()).unwrap();
        match decoded {
            BoltValue::Structure { tag: 0x10, fields } => {
                assert_eq!(fields.len(), 3);
                match &fields[2] {
                    BoltValue::Map(extra) => {
                        assert_eq!(extra.get("mode"), Some(&BoltValue::String("r".to_string())));
                    }
                    other => panic!("Expected RUN extra map, got {other:?}"),
                }
            }
            other => panic!("Expected Bolt RUN structure, got {other:?}"),
        }

        let err_neo4j = bolt_failure_to_error(
            "Neo.ClientError.Statement.AccessMode",
            "Writing in read access mode not allowed",
        );
        assert!(matches!(err_neo4j, NetError::ReadOnlyViolation(_)));

        let err_memgraph = bolt_failure_to_error(
            "Memgraph.ClientError.MemgraphError.MemgraphError",
            "Accessor type READ and query type WRITE are misaligned!",
        );
        assert!(matches!(err_memgraph, NetError::ReadOnlyViolation(_)));
    }

    #[test]
    fn server_product_detects_falkordb_from_a_uuid_connection_id() {
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/5.13.0"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("FalkorDB".to_string()), None)
        );
        assert_eq!(
            server_product_and_version(Some("Neo4j/5.26.33"), Some("bolt-506341")),
            (Some("Neo4j".to_string()), Some("5.26.33".to_string()))
        );
        assert_eq!(
            server_product_and_version(Some("Neo4j/2026.04.0"), Some("bolt-153460")),
            (Some("Neo4j".to_string()), Some("2026.04.0".to_string()))
        );
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/v5.11.0 compatible graph database server - Memgraph"),
                Some("bolt-1")
            ),
            (Some("Memgraph".to_string()), None)
        );
        assert_eq!(
            server_product_and_version(Some("Memgraph/2.20.0"), Some("bolt-1")),
            (Some("Memgraph".to_string()), Some("2.20.0".to_string()))
        );
        assert_eq!(
            server_product_and_version(Some("FalkorDB/4.14.0"), Some("bolt-1")),
            (Some("FalkorDB".to_string()), Some("4.14.0".to_string()))
        );
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/5.13.1"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("FalkorDB".to_string()), None)
        );
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/5.26.33"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("Neo4j".to_string()), Some("5.26.33".to_string()))
        );
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/2026.04.0"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("Neo4j".to_string()), Some("2026.04.0".to_string()))
        );
        assert_eq!(
            server_product_and_version(
                Some("SomeDB/1.0"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("SomeDB".to_string()), Some("1.0".to_string()))
        );
        assert_eq!(
            server_product_and_version(
                Some("Neo4j/5.13.0"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e")
            ),
            (Some("FalkorDB".to_string()), None)
        );
        assert_eq!(
            server_product_and_version(Some("Neo4j/5.13.0"), Some("bolt-1")),
            (Some("Neo4j".to_string()), Some("5.13.0".to_string()))
        );
    }

    #[test]
    fn falkordb_over_bolt_read_only_rejects_mutations_client_side() {
        let (client_io, _server_io) = tokio::io::duplex(64);
        let mut conn = BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
        conn.server_agent = Some("Neo4j/5.13.0".to_string());
        conn.server_connection_id = Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e".to_string());
        conn.read_only = true;
        for statement in [
            "CREATE (n:ZzReadOnly)",
            "MERGE (n:ZzReadOnly)",
            "MATCH (n:ZzReadOnly) SET n.x = 1",
            "MATCH (n:ZzReadOnly) DELETE n",
        ] {
            let error = conn.check_read_only_mutation(statement, true).unwrap_err();
            assert!(
                matches!(error, NetError::ReadOnlyViolation(_)),
                "{statement}: {error}"
            );
        }
        for statement in [
            "MATCH (n:ZzReadOnly) RETURN n",
            "RETURN 1 AS x",
            "CALL db.labels()",
        ] {
            conn.check_read_only_mutation(statement, true)
                .unwrap_or_else(|error| panic!("{statement}: {error}"));
        }
        conn.check_read_only_mutation("CREATE (n:ZzReadOnly)", false)
            .expect("writable connection allows writes");
        conn.server_agent = Some("Neo4j/5.26.33".to_string());
        conn.server_connection_id = Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e".to_string());
        conn.check_read_only_mutation("CREATE (n:ZzReadOnly)", true)
            .expect("a trusted Neo4j agent keeps server-side read mode");
        conn.server_agent = Some("Memgraph/2.20.0".to_string());
        conn.server_connection_id = Some("bolt-1".to_string());
        conn.check_read_only_mutation("CREATE (n:ZzReadOnly)", true)
            .expect("a trusted Memgraph agent keeps server-side read mode");
        for agent in [Some("SomeDB/1.0"), Some("SomeDB"), None, Some("")] {
            conn.server_agent = agent.map(str::to_string);
            conn.server_connection_id = Some("bolt-1".to_string());
            for statement in [
                "CREATE (n:ZzReadOnly)",
                "MERGE (n:ZzReadOnly)",
                "MATCH (n:ZzReadOnly) SET n.x = 1",
                "MATCH (n:ZzReadOnly) DELETE n",
            ] {
                let error = conn.check_read_only_mutation(statement, true).unwrap_err();
                assert!(
                    matches!(error, NetError::ReadOnlyViolation(_)),
                    "{agent:?} {statement}: {error}"
                );
                assert!(
                    !error.to_string().contains("FalkorDB"),
                    "{agent:?} {statement}: {error}"
                );
            }
            conn.check_read_only_mutation("MATCH (n:ZzReadOnly) RETURN n", true)
                .unwrap_or_else(|error| panic!("{agent:?}: {error}"));
        }
    }

    #[test]
    fn uuid_connection_id_requires_the_canonical_hyphenated_shape() {
        assert!(is_uuid_connection_id(
            "ca6988da-2f30-44d4-a140-331a199f0a0c"
        ));
        assert!(!is_uuid_connection_id("bolt-506341"));
        assert!(!is_uuid_connection_id(
            "ca6988da2f3044d4a140331a199f0a0c1234"
        ));
        assert!(!is_uuid_connection_id(
            "ca6988da-2f30-44d4-a140-331a199f0a0g"
        ));
        assert!(!is_uuid_connection_id(
            "ca6988da-2f30-44d4-a140-331a199f0a0"
        ));
    }

    #[derive(Clone, Copy, Debug)]
    enum ExtraCaptureKind {
        Execute,
        Stream,
        BeginOptions,
        BeginLegacy,
        Raw,
    }

    fn success_frame(metadata: HashMap<String, BoltValue>) -> Vec<u8> {
        let value = BoltValue::Structure {
            tag: 0x70,
            fields: vec![BoltValue::Map(metadata)],
        };
        let mut payload = BytesMut::new();
        crate::bolt::packstream::PackStream::encode(&value, &mut payload);
        let mut wire = BytesMut::new();
        encode_chunks(&payload, &mut wire);
        wire.to_vec()
    }

    async fn capture_extra(
        agent: Option<&str>,
        connection_id: Option<&str>,
        database: Option<&str>,
        read_only: bool,
        query_timeout: Option<Duration>,
        kind: ExtraCaptureKind,
        options: ExecuteOptions,
    ) -> HashMap<String, BoltValue> {
        use crate::bolt::packstream::PackStream;
        use crate::bolt::stream::read_message_frame;
        use tokio::io::AsyncWriteExt;

        let (client_io, mut server_io) = tokio::io::duplex(65536);
        let needs_pull = !matches!(
            kind,
            ExtraCaptureKind::BeginOptions | ExtraCaptureKind::BeginLegacy
        );
        let server = tokio::spawn(async move {
            let mut first = read_message_frame(&mut server_io).await.unwrap();
            let first_value = PackStream::decode(&mut first).unwrap();
            let extra = match first_value {
                BoltValue::Structure { tag: 0x10, fields } => match &fields[2] {
                    BoltValue::Map(map) => map.clone(),
                    other => panic!("expected RUN extra map, got {other:?}"),
                },
                BoltValue::Structure { tag: 0x11, fields } => match &fields[0] {
                    BoltValue::Map(map) => map.clone(),
                    other => panic!("expected BEGIN extra map, got {other:?}"),
                },
                other => panic!("expected RUN or BEGIN frame, got {other:?}"),
            };
            let mut wire = Vec::new();
            if needs_pull {
                let _pull = read_message_frame(&mut server_io).await.unwrap();
                let fields = HashMap::from([(
                    "fields".to_string(),
                    BoltValue::List(vec![BoltValue::String("x".to_string())]),
                )]);
                wire.extend_from_slice(&success_frame(fields));
                wire.extend_from_slice(&success_frame(HashMap::new()));
            } else {
                wire.extend_from_slice(&success_frame(HashMap::new()));
            }
            server_io.write_all(&wire).await.unwrap();
            server_io.flush().await.unwrap();
            extra
        });

        let mut conn = BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
        conn.server_agent = agent.map(str::to_string);
        conn.server_connection_id = connection_id.map(str::to_string);
        conn.database = database.map(str::to_string);
        conn.read_only = read_only;
        conn.query_timeout = query_timeout;
        let op_result: Result<()> = match kind {
            ExtraCaptureKind::Execute => conn
                .execute_with_options(
                    "RETURN 1 AS x",
                    &HashMap::new(),
                    ResultMode::Arrow,
                    &options,
                )
                .await
                .map(|_| ()),
            ExtraCaptureKind::Stream => conn
                .open_stream_with_options(
                    "RETURN 1 AS x",
                    &HashMap::new(),
                    &StreamOptions::new(10),
                    &options,
                )
                .await
                .map(|_| ()),
            ExtraCaptureKind::BeginOptions => conn
                .begin_transaction_with_options(&options)
                .await
                .map(|_| ()),
            ExtraCaptureKind::BeginLegacy => {
                let mut meta = HashMap::new();
                meta.insert("k".to_string(), BoltValue::String("v".to_string()));
                conn.begin_tx_with_options(
                    Some("legacy-db"),
                    Some(meta),
                    Some(5000),
                    Some(vec!["bm-legacy".to_string()]),
                )
                .await
            }
            ExtraCaptureKind::Raw => {
                let mut meta = HashMap::new();
                meta.insert("k".to_string(), BoltValue::String("v".to_string()));
                conn.execute_raw_records_with_options(
                    "RETURN 1 AS x",
                    &HashMap::new(),
                    Some("raw-db"),
                    Some(meta),
                    Some(5000),
                    Some(vec!["bm-raw".to_string()]),
                )
                .await
                .map(|_| ())
            }
        };
        let extra = server.await.unwrap();
        op_result.unwrap_or_else(|error| panic!("{agent:?} {kind:?}: {error}"));
        extra
    }

    fn full_execute_options() -> ExecuteOptions {
        let mut meta = HashMap::new();
        meta.insert("k".to_string(), ParamValue::Json(serde_json::json!("v")));
        ExecuteOptions {
            database: Some("memgraph".to_string()),
            timeout: Some(Duration::from_secs(5)),
            tx_metadata: Some(meta),
            bookmarks: Some(vec!["bm-1".to_string()]),
            cancel: None,
            read_only: Some(true),
        }
    }

    #[tokio::test]
    async fn falkordb_over_bolt_omits_run_and_begin_extra_maps() {
        let options = full_execute_options();
        for (agent, connection_id) in [
            (
                Some("Neo4j/5.13.0"),
                Some("b6f1f089-fc05-472f-a5c5-dccf08c26c8e"),
            ),
            (Some("FalkorDB/4.14.0"), Some("bolt-1")),
        ] {
            for kind in [ExtraCaptureKind::Execute, ExtraCaptureKind::Stream] {
                let extra = capture_extra(
                    agent,
                    connection_id,
                    Some("conn-db"),
                    true,
                    Some(Duration::from_secs(30)),
                    kind,
                    options.clone(),
                )
                .await;
                assert!(extra.is_empty(), "{agent:?} {kind:?}: {extra:?}");
            }
            let raw = capture_extra(
                agent,
                connection_id,
                Some("conn-db"),
                true,
                Some(Duration::from_secs(30)),
                ExtraCaptureKind::Raw,
                ExecuteOptions::default(),
            )
            .await;
            assert!(raw.is_empty(), "{agent:?}: {raw:?}");
        }
    }

    #[tokio::test]
    async fn falkordb_over_bolt_refuses_transactions_before_sending_begin() {
        use crate::bolt::stream::read_message_frame;

        for (agent, connection_id) in [
            ("Neo4j/5.13.0", "b6f1f089-fc05-472f-a5c5-dccf08c26c8e"),
            ("FalkorDB/4.14.0", "bolt-1"),
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(4096);
            let mut conn =
                BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
            conn.server_agent = Some(agent.to_string());
            conn.server_connection_id = Some(connection_id.to_string());

            let errors = [
                conn.begin_tx(Some("db")).await.unwrap_err(),
                conn.begin_tx_with_options(Some("db"), None, Some(50), None)
                    .await
                    .unwrap_err(),
                conn.begin_transaction_with_options(&ExecuteOptions::default())
                    .await
                    .unwrap_err(),
                conn.commit_tx().await.unwrap_err(),
                conn.rollback_tx().await.unwrap_err(),
            ];
            for err in errors {
                assert!(
                    matches!(err, NetError::UnsupportedFeature(_)),
                    "{agent}: {err:?}"
                );
                assert_eq!(err.code(), voyager_ogm::ErrorCode::UnsupportedFeature);
                let msg = err.to_string();
                assert!(msg.contains("Bolt"), "{agent}: {msg}");
                assert!(msg.contains("ROLLBACK"), "{agent}: {msg}");
            }
            let frame = timeout(
                Duration::from_millis(50),
                read_message_frame(&mut server_io),
            )
            .await;
            assert!(frame.is_err(), "{agent}: no Bolt frame may be sent");
        }
    }

    #[tokio::test]
    async fn begin_tx_with_options_applies_client_deadline_when_server_stalls() {
        use crate::bolt::stream::read_message_frame;

        let (client_io, mut server_io) = tokio::io::duplex(4096);
        let server = tokio::spawn(async move {
            let _ = read_message_frame(&mut server_io).await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let mut conn = BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
        conn.server_agent = Some("Neo4j/5.26.33".to_string());
        let started = std::time::Instant::now();
        let err = conn
            .begin_tx_with_options(Some("db"), None, Some(50), None)
            .await
            .unwrap_err();
        let elapsed = started.elapsed();
        server.abort();

        assert!(matches!(err, NetError::Timeout(_)), "{err:?}");
        assert!(elapsed < Duration::from_secs(1), "elapsed: {elapsed:?}");
        assert!(!conn.is_valid());
    }

    #[tokio::test]
    async fn neo4j_and_memgraph_bolt_extra_maps_are_unchanged() {
        let options = full_execute_options();

        // Neo4j keeps database, timeout, metadata, bookmarks and mode on RUN/BEGIN.
        for kind in [
            ExtraCaptureKind::Execute,
            ExtraCaptureKind::Stream,
            ExtraCaptureKind::BeginOptions,
        ] {
            let extra = capture_extra(
                Some("Neo4j/5.26.33"),
                Some("bolt-123"),
                Some("conn-db"),
                false,
                Some(Duration::from_secs(30)),
                kind,
                options.clone(),
            )
            .await;
            assert_eq!(
                extra.get("db"),
                Some(&BoltValue::String("memgraph".to_string())),
                "{kind:?}: {extra:?}"
            );
            assert_eq!(
                extra.get("tx_timeout"),
                Some(&BoltValue::Integer(5000)),
                "{kind:?}: {extra:?}"
            );
            assert_eq!(
                extra.get("mode"),
                Some(&BoltValue::String("r".to_string())),
                "{kind:?}: {extra:?}"
            );
            assert_eq!(
                extra.get("bookmarks"),
                Some(&BoltValue::List(vec![BoltValue::String(
                    "bm-1".to_string()
                )])),
                "{kind:?}: {extra:?}"
            );
            match extra.get("tx_metadata") {
                Some(BoltValue::Map(meta)) => assert_eq!(
                    meta.get("k"),
                    Some(&BoltValue::String("v".to_string())),
                    "{kind:?}"
                ),
                other => panic!("{kind:?}: tx_metadata {other:?}"),
            }
            assert_eq!(extra.len(), 5, "{kind:?}: {extra:?}");
        }

        // Memgraph auto-commit does not accept bookmarks and does not wrap
        // writable statements; its RUN keeps database, timeout and metadata.
        let mut memgraph_options = options.clone();
        memgraph_options.bookmarks = None;
        memgraph_options.read_only = Some(false);
        for kind in [ExtraCaptureKind::Execute, ExtraCaptureKind::Stream] {
            let extra = capture_extra(
                Some("Memgraph/2.20.0"),
                Some("bolt-1"),
                Some("conn-db"),
                false,
                Some(Duration::from_secs(30)),
                kind,
                memgraph_options.clone(),
            )
            .await;
            assert_eq!(
                extra.get("db"),
                Some(&BoltValue::String("memgraph".to_string())),
                "{kind:?}: {extra:?}"
            );
            assert_eq!(
                extra.get("tx_timeout"),
                Some(&BoltValue::Integer(5000)),
                "{kind:?}: {extra:?}"
            );
            match extra.get("tx_metadata") {
                Some(BoltValue::Map(meta)) => assert_eq!(
                    meta.get("k"),
                    Some(&BoltValue::String("v".to_string())),
                    "{kind:?}"
                ),
                other => panic!("{kind:?}: tx_metadata {other:?}"),
            }
            assert_eq!(extra.get("mode"), None, "{kind:?}: {extra:?}");
            assert_eq!(extra.get("bookmarks"), None, "{kind:?}: {extra:?}");
            assert_eq!(extra.len(), 3, "{kind:?}: {extra:?}");
        }
        memgraph_options.read_only = Some(true);
        let begin = capture_extra(
            Some("Memgraph/2.20.0"),
            Some("bolt-1"),
            Some("conn-db"),
            false,
            Some(Duration::from_secs(30)),
            ExtraCaptureKind::BeginOptions,
            memgraph_options,
        )
        .await;
        assert_eq!(
            begin.get("mode"),
            Some(&BoltValue::String("r".to_string())),
            "{begin:?}"
        );
        assert_eq!(begin.len(), 4, "{begin:?}");

        for (agent, connection_id) in [
            (Some("Neo4j/5.26.33"), Some("bolt-123")),
            (Some("Memgraph/2.20.0"), Some("bolt-1")),
        ] {
            let begin_legacy = capture_extra(
                agent,
                connection_id,
                Some("conn-db"),
                true,
                Some(Duration::from_secs(30)),
                ExtraCaptureKind::BeginLegacy,
                ExecuteOptions::default(),
            )
            .await;
            assert_eq!(
                begin_legacy.get("db"),
                Some(&BoltValue::String("legacy-db".to_string())),
                "{agent:?}: {begin_legacy:?}"
            );
            assert_eq!(
                begin_legacy.get("tx_timeout"),
                Some(&BoltValue::Integer(5000)),
                "{agent:?}: {begin_legacy:?}"
            );
            assert_eq!(
                begin_legacy.get("mode"),
                Some(&BoltValue::String("r".to_string())),
                "{agent:?}: {begin_legacy:?}"
            );
            assert_eq!(
                begin_legacy.get("bookmarks"),
                Some(&BoltValue::List(vec![BoltValue::String(
                    "bm-legacy".to_string()
                )])),
                "{agent:?}: {begin_legacy:?}"
            );
            assert_eq!(begin_legacy.len(), 5, "{agent:?}: {begin_legacy:?}");

            let raw = capture_extra(
                agent,
                connection_id,
                Some("conn-db"),
                true,
                Some(Duration::from_secs(30)),
                ExtraCaptureKind::Raw,
                ExecuteOptions::default(),
            )
            .await;
            assert_eq!(
                raw.get("db"),
                Some(&BoltValue::String("raw-db".to_string())),
                "{agent:?}: {raw:?}"
            );
            assert_eq!(
                raw.get("tx_timeout"),
                Some(&BoltValue::Integer(5000)),
                "{agent:?}: {raw:?}"
            );
            assert_eq!(
                raw.get("bookmarks"),
                Some(&BoltValue::List(vec![BoltValue::String(
                    "bm-raw".to_string()
                )])),
                "{agent:?}: {raw:?}"
            );
            assert_eq!(raw.len(), 4, "{agent:?}: {raw:?}");
        }
    }

    #[tokio::test]
    async fn bolt_close_sends_goodbye_only_off_falkordb() {
        use crate::bolt::packstream::PackStream;
        use crate::bolt::stream::read_message_frame;

        for (agent, connection_id, expect_goodbye) in [
            ("Neo4j/5.26.33", "bolt-123", true),
            ("Memgraph/2.20.0", "bolt-1", true),
            (
                "Neo4j/5.13.0",
                "b6f1f089-fc05-472f-a5c5-dccf08c26c8e",
                false,
            ),
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(1024);
            let mut conn =
                BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
            conn.server_agent = Some(agent.to_string());
            conn.server_connection_id = Some(connection_id.to_string());
            conn.close().await.unwrap();
            let frame = tokio::time::timeout(
                Duration::from_millis(100),
                read_message_frame(&mut server_io),
            )
            .await;
            if expect_goodbye {
                let mut frame = frame.expect("expected GOODBYE").unwrap();
                let decoded = PackStream::decode(&mut frame).unwrap();
                assert_eq!(
                    decoded,
                    BoltValue::Structure {
                        tag: 0x02,
                        fields: Vec::new()
                    },
                    "{agent}"
                );
            } else {
                assert!(
                    frame.is_err(),
                    "{agent}: FalkorDB over Bolt must not receive GOODBYE"
                );
            }
        }
    }

    #[tokio::test]
    async fn run_success_timing_is_reported_when_pull_has_no_timing() {
        use crate::bolt::stream::read_message_frame;

        for (run_meta, expected_ms) in [
            (
                HashMap::from([
                    (
                        "fields".to_string(),
                        BoltValue::List(vec![BoltValue::String("x".to_string())]),
                    ),
                    ("t_first".to_string(), BoltValue::Integer(37)),
                ]),
                37,
            ),
            (
                HashMap::from([
                    (
                        "fields".to_string(),
                        BoltValue::List(vec![BoltValue::String("x".to_string())]),
                    ),
                    ("t_first".to_string(), BoltValue::Integer(11)),
                    ("t_last".to_string(), BoltValue::Integer(29)),
                ]),
                29,
            ),
        ] {
            let (client_io, mut server_io) = tokio::io::duplex(65536);
            let server = tokio::spawn(async move {
                let _run = read_message_frame(&mut server_io).await.unwrap();
                let _pull = read_message_frame(&mut server_io).await.unwrap();
                let mut wire = success_frame(run_meta);
                wire.extend_from_slice(&success_frame(HashMap::from([(
                    "has_more".to_string(),
                    BoltValue::Boolean(false),
                )])));
                server_io.write_all(&wire).await.unwrap();
                server_io.flush().await.unwrap();
            });
            let mut conn =
                BoltConnection::from_stream(client_io, BoltVersion { major: 5, minor: 4 });
            conn.server_agent = Some("Neo4j/5.26.33".to_string());
            let result = conn
                .execute_with_options(
                    "RETURN 1 AS x",
                    &HashMap::new(),
                    ResultMode::Rows,
                    &ExecuteOptions::default(),
                )
                .await
                .unwrap();
            server.await.unwrap();
            assert_eq!(result.summary.execution_time_ms, expected_ms);
            assert!(result.server_time_reported());
        }
    }
}

#[cfg(test)]
#[path = "ro_diff_tests.rs"]
mod ro_diff_tests;
