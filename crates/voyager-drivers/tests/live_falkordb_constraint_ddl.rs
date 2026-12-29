#![cfg(feature = "redis")]
//! Live FalkorDB constraint DDL execution tests using voyager_ogm emitters.

use std::collections::HashMap;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use voyager_drivers::engine::AsyncConnection;
use voyager_drivers::redis::RedisConnection;
use voyager_drivers::uri::ParsedUri;
use voyager_ogm::schema::{FieldDescriptor, FieldType, NodeSchema, RelationshipSchema};
use voyager_ogm::{
    emit_node_constraint_ddl_with_graph, emit_node_drop_constraint_ddl_with_graph,
    emit_rel_constraint_ddl_with_graph, emit_rel_drop_constraint_ddl_with_graph,
};

const BASE_FALKORDB_ADDR: &str = "redis://127.0.0.1:6379";

fn is_live_required() -> bool {
    matches!(
        std::env::var("VOYAGER_LIVE_REQUIRED").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes" | "YES")
    )
}

async fn connect_or_skip(graph_name: &str) -> Option<RedisConnection> {
    let uri = ParsedUri::parse(&format!("{BASE_FALKORDB_ADDR}?graph={graph_name}")).unwrap();
    match RedisConnection::connect(&uri).await {
        Ok(conn) => Some(conn),
        Err(err) => {
            if is_live_required() {
                panic!("VOYAGER_LIVE_REQUIRED=1 and FalkorDB unreachable on 127.0.0.1:6379: {err}");
            }
            eprintln!("[SKIP] Live FalkorDB is not reachable on 127.0.0.1:6379: {err}");
            None
        }
    }
}

#[tokio::test]
async fn test_live_falkordb_emitted_constraint_ddl_create_and_drop() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let graph_name = format!(
        "zz_ddlpr5a2_rust_{}_{}",
        std::process::id(),
        nanos % 1_000_000
    );
    let Some(mut conn) = connect_or_skip(&graph_name).await else {
        return;
    };

    let started = Instant::now();
    let _ = conn.graph_delete(&graph_name).await;

    // Include plain, underscore-leading, and long (128-char) valid ASCII identifiers.
    let long_prop = format!("zz_ddlpr5a2_{}", "p".repeat(117));
    let node = NodeSchema::new("ZzDdlpr5a2_Account", vec!["ZzDdlpr5a2_Account".to_string()])
        .with_field(FieldDescriptor::new("account_id", FieldType::String).primary_key())
        .with_field(FieldDescriptor::new("_zz_email", FieldType::String).unique())
        .with_field(FieldDescriptor::new(&long_prop, FieldType::String).nullable(false));
    let rel = RelationshipSchema::new("ZzDdlpr5a2Rel", "_ZZ_DDLPR5A2_TRANSFER")
        .with_endpoints(
            vec!["ZzDdlpr5a2_Account".to_string()],
            vec!["ZzDdlpr5a2_Account".to_string()],
        )
        .with_field(FieldDescriptor::new("_tx_ref", FieldType::String).unique())
        .with_field(FieldDescriptor::new("currency", FieldType::String).nullable(false));

    let mut create_stmts =
        emit_node_constraint_ddl_with_graph(&node, "falkordb", false, Some(&graph_name))
            .expect("node constraint DDL emission");
    create_stmts.extend(
        emit_rel_constraint_ddl_with_graph(&rel, "falkordb", false, Some(&graph_name))
            .expect("rel constraint DDL emission"),
    );

    let mut drop_stmts =
        emit_node_drop_constraint_ddl_with_graph(&node, "falkordb", false, Some(&graph_name))
            .expect("node drop constraint DDL emission");
    drop_stmts.extend(
        emit_rel_drop_constraint_ddl_with_graph(&rel, "falkordb", false, Some(&graph_name))
            .expect("rel drop constraint DDL emission"),
    );

    let params = HashMap::new();

    // Execute every emitted CREATE INDEX / GRAPH.CONSTRAINT CREATE statement.
    for stmt in &create_stmts {
        conn.execute(stmt, &params)
            .await
            .unwrap_or_else(|e| panic!("failed to execute emitted DDL `{stmt}`: {e}"));
    }

    let constraints_after_create = conn
        .graph_ro_query(
            &graph_name,
            "CALL db.constraints() YIELD type, label, properties, entitytype, status",
            &params,
        )
        .await
        .expect("query db.constraints() after create");
    assert_eq!(
        constraints_after_create.rows.len(),
        6,
        "expected 6 constraints (pk unique+mandatory, _zz_email unique, long mandatory, rel _tx_ref unique, rel currency mandatory), got {:?}",
        constraints_after_create.rows
    );

    // Execute every emitted GRAPH.CONSTRAINT DROP / DROP INDEX statement.
    for stmt in &drop_stmts {
        conn.execute(stmt, &params)
            .await
            .unwrap_or_else(|e| panic!("failed to execute emitted drop DDL `{stmt}`: {e}"));
    }

    let constraints_after_drop = conn
        .graph_ro_query(&graph_name, "CALL db.constraints()", &params)
        .await
        .expect("query db.constraints() after drop");
    assert!(
        constraints_after_drop.rows.is_empty(),
        "expected 0 constraints after drop, got {:?}",
        constraints_after_drop.rows
    );

    let indexes_after_drop = conn
        .graph_ro_query(&graph_name, "CALL db.indexes()", &params)
        .await
        .expect("query db.indexes() after drop");
    assert!(
        indexes_after_drop.rows.is_empty(),
        "expected 0 indexes after drop, got {:?}",
        indexes_after_drop.rows
    );

    let _ = conn.graph_delete(&graph_name).await;
    conn.close().await.expect("close connection");
    eprintln!(
        "[PASS] live_falkordb_emitted_constraint_ddl_create_and_drop in {:?}",
        started.elapsed()
    );
}
