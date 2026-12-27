use super::{BackendDialect, ExecuteOptions, ensure_graph_lock_constraint};
use crate::engine::{AsyncConnection, QueryResult, ResultMode};
use crate::error::Result;
use crate::params::ParamValue;
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

mod legacy_5cd7a72 {
    use super::*;
    use voyager_ogm::migrations::MIGRATION_LOCK_LABEL;

    pub(super) async fn ensure_graph_lock_constraint(
        conn: &mut Box<dyn AsyncConnection>,
        backend: BackendDialect,
        exec_opts: &ExecuteOptions,
        graph_name: Option<&str>,
    ) -> Result<()> {
        match backend {
            BackendDialect::Neo4j => {
                let stmt = format!(
                    "CREATE CONSTRAINT __voyager_migration_lock_id IF NOT EXISTS \
                     FOR (l:{MIGRATION_LOCK_LABEL}) REQUIRE l.lock_id IS UNIQUE"
                );
                super::super::exec_query(conn, &stmt, &HashMap::new(), exec_opts).await?;
            }
            BackendDialect::Memgraph => {
                let stmt = format!(
                    "CREATE CONSTRAINT ON (l:{MIGRATION_LOCK_LABEL}) ASSERT l.lock_id IS UNIQUE;"
                );
                if let Err(err) =
                    super::super::exec_query(conn, &stmt, &HashMap::new(), exec_opts).await
                    && !super::super::is_idempotent_ddl_error(
                        &err, backend, false, false, &stmt, false,
                    )
                {
                    return Err(err);
                }
            }
            BackendDialect::FalkorDb => {
                let idx_stmt =
                    format!("CREATE INDEX FOR (l:{MIGRATION_LOCK_LABEL}) ON (l.lock_id)");
                if let Err(err) =
                    super::super::exec_query(conn, &idx_stmt, &HashMap::new(), exec_opts).await
                    && !super::super::is_idempotent_ddl_error(
                        &err, backend, false, false, &idx_stmt, false,
                    )
                {
                    return Err(err);
                }
                let target_graph = graph_name
                    .or(exec_opts.database.as_deref())
                    .unwrap_or(voyager_ogm::DEFAULT_FALKORDB_GRAPH);
                let cmd = format!(
                    "GRAPH.CONSTRAINT CREATE {target_graph} UNIQUE NODE {MIGRATION_LOCK_LABEL} PROPERTIES 1 lock_id"
                );
                if let Err(err) =
                    super::super::exec_query(conn, &cmd, &HashMap::new(), exec_opts).await
                    && !super::super::is_idempotent_ddl_error(
                        &err, backend, false, false, &cmd, false,
                    )
                {
                    return Err(err);
                }
            }
            BackendDialect::PostgresPgq | BackendDialect::Age => {}
        }
        Ok(())
    }
}

struct RecordingConn {
    executed: Arc<Mutex<Vec<String>>>,
}

impl RecordingConn {
    fn new(executed: Arc<Mutex<Vec<String>>>) -> Self {
        Self { executed }
    }
}

#[async_trait::async_trait]
impl AsyncConnection for RecordingConn {
    async fn execute(
        &mut self,
        query: &str,
        _params: &HashMap<String, ParamValue>,
    ) -> Result<QueryResult> {
        self.executed.lock().unwrap().push(query.to_string());
        Ok(QueryResult::empty(crate::engine::QuerySummary::default()))
    }

    async fn execute_with_mode(
        &mut self,
        query: &str,
        params: &HashMap<String, ParamValue>,
        _mode: ResultMode,
    ) -> Result<QueryResult> {
        self.execute(query, params).await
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
}

#[derive(Deserialize)]
struct CorpusEntry {
    id: String,
    kind: String,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn corpus_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut dirs = vec![root.join("test_data/governance_corpus")];
    if let Ok(extra) = std::env::var("VOYAGER_EXTRA_CORPUS_DIR")
        && !extra.trim().is_empty()
    {
        dirs.push(PathBuf::from(extra));
    }
    let mut files = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        entries.sort();
        files.extend(entries);
    }
    files
}

#[tokio::test]
async fn migration_lock_graph_name_matches_frozen_base_corpus() {
    let files = corpus_files();
    assert!(!files.is_empty(), "corpus files must exist");
    let mut checked = 0usize;
    let mut names = Vec::new();
    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: CorpusEntry = serde_json::from_str(trimmed).unwrap();
            if entry.kind == "ddl_identifier"
                && entry.op.as_deref() == Some("validate_graph_name")
                && let Some(name) = entry.name
            {
                names.push((entry.id, name));
            }
        }
    }
    names.push(("lock-none".to_string(), String::new()));
    for (case_id, name) in names {
        let graph_name = if case_id == "lock-none" {
            None
        } else {
            Some(name.as_str())
        };
        let opts = ExecuteOptions::default();
        let live_log = Arc::new(Mutex::new(Vec::new()));
        let frozen_log = Arc::new(Mutex::new(Vec::new()));
        let mut live_conn: Box<dyn AsyncConnection> =
            Box::new(RecordingConn::new(live_log.clone()));
        let mut frozen_conn: Box<dyn AsyncConnection> =
            Box::new(RecordingConn::new(frozen_log.clone()));
        let live = ensure_graph_lock_constraint(
            &mut live_conn,
            BackendDialect::FalkorDb,
            &opts,
            graph_name,
        )
        .await;
        let frozen = legacy_5cd7a72::ensure_graph_lock_constraint(
            &mut frozen_conn,
            BackendDialect::FalkorDb,
            &opts,
            graph_name,
        )
        .await;
        assert_eq!(
            live.is_ok(),
            frozen.is_ok(),
            "migration lock graph_name outcome mismatch for {case_id}"
        );
        assert_eq!(
            *live_log.lock().unwrap(),
            *frozen_log.lock().unwrap(),
            "migration lock GRAPH.CONSTRAINT command mismatch for {case_id}"
        );
        checked += 1;
    }
    assert!(checked > 0, "must have checked at least one graph name");
}
