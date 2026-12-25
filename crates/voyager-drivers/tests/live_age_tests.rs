use std::collections::HashMap;
use voyager_drivers::config::PoolConfig;
use voyager_drivers::pool::ConnectionPool;
use voyager_drivers::postgres::{AgeValue, PostgresConnection, parse_agtype};
use voyager_drivers::{AsyncConnection, NativeTransaction, ParsedUri};

const AGE_URI: &str = "age://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph";

async fn get_age_connection() -> Option<PostgresConnection> {
    let parsed = match ParsedUri::parse(AGE_URI) {
        Ok(p) => p,
        Err(_) => return None,
    };

    match PostgresConnection::connect(&parsed).await {
        Ok(conn) => Some(conn),
        Err(e) => {
            eprintln!("Skipping live AGE tests (container not accessible): {}", e);
            None
        }
    }
}

#[tokio::test]
async fn test_live_age_ping_and_parameters() {
    let mut conn = match get_age_connection().await {
        Some(c) => c,
        None => return,
    };

    assert!(conn.ping().await.is_ok());
    assert!(conn.is_valid());
    assert!(!conn.is_in_transaction());

    let params = conn.server_parameters();
    assert!(params.contains_key("server_version"));
    assert!(params.contains_key("client_encoding"));
}

#[tokio::test]
async fn test_live_age_graph_lifecycle_and_cypher() {
    let mut conn = match get_age_connection().await {
        Some(c) => c,
        None => return,
    };

    let graph_name = "net_test_graph";

    // Clean up graph if already existing
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;

    // 1. Create Graph
    let create_res = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.create_graph('{}');",
            graph_name
        ))
        .await;
    assert!(
        create_res.is_ok(),
        "Failed to create graph: {:?}",
        create_res
    );

    // 2. Create Vertices via Cypher
    let create_nodes_sql = format!(
        "SELECT * FROM cypher('{}', $$ CREATE (a:Person {{name: 'Alice', age: 30}}), (b:Person {{name: 'Bob', age: 35}}) $$) as (v agtype);",
        graph_name
    );
    let create_nodes_res = conn.execute_simple(&create_nodes_sql).await;
    assert!(
        create_nodes_res.is_ok(),
        "Failed to create vertices: {:?}",
        create_nodes_res
    );

    // 3. Create Edge via Cypher
    let create_edge_sql = format!(
        "SELECT * FROM cypher('{}', $$ MATCH (a:Person {{name: 'Alice'}}), (b:Person {{name: 'Bob'}}) CREATE (a)-[r:KNOWS {{since: 2022}}]->(b) $$) as (v agtype);",
        graph_name
    );
    let create_edge_res = conn.execute_simple(&create_edge_sql).await;
    assert!(
        create_edge_res.is_ok(),
        "Failed to create edge: {:?}",
        create_edge_res
    );

    // 4. Query Vertices and verify Arrow canonical JSON + field metadata
    let query_vertices_sql = format!(
        "SELECT * FROM cypher('{}', $$ MATCH (p:Person) RETURN p ORDER BY p.name $$) as (p agtype);",
        graph_name
    );
    let query_res = conn.execute_simple(&query_vertices_sql).await.unwrap();
    assert_eq!(query_res.columns, vec!["p".to_string()]);
    assert_eq!(query_res.row_count(), 2);

    let batch = &query_res.batches[0];
    let schema = batch.schema();
    let p_meta = schema.field(0).metadata();
    assert_eq!(
        p_meta.get("voyager.encoding").map(String::as_str),
        Some("json")
    );
    assert_eq!(p_meta.get("voyager.kind").map(String::as_str), Some("node"));

    let string_array = batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .unwrap();

    let p1_json: serde_json::Value = serde_json::from_str(string_array.value(0)).unwrap();
    assert_eq!(p1_json["kind"], "node");
    assert_eq!(p1_json["labels"], serde_json::json!(["Person"]));
    assert_eq!(p1_json["properties"]["name"], "Alice");
    assert_eq!(p1_json["properties"]["age"], 30);

    let p2_json: serde_json::Value = serde_json::from_str(string_array.value(1)).unwrap();
    assert_eq!(p2_json["kind"], "node");
    assert_eq!(p2_json["labels"], serde_json::json!(["Person"]));
    assert_eq!(p2_json["properties"]["name"], "Bob");
    assert_eq!(p2_json["properties"]["age"], 35);

    // Keep direct coverage of parse_agtype on raw agtype entity text
    let raw_vertex =
        r#"{"id": 1, "label": "Person", "properties": {"name": "Alice", "age": 30}}::vertex"#;
    match parse_agtype(raw_vertex).unwrap() {
        AgeValue::Vertex(v) => {
            assert_eq!(v.label, "Person");
            assert_eq!(
                v.properties.get("name").unwrap(),
                &AgeValue::String("Alice".to_string())
            );
            assert_eq!(v.properties.get("age").unwrap(), &AgeValue::Integer(30));
        }
        other => panic!("Expected AgeValue::Vertex for raw agtype, got {other:?}"),
    }

    // 5. Query Scalar Projections (Arrow Column Types)
    let query_scalars_sql = format!(
        "SELECT * FROM cypher('{}', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN a.name, r.since, b.name $$) as (a_name agtype, since agtype, b_name agtype);",
        graph_name
    );
    let scalar_res = conn.execute_simple(&query_scalars_sql).await.unwrap();
    assert_eq!(scalar_res.columns.len(), 3);
    assert_eq!(scalar_res.row_count(), 1);

    // 6. Query Path (canonical JSON + field metadata)
    let query_path_sql = format!(
        "SELECT * FROM cypher('{}', $$ MATCH p = (a:Person)-[:KNOWS]->(b:Person) RETURN p $$) as (p agtype);",
        graph_name
    );
    let path_res = conn.execute_simple(&query_path_sql).await.unwrap();
    assert_eq!(path_res.row_count(), 1);
    let path_batch = &path_res.batches[0];
    let path_schema = path_batch.schema();
    let path_meta = path_schema.field(0).metadata();
    assert_eq!(
        path_meta.get("voyager.encoding").map(String::as_str),
        Some("json")
    );
    assert_eq!(
        path_meta.get("voyager.kind").map(String::as_str),
        Some("path")
    );

    let path_str_col = path_batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .unwrap();
    let path_json: serde_json::Value = serde_json::from_str(path_str_col.value(0)).unwrap();
    assert_eq!(path_json["kind"], "path");
    let nodes = path_json["nodes"].as_array().unwrap();
    let relationships = path_json["relationships"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    assert_eq!(relationships.len(), 1);
    assert_eq!(nodes[0]["labels"], serde_json::json!(["Person"]));
    assert_eq!(nodes[0]["properties"]["name"], "Alice");
    assert_eq!(nodes[1]["labels"], serde_json::json!(["Person"]));
    assert_eq!(nodes[1]["properties"]["name"], "Bob");
    assert_eq!(relationships[0]["kind"], "relationship");
    assert_eq!(relationships[0]["type"], "KNOWS");
    assert_eq!(relationships[0]["properties"]["since"], 2022);
    assert_eq!(relationships[0]["start_id"], nodes[0]["id"]);
    assert_eq!(relationships[0]["end_id"], nodes[1]["id"]);

    // 7. Teardown / Drop Graph
    let drop_res = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
    assert!(drop_res.is_ok());
}

#[tokio::test]
async fn test_live_age_transaction_rollback() {
    let mut conn = match get_age_connection().await {
        Some(c) => c,
        None => return,
    };

    let graph_name = "net_tx_graph";
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.create_graph('{}');",
            graph_name
        ))
        .await;

    // Start transaction, create vertex, and roll back
    let pool: ConnectionPool<PostgresConnection> =
        ConnectionPool::from_fn(PoolConfig::default(), || async {
            let parsed = ParsedUri::parse(AGE_URI)?;
            PostgresConnection::connect(&parsed).await
        });
    {
        let mut tx = NativeTransaction::begin(pool.acquire().await.unwrap())
            .await
            .unwrap();
        let create_sql = format!(
            "SELECT * FROM cypher('{}', $$ CREATE (:Person {{name: 'Ghost'}}) $$) as (v agtype);",
            graph_name
        );
        let _ = tx.execute(&create_sql, &HashMap::new()).await.unwrap();
        tx.rollback().await.unwrap();
    }

    // Verify node does not exist
    let verify_sql = format!(
        "SELECT * FROM cypher('{}', $$ MATCH (p:Person {{name: 'Ghost'}}) RETURN p $$) as (p agtype);",
        graph_name
    );
    let res = conn.execute_simple(&verify_sql).await.unwrap();
    assert_eq!(res.row_count(), 0);

    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
}

#[tokio::test]
async fn test_live_age_fluent_builder_with_clause() {
    let mut conn = match get_age_connection().await {
        Some(c) => c,
        None => return,
    };

    use voyager_ogm::builder::QueryBuilder;
    use voyager_ogm::emitters::CypherEmitter;
    use voyager_ogm::visitor::AstVisitor;

    let graph_name = "net_fluent_age_graph";
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.create_graph('{}');",
            graph_name
        ))
        .await;

    // Seed test nodes
    let seed_sql = format!(
        "SELECT * FROM cypher('{}', $$ CREATE (:Person {{name: 'Bob', age: 20}}), (:Person {{name: 'David', age: 25}}), (:Person {{name: 'Alice', age: 30}}), (:Person {{name: 'Charlie', age: 40}}) $$) as (v agtype);",
        graph_name
    );
    conn.execute_simple(&seed_sql).await.unwrap();

    // Build query with WITH clause: MATCH -> WHERE -> WITH p -> WHERE -> RETURN
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .where_gte("p", "age", 20)
        .r#with()
        .field("p", "", None::<&str>)
        .where_gt("p", "age", 25)
        .r#return()
        .field("p", "name", None::<&str>)
        .order_by_asc("p", "age");

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    let mut stmt = compiled.statement.clone();
    for (k, v) in &compiled.parameters {
        if let voyager_ogm::ast::LiteralValue::Int64(i) = v {
            stmt = stmt.replace(&format!("${k}"), &i.to_string());
        }
    }

    let query_sql = format!(
        "SELECT * FROM cypher('{}', $$ {} $$) as (name agtype);",
        graph_name, stmt
    );
    let res = conn.execute_simple(&query_sql).await.unwrap();
    assert_eq!(res.row_count(), 2);

    let batch = &res.batches[0];
    let col = batch
        .column(0)
        .as_any()
        .downcast_ref::<arrow_array::StringArray>()
        .unwrap();

    let name1 = parse_agtype(col.value(0)).unwrap();
    let name2 = parse_agtype(col.value(1)).unwrap();
    assert_eq!(name1, AgeValue::String("Alice".to_string()));
    assert_eq!(name2, AgeValue::String("Charlie".to_string()));

    // Clean up
    let _ = conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
}

#[tokio::test]
async fn test_live_age_simultaneous_explain_and_profile_connections() {
    let mut setup_conn = match get_age_connection().await {
        Some(c) => c,
        None => return,
    };

    use voyager_ogm::builder::QueryBuilder;
    use voyager_ogm::emitters::AgeEmitter;
    use voyager_ogm::visitor::AstVisitor;

    let graph_name = "net_simultaneous_age_graph";

    // Clean up graph if already existing and create fresh
    let _ = setup_conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;

    setup_conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.create_graph('{}');",
            graph_name
        ))
        .await
        .unwrap();

    // Seed test nodes
    let seed_sql = format!(
        "SELECT * FROM cypher('{}', $$ CREATE (:Person {{name: 'Alice', age: 30}}), (:Person {{name: 'Bob', age: 25}}) $$) as (v agtype);",
        graph_name
    );
    setup_conn.execute_simple(&seed_sql).await.unwrap();

    // 1. Build explain query with AgeEmitter
    let mut b_explain = QueryBuilder::new();
    b_explain
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .explain();

    let (arena_exp, root_exp) = b_explain.build();
    let mut emitter_exp = AgeEmitter::new(graph_name);
    let compiled_exp = emitter_exp
        .visit_query(&arena_exp, root_exp)
        .expect("AGE explain emission failed");
    assert_eq!(compiled_exp.execution_mode.as_str(), "explain");
    assert!(compiled_exp.statement.starts_with("EXPLAIN SELECT"));

    // 2. Build profile query with AgeEmitter
    let mut b_profile = QueryBuilder::new();
    b_profile
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .profile();

    let (arena_prof, root_prof) = b_profile.build();
    let mut emitter_prof = AgeEmitter::new(graph_name);
    let compiled_prof = emitter_prof
        .visit_query(&arena_prof, root_prof)
        .expect("AGE profile emission failed");
    assert_eq!(compiled_prof.execution_mode.as_str(), "profile");
    assert!(
        compiled_prof
            .statement
            .starts_with("EXPLAIN ANALYZE SELECT")
    );

    let stmt_exp = compiled_exp.statement.clone();
    let stmt_prof = compiled_prof.statement.clone();

    // 3. Run 2 connections simultaneously
    let handle1 = tokio::spawn(async move {
        let mut conn1 = get_age_connection().await.expect("AGE connection 1 failed");
        conn1.execute_simple(&stmt_exp).await
    });

    let handle2 = tokio::spawn(async move {
        let mut conn2 = get_age_connection().await.expect("AGE connection 2 failed");
        conn2.execute_simple(&stmt_prof).await
    });

    let (res1, res2) = tokio::join!(handle1, handle2);
    let exp_result = res1
        .expect("Task 1 panicked")
        .expect("AGE explain execution failed");
    let prof_result = res2
        .expect("Task 2 panicked")
        .expect("AGE profile execution failed");

    // Both queries executed concurrently on PostgreSQL/AGE returning query plans
    assert!(exp_result.row_count() > 0);
    assert!(prof_result.row_count() > 0);

    // Clean up
    let _ = setup_conn
        .execute_simple(&format!(
            "SELECT * FROM ag_catalog.drop_graph('{}', true);",
            graph_name
        ))
        .await;
}

#[tokio::test]
async fn test_live_age_execute_rows_and_arrow_equivalence() {
    if get_age_connection().await.is_none() {
        return;
    }

    use voyager_drivers::NativeClient;
    let client = NativeClient::new(AGE_URI, None).unwrap();
    let graph_name = "zz_stage1_462_age";

    let _ = client
        .execute(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client
        .execute(
            &format!("SELECT * FROM ag_catalog.create_graph('{graph_name}');"),
            &HashMap::new(),
        )
        .await
        .unwrap();

    client
        .execute(
            &format!(
                "SELECT * FROM cypher('{graph_name}', $$ CREATE (a:Person {{name: 'Alice', age: 30}})-[:KNOWS {{since: 2024}}]->(b:Person {{name: 'Bob', age: 25}}) $$) as (v agtype);"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();

    let q_rich = format!(
        "SELECT * FROM cypher('{graph_name}', $$ MATCH p=(a:Person)-[r:KNOWS]->(b:Person) RETURN a.name, a.age, a, r, p $$) as (name agtype, age agtype, a agtype, r agtype, p agtype);"
    );
    let leg = client.execute(&q_rich, &HashMap::new()).await.unwrap();
    let rows = client.execute_rows(&q_rich, &HashMap::new()).await.unwrap();
    let arr = client
        .execute_arrow(&q_rich, &HashMap::new())
        .await
        .unwrap();

    assert!(rows.batches.is_empty());
    assert!(rows.bolt_rows.is_none());
    assert!(arr.result_rows.is_none());
    assert!(arr.bolt_rows.is_none());
    assert_eq!(rows.row_count(), 1);
    assert_eq!(
        rows.to_record_batch().unwrap().unwrap(),
        leg.to_record_batch().unwrap().unwrap()
    );
    assert_eq!(
        arr.to_record_batch().unwrap().unwrap(),
        leg.to_record_batch().unwrap().unwrap()
    );

    let _ = client
        .execute(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client.close().await;
}

#[tokio::test]
async fn test_live_age_stream_lifecycle_early_close_tx_and_hints() {
    if get_age_connection().await.is_none() {
        return;
    }

    use std::time::Duration;
    use voyager_drivers::config::PoolConfig;
    use voyager_drivers::value::result::ResultValue;
    use voyager_drivers::{NativeClient, NetError, ParamValue, StreamOptions};

    let client = NativeClient::new(
        AGE_URI,
        Some(
            PoolConfig::new()
                .with_min_idle(0)
                .with_max_size(1)
                .with_acquire_timeout(Duration::from_secs(5)),
        ),
    )
    .unwrap();

    let graph_name = "zz_stage4_458_age";
    let _ = client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.create_graph('{graph_name}');"),
            &HashMap::new(),
        )
        .await
        .unwrap();
    client
        .execute_rows(
            &format!(
                "SELECT * FROM cypher('{graph_name}', $$ UNWIND range(1, 250) AS i CREATE (:Person {{idx: i, name: 'P' + toString(i)}}) $$) as (v agtype);"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();

    async fn fetch_pid(c: &NativeClient) -> i64 {
        let res = c
            .execute_rows("SELECT pg_backend_pid() AS pid", &HashMap::new())
            .await
            .unwrap();
        match res.result_rows.as_ref().unwrap()[0][0] {
            ResultValue::Int(pid) => pid,
            ref other => panic!("expected Int backend_pid, got {other:?}"),
        }
    }
    let initial_pid = fetch_pid(&client).await;

    // 1. Multi-chunk AGE stream matches execute_rows().to_record_batch() schema/hints
    let q_vertices = format!(
        "SELECT * FROM cypher('{graph_name}', $$ MATCH (p:Person) RETURN p.idx, p ORDER BY p.idx $$) as (idx agtype, p agtype);"
    );
    let expected_batch = client
        .execute_rows(&q_vertices, &HashMap::new())
        .await
        .unwrap()
        .to_record_batch()
        .unwrap()
        .unwrap();

    let mut full_stream = client
        .stream(&q_vertices, &HashMap::new(), StreamOptions::new(100))
        .await
        .unwrap();
    assert!(full_stream.is_server_streaming());
    assert_eq!(full_stream.columns(), &["idx".to_string(), "p".to_string()]);
    let mut chunk_sizes = Vec::new();
    while let Some(chunk) = full_stream.next_chunk().await.unwrap() {
        chunk_sizes.push(chunk.num_rows());
        let batch = chunk.to_record_batch().unwrap();
        assert_eq!(batch.schema(), expected_batch.schema());
        assert!(matches!(chunk.rows[0][1], ResultValue::Node(_)));
    }
    assert_eq!(chunk_sizes, vec![100, 100, 50]);
    assert_eq!(fetch_pid(&client).await, initial_pid);
    assert_eq!(client.pool().metrics().connections_created, 1);

    // 2. Early close on parameterized AGE %s stream reuses same backend_pid
    let q_param = format!(
        "SELECT * FROM cypher('{graph_name}', $$ MATCH (p:Person) WHERE p.idx >= $min_idx RETURN p $$ , %s) as (p agtype);"
    );
    let params = HashMap::from([(
        "min_idx".to_string(),
        ParamValue::Json(serde_json::json!(1)),
    )]);
    let mut early_stream = client
        .stream(&q_param, &params, StreamOptions::new(50))
        .await
        .unwrap();
    let c1 = early_stream.next_chunk().await.unwrap().unwrap();
    assert_eq!(c1.num_rows(), 50);
    early_stream.close().await.unwrap();
    assert_eq!(fetch_pid(&client).await, initial_pid);
    assert_eq!(client.pool().metrics().connections_created, 1);

    // 3. Explicit transaction AGE stream + fail-fast + follow-up + COMMIT
    let mut tx = client.begin_transaction().await.unwrap();
    let mut cursor = tx
        .open_stream_cursor(&q_param, &params, &StreamOptions::new(50))
        .await
        .unwrap();
    let err_concurrent = tx
        .execute_rows("SELECT 1 AS ok", &HashMap::new())
        .await
        .unwrap_err();
    assert!(
        matches!(err_concurrent, NetError::TransactionError(ref m) if m.contains("active stream"))
    );
    let tx_c1 = tx.next_stream_chunk(&mut cursor).await.unwrap().unwrap();
    assert_eq!(tx_c1.num_rows(), 50);
    tx.close_stream_cursor(&mut cursor).await.unwrap();
    let follow = tx
        .execute_rows(
            &format!(
                "SELECT * FROM cypher('{graph_name}', $$ MATCH (p:Person) WHERE p.idx = 1 RETURN p.name $$) as (name agtype);"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();
    assert_eq!(follow.row_count(), 1);
    tx.commit().await.unwrap();
    assert_eq!(fetch_pid(&client).await, initial_pid);
    assert_eq!(client.pool().metrics().connections_created, 1);

    let _ = client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client.close().await;
}

#[tokio::test]
async fn test_live_age_stream_ttfb_1k_vs_100k() {
    if get_age_connection().await.is_none() {
        return;
    }

    use std::time::Instant;
    use voyager_drivers::{NativeClient, StreamOptions};

    let client = NativeClient::new(AGE_URI, None).unwrap();
    client.ping().await.unwrap();

    let graph_name = "zz_stage4_458_age_ttfb";
    let _ = client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.create_graph('{graph_name}');"),
            &HashMap::new(),
        )
        .await
        .unwrap();

    // Seed 100k vertices once upfront so the measured queries scan existing graph
    // rows instead of evaluating `UNWIND range(1, 100000)` inside `cypher()`.
    // In Apache AGE, `UNWIND range(1, 100000)` materializes the entire SRF result
    // into a tuplestore before returning row 1 (~18-25ms server-side startup even
    // with LIMIT 1), masking portal streaming; `MATCH (n:StreamItem)` lowers to
    // a pipelined `Seq Scan`, so the driver's named-portal `Execute{max_rows}`
    // delivers the first 1,000-row batch before reading the remaining 99,000.
    client
        .execute_rows(
            &format!(
                "SELECT * FROM cypher('{graph_name}', $$ UNWIND range(1, 100000) AS i CREATE (:StreamItem {{i: i}}) $$) as (v agtype);"
            ),
            &HashMap::new(),
        )
        .await
        .unwrap();

    let q_1k = format!(
        "SELECT * FROM cypher('{graph_name}', $$ MATCH (n:StreamItem) RETURN n.i LIMIT 1000 $$) as (i agtype);"
    );
    let t0_1k = Instant::now();
    let mut s_1k = client
        .stream(&q_1k, &HashMap::new(), StreamOptions::new(1_000))
        .await
        .unwrap();
    assert!(s_1k.is_server_streaming());
    let first_1k = s_1k.next_chunk().await.unwrap().unwrap();
    let ttfb_1k = t0_1k.elapsed();
    assert_eq!(first_1k.num_rows(), 1_000);
    while s_1k.next_chunk().await.unwrap().is_some() {}

    let q_100k = format!(
        "SELECT * FROM cypher('{graph_name}', $$ MATCH (n:StreamItem) RETURN n.i $$) as (i agtype);"
    );
    let t0_100k = Instant::now();
    let mut s_100k = client
        .stream(&q_100k, &HashMap::new(), StreamOptions::new(1_000))
        .await
        .unwrap();
    assert!(s_100k.is_server_streaming());
    let first_100k = s_100k.next_chunk().await.unwrap().unwrap();
    let ttfb_100k = t0_100k.elapsed();
    assert_eq!(first_100k.num_rows(), 1_000);
    let mut chunk_count = 1usize;
    let mut total_100k = first_100k.num_rows();
    while let Some(c) = s_100k.next_chunk().await.unwrap() {
        assert_eq!(c.num_rows(), 1_000);
        chunk_count += 1;
        total_100k += c.num_rows();
    }
    let ttlb_100k = t0_100k.elapsed();
    let tail_100k = ttlb_100k.saturating_sub(ttfb_100k);
    assert_eq!(total_100k, 100_000);
    assert_eq!(chunk_count, 100);

    let ratio = ttfb_100k.as_secs_f64() / ttlb_100k.as_secs_f64();
    eprintln!(
        "[age stream] ttfb_1k={:?}, ttfb_100k={:?}, tail_100k={:?}, ttlb_100k={:?}, ratio={:.4}",
        ttfb_1k, ttfb_100k, tail_100k, ttlb_100k, ratio
    );
    assert!(
        ttfb_100k.as_secs_f64() < ttlb_100k.as_secs_f64() * 0.25,
        "100k AGE TTFB {:?} was not well below TTLB {:?} (ratio={:.4})",
        ttfb_100k,
        ttlb_100k,
        ratio
    );

    let _ = client
        .execute_rows(
            &format!("SELECT * FROM ag_catalog.drop_graph('{graph_name}', true);"),
            &HashMap::new(),
        )
        .await;
    client.close().await;
}
