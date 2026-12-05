//! Live SQLSTATE classification checks for Apache AGE (5455) and PostgreSQL 19 (5456).
//!
//! Each test returns without failing when its server is unreachable, like the
//! other `live_*` suites. Every object created here uses the `zz_drv532_` prefix
//! and is dropped before and after the run, even when an assertion fails.

use std::collections::HashMap;

use voyager_drivers::postgres::PostgresConnection;
use voyager_drivers::{AsyncConnection, ParsedUri, StreamOptions};
use voyager_ogm::ErrorCode;

const PG_USER: &str = "postgres";
const PG_PASSWORD: &str = "voyagerpass123";
const PG_DATABASE: &str = "voyager_graph";

const MAIN_TABLE: &str = "zz_drv532_sqlstate";
const UNIQUE_TABLE: &str = "zz_drv532_unique";
const PARENT_TABLE: &str = "zz_drv532_parent";
const CHILD_TABLE: &str = "zz_drv532_child";
const MISSING_TABLE: &str = "zz_drv532_missing_table";
const MISSING_DATABASE: &str = "zz_drv532_missing_database";
const MISSING_SCHEMA: &str = "zz_drv532_missing_schema";
const MISSING_INDEX: &str = "zz_drv532_missing_index";

fn test_host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn database_uri(host: &str, port: u16, database: &str) -> String {
    format!("postgresql://{PG_USER}:{PG_PASSWORD}@{host}:{port}/{database}")
}

async fn connect(port: u16, label: &str) -> Option<PostgresConnection> {
    let uri = database_uri(&test_host(), port, PG_DATABASE);
    let parsed = match ParsedUri::parse(&uri) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("Skipping live {label} SQLSTATE tests: invalid URI: {err}");
            return None;
        }
    };
    match PostgresConnection::connect(&parsed).await {
        Ok(conn) => Some(conn),
        Err(err) => {
            eprintln!("Skipping live {label} SQLSTATE tests (server not accessible): {err}");
            None
        }
    }
}

async fn drop_fixtures(conn: &mut PostgresConnection) -> Vec<String> {
    let mut failures = Vec::new();
    for table in [CHILD_TABLE, PARENT_TABLE, UNIQUE_TABLE, MAIN_TABLE] {
        if let Err(error) = conn
            .execute_simple(&format!("DROP TABLE IF EXISTS {table} CASCADE"))
            .await
        {
            failures.push(format!("drop {table}: {error}"));
        }
    }
    failures
}

async fn exec_simple(conn: &mut PostgresConnection, sql: &str) -> Result<(), String> {
    conn.execute_simple(sql)
        .await
        .map(|_| ())
        .map_err(|error| format!("{sql}: {error}"))
}

async fn expect_code(
    conn: &mut PostgresConnection,
    sql: &str,
    expected: ErrorCode,
) -> Result<(), String> {
    match conn.execute_simple(sql).await {
        Ok(_) => Err(format!(
            "expected {expected} from {sql:?}, but the statement succeeded"
        )),
        Err(error) if error.code() == expected => {
            assert!(
                !error.code().is_transient(),
                "expected a semantic code from {sql:?}: {error}"
            );
            Ok(())
        }
        Err(error) => Err(format!(
            "expected {expected} from {sql:?}, got {}: {error}",
            error.code()
        )),
    }
}

async fn expect_stream_code(
    conn: &mut PostgresConnection,
    sql: &str,
    expected: ErrorCode,
) -> Result<(), String> {
    match conn
        .open_stream(sql, &HashMap::new(), &StreamOptions::new(10))
        .await
    {
        Ok(mut cursor) => {
            let _ = conn.close_stream(&mut cursor).await;
            Err(format!(
                "expected {expected} from stream {sql:?}, but it opened"
            ))
        }
        Err(error) if error.code() == expected => {
            assert!(
                !error.code().is_transient(),
                "expected a semantic code from stream {sql:?}: {error}"
            );
            Ok(())
        }
        Err(error) => Err(format!(
            "expected {expected} from stream {sql:?}, got {}: {error}",
            error.code()
        )),
    }
}

async fn run_sqlstate_cases(port: u16, label: &str) {
    let Some(mut conn) = connect(port, label).await else {
        return;
    };

    // Best-effort pre-clean of leftovers from an interrupted earlier run.
    let _ = drop_fixtures(&mut conn).await;

    let outcome: Result<(), String> = async {
        // 42P01 undefined table.
        expect_code(
            &mut conn,
            &format!("SELECT * FROM {MISSING_TABLE}"),
            ErrorCode::UnknownNodeLabel,
        )
        .await?;

        // 3D000 undefined database.
        expect_code(
            &mut conn,
            &format!("DROP DATABASE {MISSING_DATABASE}"),
            ErrorCode::UnknownDatabase,
        )
        .await?;

        // 3F000 invalid schema name.
        expect_code(
            &mut conn,
            &format!("DROP SCHEMA {MISSING_SCHEMA}"),
            ErrorCode::UnknownGraph,
        )
        .await?;

        // 42704 undefined object (a missing index).
        expect_code(
            &mut conn,
            &format!("DROP INDEX {MISSING_INDEX}"),
            ErrorCode::SchemaError,
        )
        .await?;

        exec_simple(
            &mut conn,
            &format!(
                "CREATE TABLE {MAIN_TABLE} (id INTEGER PRIMARY KEY, name TEXT NOT NULL)"
            ),
        )
        .await?;

        // 42703 undefined column.
        expect_code(
            &mut conn,
            &format!("SELECT zz_drv532_missing_column FROM {MAIN_TABLE}"),
            ErrorCode::UnknownProperty,
        )
        .await?;

        // 42883 undefined function.
        expect_code(
            &mut conn,
            "SELECT zz_drv532_missing_function(1)",
            ErrorCode::UnknownFunction,
        )
        .await?;

        // 23502 not-null violation.
        expect_code(
            &mut conn,
            &format!("INSERT INTO {MAIN_TABLE} (id, name) VALUES (1, NULL)"),
            ErrorCode::NotNullViolation,
        )
        .await?;

        // 22P02 invalid text representation.
        expect_code(
            &mut conn,
            "SELECT 'zz_drv532_not_an_integer'::integer",
            ErrorCode::PropertyTypeMismatch,
        )
        .await?;

        exec_simple(
            &mut conn,
            &format!("CREATE TABLE {UNIQUE_TABLE} (id INTEGER PRIMARY KEY, email TEXT UNIQUE)"),
        )
        .await?;
        exec_simple(
            &mut conn,
            &format!("INSERT INTO {UNIQUE_TABLE} (id, email) VALUES (1, 'zz_drv532@example.com')"),
        )
        .await?;

        // 23505 unique violation must not report a type mismatch.
        expect_code(
            &mut conn,
            &format!("INSERT INTO {UNIQUE_TABLE} (id, email) VALUES (2, 'zz_drv532@example.com')"),
            ErrorCode::UniqueViolation,
        )
        .await?;

        exec_simple(
            &mut conn,
            &format!("CREATE TABLE {PARENT_TABLE} (id INTEGER PRIMARY KEY)"),
        )
        .await?;
        exec_simple(
            &mut conn,
            &format!(
                "CREATE TABLE {CHILD_TABLE} (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES {PARENT_TABLE}(id))"
            ),
        )
        .await?;

        // 23503 foreign-key violation.
        expect_code(
            &mut conn,
            &format!("INSERT INTO {CHILD_TABLE} (id, parent_id) VALUES (1, 999)"),
            ErrorCode::IncompatibleEndpoints,
        )
        .await?;

        // The same SQLSTATE error inside an explicit transaction.
        conn.begin_transaction()
            .await
            .map_err(|error| format!("begin transaction: {error}"))?;
        let transaction_result = expect_code(
            &mut conn,
            &format!("SELECT * FROM {MISSING_TABLE}"),
            ErrorCode::UnknownNodeLabel,
        )
        .await;
        let rollback_result = conn
            .rollback_transaction()
            .await
            .map_err(|error| format!("rollback transaction: {error}"));
        transaction_result?;
        rollback_result?;

        // The same SQLSTATE error from an open stream.
        expect_stream_code(
            &mut conn,
            &format!("SELECT * FROM {MISSING_TABLE}"),
            ErrorCode::UnknownNodeLabel,
        )
        .await?;

        Ok(())
    }
    .await;

    let cleanup_errors = drop_fixtures(&mut conn).await;
    if let Err(message) = outcome {
        if cleanup_errors.is_empty() {
            panic!("{message}");
        }
        panic!("{message}; cleanup errors: {cleanup_errors:?}");
    }
    assert!(
        cleanup_errors.is_empty(),
        "fixture cleanup failed on {label}: {cleanup_errors:?}"
    );
}

async fn run_missing_database_startup(port: u16, label: &str) {
    // Probe the same host/credentials first so an unreachable server still skips.
    if connect(port, label).await.is_none() {
        return;
    }
    let uri = database_uri(&test_host(), port, MISSING_DATABASE);
    let parsed = ParsedUri::parse(&uri).unwrap_or_else(|error| {
        panic!("invalid missing-database URI for {label}: {error}");
    });
    match PostgresConnection::connect(&parsed).await {
        Ok(_) => panic!("connected to a database that should not exist on {label}"),
        Err(error) => {
            assert_eq!(
                error.code(),
                ErrorCode::UnknownDatabase,
                "startup error for {MISSING_DATABASE} on {label}: {error}"
            );
            assert!(
                !error.code().is_transient(),
                "a missing database must not be classified as transient on {label}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn live_age_sqlstate_classification() {
    run_sqlstate_cases(5455, "Apache AGE").await;
}

#[tokio::test]
async fn live_postgres19_sqlstate_classification() {
    run_sqlstate_cases(5456, "PostgreSQL 19").await;
}

#[tokio::test]
async fn live_age_missing_database_startup() {
    run_missing_database_startup(5455, "Apache AGE").await;
}

#[tokio::test]
async fn live_postgres19_missing_database_startup() {
    run_missing_database_startup(5456, "PostgreSQL 19").await;
}
