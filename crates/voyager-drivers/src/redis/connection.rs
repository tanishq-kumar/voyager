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
use crate::error::{DatabaseErrorDetails, NetError, Result};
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
    /// Route queries via `GRAPH.RO_QUERY` and reject `GRAPH.CONSTRAINT` mutations.
    read_only: bool,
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
            read_only: false,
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

        // 4. For a FalkorDB URI (`falkordb://`, `falkordbs://`, or a documented
        // namespace-prefixed form) whose HELLO reply carried no graph module entry,
        // read MODULE LIST once and cache it alongside the handshake map.
        // Other connections make no extra round trip.
        let has_graph_module = self
            .server_info
            .get("modules")
            .is_some_and(|modules| falkordb_module_info(modules).0);
        if self.uri.targets_falkordb() && !has_graph_module {
            write_command(&mut self.stream, &["MODULE", "LIST"]).await?;
            let resp = read_resp_value(&mut self.stream, &mut self.buffer).await?;
            if matches!(resp, RespValue::Array(_)) {
                self.server_info.insert("modules".to_string(), resp);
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

    /// Returns `true` when this connection enforces wire-level read-only (`GRAPH.RO_QUERY`).
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Enables or disables wire-level read-only (`GRAPH.RO_QUERY`) enforcement.
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    fn check_read_only_command(&self, args: &[&str]) -> Result<()> {
        if !self.read_only {
            return Ok(());
        }
        let command = args
            .first()
            .map(|command| command.to_ascii_uppercase())
            .unwrap_or_default();
        let allowed = matches!(
            command.as_str(),
            "GRAPH.RO_QUERY"
                | "GRAPH.EXPLAIN"
                | "PING"
                | "INFO"
                | "GRAPH.LIST"
                | "COMMAND"
                | "CLIENT"
        );
        if allowed {
            Ok(())
        } else {
            Err(NetError::ReadOnlyViolation(format!(
                "Redis command {command} is not allowed in read-only mode"
            )))
        }
    }

    /// Executes an arbitrary raw Redis / Valkey command and returns the raw [`RespValue`].
    pub async fn execute_raw(&mut self, args: &[&str]) -> Result<RespValue> {
        self.check_read_only_command(args)?;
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
        self.check_read_only_command(args)?;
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
        if self.read_only {
            return Err(NetError::ReadOnlyViolation(
                "GRAPH.QUERY is not allowed on a read-only FalkorDB connection".to_string(),
            ));
        }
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
        self.execute_compact_with_options("GRAPH.QUERY", graph, query, params, timeout, cancel)
            .await
    }

    async fn graph_ro_query_compact_with_options(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        timeout: Option<Duration>,
        cancel: Option<&CancelHandle>,
    ) -> Result<FalkorCompactResult> {
        self.execute_compact_with_options("GRAPH.RO_QUERY", graph, query, params, timeout, cancel)
            .await
    }

    async fn execute_compact_with_options(
        &mut self,
        command: &str,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        timeout: Option<Duration>,
        cancel: Option<&CancelHandle>,
    ) -> Result<FalkorCompactResult> {
        if command != "GRAPH.RO_QUERY" && self.read_only {
            return Err(NetError::ReadOnlyViolation(format!(
                "{command} is not allowed on a read-only FalkorDB connection"
            )));
        }
        let formatted = format_cypher_with_params(query, params)?;
        let resp = if let Some(ms) = timeout.and_then(ExecuteOptions::duration_to_ms_ceil) {
            let ms_str = ms.to_string();
            self.execute_raw_with_options(
                &[command, graph, &formatted, "--compact", "TIMEOUT", &ms_str],
                Self::client_grace_timeout(timeout),
                cancel,
            )
            .await?
        } else {
            self.execute_raw_with_options(&[command, graph, &formatted, "--compact"], None, cancel)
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

    /// Executes `GRAPH.EXPLAIN` or `GRAPH.PROFILE`, honoring a timeout and cooperative cancellation.
    ///
    /// `GRAPH.PROFILE` executes the statement, so it is refused on a read-only connection;
    /// `GRAPH.EXPLAIN` is read-only and is allowed. Errors are wrapped with the failing
    /// statement so callers get the same structured details as `exec`.
    pub async fn graph_explain_with_options(
        &mut self,
        graph: &str,
        query: &str,
        params: &HashMap<String, ParamValue>,
        analyze: bool,
        timeout: Option<Duration>,
        cancel: Option<&CancelHandle>,
    ) -> Result<RespValue> {
        if analyze && self.read_only {
            return Err(NetError::ReadOnlyViolation(
                "GRAPH.PROFILE is not allowed on a read-only FalkorDB connection".to_string(),
            ));
        }
        let formatted = format_cypher_with_params(query, params)?;
        let command = if analyze {
            "GRAPH.PROFILE"
        } else {
            "GRAPH.EXPLAIN"
        };
        let effective_timeout = timeout.or(self.query_timeout);
        self.execute_raw_with_options(&[command, graph, &formatted], effective_timeout, cancel)
            .await
            .map_err(|error| redis_query_error(error, query))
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

/// Parses the FalkorDB graph module `ver` integer (`major * 10000 + minor * 100 + patch`)
/// into a dotted version string (`60004` -> `"6.0.4"`, `41400` -> `"4.14.0"`).
fn parse_falkordb_module_version(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.len() < 5 || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let packed: u64 = trimmed.parse().ok()?;
    let major = packed / 10_000;
    let minor = (packed / 100) % 100;
    let patch = packed % 100;
    Some(format!("{major}.{minor}.{patch}"))
}

/// Extracts `(has_graph_module, raw_graph_module_ver)` from a RESP module list.
fn falkordb_module_info(modules: &RespValue) -> (bool, Option<String>) {
    let RespValue::Array(Some(modules)) = modules else {
        return (false, None);
    };
    for item in modules {
        let pairs: Vec<(&RespValue, &RespValue)> = match item {
            RespValue::Map(pairs) => pairs.iter().map(|(k, v)| (k, v)).collect(),
            RespValue::Array(Some(items)) => items
                .chunks(2)
                .filter_map(|chunk| (chunk.len() == 2).then_some((&chunk[0], &chunk[1])))
                .collect(),
            _ => Vec::new(),
        };
        let mut is_graph = false;
        let mut ver_str: Option<String> = None;
        for (key_value, value) in pairs {
            let key = key_value.to_string_lossy();
            if key == "name" && value.to_string_lossy() == "graph" {
                is_graph = true;
            } else if key == "ver" {
                let text = value.to_string_lossy();
                if !text.is_empty() {
                    ver_str = Some(text);
                }
            }
        }
        if is_graph {
            return (true, ver_str);
        }
    }
    (false, None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConstraintAction {
    Create,
    Drop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FalkorConstraintCommand<'a> {
    action: ConstraintAction,
    graph: &'a str,
    kind: String,
    entity_type: String,
    label: &'a str,
    properties: Vec<&'a str>,
}

fn parse_falkordb_constraint_command(query: &str) -> Result<Option<FalkorConstraintCommand<'_>>> {
    let tokens: Vec<&str> = query.split_whitespace().collect();
    let Some(first) = tokens.first() else {
        return Ok(None);
    };
    if !first.eq_ignore_ascii_case("GRAPH.CONSTRAINT") {
        return Ok(None);
    }
    let Some(action_tok) = tokens.get(1) else {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB GRAPH.CONSTRAINT command: {query}"
        )));
    };
    let action = if action_tok.eq_ignore_ascii_case("CREATE") {
        ConstraintAction::Create
    } else if action_tok.eq_ignore_ascii_case("DROP") {
        ConstraintAction::Drop
    } else {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB GRAPH.CONSTRAINT subcommand '{action_tok}': expected CREATE or DROP"
        )));
    };
    let (
        Some(&graph),
        Some(&kind_tok),
        Some(&entity_tok),
        Some(&label),
        Some(&props_kw),
        Some(&count_tok),
    ) = (
        tokens.get(2),
        tokens.get(3),
        tokens.get(4),
        tokens.get(5),
        tokens.get(6),
        tokens.get(7),
    )
    else {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB GRAPH.CONSTRAINT command syntax: {query}"
        )));
    };
    let kind = kind_tok.to_ascii_uppercase();
    if kind != "UNIQUE" && kind != "MANDATORY" {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB constraint kind '{kind_tok}': expected UNIQUE or MANDATORY"
        )));
    }
    let entity_type = entity_tok.to_ascii_uppercase();
    if entity_type != "NODE" && entity_type != "RELATIONSHIP" {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB constraint entity type '{entity_tok}': expected NODE or RELATIONSHIP"
        )));
    }
    if !props_kw.eq_ignore_ascii_case("PROPERTIES") {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB GRAPH.CONSTRAINT command (expected PROPERTIES): {query}"
        )));
    }
    let Ok(prop_count) = count_tok.parse::<usize>() else {
        return Err(NetError::SchemaError(format!(
            "Invalid FalkorDB constraint property count '{count_tok}': {query}"
        )));
    };
    let props = tokens.get(8..).unwrap_or_default();
    if prop_count == 0 || props.len() != prop_count {
        return Err(NetError::SchemaError(format!(
            "FalkorDB constraint expected {prop_count} properties, got {}: {query}",
            props.len()
        )));
    }
    Ok(Some(FalkorConstraintCommand {
        action,
        graph,
        kind,
        entity_type,
        label,
        properties: props.to_vec(),
    }))
}

fn constraint_entity_desc(entity_type: &str) -> &'static str {
    if entity_type == "RELATIONSHIP" {
        "relationship type"
    } else {
        "node label"
    }
}

fn extract_resp_error(resp: RespValue) -> std::result::Result<String, RespValue> {
    match resp {
        RespValue::Error(err) => Err(RespValue::Error(err)),
        RespValue::BlobError(bytes) => Err(RespValue::Error(
            String::from_utf8_lossy(&bytes).into_owned(),
        )),
        other => Ok(match other {
            RespValue::SimpleString(s) => s,
            RespValue::BulkString(Some(b)) => String::from_utf8_lossy(&b).into_owned(),
            _ => String::new(),
        }),
    }
}

fn compact_string(cell: &RespValue, schema: &FalkorGraphSchema) -> Option<String> {
    match crate::redis::graph::decode_compact_cell(cell, schema).ok()? {
        crate::bolt::BoltValue::String(s) => Some(s),
        _ => None,
    }
}

fn compact_property_list(cell: &RespValue, schema: &FalkorGraphSchema) -> Option<Vec<String>> {
    match crate::redis::graph::decode_compact_cell(cell, schema).ok()? {
        crate::bolt::BoltValue::List(items) => items
            .into_iter()
            .map(|v| match v {
                crate::bolt::BoltValue::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        crate::bolt::BoltValue::String(s) => Some(vec![s]),
        _ => None,
    }
}

fn find_constraint_status(
    res: &FalkorCompactResult,
    kind: &str,
    entity_type: &str,
    label: &str,
    properties: &[&str],
) -> Option<String> {
    let empty_schema = FalkorGraphSchema::default();
    let col_idx = |name: &str, default: usize| -> usize {
        res.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
            .unwrap_or(default)
    };
    let type_i = col_idx("type", 0);
    let label_i = col_idx("label", 1);
    let props_i = col_idx("properties", 2);
    let entity_i = col_idx("entitytype", 3);
    let status_i = col_idx("status", 4);

    for row in &res.rows {
        let Some(row_type) = row
            .get(type_i)
            .and_then(|c| compact_string(c, &empty_schema))
        else {
            continue;
        };
        let Some(row_label) = row
            .get(label_i)
            .and_then(|c| compact_string(c, &empty_schema))
        else {
            continue;
        };
        let Some(row_props) = row
            .get(props_i)
            .and_then(|c| compact_property_list(c, &empty_schema))
        else {
            continue;
        };
        let Some(row_entity) = row
            .get(entity_i)
            .and_then(|c| compact_string(c, &empty_schema))
        else {
            continue;
        };
        let Some(row_status) = row
            .get(status_i)
            .and_then(|c| compact_string(c, &empty_schema))
        else {
            continue;
        };
        if row_type.eq_ignore_ascii_case(kind)
            && row_entity.eq_ignore_ascii_case(entity_type)
            && row_label == label
            && row_props.len() == properties.len()
            && row_props.iter().zip(properties.iter()).all(|(a, b)| a == b)
        {
            return Some(row_status);
        }
    }
    None
}

fn empty_query_result_with_warnings(warnings: Vec<DriverWarning>) -> QueryResult {
    let mut empty = QueryResult::empty(QuerySummary::default());
    if !warnings.is_empty() {
        empty.warnings.extend(warnings);
    }
    empty
}

impl RedisConnection {
    async fn execute_falkordb_constraint(
        &mut self,
        cmd: FalkorConstraintCommand<'_>,
        options: &ExecuteOptions,
        warnings: Vec<DriverWarning>,
    ) -> Result<QueryResult> {
        let target_graph = options.database.as_deref().unwrap_or(cmd.graph);
        let effective_timeout = options
            .timeout
            .or(self.query_timeout)
            .unwrap_or(Duration::from_secs(30));
        let cancel = options.cancel.as_ref();
        let count_str = cmd.properties.len().to_string();
        let action_str = match cmd.action {
            ConstraintAction::Create => "CREATE",
            ConstraintAction::Drop => "DROP",
        };
        let mut args: Vec<&str> = Vec::with_capacity(8 + cmd.properties.len());
        args.push("GRAPH.CONSTRAINT");
        args.push(action_str);
        args.push(target_graph);
        args.push(&cmd.kind);
        args.push(&cmd.entity_type);
        args.push(cmd.label);
        args.push("PROPERTIES");
        args.push(&count_str);
        args.extend(cmd.properties.iter().copied());

        let props_joined = cmd.properties.join(", ");
        let entity_desc = constraint_entity_desc(&cmd.entity_type);
        let resp = self
            .execute_raw_with_options(&args, Some(effective_timeout), cancel)
            .await?;

        let mut already_existed = false;
        match extract_resp_error(resp) {
            Ok(_) => {}
            Err(RespValue::Error(err)) => {
                let lower = err.to_ascii_lowercase();
                match cmd.action {
                    ConstraintAction::Drop
                        if lower.contains("no such constraint")
                            || lower.contains("does not exist") =>
                    {
                        return Ok(empty_query_result_with_warnings(warnings));
                    }
                    ConstraintAction::Create if lower.contains("constraint already exists") => {
                        already_existed = true;
                    }
                    _ => {
                        return Err(NetError::SchemaError(format!(
                            "FalkorDB {} constraint {} failed on {} '{}' (properties: {}) in graph '{}': {}",
                            cmd.kind,
                            action_str,
                            entity_desc,
                            cmd.label,
                            props_joined,
                            target_graph,
                            err
                        )));
                    }
                }
            }
            Err(_) => unreachable!("extract_resp_error only wraps Error"),
        }

        if cmd.action == ConstraintAction::Drop {
            return Ok(empty_query_result_with_warnings(warnings));
        }

        let deadline = tokio::time::Instant::now() + effective_timeout;
        let poll_interval = Duration::from_millis(25);
        loop {
            if cancel.is_some_and(CancelHandle::is_cancelled) {
                return Err(NetError::Cancelled(
                    "FalkorDB constraint creation wait cancelled".to_string(),
                ));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let ro_timeout = if remaining.is_zero() {
                Duration::from_millis(1)
            } else {
                remaining
            };
            let res = self
                .graph_ro_query_compact_with_options(
                    target_graph,
                    "CALL db.constraints() YIELD type, label, properties, entitytype, status",
                    &HashMap::new(),
                    Some(ro_timeout),
                    cancel,
                )
                .await?;
            if let Some(status) = find_constraint_status(
                &res,
                &cmd.kind,
                &cmd.entity_type,
                cmd.label,
                &cmd.properties,
            ) {
                match status.to_ascii_uppercase().as_str() {
                    "OPERATIONAL" => {
                        return Ok(empty_query_result_with_warnings(warnings));
                    }
                    "FAILED" => {
                        return Err(NetError::SchemaError(format!(
                            "FalkorDB {} constraint on {} '{}' (properties: {}) failed on graph '{}' (status: FAILED; existing data may violate the constraint)",
                            cmd.kind, entity_desc, cmd.label, props_joined, target_graph
                        )));
                    }
                    _ => {}
                }
            } else if already_existed {
                return Ok(empty_query_result_with_warnings(warnings));
            }

            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(NetError::Timeout(format!(
                    "Timed out after {:?} waiting for FalkorDB {} constraint on {} '{}' (properties: {}) on graph '{}' to become OPERATIONAL",
                    effective_timeout, cmd.kind, entity_desc, cmd.label, props_joined, target_graph
                )));
            }

            let sleep_dur = poll_interval.min(deadline.saturating_duration_since(now));
            if !sleep_dur.is_zero() {
                tokio::select! {
                    biased;
                    _ = async {
                        match cancel {
                            Some(c) => c.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => {
                        return Err(NetError::Cancelled(
                            "FalkorDB constraint creation wait cancelled".to_string(),
                        ));
                    }
                    _ = tokio::time::sleep(sleep_dur) => {}
                }
            }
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
        let effective_ro = self.read_only || options.read_only == Some(true);
        if let Some(cmd) = parse_falkordb_constraint_command(query)? {
            if effective_ro {
                let action_str = match cmd.action {
                    ConstraintAction::Create => "CREATE",
                    ConstraintAction::Drop => "DROP",
                };
                return Err(NetError::ReadOnlyViolation(format!(
                    "FalkorDB GRAPH.CONSTRAINT {action_str} is not allowed in read-only mode"
                )));
            }
            return self
                .execute_falkordb_constraint(cmd, options, warnings)
                .await;
        }
        let graph = options
            .database
            .as_deref()
            .unwrap_or(&self.default_graph)
            .to_string();
        let effective_timeout = options.timeout.or(self.query_timeout);
        let cancel = options.cancel.as_ref();

        let compact_attempt = if effective_ro {
            self.graph_ro_query_compact_with_options(
                &graph,
                query,
                params,
                effective_timeout,
                cancel,
            )
            .await
        } else {
            self.graph_query_compact_with_options(&graph, query, params, effective_timeout, cancel)
                .await
        };
        match compact_attempt {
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
                Err(redis_query_error(e, query))
            }
        }
    }
}

fn redis_query_error(error: NetError, statement: &str) -> NetError {
    if let NetError::ExecutionError(message) = error {
        let position = crate::error::position_from_error_message(&message);
        let mut details = DatabaseErrorDetails::new(message).with_statement(statement);
        if let Some(position) = position {
            details = details.with_position(position);
        }
        return NetError::DatabaseError(Box::new(details));
    }
    error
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
        let (has_graph_module, falkor_module_ver) = self
            .server_info
            .get("modules")
            .map(falkordb_module_info)
            .unwrap_or((false, None));
        let module_version = falkor_module_ver
            .as_deref()
            .and_then(parse_falkordb_module_version);
        let raw_version = [
            "falkor_version",
            "version",
            "redis_version",
            "server_version",
        ]
        .iter()
        .find_map(|key| self.server_info.get(*key))
        .map(RespValue::to_string_lossy)
        .filter(|value| !value.is_empty())
        .or(falkor_module_ver);
        let server_name = self
            .server_info
            .get("server")
            .map(RespValue::to_string_lossy)
            .filter(|s| !s.is_empty());
        let product = if has_graph_module
            || self.server_info.contains_key("falkor_version")
            || self.uri.targets_falkordb()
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
            module_version,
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
            read_only: false,
        };
        let info = AsyncConnection::server_info(&conn);
        assert_eq!(info.product.as_deref(), Some("FalkorDB"));
        assert_eq!(info.version.as_deref(), Some("8.10.2"));
        assert_eq!(info.module_version.as_deref(), Some("6.0.4"));
        assert_eq!(info.protocol_version.as_deref(), Some("RESP3"));
    }

    #[test]
    fn falkordb_module_version_parses_packed_integer() {
        assert_eq!(
            parse_falkordb_module_version("60004").as_deref(),
            Some("6.0.4")
        );
        assert_eq!(
            parse_falkordb_module_version("41400").as_deref(),
            Some("4.14.0")
        );
        assert_eq!(
            parse_falkordb_module_version("42206").as_deref(),
            Some("4.22.6")
        );
        assert_eq!(
            parse_falkordb_module_version("40000").as_deref(),
            Some("4.0.0")
        );
        for garbage in ["", "garbage", "4.14.0", "1234", "-60004", "60004x", "null"] {
            assert_eq!(parse_falkordb_module_version(garbage), None, "{garbage}");
        }
    }

    #[tokio::test]
    async fn server_info_falkordb_unknown_module_version_never_uses_redis_version() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _server = listener.accept().await.unwrap().0;

        let std_client = client.into_std().unwrap();
        let probe = std_client.try_clone().unwrap();
        let stream = tokio::net::TcpStream::from_std(std_client).unwrap();
        let mut server_info = HashMap::new();
        server_info.insert(
            "version".to_string(),
            RespValue::BulkString(Some(b"8.10.2".to_vec())),
        );
        server_info.insert(
            "modules".to_string(),
            RespValue::Array(Some(vec![RespValue::Map(vec![(
                RespValue::BulkString(Some(b"name".to_vec())),
                RespValue::BulkString(Some(b"graph".to_vec())),
            )])])),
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
            read_only: false,
        };
        let info = AsyncConnection::server_info(&conn);
        assert_eq!(info.product.as_deref(), Some("FalkorDB"));
        assert_eq!(info.version.as_deref(), Some("8.10.2"));
        assert_eq!(info.module_version, None);
    }

    fn falkordb_module_list_reply() -> RespValue {
        RespValue::Array(Some(vec![RespValue::Map(vec![
            (
                RespValue::SimpleString("name".to_string()),
                RespValue::SimpleString("graph".to_string()),
            ),
            (
                RespValue::SimpleString("ver".to_string()),
                RespValue::Integer(60004),
            ),
        ])]))
    }

    async fn spawn_handshake_stub(
        module_reply: RespValue,
    ) -> (u16, Arc<std::sync::Mutex<Vec<String>>>) {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let commands = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&commands);
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut buffer = BytesMut::new();
            loop {
                let Ok(command) = read_resp_value(&mut stream, &mut buffer).await else {
                    break;
                };
                let args: Vec<String> = match &command {
                    RespValue::Array(Some(items)) => {
                        items.iter().map(RespValue::to_string_lossy).collect()
                    }
                    _ => Vec::new(),
                };
                recorded.lock().unwrap().push(args.join(" "));
                let head = args.first().map(String::as_str).unwrap_or_default();
                let reply = if head.eq_ignore_ascii_case("HELLO") {
                    RespValue::Map(vec![
                        (
                            RespValue::SimpleString("server".to_string()),
                            RespValue::SimpleString("redis".to_string()),
                        ),
                        (
                            RespValue::SimpleString("version".to_string()),
                            RespValue::SimpleString("8.10.2".to_string()),
                        ),
                        (
                            RespValue::SimpleString("proto".to_string()),
                            RespValue::Integer(3),
                        ),
                    ])
                } else if head.eq_ignore_ascii_case("MODULE") {
                    module_reply.clone()
                } else {
                    RespValue::SimpleString("OK".to_string())
                };
                let mut out = BytesMut::new();
                reply.encode(&mut out);
                if stream.write_all(&out).await.is_err() {
                    break;
                }
                if head.eq_ignore_ascii_case("QUIT") {
                    break;
                }
            }
        });
        (port, commands)
    }

    #[tokio::test]
    async fn falkordb_uri_forms_read_module_list_when_hello_has_no_modules() {
        let forms = [
            "falkordb://127.0.0.1:{port}/zz_g",
            "voyager:falkordb://127.0.0.1:{port}/zz_g",
            "voyager+native:falkordb://127.0.0.1:{port}/zz_g",
            "voyager+bridge:falkordb://127.0.0.1:{port}/zz_g",
            "vn:falkordb://127.0.0.1:{port}/zz_g",
            "voy:falkordb://127.0.0.1:{port}/zz_g",
            "voyager-drivers:falkordb://127.0.0.1:{port}/zz_g",
        ];
        for template in forms {
            let (port, commands) = spawn_handshake_stub(falkordb_module_list_reply()).await;
            let raw = template.replace("{port}", &port.to_string());
            let uri = ParsedUri::parse(&raw).unwrap_or_else(|e| panic!("{template}: {e}"));
            assert!(uri.targets_falkordb(), "{template}");
            let mut conn = RedisConnection::connect(&uri)
                .await
                .unwrap_or_else(|e| panic!("{template}: {e}"));
            let info = AsyncConnection::server_info(&conn);
            assert_eq!(info.product.as_deref(), Some("FalkorDB"), "{template}");
            assert_eq!(info.version.as_deref(), Some("8.10.2"), "{template}");
            assert_eq!(info.module_version.as_deref(), Some("6.0.4"), "{template}");
            let recorded = commands.lock().unwrap().clone();
            assert!(
                recorded
                    .iter()
                    .any(|command| command.eq_ignore_ascii_case("MODULE LIST")),
                "{template}: {recorded:?}"
            );
            conn.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn falkordb_module_list_error_leaves_module_version_unknown() {
        let (port, _) = spawn_handshake_stub(RespValue::Error(
            "NOPERM this user has no permissions to run the 'module_list' command".to_string(),
        ))
        .await;
        let uri = ParsedUri::parse(&format!("voyager:falkordb://127.0.0.1:{port}/zz_g")).unwrap();
        let conn = RedisConnection::connect(&uri).await.unwrap();
        let info = AsyncConnection::server_info(&conn);
        assert_eq!(info.product.as_deref(), Some("FalkorDB"));
        assert_eq!(info.version.as_deref(), Some("8.10.2"));
        assert_eq!(info.module_version, None);
    }

    #[tokio::test]
    async fn plain_redis_uri_makes_no_extra_module_list_round_trip() {
        let (port, commands) = spawn_handshake_stub(falkordb_module_list_reply()).await;
        let uri = ParsedUri::parse(&format!("redis://127.0.0.1:{port}/zz_g")).unwrap();
        assert!(!uri.targets_falkordb());
        let conn = RedisConnection::connect(&uri).await.unwrap();
        let info = AsyncConnection::server_info(&conn);
        assert_eq!(info.product.as_deref(), Some("Redis"));
        assert_eq!(info.version.as_deref(), Some("8.10.2"));
        assert_eq!(info.module_version, None);
        let recorded = commands.lock().unwrap().clone();
        assert!(
            !recorded
                .iter()
                .any(|command| command.eq_ignore_ascii_case("MODULE LIST")),
            "{recorded:?}"
        );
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
            read_only: false,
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

#[cfg(test)]
#[path = "ro_diff_tests.rs"]
mod ro_diff_tests;
