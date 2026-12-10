use bytes::BytesMut;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;
use voyager_drivers::bolt::packstream::{BoltValue, PackStream};
use voyager_drivers::config::PoolConfig;
use voyager_drivers::mock::MockConnectionFactory;
use voyager_drivers::pool::ConnectionPool;
use voyager_drivers::postgres::prepare_postgres_statement;
use voyager_drivers::redis::resp::RespValue;
use voyager_drivers::redis::transaction::format_cypher_with_params;

#[tokio::main]
async fn main() {
    if std::env::args().any(|arg| arg == "--list") {
        return;
    }
    println!("=========================================================================");
    println!("     VOYAGER-NET: SECURITY HARDENING PERFORMANCE OVERHEAD BENCHMARK      ");
    println!("=========================================================================");

    // 0. Cold parameterless preparation: the first call in the process.
    {
        let empty = HashMap::new();
        let start = Instant::now();
        let _ = prepare_postgres_statement("SELECT 1", &empty);
        let cold_us = start.elapsed().as_secs_f64() * 1_000_000.0;
        println!(
            "PostgreSQL Parameterless Preparation (first call, cold):         {:>6.2} µs/op",
            cold_us
        );
    }

    // 1. PackStream List Deserialization Benchmark (100,000 elements)
    {
        let items: Vec<BoltValue> = (0..100_000).map(|i| BoltValue::Integer(i as i64)).collect();
        let list_val = BoltValue::List(items);
        let mut buf = BytesMut::new();
        PackStream::encode(&list_val, &mut buf);
        let encoded_bytes = buf.freeze();

        // Warmup
        let mut test_bytes = encoded_bytes.clone();
        let _ = PackStream::decode(&mut test_bytes).unwrap();

        let iters = 50;
        let start = Instant::now();
        for _ in 0..iters {
            let mut test_bytes = encoded_bytes.clone();
            let _ = PackStream::decode(&mut test_bytes).unwrap();
        }
        let elapsed = start.elapsed();
        let per_op_ms = elapsed.as_secs_f64() * 1000.0 / iters as f64;
        let throughput = (100_000.0 * iters as f64) / elapsed.as_secs_f64();
        println!(
            "PackStream List Decode (100K items, guarded capacity & bounds): {:>6.2} ms/op | {:>10.0} items/sec",
            per_op_ms, throughput
        );
    }

    // 2. RESP Array Parsing Benchmark (100,000 elements)
    {
        let mut resp_buf = BytesMut::new();
        resp_buf.extend_from_slice(b"*100000\r\n");
        for i in 0..100_000 {
            resp_buf.extend_from_slice(format!(":{}\r\n", i).as_bytes());
        }

        // Warmup
        let mut test_buf = resp_buf.clone();
        let _ = RespValue::parse(&mut test_buf).unwrap();

        let iters = 50;
        let start = Instant::now();
        for _ in 0..iters {
            let mut test_buf = resp_buf.clone();
            let _ = RespValue::parse(&mut test_buf).unwrap();
        }
        let elapsed = start.elapsed();
        let per_op_ms = elapsed.as_secs_f64() * 1000.0 / iters as f64;
        let throughput = (100_000.0 * iters as f64) / elapsed.as_secs_f64();
        println!(
            "RESP Array Parsing (100K items, capped capacity & length check):  {:>6.2} ms/op | {:>10.0} items/sec",
            per_op_ms, throughput
        );
    }

    // 3. PostgreSQL Parameter Binding Preparation Benchmark (100,000 queries)
    {
        let mut params = HashMap::new();
        params.insert("p1".to_string(), serde_json::json!(42).into());
        params.insert("p2".to_string(), serde_json::json!("O'Reilly").into());
        params.insert("p10".to_string(), serde_json::json!(100).into());
        params.insert("p11".to_string(), serde_json::json!(true).into());
        params.insert(
            "p12".to_string(),
            serde_json::json!("escaped'value'here").into(),
        );

        let query =
            "SELECT * FROM t WHERE a = $p10 AND b = $p1 AND c = $p2 AND d = $p11 AND e = $p12;";

        let iters = 100_000;
        // Warm up the allocator and the lexer before measuring.
        for _ in 0..iters {
            let _ = prepare_postgres_statement(query, &params);
        }
        let mut runs = Vec::with_capacity(5);
        for _ in 0..5 {
            let start = Instant::now();
            for _ in 0..iters {
                let _ = prepare_postgres_statement(query, &params);
            }
            runs.push(start.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64);
        }
        runs.sort_by(f64::total_cmp);
        let per_op_us = runs[runs.len() / 2];
        let qps = 1_000_000.0 / per_op_us;
        println!(
            "PostgreSQL Param Binding Preparation (Positional Rewrite):      {:>6.2} µs/op | {:>10.0} qps (median of {} runs)",
            per_op_us,
            qps,
            runs.len()
        );
    }

    // 3b. Parameterless preparation (an empty map still lexes and validates).
    {
        let empty = HashMap::new();
        let query = "SELECT 1";
        let iters = 100_000;
        for _ in 0..iters {
            let _ = prepare_postgres_statement(query, &empty);
        }
        let mut runs = Vec::with_capacity(5);
        for _ in 0..5 {
            let start = Instant::now();
            for _ in 0..iters {
                let _ = prepare_postgres_statement(query, &empty);
            }
            runs.push(start.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64);
        }
        runs.sort_by(f64::total_cmp);
        let per_op_us = runs[runs.len() / 2];
        println!(
            "PostgreSQL Parameterless Preparation (empty map, warm):         {:>6.2} µs/op (median of {} runs)",
            per_op_us,
            runs.len()
        );

        // The removed empty-map shortcut only copied the statement text. This
        // measures that allocation alone as a lower bound for comparison.
        let mut baseline = Vec::with_capacity(5);
        for _ in 0..5 {
            let start = Instant::now();
            for _ in 0..iters {
                let _ = std::hint::black_box(query.to_string());
            }
            baseline.push(start.elapsed().as_secs_f64() * 1_000_000.0 / iters as f64);
        }
        baseline.sort_by(f64::total_cmp);
        println!(
            "PostgreSQL Parameterless Baseline (statement copy only, warm):   {:>6.2} µs/op",
            baseline[baseline.len() / 2]
        );
    }

    // 4. FalkorDB Double Escaping Benchmark (100,000 queries)
    {
        let mut params = HashMap::new();
        params.insert("p1".to_string(), serde_json::json!(42).into());
        params.insert(
            "name".to_string(),
            serde_json::json!(r#"Alice \"The Great\""#).into(),
        );
        params.insert(
            "path".to_string(),
            serde_json::json!(r#"C:\Data\graph_store"#).into(),
        );
        let query = "MATCH (n:Person {name: $name, path: $path}) RETURN n;";

        let iters = 100_000;
        let start = Instant::now();
        for _ in 0..iters {
            let _ = format_cypher_with_params(query, &params);
        }
        let elapsed = start.elapsed();
        let per_op_us = elapsed.as_secs_f64() * 1_000_000.0 / iters as f64;
        let qps = iters as f64 / elapsed.as_secs_f64();
        println!(
            "FalkorDB Param Formatting (Backslash + Quote Escaping):          {:>6.2} µs/op | {:>10.0} qps",
            per_op_us, qps
        );
    }

    // 5. ConnectionPool Acquire / Release Lifecycle with Reset Check (100,000 cycles)
    {
        let factory = Arc::new(MockConnectionFactory::new());
        let config = PoolConfig::new().with_min_idle(5).with_max_size(10);
        let pool = ConnectionPool::new(config, factory);
        pool.warm_up().await.expect("Failed to warm up");

        let iters = 100_000;
        let start = Instant::now();
        for _ in 0..iters {
            let conn = pool.acquire().await.unwrap();
            drop(conn);
        }
        let elapsed = start.elapsed();
        let per_op_us = elapsed.as_secs_f64() * 1_000_000.0 / iters as f64;
        let qps = iters as f64 / elapsed.as_secs_f64();
        println!(
            "ConnectionPool Check-out & Verified Reset (100K cycles):         {:>6.2} µs/op | {:>10.0} checkouts/sec",
            per_op_us, qps
        );
    }

    println!("=========================================================================");
}
