//! Connection implementation for Redis and FalkorDB graph engines.

use async_trait::async_trait;
use bytes::BytesMut;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use crate::cancel::CancelHandle;
use crate::config::Auth;
use crate::engine::{
    AsyncConnection, DriverWarning, ExecuteOptions, QueryResult, QuerySummary, ResultMode,
    ServerInfo,
};
use crate::error::{NetError, Result};
use crate::params::ParamValue;
use crate::redis::codec::{read_resp_value, write_command};
use crate::redis::graph::{FalkorCompactResult, FalkorGraphSchema, FalkorQueryResult};
use crate::redis::resp::RespValue;
use crate::redis::transaction::{RedisTransaction, format_cypher_with_params};
use crate::tls::{NetStream, TlsOptions, TlsVerification};
use crate::uri::ParsedUri;

/// Connection to a Redis / FalkorDB server implementing [`AsyncConnection`].
///
/// # Cancellation and timeouts
///
/// RESP has no out-of-band query cancellation message: cancelling a running
/// FalkorDB query mid-read via [`CancelHandle`] invalidates and closes the
/// underlying socket so the pool opens a fresh connection on the next acquire.
/// To enforce a time limit while keeping the pooled socket reusable, prefer
/// passing a per-call or per-session `timeout`, which sends server-side
/// `TIMEOUT <ms>` on `GRAPH.QUERY` and `GRAPH.RO_QUERY`.
pub struct RedisConnection {
    stream: NetStream,
    socket_probe: Option<std::net::TcpStream>,
    uri: ParsedUri,
    buffer: BytesMut,
    is_resp3: bool,
    server_info: HashMap<String, RespValue>,
    default_graph: String,
    graph_schemas: HashMap<String, Arc<FalkorGraphSchema>>,
    in_transaction: bool,
    is_valid: bool,
    query_timeout: Option<std::time::Duration>,
}

impl RedisConnection {
    /// Asynchronously establishes a new connection to Redis / FalkorDB based on the parsed URI.
    ///
    /// `rediss://`, `falkordbs://` and `valkeys://` (or `?tls=true`) connect over TLS with the
    /// server certificate verified; `?tls=insecure` accepts any certificate. TLS settings come
    /// from the URI parameters (see [`TlsOptions::from_params`]).
    pub async fn connect(uri: &ParsedUri) -> Result<Self> {
        Self::connect_with_tls(uri, &TlsOptions::new()).await
    }

    /// Like [`connect`](Self::connect), with TLS options that win over the URI parameters.
    pub async fn connect_with_tls(uri: &ParsedUri, tls_options: &TlsOptions) -> Result<Self> {
        if uri.tls != crate::config::TlsMode::Disabled && !crate::tls::TLS_AVAILABLE {
            return Err(crate::tls::tls_unavailable(uri.protocol, &uri.host));
        }
        let tls_options = tls_options.clone().or(TlsOptions::from_params(&uri.params));
        let timeout_secs = uri
            .params
            .get("connect_timeout")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(5);
        let timeout_dur = std::time::Duration::from_secs(timeout_secs);
        match tokio::time::timeout(timeout_dur, Self::connect_raw(uri, &tls_options)).await {
            Ok(res) => res,
            Err(_) => Err(NetError::Timeout(format!(
                "Connection or handshake to Redis/FalkorDB host at {} timed out after {:?}",
                uri.socket_addr(),
                timeout_dur
            ))),
        }
    }

    async fn connect_raw(uri: &ParsedUri, tls_options: &TlsOptions) -> Result<Self> {
        let socket_addr = uri.socket_addr();
        let (stream, socket_probe) = crate::tls::connect_tcp(&socket_addr).await.map_err(|e| {
            NetError::ConnectionFailed(format!(
                "Failed to connect to Redis/FalkorDB host at {}: {}",
                socket_addr, e
            ))
        })?;

        let stream = match TlsVerification::for_mode(uri.tls) {
            Some(verification) => {
                crate::tls::upgrade(stream, uri.protocol, &uri.host, verification, tls_options)
                    .await?
            }
            None => NetStream::Plain(stream),
        };

        // Resolve default graph name: from database segment, query params, or default
        let default_graph = if let Some(db) = &uri.database {
            db.clone()
        } else if let Some(graph) = uri.params.get("graph") {
            graph.clone()
        } else {
            "voyager_graph".to_string()
        };

        let query_timeout = uri
            .params
            .get("query_timeout")
            .and_then(|s| s.parse::<u64>().ok())
            .map(std::time::Duration::from_secs)
            .or(Some(std::time::Duration::from_secs(30)));

        let mut conn = Self {
            stream,
            socket_probe: Some(socket_probe),
            uri: uri.clone(),
            buffer: BytesMut::with_capacity(8192),
            is_resp3: false,
            server_info: HashMap::new(),
            default_graph,
            graph_schemas: HashMap::new(),
            in_transaction: false,
            is_valid: true,
            query_timeout,
        };

        // Perform protocol handshake & authentication
        conn.handshake().await?;

        Ok(conn)
    }

    /// Performs the RESP handshake, protocol negotiation (RESP3), and authentication.
    async fn handshake(&mut self) -> Result<()> {
        let auth_credentials = match &self.uri.auth {
            Auth::Basic {
                username, password, ..
            } => Some((Some(username.as_str()), password.as_str())),
            Auth::Bearer { token } => Some((None, token.as_str())),
            Auth::None => None,
        };

        // 1. Try RESP3 handshake via HELLO 3
        let hello_result = match auth_credentials {
            Some((Some(user), pass)) => {
                write_command(&mut self.stream, &["HELLO", "3", "AUTH", user, pass]).await
            }
            Some((None, pass)) => {
                write_command(&mut self.stream, &["HELLO", "3", "AUTH", "default", pass]).await
            }
            None => write_command(&mut self.stream, &["HELLO", "3"]).await,
        };

        // The server must answer HELLO (a map, or an error from a server without RESP3);
        // a connection that closes or never answers is not a working session.
        hello_result.map_err(|e| {
            NetError::ConnectionFailed(format!(
                "Redis/FalkorDB host at {}: cannot send HELLO: {e}",
                self.uri.socket_addr()
            ))
        })?;
        let hello_reply = read_resp_value(&mut self.stream, &mut self.buffer)
            .await
            .map_err(|e| {
                NetError::ConnectionFailed(format!(
                    "Redis/FalkorDB host at {} did not answer HELLO: {e}",
                    self.uri.socket_addr()
                ))
            })?;
        let mut switched_to_resp3 = false;
        match hello_reply {
            RespValue::Map(pairs) => {
                self.is_resp3 = true;
                switched_to_resp3 = true;
                for (k, v) in pairs {
                    self.server_info.insert(k.to_string_lossy(), v);
                }
            }
            RespValue::Array(Some(items)) => {
                // Some servers reply with flat arrays to HELLO
                self.is_resp3 = true;
                switched_to_resp3 = true;
                for chunk in items.chunks(2) {
                    if chunk.len() == 2 {
                        self.server_info
                            .insert(chunk[0].to_string_lossy(), chunk[1].clone());
                    }
                }
            }
            RespValue::Error(err) if err.starts_with("WRONGPASS") => {
                return Err(NetError::AuthenticationFailed(format!(
                    "Redis authentication failed: {}",
                    err
                )));
            }
            _ => {
                // Server rejected HELLO 3 (e.g. unknown command), fall back to RESP2
            }
        }

        // 2. If HELLO 3 wasn't supported, fall back to RESP2 and authenticate via AUTH if needed
        if !switched_to_resp3 && let Some((user_opt, pass)) = auth_credentials {
            if let Some(user) = user_opt {
                write_command(&mut self.stream, &["AUTH", user, pass]).await?;
            } else {
                write_command(&mut self.stream, &["AUTH", pass]).await?;
            }

            let resp = read_resp_value(&mut self.stream, &mut self.buffer).await?;
            match resp {
                RespValue::SimpleString(s) if s == "OK" => {}
                RespValue::Error(err) => {
                    return Err(NetError::AuthenticationFailed(format!(
                        "Redis authentication failed: {}",
                        err
                    )));
                }
                other => {
                    return Err(NetError::ProtocolError(format!(
                        "Unexpected authentication response: {:?}",
                        other
                    )));
                }
            }
        }

        // 3. If database index was specified as a numeric index in query params, switch db
        if let Some(db_str) = self.uri.params.get("db")
            && let Ok(db_idx) = db_str.parse::<u32>()
        {
            write_command(&mut self.stream, &["SELECT", &db_idx.to_string()]).await?;
            let resp = read_resp_value(&mut self.stream, &mut self.buffer).await?;
            if let RespValue::Error(err) = resp {
                return Err(NetError::ExecutionError(format!(
                    "Failed to SELECT Redis db {}: {}",
                    db_idx, err
                )));
            }
        }

        Ok(())
    }

    /// Returns whether the connection is encrypted with TLS.
    pub fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    /// Returns `true` if this connection negotiated RESP3.
    pub fn is_resp3(&self) -> bool {
        self.is_resp3
    }

    /// Returns the default graph name associated with this connection.
    pub fn default_graph(&self) -> &str {
        &self.default_graph
    }

    /// Sets the default graph name for subsequent queries.
    pub fn set_default_graph(&mut self, graph: String) {
        self.default_graph = graph;
    }

    /// Returns the metadata key-value map reported by the server during HELLO.
    pub fn server_info(&self) -> &HashMap<String, RespValue> {
        &self.server_info
    }

    /// Internal helper to update connection transaction status.
    pub(crate) fn set_in_transaction(&mut self, in_tx: bool) {
        self.in_transaction = in_tx;
    }

    /// Returns the active query timeout.
    pub fn query_timeout(&self) -> Option<std::time::Duration> {
        self.query_timeout
    }

    /// Sets the query timeout for this connection.
    pub fn set_query_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.query_timeout = timeout;
    }

    /// Executes an arbitrary raw Redis / Valkey command and returns the raw [`RespValue`].
    pub async fn execute_raw(&mut self, args: &[&str]) -> Result<RespValue> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Redis connection is closed or broken".to_string(),
            ));
        }
        if let Some(to) = self.query_timeout {
            match tokio::time::timeout(to, self.execute_raw_inner(args)).await {
                Ok(res) => res,
                Err(_) => {
                    self.is_valid = false;
                    Err(NetError::Timeout(format!(
                        "Redis command timed out after {:?}",
                        to
                    )))
                }
            }
        } else {
            self.execute_raw_inner(args).await
        }
    }

    /// Executes a Redis/FalkorDB command with `query_timeout`, optional explicit deadline,
    /// and cooperative [`CancelHandle`] monitoring.
    async fn execute_raw_with_options(
        &mut self,
        args: &[&str],
        client_timeout: Option<Duration>,
        cancel: Option<&CancelHandle>,
    ) -> Result<RespValue> {
        if cancel.is_some_and(CancelHandle::is_cancelled) {
            return Err(NetError::Cancelled(
                "FalkorDB command cancelled before dispatch".to_string(),
            ));
        }
        if !self.is_valid {
            return Err(NetError::Closed(
                "Redis connection is closed or broken".to_string(),
            ));
        }
        let deadline = client_timeout.map(|d| tokio::time::Instant::now() + d);
        let cancel_fut = async {
            match cancel {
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
            _ = cancel_fut => {
                // RESP has no out-of-band cancel: an aborted in-flight read leaves the
                // socket out of sync, so invalidate it before returning.
                self.is_valid = false;
                Err(NetError::Cancelled(
                    "FalkorDB command cancelled mid-flight; socket closed".to_string(),
                ))
            }
            _ = sleep_fut => {
                self.is_valid = false;
                Err(NetError::Timeout(format!(
                    "Redis command timed out after {:?}",
                    client_timeout.expect("timeout present")
                )))
            }
            res = self.execute_raw_inner(args) => res,
        }
    }

    async fn execute_raw_inner(&mut self, args: &[&str]) -> Result<RespValue> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Redis connection is closed or broken".to_string(),
            ));
        }
        self.is_valid = false;
        write_command(&mut self.stream, args).await?;
        let resp = read_resp_value(&mut self.stream, &mut self.buffer).await?;
        self.is_valid = true;
        Ok(resp)
    }

    fn client_grace_timeout(timeout: Option<Duration>) -> Option<Duration> {
        // Wait slightly longer than server `TIMEOUT <ms>` so FalkorDB returns its
        // `Query timed out` RESP error cleanly without invalidating the socket.
        timeout.map(|d| d.saturating_add(Duration::from_secs(2)))
    }

    /// Executes a Cypher query on FalkorDB via `GRAPH.QUERY`.
    ///
    /// When `self.query_timeout` is set, passes `TIMEOUT <ms>` on the wire so FalkorDB aborts
    /// execution server-side cleanly without poisoning the pooled socket.
    pub async fn graph_query(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<FalkorQueryResult> {
        self.graph_query_with_timeout(graph, query, params, self.query_timeout)
            .await
    }

    /// Executes a Cypher query on FalkorDB via `GRAPH.QUERY`, passing `TIMEOUT <ms>` when `timeout` is `Some`.
    pub async fn graph_query_with_timeout(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        timeout: Option<Duration>,
    ) -> Result<FalkorQueryResult> {
        let formatted = format_cypher_with_params(query, params)?;
        let resp = if let Some(ms) = timeout.and_then(ExecuteOptions::duration_to_ms_ceil) {
            let ms_str = ms.to_string();
            self.execute_raw_with_options(
                &["GRAPH.QUERY", graph, &formatted, "TIMEOUT", &ms_str],
                Self::client_grace_timeout(timeout),
                None,
            )
            .await?
        } else {
            self.execute_raw_with_options(
                &["GRAPH.QUERY", graph, &formatted],
                self.query_timeout,
                None,
            )
            .await?
        };
        FalkorQueryResult::parse(resp)
    }

    /// Executes a Cypher query on FalkorDB via `GRAPH.QUERY` in `--compact` mode, forwarding
    /// `TIMEOUT <ms>` when `timeout` is set and observing `cancel` during the socket read.
    async fn graph_query_compact_with_options(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        timeout: Option<Duration>,
        cancel: Option<&CancelHandle>,
    ) -> Result<FalkorCompactResult> {
        let formatted = format_cypher_with_params(query, params)?;
        let resp = if let Some(ms) = timeout.and_then(ExecuteOptions::duration_to_ms_ceil) {
            let ms_str = ms.to_string();
            self.execute_raw_with_options(
                &[
                    "GRAPH.QUERY",
                    graph,
                    &formatted,
                    "--compact",
                    "TIMEOUT",
                    &ms_str,
                ],
                Self::client_grace_timeout(timeout),
                cancel,
            )
            .await?
        } else {
            self.execute_raw_with_options(
                &["GRAPH.QUERY", graph, &formatted, "--compact"],
                None,
                cancel,
            )
            .await?
        };
        FalkorCompactResult::parse(resp)
    }

    async fn fetch_schema_string_list(
        &mut self,
        graph: &str,
        proc_call: &str,
    ) -> Result<Vec<String>> {
        let resp = self
            .execute_raw(&["GRAPH.RO_QUERY", graph, proc_call, "--compact"])
            .await?;
        let parsed = FalkorCompactResult::parse(resp)?;
        let empty = FalkorGraphSchema::default();
        let mut out = Vec::with_capacity(parsed.rows.len());
        for row in &parsed.rows {
            if let Some(cell) = row.first()
                && let crate::bolt::BoltValue::String(s) =
                    crate::redis::graph::decode_compact_cell(cell, &empty)?
            {
                out.push(s);
            }
        }
        Ok(out)
    }

    async fn refresh_graph_schema(
        &mut self,
        graph: &str,
        version: Option<i64>,
    ) -> Result<Arc<FalkorGraphSchema>> {
        let labels = self
            .fetch_schema_string_list(graph, "CALL db.labels()")
            .await?;
        let relationships = self
            .fetch_schema_string_list(graph, "CALL db.relationshipTypes()")
            .await?;
        let properties = self
            .fetch_schema_string_list(graph, "CALL db.propertyKeys()")
            .await?;
        let schema = Arc::new(FalkorGraphSchema {
            version,
            labels,
            relationships,
            properties,
        });
        self.graph_schemas
            .insert(graph.to_string(), Arc::clone(&schema));
        Ok(schema)
    }

    /// Executes a read-only Cypher query on FalkorDB via `GRAPH.RO_QUERY`.
    ///
    /// When `self.query_timeout` is set, passes `TIMEOUT <ms>` so FalkorDB enforces the timeout
    /// cleanly server-side without poisoning the pooled socket.
    pub async fn graph_ro_query(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<FalkorQueryResult> {
        self.graph_ro_query_with_timeout(graph, query, params, self.query_timeout)
            .await
    }

    /// Executes a read-only Cypher query on FalkorDB via `GRAPH.RO_QUERY` with explicit `TIMEOUT <ms>`.
    pub async fn graph_ro_query_with_timeout(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        timeout: Option<Duration>,
    ) -> Result<FalkorQueryResult> {
        let formatted = format_cypher_with_params(query, params)?;
        let resp = if let Some(ms) = timeout.and_then(ExecuteOptions::duration_to_ms_ceil) {
            let ms_str = ms.to_string();
            self.execute_raw_with_options(
                &["GRAPH.RO_QUERY", graph, &formatted, "TIMEOUT", &ms_str],
                Self::client_grace_timeout(timeout),
                None,
            )
            .await?
        } else {
            self.execute_raw_with_options(
                &["GRAPH.RO_QUERY", graph, &formatted],
                self.query_timeout,
                None,
            )
            .await?
        };
        FalkorQueryResult::parse(resp)
    }

    /// Deletes an entire graph from FalkorDB via `GRAPH.DELETE`.
    pub async fn graph_delete(&mut self, graph: &str) -> Result<()> {
        let resp = self.execute_raw(&["GRAPH.DELETE", graph]).await?;
        match resp {
            RespValue::SimpleString(_) => Ok(()),
            RespValue::Error(e) if e.contains("does not exist") || e.contains("Graph key") => {
                // Deleting a non-existent graph is considered safe/idempotent
                Ok(())
            }
            RespValue::Error(e) => Err(NetError::ExecutionError(format!(
                "Failed to delete graph '{}': {}",
                graph, e
            ))),
            _ => Ok(()),
        }
    }

    /// The legacy Redis `MULTI` API is intentionally unsupported as a transaction.
    ///
    /// FalkorDB/Redis cannot provide rollback or read-your-writes, so this
    /// legacy entry point fails like the [`AsyncConnection`] transaction API.
    pub async fn begin_transaction(&mut self) -> Result<RedisTransaction<'_>> {
        Err(falkordb_transaction_error())
    }
}

/// Error explaining why FalkorDB/Redis cannot act as a transactional database.
pub(crate) fn falkordb_transaction_error() -> NetError {
    NetError::TransactionError(
        "FalkorDB does not support transactions: Redis MULTI/EXEC cannot provide rollback or read-your-writes"
            .to_string(),
    )
}

impl RedisConnection {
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
        if let Some(ref db) = options.database
            && db.trim().is_empty()
        {
            return Err(NetError::UnsupportedOption(
                "FalkorDB target graph ('database') must not be empty".to_string(),
            ));
        }

        if options.bookmarks.is_some() {
            return Err(NetError::UnsupportedOption(
                "FalkorDB does not support Neo4j causal consistency bookmarks".to_string(),
            ));
        }

        if options
            .tx_metadata
            .as_ref()
            .is_some_and(|meta| !meta.is_empty())
        {
            warnings.push(DriverWarning::option_ignored(
                "tx_metadata",
                "falkordb",
                "FalkorDB GRAPH.QUERY has no transaction metadata field",
            ));
        }

        Ok(warnings)
    }

    async fn execute_with_optional_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: Option<ResultMode>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let warnings = self.validate_execute_options(options)?;
        let graph = options
            .database
            .as_deref()
            .unwrap_or(&self.default_graph)
            .to_string();
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();

        match self
            .graph_query_compact_with_options(&graph, query, params, effective_timeout, cancel)
            .await
        {
            Ok(compact_res) => {
                // Hold the cached schema by `Arc` so a query never deep-clones
                // the label/relationship/property lists.
                let cached = self.graph_schemas.get(&graph).cloned();
                let schema = if compact_res.needs_schema_refresh(cached.as_deref()) {
                    self.refresh_graph_schema(&graph, compact_res.graph_version)
                        .await?
                } else {
                    cached.unwrap_or_default()
                };
                let mut result = match mode {
                    Some(m) => compact_res.to_query_result_with_mode(&schema, m),
                    None => compact_res.to_query_result(&schema),
                }?;
                if !warnings.is_empty() {
                    result.warnings.extend(warnings);
                }
                Ok(result)
            }
            Err(e) => {
                let q_lower = query.trim().to_ascii_lowercase();
                let is_index_ddl = q_lower.starts_with("create index")
                    || q_lower.starts_with("drop index")
                    || q_lower.starts_with("create fulltext index")
                    || q_lower.starts_with("drop fulltext index")
                    || q_lower.starts_with("create vector index")
                    || q_lower.starts_with("drop vector index");
                let err_msg = e.to_string().to_ascii_lowercase();
                if is_index_ddl
                    && (err_msg.contains("already indexed") || err_msg.contains("no such index"))
                {
                    let mut empty = QueryResult::empty(QuerySummary::default());
                    if !warnings.is_empty() {
                        empty.warnings.extend(warnings);
                    }
                    return Ok(empty);
                }
                Err(e)
            }
        }
    }
}

#[async_trait]
impl AsyncConnection for RedisConnection {
    async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        self.execute_with_optional_mode(query, params, None, &ExecuteOptions::default())
            .await
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
    ) -> Result<QueryResult> {
        self.execute_with_optional_mode(query, params, Some(mode), &ExecuteOptions::default())
            .await
    }

    async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        self.execute_with_optional_mode(query, params, Some(mode), options)
            .await
    }

    async fn ping(&mut self) -> Result<()> {
        let resp = self.execute_raw(&["PING"]).await?;
        match resp {
            RespValue::SimpleString(s) if s == "PONG" => Ok(()),
            RespValue::BulkString(Some(b)) if b == b"PONG" => Ok(()),
            RespValue::Error(err) => Err(NetError::ExecutionError(format!("PING failed: {}", err))),
            other => Err(NetError::ProtocolError(format!(
                "Unexpected PING response: {:?}",
                other
            ))),
        }
    }

    async fn reset(&mut self) -> Result<()> {
        if !self.is_valid {
            return Err(NetError::Closed(
                "Redis connection is closed or broken".to_string(),
            ));
        }
        if self.in_transaction {
            self.execute_raw(&["DISCARD"]).await?;
            self.in_transaction = false;
        }
        Ok(())
    }

    fn is_valid(&self) -> bool {
        self.is_valid
    }

    fn protocol_version(&self) -> Option<String> {
        Some(if self.is_resp3 { "RESP3" } else { "RESP2" }.to_string())
    }

    fn server_info(&self) -> ServerInfo {
        let protocol_version = Some(if self.is_resp3 { "RESP3" } else { "RESP2" }.to_string());
        let mut falkor_module_ver: Option<String> = None;
        let mut has_graph_module = false;
        if let Some(RespValue::Array(Some(modules))) = self.server_info.get("modules") {
            for item in modules {
                let pairs: Vec<(&RespValue, &RespValue)> = match item {
                    RespValue::Map(p) => p.iter().map(|(k, v)| (k, v)).collect(),
                    RespValue::Array(Some(items)) => items
                        .chunks(2)
                        .filter_map(|c| (c.len() == 2).then_some((&c[0], &c[1])))
                        .collect(),
                    _ => Vec::new(),
                };
                let mut is_graph = false;
                let mut ver_str: Option<String> = None;
                for (k, v) in pairs {
                    let key = k.to_string_lossy();
                    if key == "name" && v.to_string_lossy() == "graph" {
                        is_graph = true;
                    } else if key == "ver" {
                        let s = v.to_string_lossy();
                        if !s.is_empty() {
                            ver_str = Some(s);
                        }
                    }
                }
                if is_graph {
                    has_graph_module = true;
                    falkor_module_ver = ver_str;
                    break;
                }
            }
        }
        let raw_version = [
            "falkor_version",
            "version",
            "redis_version",
            "server_version",
        ]
        .iter()
        .find_map(|key| self.server_info.get(*key))
        .map(RespValue::to_string_lossy)
        .filter(|v| !v.is_empty())
        .or(falkor_module_ver);
        let server_name = self
            .server_info
            .get("server")
            .map(RespValue::to_string_lossy)
            .filter(|s| !s.is_empty());
        let raw_lower = self.uri.raw.to_ascii_lowercase();
        let product = if has_graph_module
            || self.server_info.contains_key("falkor_version")
            || raw_lower.starts_with("falkordb://")
            || raw_lower.starts_with("falkordbs://")
        {
            Some("FalkorDB".to_string())
        } else {
            server_name.map(|s| match s.as_str() {
                "redis" => "Redis".to_string(),
                "valkey" => "Valkey".to_string(),
                _ => s,
            })
        };
        ServerInfo {
            product,
            version: raw_version,
            protocol_version,
            agent: None,
        }
    }

    fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    fn is_locally_alive(&self) -> bool {
        self.is_valid
            && self.buffer.is_empty()
            && crate::tls::is_stream_locally_alive(&self.stream, self.socket_probe.as_ref())
    }

    fn is_in_transaction(&self) -> bool {
        self.in_transaction
    }

    async fn close(&mut self) -> Result<()> {
        let _ = write_command(&mut self.stream, &["QUIT"]).await;
        self.is_valid = false;
        Ok(())
    }

    async fn begin_transaction(&mut self) -> Result<()> {
        Err(falkordb_transaction_error())
    }

    async fn begin_transaction_with_options(
        &mut self,
        options: &ExecuteOptions,
    ) -> Result<Vec<DriverWarning>> {
        options.validate()?;
        if options
            .cancel
            .as_ref()
            .is_some_and(CancelHandle::is_cancelled)
        {
            return Err(NetError::Cancelled(
                "Transaction begin cancelled before execution".to_string(),
            ));
        }
        Err(falkordb_transaction_error())
    }

    async fn commit_transaction(&mut self) -> Result<()> {
        Err(falkordb_transaction_error())
    }

    async fn rollback_transaction(&mut self) -> Result<()> {
        Err(falkordb_transaction_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn server_info_detects_falkordb_from_modules() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _server = listener.accept().await.unwrap().0;

        let std_client = client.into_std().unwrap();
        let probe = std_client.try_clone().unwrap();
        let stream = tokio::net::TcpStream::from_std(std_client).unwrap();
        let mut server_info = HashMap::new();
        server_info.insert(
            "server".to_string(),
            RespValue::BulkString(Some(b"redis".to_vec())),
        );
        server_info.insert(
            "version".to_string(),
            RespValue::BulkString(Some(b"8.10.2".to_vec())),
        );
        server_info.insert(
            "modules".to_string(),
            RespValue::Array(Some(vec![RespValue::Map(vec![
                (
                    RespValue::BulkString(Some(b"name".to_vec())),
                    RespValue::BulkString(Some(b"graph".to_vec())),
                ),
                (
                    RespValue::BulkString(Some(b"ver".to_vec())),
                    RespValue::Integer(60004),
                ),
            ])])),
        );
        let conn = RedisConnection {
            stream: NetStream::Plain(stream),
            socket_probe: Some(probe),
            buffer: BytesMut::new(),
            uri: ParsedUri::parse(&format!("redis://127.0.0.1:{}", addr.port())).unwrap(),
            is_valid: true,
            is_resp3: true,
            in_transaction: false,
            default_graph: "voyager_graph".to_string(),
            server_info,
            query_timeout: None,
            graph_schemas: HashMap::new(),
        };
        let info = AsyncConnection::server_info(&conn);
        assert_eq!(info.product.as_deref(), Some("FalkorDB"));
        assert_eq!(info.version.as_deref(), Some("8.10.2"));
        assert_eq!(info.protocol_version.as_deref(), Some("RESP3"));
    }

    #[tokio::test]
    async fn mid_flight_cancel_closes_socket_instead_of_poisoning() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut server = listener.accept().await.unwrap().0;

        // Keep the server side open without replying so the read stalls until cancelled.
        let server_task = tokio::spawn(async move {
            let mut drain = [0u8; 256];
            while let Ok(n) = server.read(&mut drain).await {
                if n == 0 {
                    break;
                }
            }
        });

        let std_client = client.into_std().unwrap();
        let probe = std_client.try_clone().unwrap();
        let stream = tokio::net::TcpStream::from_std(std_client).unwrap();
        let mut conn = RedisConnection {
            stream: NetStream::Plain(stream),
            socket_probe: Some(probe),
            buffer: BytesMut::new(),
            uri: ParsedUri::parse(&format!("falkordb://127.0.0.1:{}/zz_cancel", addr.port()))
                .unwrap(),
            is_valid: true,
            is_resp3: true,
            in_transaction: false,
            default_graph: "zz_cancel".to_string(),
            server_info: HashMap::new(),
            query_timeout: None,
            graph_schemas: HashMap::new(),
        };

        let cancel = CancelHandle::new();
        let cancel_trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            cancel_trigger.cancel();
        });

        let opts = ExecuteOptions {
            cancel: Some(cancel),
            ..Default::default()
        };
        let err = conn
            .execute_with_options(
                "RETURN 1 AS n",
                &HashMap::new(),
                crate::engine::ResultMode::Rows,
                &opts,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, NetError::Cancelled(_)));
        assert!(!conn.is_valid());
        assert!(!conn.is_locally_alive());

        drop(conn);
        let _ = server_task.await;
    }
}
