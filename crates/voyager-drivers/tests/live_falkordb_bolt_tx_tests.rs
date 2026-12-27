//! Live regression tests for FalkorDB over its opt-in 4.x Bolt listener.
//!
//! Statements are built with [`QueryBuilder`] and compiled by Voyager. Each
//! test skips when `127.0.0.1:7689` is unreachable unless
//! `VOYAGER_LIVE_REQUIRED=1` is set, and removes its fixtures before leaving.

use std::collections::HashMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use voyager_drivers::config::PoolConfig;
use voyager_drivers::engine::ExecuteOptions;
use voyager_drivers::{AsyncConnection, BoltConnection, ConnectionConfig, NativeClient};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect};

fn host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn live_required() -> bool {
    matches!(
        std::env::var("VOYAGER_LIVE_REQUIRED")
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn port_open(host: &str, port: u16) -> bool {
    let Ok(addresses) = (host, port).to_socket_addrs() else {
        return false;
    };
    addresses
        .into_iter()
        .any(|address| TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok())
}

fn skip_or_fail<T>(message: &str) -> Option<T> {
    assert!(
        !live_required(),
        "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
    );
    eprintln!("[SKIP] {message}");
    None
}

async fn require_falkordb_bolt() -> Option<String> {
    let host = host();
    if !port_open(&host, 7689) {
        return skip_or_fail(&format!("FalkorDB Bolt is not reachable on {host}:7689"));
    }
    let mut config = ConnectionConfig::try_from_uri(format!("bolt://{host}:7689"))
        .expect("FalkorDB URI must parse");
    config.connect_timeout = Duration::from_secs(2);
    match BoltConnection::connect(&config).await {
        Ok(mut connection) => {
            let _ = connection.close().await;
            Some(host)
        }
        Err(error) => skip_or_fail(&format!(
            "FalkorDB Bolt on {host}:7689 accepts TCP but not a Bolt session: {error}"
        )),
    }
}

fn unique_label(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default();
    format!("zz_bug663_{prefix}_{}_{nanos}", std::process::id())
}

fn compile_statement(build: impl FnOnce(&mut QueryBuilder)) -> String {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    builder
        .compile(Dialect::FalkorDb, &CompileOptions::default())
        .expect("compile FalkorDB statement")
        .statement
}

fn create_statement(label: &str) -> String {
    compile_statement(|builder| {
        builder.create().node(Some("n"), vec![label]);
        builder.return_wildcard();
    })
}

fn match_statement(label: &str) -> String {
    compile_statement(|builder| {
        builder.match_node(Some("n"), vec![label]);
        builder.return_wildcard();
    })
}

fn delete_statement(label: &str) -> String {
    compile_statement(|builder| {
        builder.match_node(Some("n"), vec![label]);
        builder.delete(vec!["n"]);
    })
}

fn client(host: &str) -> NativeClient {
    NativeClient::new(
        &format!("bolt://{host}:7689"),
        Some(PoolConfig::new().with_min_idle(1).with_max_size(1)),
    )
    .expect("create native client")
}

#[tokio::test]
async fn live_falkordb_bolt_refuses_explicit_transactions() {
    let Some(host) = require_falkordb_bolt().await else {
        return;
    };
    let client = client(&host);
    let plain = client.begin_transaction().await;
    let with_options = client
        .begin_transaction_with_options(&ExecuteOptions::default())
        .await;
    client.close().await;

    for outcome in [plain.err(), with_options.err()] {
        let error = outcome.expect("FalkorDB over Bolt must refuse explicit transactions");
        assert!(
            matches!(error, voyager_drivers::NetError::UnsupportedFeature(_)),
            "{error:?}"
        );
        assert_eq!(
            error.code(),
            voyager_ogm::ErrorCode::UnsupportedFeature,
            "{error:?}"
        );
        let message = error.to_string();
        assert!(message.contains("Bolt"), "{message}");
        assert!(message.contains("ROLLBACK"), "{message}");
    }
}

#[tokio::test]
async fn live_falkordb_bolt_auto_commit_read_write_stays_working() {
    let Some(host) = require_falkordb_bolt().await else {
        return;
    };
    let label = unique_label("AutoCommit");
    let create = create_statement(&label);
    let read = match_statement(&label);
    let delete = delete_statement(&label);
    let client = client(&host);

    let result = async {
        client.execute(&create, &HashMap::new()).await?;
        client.execute(&read, &HashMap::new()).await
    }
    .await;
    let cleanup = client.execute(&delete, &HashMap::new()).await;
    client.close().await;

    cleanup.expect("cleanup committed fixture");
    assert_eq!(
        result.expect("auto-commit write then read").row_count(),
        1,
        "auto-commit writes and reads keep working on the same pooled connection"
    );
}
