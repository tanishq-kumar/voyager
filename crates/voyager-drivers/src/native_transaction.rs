//! Native transaction handle that leases one pooled connection for its whole lifetime.

use std::collections::HashMap;

use crate::cancel::CancelHandle;
use crate::engine::{
    AsyncConnection, DriverWarning, ExecuteOptions, QueryResult, QuerySummary, ResultMode,
};
use crate::error::{NetError, Result};
use crate::params::ParamValue;
use crate::pool::PooledConnection;
use crate::stream::{ResultChunk, StreamCursor, StreamOptions, TransactionStream};

/// Lifecycle state of a native transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NativeTransactionState {
    /// The transaction accepts statements.
    Active,
    /// A statement failed; only rollback (or drop) is allowed.
    Failed,
    /// The transaction committed successfully.
    Committed,
    /// The transaction rolled back successfully.
    RolledBack,
}

impl NativeTransactionState {
    /// Returns the Python-facing lifecycle string.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "ACTIVE",
            Self::Failed => "FAILED",
            Self::Committed => "COMMITTED",
            Self::RolledBack => "ROLLED_BACK",
        }
    }
}

/// Explicit database transaction holding a single pooled connection.
///
/// The connection is leased when the transaction begins and is only returned to
/// the pool when the transaction is committed, rolled back, or dropped. This
/// guarantees that every statement issued inside the transaction runs on the
/// same physical connection, so reads observe the transaction's own writes.
///
/// A failed statement marks the transaction [`NativeTransactionState::Failed`].
/// From then on `execute` and `commit` fail closed with a clear "transaction is
/// aborted" error; only `rollback` (a no-op when the driver already aborted the
/// transaction) is allowed.
pub struct NativeTransaction<C: AsyncConnection + 'static> {
    conn: Option<PooledConnection<C>>,
    state: NativeTransactionState,
    supports_savepoints: bool,
    has_open_stream: bool,
    summary: QuerySummary,
    last_bookmark: Option<String>,
    warnings: Vec<DriverWarning>,
}

impl<C: AsyncConnection + 'static> NativeTransaction<C> {
    /// Begins an explicit transaction on an already leased pooled connection.
    pub async fn begin(mut conn: PooledConnection<C>) -> Result<Self> {
        let supports_savepoints = conn.supports_savepoints();
        conn.begin_transaction().await?;
        Ok(Self {
            conn: Some(conn),
            state: NativeTransactionState::Active,
            supports_savepoints,
            has_open_stream: false,
            summary: QuerySummary::empty(),
            last_bookmark: None,
            warnings: Vec::new(),
        })
    }

    /// Begins an explicit transaction honoring caller [`ExecuteOptions`].
    pub async fn begin_with_options(
        mut conn: PooledConnection<C>,
        options: &ExecuteOptions,
    ) -> Result<Self> {
        let supports_savepoints = conn.supports_savepoints();
        let warnings = conn.begin_transaction_with_options(options).await?;
        Ok(Self {
            conn: Some(conn),
            state: NativeTransactionState::Active,
            supports_savepoints,
            has_open_stream: false,
            summary: QuerySummary::empty(),
            last_bookmark: None,
            warnings,
        })
    }

    /// Returns any non-fatal warnings produced when beginning the transaction.
    pub fn warnings(&self) -> &[DriverWarning] {
        &self.warnings
    }

    /// Takes and clears any non-fatal warnings produced when beginning the transaction.
    pub fn take_warnings(&mut self) -> Vec<DriverWarning> {
        std::mem::take(&mut self.warnings)
    }

    /// Returns the most recent causal bookmark observed on this transaction (including after commit).
    pub fn last_bookmark(&self) -> Option<&str> {
        self.last_bookmark
            .as_deref()
            .or_else(|| self.conn.as_ref().and_then(|c| c.last_bookmark()))
    }

    /// Returns the current lifecycle state.
    pub fn state(&self) -> NativeTransactionState {
        self.state
    }

    /// Returns `true` while the transaction accepts statements.
    pub fn is_active(&self) -> bool {
        self.state == NativeTransactionState::Active
    }

    /// Ensures a PostgreSQL connection supports SQL/PGQ.
    ///
    /// A capability already probed on this physical connection is reused. Otherwise the
    /// probe runs under a savepoint so a probe failure cannot abort the caller's
    /// transaction, and probe errors are never cached as "unsupported".
    #[cfg(feature = "postgres")]
    #[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
    pub async fn ensure_pgq_support(&mut self) -> Result<()> {
        if self.active_conn()?.cached_pgq_support() == Some(true) {
            return Ok(());
        }
        let supports_savepoints = self.supports_savepoints;
        let conn = self.active_conn()?;
        if !supports_savepoints {
            match conn.pgq_support().await? {
                Some(crate::introspect::PgqSupport::Unsupported { server_version, .. }) => {
                    return Err(NetError::PostgresPgqUnavailable {
                        message: crate::introspect::pgq_unavailable_guidance(
                            server_version.as_deref(),
                        ),
                        server_version,
                    });
                }
                _ => return Ok(()),
            }
        }

        const SAVEPOINT: &str = "voyager_pgq_probe";
        conn.create_savepoint(SAVEPOINT).await?;
        match conn.pgq_support().await {
            Ok(Some(crate::introspect::PgqSupport::Unsupported { server_version, .. })) => {
                // The probe may have swallowed a catalog error, leaving the subtransaction
                // aborted; roll back to the savepoint before releasing it.
                let _ = conn.rollback_to_savepoint(SAVEPOINT).await;
                let _ = conn.release_savepoint(SAVEPOINT).await;
                Err(NetError::PostgresPgqUnavailable {
                    message: crate::introspect::pgq_unavailable_guidance(server_version.as_deref()),
                    server_version,
                })
            }
            Ok(_) => {
                conn.release_savepoint(SAVEPOINT).await?;
                Ok(())
            }
            Err(error) => {
                let _ = conn.rollback_to_savepoint(SAVEPOINT).await;
                let _ = conn.release_savepoint(SAVEPOINT).await;
                Err(error)
            }
        }
    }

    /// Returns `true` when this transaction supports real savepoints.
    pub fn supports_savepoints(&self) -> bool {
        self.supports_savepoints
    }

    /// Returns `true` while a streaming cursor is active on this transaction.
    pub fn has_open_stream(&self) -> bool {
        self.has_open_stream
    }

    /// Returns the accumulated mutation summary for the transaction.
    pub fn summary(&self) -> &QuerySummary {
        &self.summary
    }

    fn active_conn(&mut self) -> Result<&mut PooledConnection<C>> {
        match self.state {
            NativeTransactionState::Active => {}
            NativeTransactionState::Failed => {
                return Err(NetError::TransactionError(
                    "transaction is aborted; roll back before executing more statements"
                        .to_string(),
                ));
            }
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => {
                return Err(NetError::TransactionError(
                    "Transaction is already completed".to_string(),
                ));
            }
        }
        if self.has_open_stream {
            return Err(NetError::TransactionError(
                "An active stream is open on this transaction; close or exhaust it first"
                    .to_string(),
            ));
        }
        self.conn.as_mut().ok_or_else(|| {
            NetError::TransactionError("Transaction has no leased connection".to_string())
        })
    }

    fn accumulate(&mut self, summary: &QuerySummary) {
        self.summary.nodes_created += summary.nodes_created;
        self.summary.nodes_deleted += summary.nodes_deleted;
        self.summary.relationships_created += summary.relationships_created;
        self.summary.relationships_deleted += summary.relationships_deleted;
        self.summary.properties_set += summary.properties_set;
        self.summary.labels_added += summary.labels_added;
        self.summary.labels_removed += summary.labels_removed;
        self.summary.indexes_added += summary.indexes_added;
        self.summary.constraints_added += summary.constraints_added;
        self.summary.execution_time_ms += summary.execution_time_ms;
        self.summary
            .notifications
            .extend(summary.notifications.iter().cloned());
    }

    /// Executes a parameterized statement inside the transaction.
    pub async fn execute(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        let conn = self.active_conn()?;
        match conn.execute(query, params).await {
            Ok(res) => {
                self.accumulate(&res.summary);
                Ok(res)
            }
            Err(err) => {
                // Any statement error aborts the transaction on every backend:
                // Bolt RESET aborts the explicit transaction and PostgreSQL
                // enters FailedTransaction. Never allow a later autocommit.
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
    ) -> Result<QueryResult> {
        let conn = self.active_conn()?;
        match conn.execute_with_mode(query, params, mode).await {
            Ok(res) => {
                self.accumulate(&res.summary);
                Ok(res)
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    async fn execute_with_mode_and_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        mode: ResultMode,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        let conn = self.active_conn()?;
        match conn
            .execute_with_options(query, params, mode, options)
            .await
        {
            Ok(res) => {
                if let Some(ref bm) = res.last_bookmark {
                    self.last_bookmark = Some(bm.clone());
                }
                self.accumulate(&res.summary);
                Ok(res)
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    /// Executes a parameterized statement inside the transaction honoring [`ExecuteOptions`].
    pub async fn execute_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute(query, params).await;
        }
        self.execute_with_mode_and_options(query, params, ResultMode::Arrow, options)
            .await
    }

    /// Executes a parameterized statement inside the transaction, retaining decoded
    /// [`ResultValue`](crate::ResultValue) rows without building an Apache Arrow `RecordBatch`.
    pub async fn execute_rows(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        self.execute_with_mode(query, params, ResultMode::Rows)
            .await
    }

    /// Executes a parameterized statement in [`ResultMode::Rows`] honoring [`ExecuteOptions`].
    pub async fn execute_rows_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute_rows(query, params).await;
        }
        self.execute_with_mode_and_options(query, params, ResultMode::Rows, options)
            .await
    }

    /// Executes a parameterized statement inside the transaction, building an Apache Arrow
    /// `RecordBatch` directly without retaining `result_rows` or `bolt_rows`.
    pub async fn execute_arrow(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        self.execute_with_mode(query, params, ResultMode::Arrow)
            .await
    }

    /// Executes a parameterized statement in [`ResultMode::Arrow`] honoring [`ExecuteOptions`].
    pub async fn execute_arrow_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &ExecuteOptions,
    ) -> Result<QueryResult> {
        if options.is_empty() {
            return self.execute_arrow(query, params).await;
        }
        self.execute_with_mode_and_options(query, params, ResultMode::Arrow, options)
            .await
    }

    /// Opens a pull-based result stream borrowing this transaction.
    ///
    /// Rejects concurrent statements, `commit()`, or another stream while open.
    pub async fn stream(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: StreamOptions,
    ) -> Result<TransactionStream<'_, C>> {
        self.stream_with_options(query, params, options, &ExecuteOptions::default())
            .await
    }

    /// Opens a pull-based result stream borrowing this transaction and honoring [`ExecuteOptions`].
    pub async fn stream_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        stream_options: StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<TransactionStream<'_, C>> {
        let cancel_handle = exec_options.cancel.clone().unwrap_or_default();
        let mut open_opts = exec_options.clone();
        open_opts.cancel = Some(cancel_handle.clone());
        let (cursor, warnings) = self
            .open_stream_cursor_with_options(query, params, &stream_options, &open_opts)
            .await?;
        Ok(TransactionStream::new_with_options(
            self,
            cursor,
            cancel_handle,
            warnings,
        ))
    }

    /// Low-level helper opening a [`StreamCursor`] inside this transaction while enforcing
    /// [`Self::has_open_stream`]. Intended for wrapper types such as PyO3 bindings.
    pub async fn open_stream_cursor(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        options: &StreamOptions,
    ) -> Result<StreamCursor> {
        let (cursor, _) = self
            .open_stream_cursor_with_options(query, params, options, &ExecuteOptions::default())
            .await?;
        Ok(cursor)
    }

    /// Low-level helper opening a [`StreamCursor`] inside this transaction with [`ExecuteOptions`].
    pub async fn open_stream_cursor_with_options(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        stream_options: &StreamOptions,
        exec_options: &ExecuteOptions,
    ) -> Result<(StreamCursor, Vec<DriverWarning>)> {
        let _ = stream_options.validate_fetch_size()?;
        let conn = self.active_conn()?;
        match conn
            .open_stream_with_options(query, params, stream_options, exec_options)
            .await
        {
            Ok((cursor, warnings)) => {
                self.has_open_stream = true;
                Ok((cursor, warnings))
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    /// Low-level helper pulling the next chunk from an open transaction [`StreamCursor`].
    pub async fn next_stream_chunk(
        &mut self,
        cursor: &mut StreamCursor,
    ) -> Result<Option<ResultChunk>> {
        self.next_stream_chunk_with_cancel(cursor, None).await
    }

    /// Low-level helper pulling the next chunk from an open transaction [`StreamCursor`] while
    /// observing an optional [`CancelHandle`].
    pub async fn next_stream_chunk_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<Option<ResultChunk>> {
        match self.state {
            NativeTransactionState::Active => {}
            NativeTransactionState::Failed => {
                return Err(NetError::TransactionError(
                    "transaction is aborted; roll back before executing more statements"
                        .to_string(),
                ));
            }
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => {
                return Err(NetError::TransactionError(
                    "Transaction is already completed".to_string(),
                ));
            }
        }
        let conn = self.conn.as_mut().ok_or_else(|| {
            NetError::TransactionError("Transaction has no leased connection".to_string())
        })?;
        match conn.next_stream_chunk_with_cancel(cursor, cancel).await {
            Ok(Some(chunk)) => Ok(Some(chunk)),
            Ok(None) => {
                if self.has_open_stream {
                    self.accumulate(cursor.summary());
                    self.has_open_stream = false;
                }
                Ok(None)
            }
            Err(err) => {
                if !cursor.is_wire_clean() {
                    conn.mark_broken();
                }
                self.state = NativeTransactionState::Failed;
                self.has_open_stream = false;
                Err(err)
            }
        }
    }

    /// Low-level helper closing an open transaction [`StreamCursor`].
    pub async fn close_stream_cursor(&mut self, cursor: &mut StreamCursor) -> Result<()> {
        self.close_stream_cursor_with_cancel(cursor, None).await
    }

    /// Low-level helper closing an open transaction [`StreamCursor`] while honoring an optional [`CancelHandle`].
    pub async fn close_stream_cursor_with_cancel(
        &mut self,
        cursor: &mut StreamCursor,
        cancel: Option<&CancelHandle>,
    ) -> Result<()> {
        if !self.has_open_stream {
            return Ok(());
        }
        let Some(conn) = self.conn.as_mut() else {
            self.has_open_stream = false;
            return Ok(());
        };
        if !cursor.is_wire_clean() {
            let close_timeout = conn.stream_close_timeout();
            let res =
                tokio::time::timeout(close_timeout, conn.close_stream_with_cancel(cursor, cancel))
                    .await;
            match res {
                Ok(Ok(())) => {
                    self.accumulate(cursor.summary());
                    self.has_open_stream = false;
                    Ok(())
                }
                Ok(Err(err)) => {
                    if !cursor.is_wire_clean() {
                        conn.mark_broken();
                    }
                    self.state = NativeTransactionState::Failed;
                    self.has_open_stream = false;
                    Err(err)
                }
                Err(_) => {
                    conn.mark_broken();
                    self.state = NativeTransactionState::Failed;
                    self.has_open_stream = false;
                    Err(NetError::Timeout(format!(
                        "Closing stream timed out after {:?}",
                        close_timeout
                    )))
                }
            }
        } else {
            let res = conn.close_stream_with_cancel(cursor, cancel).await;
            self.accumulate(cursor.summary());
            self.has_open_stream = false;
            res
        }
    }

    /// Synchronously aborts an unclosed server-streaming cursor when its wrapper drops without `close()`.
    pub fn abort_stream_on_drop(&mut self) {
        if let Some(conn) = self.conn.as_mut() {
            conn.mark_broken();
        }
        self.state = NativeTransactionState::Failed;
        self.has_open_stream = false;
    }

    /// Clears `has_open_stream` and accumulates summary when a clean/buffered cursor drops without `close()`.
    pub fn clear_clean_stream(&mut self, cursor: &StreamCursor) {
        if self.has_open_stream {
            self.accumulate(cursor.summary());
            self.has_open_stream = false;
        }
    }

    /// Commits the transaction and returns its accumulated mutation summary.
    pub async fn commit(&mut self) -> Result<QuerySummary> {
        match self.state {
            NativeTransactionState::Failed => {
                return Err(NetError::TransactionError(
                    "transaction is aborted; roll back instead of committing".to_string(),
                ));
            }
            NativeTransactionState::Active => {}
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => {
                return Err(NetError::TransactionError(
                    "Transaction is already completed".to_string(),
                ));
            }
        }
        if self.has_open_stream {
            return Err(NetError::TransactionError(
                "An active stream is open on this transaction; close or exhaust it first"
                    .to_string(),
            ));
        }
        let mut conn = self.conn.take().ok_or_else(|| {
            NetError::TransactionError("Transaction has no leased connection".to_string())
        })?;
        match conn.commit_transaction().await {
            Ok(()) => {
                self.last_bookmark = conn.last_bookmark().map(str::to_string);
                self.state = NativeTransactionState::Committed;
                drop(conn);
                Ok(self.summary.clone())
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                self.conn = Some(conn);
                Err(err)
            }
        }
    }

    /// Rolls the transaction back and releases its pooled connection.
    pub async fn rollback(&mut self) -> Result<()> {
        match self.state {
            NativeTransactionState::Active | NativeTransactionState::Failed => {}
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => {
                return Err(NetError::TransactionError(
                    "Transaction is already completed".to_string(),
                ));
            }
        }
        let mut conn = self.conn.take().ok_or_else(|| {
            NetError::TransactionError("Transaction has no leased connection".to_string())
        })?;
        if self.has_open_stream {
            self.has_open_stream = false;
            conn.mark_broken();
            drop(conn);
            self.state = NativeTransactionState::RolledBack;
            return Ok(());
        }
        if conn.is_broken() || (!conn.is_valid() && !conn.can_rollback()) {
            conn.mark_broken();
            drop(conn);
            self.state = NativeTransactionState::RolledBack;
            return Ok(());
        }
        // A failed Bolt transaction was already aborted by RESET, so there is
        // no server-side transaction left to roll back. PostgreSQL keeps the
        // failed transaction open and does accept ROLLBACK.
        let result = if conn.can_rollback() {
            conn.rollback_transaction().await
        } else {
            Ok(())
        };
        match result {
            Ok(()) => {
                self.state = NativeTransactionState::RolledBack;
                drop(conn);
                Ok(())
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                self.conn = Some(conn);
                Err(err)
            }
        }
    }

    /// Creates a named savepoint inside the transaction.
    pub async fn savepoint(&mut self, name: &str) -> Result<()> {
        if !self.supports_savepoints {
            return Err(NetError::TransactionError(format!(
                "Savepoints are not supported by this backend; cannot create savepoint '{name}'"
            )));
        }
        let conn = self.active_conn()?;
        match conn.create_savepoint(name).await {
            Ok(()) => Ok(()),
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    /// Rolls the transaction back to a named savepoint.
    pub async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        if !self.supports_savepoints {
            return Err(NetError::TransactionError(format!(
                "Savepoints are not supported by this backend; cannot roll back to '{name}'"
            )));
        }
        match self.state {
            NativeTransactionState::Active | NativeTransactionState::Failed => {}
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => {
                return Err(NetError::TransactionError(
                    "Transaction is already completed".to_string(),
                ));
            }
        }
        if self.has_open_stream {
            return Err(NetError::TransactionError(
                "An active stream is open on this transaction; close or exhaust it first"
                    .to_string(),
            ));
        }
        let conn = self.conn.as_mut().ok_or_else(|| {
            NetError::TransactionError("Transaction has no leased connection".to_string())
        })?;
        match conn.rollback_to_savepoint(name).await {
            Ok(()) => {
                self.state = NativeTransactionState::Active;
                Ok(())
            }
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }

    /// Releases a named savepoint from the transaction.
    pub async fn release_savepoint(&mut self, name: &str) -> Result<()> {
        if !self.supports_savepoints {
            return Err(NetError::TransactionError(format!(
                "Savepoints are not supported by this backend; cannot release '{name}'"
            )));
        }
        let conn = self.active_conn()?;
        match conn.release_savepoint(name).await {
            Ok(()) => Ok(()),
            Err(err) => {
                self.state = NativeTransactionState::Failed;
                Err(err)
            }
        }
    }
}

impl<C: AsyncConnection + 'static> Drop for NativeTransaction<C> {
    fn drop(&mut self) {
        // Dropping an open transaction must deterministically end the server
        // transaction. We cannot await here, so mark the pooled connection
        // broken: the pool discards the physical socket instead of RESET/reuse,
        // which makes the server abort the transaction when the socket closes.
        let should_discard = self.conn.as_ref().is_some_and(|conn| match self.state {
            NativeTransactionState::Active => true,
            NativeTransactionState::Failed => conn.can_rollback(),
            NativeTransactionState::Committed | NativeTransactionState::RolledBack => false,
        });
        if should_discard && let Some(conn) = self.conn.as_mut() {
            conn.mark_broken();
        }
    }
}

#[cfg(all(test, feature = "testkit"))]
mod tests {
    use super::*;
    use crate::config::PoolConfig;
    use crate::mock::MockConnectionFactory;
    use crate::pool::ConnectionPool;
    use std::sync::Arc;
    use std::time::Duration;

    type MockConnectionType = crate::mock::MockConnection;

    fn pool_config() -> PoolConfig {
        PoolConfig {
            max_size: 1,
            acquire_timeout: Duration::from_secs(1),
            ..PoolConfig::default()
        }
    }

    async fn pool() -> (
        ConnectionPool<MockConnectionType>,
        Arc<MockConnectionFactory>,
    ) {
        let factory = Arc::new(MockConnectionFactory::new());
        let pool = ConnectionPool::new(pool_config(), factory.clone());
        (pool, factory)
    }

    #[tokio::test]
    async fn native_transaction_holds_one_connection_commit_and_rollback() {
        let (pool, factory) = pool().await;
        let conn = pool.acquire().await.expect("acquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin");
        assert!(tx.is_active());
        assert_eq!(tx.state().as_str(), "ACTIVE");
        assert_eq!(pool.active_count(), 1);
        assert_eq!(pool.idle_count(), 0);

        tx.execute("CREATE (n)", &HashMap::new())
            .await
            .expect("execute inside tx");
        assert_eq!(pool.active_count(), 1);
        assert!(
            factory.row_count() == 0,
            "uncommitted write must not be visible"
        );
        assert!(tx.commit().await.is_ok());
        assert!(!tx.is_active());
        assert_eq!(tx.state().as_str(), "COMMITTED");
        assert_eq!(pool.active_count(), 0);
        assert_eq!(factory.row_count(), 1);

        let conn = pool.acquire().await.expect("reacquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin again");
        tx.execute("CREATE (n)", &HashMap::new())
            .await
            .expect("execute inside tx");
        tx.rollback().await.expect("rollback");
        assert!(!tx.is_active());
        assert_eq!(tx.state().as_str(), "ROLLED_BACK");
        assert_eq!(pool.active_count(), 0);
        assert_eq!(factory.row_count(), 1);
    }

    #[tokio::test]
    async fn native_transaction_fails_closed_after_statement_error() {
        let (pool, factory) = pool().await;
        let conn = pool.acquire().await.expect("acquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin");
        tx.execute("CREATE (n)", &HashMap::new())
            .await
            .expect("execute inside tx");

        tx.conn.as_mut().expect("leased connection").fail_execute = true;
        let err = tx
            .execute("CREATE (n)", &HashMap::new())
            .await
            .expect_err("failing statement must return an error");
        assert!(err.to_string().contains("Simulated execution failure"));
        assert_eq!(tx.state().as_str(), "FAILED");
        assert!(!tx.is_active());

        let err = tx
            .execute("CREATE (n)", &HashMap::new())
            .await
            .expect_err("writes after failure must be rejected");
        assert!(err.to_string().contains("aborted"));

        let err = tx
            .commit()
            .await
            .expect_err("commit after failure must fail");
        assert!(err.to_string().contains("aborted"));
        assert_eq!(tx.state().as_str(), "FAILED");

        tx.rollback().await.expect("rollback after failure");
        assert_eq!(tx.state().as_str(), "ROLLED_BACK");
        assert_eq!(factory.row_count(), 0);
    }

    #[tokio::test]
    async fn native_transaction_drop_discards_open_server_transaction() {
        let (pool, factory) = pool().await;
        let conn = pool.acquire().await.expect("acquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin");
        tx.execute("CREATE (n)", &HashMap::new())
            .await
            .expect("execute inside tx");
        assert!(!tx.conn.as_ref().expect("leased connection").is_broken());

        drop(tx);
        assert_eq!(pool.active_count(), 0);
        assert_eq!(factory.row_count(), 0, "dropped write must be rolled back");

        let conn = pool.acquire().await.expect("reacquire after drop");
        assert!(!conn.is_in_transaction());
        assert_eq!(conn.row_count(), 0);
    }

    #[tokio::test]
    async fn native_transaction_savepoints_follow_backend_support() {
        let (pool, _) = pool().await;
        let conn = pool.acquire().await.expect("acquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin");
        assert!(tx.supports_savepoints());

        tx.savepoint("sp_1").await.expect("create savepoint");
        tx.rollback_to_savepoint("sp_1")
            .await
            .expect("rollback to savepoint");
        tx.release_savepoint("sp_1")
            .await
            .expect("release savepoint");
        tx.commit().await.expect("commit");
    }

    #[tokio::test]
    async fn native_transaction_rollback_to_savepoint_recovers_from_failed_state() {
        let (pool, _) = pool().await;
        let conn = pool.acquire().await.expect("acquire connection");
        let mut tx = NativeTransaction::begin(conn).await.expect("begin");
        tx.savepoint("sp_recover").await.expect("create savepoint");

        tx.conn.as_mut().expect("leased connection").fail_execute = true;
        let err = tx
            .execute("CREATE (n)", &HashMap::new())
            .await
            .expect_err("expected failure");
        assert!(err.to_string().contains("Simulated execution failure"));
        assert_eq!(tx.state(), NativeTransactionState::Failed);

        tx.conn.as_mut().expect("leased connection").fail_execute = false;
        tx.rollback_to_savepoint("sp_recover")
            .await
            .expect("rollback to savepoint from Failed state must succeed");
        assert_eq!(tx.state(), NativeTransactionState::Active);

        tx.execute("CREATE (n)", &HashMap::new())
            .await
            .expect("execute after savepoint recovery");
        tx.commit().await.expect("commit after recovery");
    }
}

#[cfg(all(test, feature = "postgres"))]
mod pgq_tests {
    use super::*;
    use crate::config::PoolConfig;
    use crate::engine::QuerySummary;
    use crate::pool::ConnectionPool;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    #[derive(Default)]
    struct ProbeState {
        probe_calls: usize,
        cached: Option<bool>,
        unsupported: bool,
        fail: bool,
        abort_savepoint_on_unsupported: bool,
        savepoint_aborted: bool,
        events: Vec<String>,
    }

    #[derive(Clone)]
    struct ProbeConn {
        state: Arc<Mutex<ProbeState>>,
    }

    impl ProbeConn {
        fn record(&self, event: impl Into<String>) {
            self.state.lock().unwrap().events.push(event.into());
        }
    }

    #[async_trait::async_trait]
    impl AsyncConnection for ProbeConn {
        async fn execute(
            &mut self,
            _query: &str,
            _params: &HashMap<String, ParamValue>,
        ) -> Result<QueryResult> {
            Ok(QueryResult::empty(QuerySummary::default()))
        }

        async fn ping(&mut self) -> Result<()> {
            Ok(())
        }

        async fn reset(&mut self) -> Result<()> {
            Ok(())
        }

        fn is_valid(&self) -> bool {
            true
        }

        fn is_in_transaction(&self) -> bool {
            false
        }

        async fn close(&mut self) -> Result<()> {
            Ok(())
        }

        async fn begin_transaction(&mut self) -> Result<()> {
            self.record("begin");
            Ok(())
        }

        async fn commit_transaction(&mut self) -> Result<()> {
            self.record("commit");
            Ok(())
        }

        async fn rollback_transaction(&mut self) -> Result<()> {
            self.record("rollback");
            Ok(())
        }

        async fn create_savepoint(&mut self, name: &str) -> Result<()> {
            self.record(format!("create:{name}"));
            Ok(())
        }

        async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
            self.record(format!("rollback_to:{name}"));
            self.state.lock().unwrap().savepoint_aborted = false;
            Ok(())
        }

        async fn release_savepoint(&mut self, name: &str) -> Result<()> {
            self.record(format!("release:{name}"));
            if self.state.lock().unwrap().savepoint_aborted {
                return Err(NetError::ProtocolError(
                    "current transaction is aborted, commands ignored until end of transaction block"
                        .to_string(),
                ));
            }
            Ok(())
        }

        fn supports_savepoints(&self) -> bool {
            true
        }

        async fn pgq_support(&mut self) -> Result<Option<crate::introspect::PgqSupport>> {
            let (fail, unsupported) = {
                let mut state = self.state.lock().unwrap();
                state.probe_calls += 1;
                (state.fail, state.unsupported)
            };
            if fail {
                return Err(NetError::ProtocolError(
                    "simulated probe transport failure".to_string(),
                ));
            }
            let support = if unsupported {
                crate::introspect::PgqSupport::Unsupported {
                    server_version: Some("19.0".to_string()),
                    message: crate::introspect::no_pgq_support_message(Some("19.0")),
                }
            } else {
                crate::introspect::PgqSupport::Supported
            };
            let mut state = self.state.lock().unwrap();
            state.cached = Some(!unsupported);
            if unsupported && state.abort_savepoint_on_unsupported {
                state.savepoint_aborted = true;
            }
            Ok(Some(support))
        }

        fn cached_pgq_support(&self) -> Option<bool> {
            self.state.lock().unwrap().cached
        }
    }

    fn pool(state: Arc<Mutex<ProbeState>>) -> ConnectionPool<ProbeConn> {
        ConnectionPool::from_fn(
            PoolConfig {
                max_size: 1,
                acquire_timeout: Duration::from_secs(1),
                ..PoolConfig::default()
            },
            move || {
                let state = state.clone();
                async move { Ok::<_, NetError>(ProbeConn { state }) }
            },
        )
    }

    #[tokio::test]
    async fn probe_error_rolls_back_the_savepoint_without_aborting_the_transaction() {
        let state = Arc::new(Mutex::new(ProbeState {
            fail: true,
            ..ProbeState::default()
        }));
        let pool = pool(state.clone());
        let mut tx = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");

        let error = tx.ensure_pgq_support().await.expect_err("probe error");
        assert!(matches!(error, NetError::ProtocolError(_)), "{error}");
        assert_eq!(tx.state(), NativeTransactionState::Active);
        let observed = state.lock().unwrap();
        assert_eq!(observed.probe_calls, 1);
        assert_eq!(observed.cached, None, "probe errors must not be cached");
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "create:voyager_pgq_probe")
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "rollback_to:voyager_pgq_probe")
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "release:voyager_pgq_probe")
        );
    }

    #[tokio::test]
    async fn unsupported_probe_releases_the_savepoint_and_reports_guidance() {
        let state = Arc::new(Mutex::new(ProbeState {
            unsupported: true,
            ..ProbeState::default()
        }));
        let pool = pool(state.clone());
        let mut tx = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");

        let error = tx
            .ensure_pgq_support()
            .await
            .expect_err("unsupported server");
        assert!(
            matches!(error, NetError::PostgresPgqUnavailable { .. }),
            "{error}"
        );
        assert_eq!(tx.state(), NativeTransactionState::Active);
        let observed = state.lock().unwrap();
        assert_eq!(observed.cached, Some(false));
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "rollback_to:voyager_pgq_probe")
        );
        assert!(
            observed
                .events
                .iter()
                .any(|event| event == "release:voyager_pgq_probe")
        );
    }

    #[tokio::test]
    async fn unsupported_probe_rolls_back_an_aborted_savepoint_before_release() {
        let state = Arc::new(Mutex::new(ProbeState {
            unsupported: true,
            abort_savepoint_on_unsupported: true,
            ..ProbeState::default()
        }));
        let pool = pool(state.clone());
        let mut tx = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");

        let error = tx
            .ensure_pgq_support()
            .await
            .expect_err("unsupported server");
        assert!(
            matches!(error, NetError::PostgresPgqUnavailable { .. }),
            "{error}"
        );
        assert_eq!(tx.state(), NativeTransactionState::Active);
        let observed = state.lock().unwrap();
        let rollback = observed
            .events
            .iter()
            .position(|event| event == "rollback_to:voyager_pgq_probe")
            .expect("rollback to the aborted savepoint");
        let release = observed
            .events
            .iter()
            .position(|event| event == "release:voyager_pgq_probe")
            .expect("release after rollback");
        assert!(rollback < release, "{:?}", observed.events);
        assert!(!observed.savepoint_aborted);
    }

    #[tokio::test]
    async fn cached_capability_skips_the_probe_and_savepoint() {
        let state = Arc::new(Mutex::new(ProbeState {
            cached: Some(true),
            ..ProbeState::default()
        }));
        let pool = pool(state.clone());
        let mut tx = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");

        tx.ensure_pgq_support().await.expect("cached support");
        let observed = state.lock().unwrap();
        assert_eq!(observed.probe_calls, 0);
        assert!(observed.events.iter().all(|event| event == "begin"));
    }

    #[tokio::test]
    async fn supported_probe_is_cached_on_the_physical_connection() {
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let pool = pool(state.clone());

        let mut first = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");
        first.ensure_pgq_support().await.expect("first probe");
        first.commit().await.expect("commit");
        assert_eq!(state.lock().unwrap().cached, Some(true));

        let mut second = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .expect("begin");
        second.ensure_pgq_support().await.expect("cached probe");
        assert_eq!(state.lock().unwrap().probe_calls, 1);
    }
}
