//! Live PostgreSQL 19 / Apache AGE tests for lexer-driven parameter rewriting
//! and the COPY / read-only guards.
//!
//! These tests use `zz_flex3_` object names and clean up after themselves.

#![cfg(feature = "postgres")]

use std::collections::HashMap;
use std::time::Instant;

use serde_json::json;
use voyager_drivers::postgres::{PostgresConnection, prepare_postgres_statement_with_scs};
use voyager_drivers::{
    AsyncConnection, CompiledQueryDriverExt, NetError, ParamValue, ParsedUri, ResultMode,
    ResultValue, TlsOptions,
};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::{CompileOptions, Dialect, ErrorCode, compile};

const PG19_URI: &str = "postgresql://postgres:voyagerpass123@127.0.0.1:5456/voyager_graph";
const AGE_URI: &str = "postgresql://postgres:voyagerpass123@127.0.0.1:5455/voyager_graph";

fn server_scs(conn: &PostgresConnection) -> bool {
    conn.server_parameters()
        .get("standard_conforming_strings")
        .is_none_or(|value| !value.eq_ignore_ascii_case("off"))
}

fn params_p7() -> HashMap<String, ParamValue> {
    let mut params = HashMap::new();
    params.insert("p".to_string(), ParamValue::from(json!(7)));
    params
}

#[tokio::test]
async fn live_postgres19_rewrites_and_executes_sql_pgq_parameters() {
    let parsed = match ParsedUri::parse(PG19_URI) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[SKIP] invalid PostgreSQL 19 URI: {error}");
            return;
        }
    };
    let mut conn = match PostgresConnection::connect(&parsed).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] Live PostgreSQL 19 unavailable on 127.0.0.1:5456: {error}");
            return;
        }
    };

    let setup = Instant::now();
    let _ = conn
        .execute_simple("DROP PROPERTY GRAPH IF EXISTS zz_flex3_graph;")
        .await;
    let _ = conn
        .execute_simple("DROP TABLE IF EXISTS zz_flex3_person;")
        .await;
    conn.execute_simple(
        "CREATE TABLE zz_flex3_person (id BIGINT PRIMARY KEY, name TEXT, age BIGINT);",
    )
    .await
    .expect("create zz_flex3_person");
    conn.execute_simple("INSERT INTO zz_flex3_person VALUES (1, 'Alice', 31), (2, 'Bob', 22);")
        .await
        .expect("insert zz_flex3_person rows");
    conn.execute_simple(
        "CREATE PROPERTY GRAPH zz_flex3_graph VERTEX TABLES (zz_flex3_person LABEL \"ZzFlex3Person\");",
    )
    .await
    .expect("create zz_flex3_graph");
    eprintln!("[live] PostgreSQL 19 setup took {:?}", setup.elapsed());

    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["ZzFlex3Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let compiled = compile(
        &builder,
        Dialect::SqlPgq,
        &CompileOptions::default().with_graph_name("zz_flex3_graph"),
    )
    .expect("compile SQL/PGQ query");
    let params = compiled.driver_params().expect("driver params");
    let prepared =
        prepare_postgres_statement_with_scs(&compiled.statement, &params, server_scs(&conn))
            .expect("prepare SQL/PGQ query");
    assert!(
        prepared.statement.contains("$1"),
        "expected positional placeholders in {}",
        prepared.statement
    );
    assert!(
        !prepared.statement.contains("$__v"),
        "compiled named placeholders must be rewritten in {}",
        prepared.statement
    );

    let started = Instant::now();
    let result = conn
        .execute_with_mode(&compiled.statement, &params, ResultMode::Rows)
        .await
        .expect("execute rewritten SQL/PGQ query on PostgreSQL 19");
    let elapsed = started.elapsed();
    eprintln!("[live] PostgreSQL 19 rewritten SQL/PGQ execute took {elapsed:?}");
    assert_eq!(result.row_count(), 1);
    let rows = result.result_rows.as_ref().expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("Alice".into()));

    // Valid backslash-escape and UESCAPE literals must not be refused by the guards,
    // and a trailing named parameter must still be rewritten and bound.
    let literal_started = Instant::now();
    let literal_result = conn
        .execute_with_mode(
            "SELECT E'\\\\' AS e, U&'d!0061t!0061' UESCAPE '!' AS u, $p AS v",
            &params_p7(),
            ResultMode::Rows,
        )
        .await
        .expect("execute valid E'' and U&'' UESCAPE literals");
    eprintln!(
        "[live] PostgreSQL 19 valid E''/U&'' execute took {:?}",
        literal_started.elapsed()
    );
    assert_eq!(literal_result.row_count(), 1);
    let rows = literal_result
        .result_rows
        .as_ref()
        .expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("\\".into()));
    assert_eq!(rows[0][1], ResultValue::Str("data".into()));
    assert_eq!(rows[0][2], ResultValue::Int(7));

    let cleanup = Instant::now();
    let _ = conn
        .execute_simple("DROP PROPERTY GRAPH IF EXISTS zz_flex3_graph;")
        .await;
    let _ = conn
        .execute_simple("DROP TABLE IF EXISTS zz_flex3_person;")
        .await;
    eprintln!(
        "[live] PostgreSQL 19 SQL/PGQ test finished in {:?}",
        cleanup.elapsed()
    );
}

#[tokio::test]
async fn live_age_rewrites_and_executes_cypher_parameters() {
    let parsed = match ParsedUri::parse(AGE_URI) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[SKIP] invalid Apache AGE URI: {error}");
            return;
        }
    };
    let mut conn = match PostgresConnection::connect_with_age(&parsed, true).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] Live Apache AGE unavailable on 127.0.0.1:5455: {error}");
            return;
        }
    };

    let setup = Instant::now();
    let _ = conn
        .execute_simple("SELECT * FROM ag_catalog.drop_graph('zz_flex3_graph', true);")
        .await;
    conn.execute_simple("SELECT * FROM ag_catalog.create_graph('zz_flex3_graph');")
        .await
        .expect("create zz_flex3_graph");

    let mut create_builder = QueryBuilder::new();
    create_builder
        .create()
        .node_with_props(
            Some("p"),
            vec!["ZzFlex3Person"],
            vec![
                ("name", LiteralValue::String("Alice".into())),
                ("age", LiteralValue::Int64(31)),
            ],
        )
        .r#return()
        .field("p", "name", Some("name"));
    let compiled_create = compile(
        &create_builder,
        Dialect::Age {
            graph_name: "zz_flex3_graph".to_string(),
        },
        &CompileOptions::default().with_graph_name("zz_flex3_graph"),
    )
    .expect("compile AGE CREATE");
    eprintln!(
        "[live] Apache AGE setup took {:?} (compiled CREATE: {})",
        setup.elapsed(),
        compiled_create.statement
    );
    let create_params = compiled_create
        .driver_params()
        .expect("AGE CREATE driver params");
    let prepared_create = prepare_postgres_statement_with_scs(
        &compiled_create.statement,
        &create_params,
        server_scs(&conn),
    )
    .expect("prepare AGE CREATE");
    assert_eq!(
        prepared_create.statement.matches(", $1)").count(),
        1,
        "outer AGE %s placeholder must become $1 exactly once in {}",
        prepared_create.statement
    );
    assert!(
        prepared_create.statement.contains("$__v0"),
        "Cypher body placeholders must stay untouched in {}",
        prepared_create.statement
    );

    let create_started = Instant::now();
    conn.execute_with_mode(&compiled_create.statement, &create_params, ResultMode::Rows)
        .await
        .expect("execute rewritten AGE CREATE");
    eprintln!(
        "[live] Apache AGE rewritten CREATE execute took {:?}",
        create_started.elapsed()
    );

    let mut match_builder = QueryBuilder::new();
    match_builder
        .match_node(Some("p"), vec!["ZzFlex3Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "age", Some("age"));
    let compiled_match = compile(
        &match_builder,
        Dialect::Age {
            graph_name: "zz_flex3_graph".to_string(),
        },
        &CompileOptions::default().with_graph_name("zz_flex3_graph"),
    )
    .expect("compile AGE MATCH");
    let match_params = compiled_match
        .driver_params()
        .expect("AGE MATCH driver params");
    let prepared_match = prepare_postgres_statement_with_scs(
        &compiled_match.statement,
        &match_params,
        server_scs(&conn),
    )
    .expect("prepare AGE MATCH");
    assert_eq!(
        prepared_match.statement.matches(", $1)").count(),
        1,
        "outer AGE %s placeholder must become $1 exactly once in {}",
        prepared_match.statement
    );

    let match_started = Instant::now();
    let result = conn
        .execute_with_mode(&compiled_match.statement, &match_params, ResultMode::Rows)
        .await
        .expect("execute rewritten AGE MATCH");
    eprintln!(
        "[live] Apache AGE rewritten MATCH execute took {:?}",
        match_started.elapsed()
    );
    assert_eq!(result.row_count(), 1);
    let rows = result.result_rows.as_ref().expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Int(31));

    // Apache AGE runs on PostgreSQL 18, where `standard_conforming_strings = off`
    // is still supported. The driver must pick up the ParameterStatus update so
    // `\'` keeps the string open and the trailing `$p` is rewritten.
    conn.execute_simple("SET standard_conforming_strings = off;")
        .await
        .expect("disable standard_conforming_strings");
    assert_eq!(
        conn.server_parameters()
            .get("standard_conforming_strings")
            .map(String::as_str),
        Some("off")
    );
    let scs_started = Instant::now();
    let scs_result = conn
        .execute_with_mode(
            "SELECT 'a\\'b' AS s, $p AS v",
            &params_p7(),
            ResultMode::Rows,
        )
        .await
        .expect("execute scs=off query with a rewritten trailing parameter");
    eprintln!(
        "[live] Apache AGE standard_conforming_strings=off execute took {:?}",
        scs_started.elapsed()
    );
    assert_eq!(scs_result.row_count(), 1);
    let rows = scs_result.result_rows.as_ref().expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("a'b".into()));
    assert_eq!(rows[0][1], ResultValue::Int(7));

    // With scs=off the `;` is inside the string, so the multi-statement guard
    // must not split it (the old scs=on splitter rejected this as two commands).
    let semicolon_started = Instant::now();
    let semicolon_result = conn
        .execute_with_mode(
            "SELECT 'a\\';b' AS s, $p AS v",
            &params_p7(),
            ResultMode::Rows,
        )
        .await
        .expect("scs=off string with a semicolon must stay one statement");
    eprintln!(
        "[live] Apache AGE scs=off semicolon-in-string execute took {:?}",
        semicolon_started.elapsed()
    );
    assert_eq!(semicolon_result.row_count(), 1);
    let rows = semicolon_result
        .result_rows
        .as_ref()
        .expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("a';b".into()));
    assert_eq!(rows[0][1], ResultValue::Int(7));

    // N'...' follows the same `standard_conforming_strings` rule as '...'.
    let national_started = Instant::now();
    let national_result = conn
        .execute_with_mode(
            "SELECT N'a\\'b' AS s, $p AS v",
            &params_p7(),
            ResultMode::Rows,
        )
        .await
        .expect("execute scs=off national string with an escaped quote");
    eprintln!(
        "[live] Apache AGE scs=off N'...' execute took {:?}",
        national_started.elapsed()
    );
    assert_eq!(national_result.row_count(), 1);
    let rows = national_result
        .result_rows
        .as_ref()
        .expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("a'b".into()));
    assert_eq!(rows[0][1], ResultValue::Int(7));

    // A semicolon inside the escaped quote stays inside the N'...' literal, so
    // the multi-statement guard must see exactly one statement.
    let national_semicolon_started = Instant::now();
    let national_semicolon_result = conn
        .execute_with_mode(
            "SELECT N'a\\';b' AS s, $p AS v",
            &params_p7(),
            ResultMode::Rows,
        )
        .await
        .expect("scs=off N'...' string with a semicolon must stay one statement");
    eprintln!(
        "[live] Apache AGE scs=off N'...' semicolon execute took {:?}",
        national_semicolon_started.elapsed()
    );
    assert_eq!(national_semicolon_result.row_count(), 1);
    let rows = national_semicolon_result
        .result_rows
        .as_ref()
        .expect("rows mode result");
    assert_eq!(rows[0][0], ResultValue::Str("a';b".into()));
    assert_eq!(rows[0][1], ResultValue::Int(7));
    conn.execute_simple("SET standard_conforming_strings = on;")
        .await
        .expect("restore standard_conforming_strings");

    let cleanup = Instant::now();
    let _ = conn
        .execute_simple("SELECT * FROM ag_catalog.drop_graph('zz_flex3_graph', true);")
        .await;
    eprintln!(
        "[live] Apache AGE test cleanup took {:?}",
        cleanup.elapsed()
    );
}

#[tokio::test]
async fn live_postgres_guards_reject_copy_and_fail_closed_on_read_only() {
    let parsed = match ParsedUri::parse(PG19_URI) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[SKIP] invalid PostgreSQL 19 URI: {error}");
            return;
        }
    };
    let mut conn = match PostgresConnection::connect(&parsed).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] Live PostgreSQL 19 unavailable on 127.0.0.1:5456: {error}");
            return;
        }
    };

    let copy_started = Instant::now();
    let copy_error = conn
        .execute("COPY zz_flex3_person TO STDOUT", &HashMap::new())
        .await
        .expect_err("COPY ... TO STDOUT must be refused before sending");
    eprintln!(
        "[live] PostgreSQL 19 COPY TO STDOUT guard took {:?}: {copy_error}",
        copy_started.elapsed()
    );
    assert_eq!(
        copy_error.code(),
        ErrorCode::UnsupportedFeature,
        "{copy_error}"
    );
    assert!(
        copy_error.to_string().contains("TO STDOUT"),
        "unexpected COPY error: {copy_error}"
    );

    let stdin_started = Instant::now();
    let stdin_error = conn
        .execute("COPY zz_flex3_missing FROM STDIN", &HashMap::new())
        .await
        .expect_err("COPY ... FROM STDIN must be refused before sending");
    eprintln!(
        "[live] PostgreSQL 19 COPY FROM STDIN guard took {:?}: {stdin_error}",
        stdin_started.elapsed()
    );
    assert_eq!(
        stdin_error.code(),
        ErrorCode::UnsupportedFeature,
        "{stdin_error}"
    );
    assert!(
        stdin_error.to_string().contains("FROM STDIN"),
        "unexpected COPY error: {stdin_error}"
    );

    let unterminated_started = Instant::now();
    let unterminated_error = conn
        .execute("SELECT 'unterminated", &HashMap::new())
        .await
        .expect_err("unterminated SQL must fail closed on a writable connection");
    eprintln!(
        "[live] PostgreSQL 19 writable unterminated guard took {:?}: {unterminated_error}",
        unterminated_started.elapsed()
    );
    assert_eq!(
        unterminated_error.code(),
        ErrorCode::UnterminatedQueryText,
        "{unterminated_error}"
    );
    match &unterminated_error {
        NetError::UnterminatedQueryText(message) => {
            assert!(message.contains("unterminated string literal"), "{message}");
            assert!(message.contains("byte offset 7"), "{message}");
        }
        other => panic!("unexpected unterminated error: {other}"),
    }

    let read_only = match PostgresConnection::connect_with_tls_age_and_read_only(
        &parsed,
        &TlsOptions::new(),
        false,
        true,
    )
    .await
    {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] read-only PostgreSQL 19 unavailable: {error}");
            return;
        }
    };

    let mut read_only = read_only;
    let do_started = Instant::now();
    let do_error = read_only
        .execute("DO $$ BEGIN PERFORM 1; END $$", &HashMap::new())
        .await
        .expect_err("DO must be refused on a read-only connection");
    eprintln!(
        "[live] PostgreSQL 19 read-only DO guard took {:?}: {do_error}",
        do_started.elapsed()
    );
    assert_eq!(do_error.code(), ErrorCode::ReadOnlyViolation, "{do_error}");
    assert!(do_error.to_string().contains("DO statements"), "{do_error}");

    for (statement, construct, offset) in [
        ("SELECT 'unterminated", "unterminated string literal", 7),
        ("SELECT 1 /* unterminated", "unterminated block comment", 9),
    ] {
        let started = Instant::now();
        let error = read_only
            .execute(statement, &HashMap::new())
            .await
            .expect_err("unterminated SQL must fail closed on a read-only connection");
        eprintln!(
            "[live] PostgreSQL 19 read-only unterminated guard for {statement:?} took {:?}: {error}",
            started.elapsed()
        );
        assert_eq!(
            error.code(),
            ErrorCode::UnterminatedQueryText,
            "unexpected unterminated error for {statement:?}: {error}"
        );
        match &error {
            NetError::UnterminatedQueryText(message) => {
                assert!(message.contains(construct), "{message}");
                assert!(
                    message.contains(&format!("byte offset {offset}")),
                    "{message}"
                );
            }
            other => panic!("unexpected unterminated error for {statement:?}: {other}"),
        }
    }
}

#[tokio::test]
async fn live_age_guards_reject_copy_and_fail_closed_on_read_only() {
    let parsed = match ParsedUri::parse(AGE_URI) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("[SKIP] invalid Apache AGE URI: {error}");
            return;
        }
    };
    let mut conn = match PostgresConnection::connect_with_age(&parsed, true).await {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] Live Apache AGE unavailable on 127.0.0.1:5455: {error}");
            return;
        }
    };

    let copy_started = Instant::now();
    let copy_error = conn
        .execute("COPY zz_flex3_person TO STDOUT", &HashMap::new())
        .await
        .expect_err("COPY ... TO STDOUT must be refused before sending");
    eprintln!(
        "[live] Apache AGE COPY TO STDOUT guard took {:?}: {copy_error}",
        copy_started.elapsed()
    );
    assert_eq!(
        copy_error.code(),
        ErrorCode::UnsupportedFeature,
        "{copy_error}"
    );
    assert!(
        copy_error.to_string().contains("TO STDOUT"),
        "unexpected COPY error: {copy_error}"
    );

    let stdin_started = Instant::now();
    let stdin_error = conn
        .execute("COPY zz_flex3_missing FROM STDIN", &HashMap::new())
        .await
        .expect_err("COPY ... FROM STDIN must be refused before sending");
    eprintln!(
        "[live] Apache AGE COPY FROM STDIN guard took {:?}: {stdin_error}",
        stdin_started.elapsed()
    );
    assert_eq!(
        stdin_error.code(),
        ErrorCode::UnsupportedFeature,
        "{stdin_error}"
    );
    assert!(
        stdin_error.to_string().contains("FROM STDIN"),
        "unexpected COPY error: {stdin_error}"
    );

    let mut read_only = match PostgresConnection::connect_with_tls_age_and_read_only(
        &parsed,
        &TlsOptions::new(),
        true,
        true,
    )
    .await
    {
        Ok(conn) => conn,
        Err(error) => {
            eprintln!("[SKIP] read-only Apache AGE unavailable: {error}");
            return;
        }
    };

    let do_started = Instant::now();
    let do_error = read_only
        .execute("DO $$ BEGIN PERFORM 1; END $$", &HashMap::new())
        .await
        .expect_err("DO must be refused on a read-only connection");
    eprintln!(
        "[live] Apache AGE read-only DO guard took {:?}: {do_error}",
        do_started.elapsed()
    );
    assert_eq!(do_error.code(), ErrorCode::ReadOnlyViolation, "{do_error}");
    assert!(do_error.to_string().contains("DO statements"), "{do_error}");

    for (statement, construct, offset) in [
        ("SELECT 'unterminated", "unterminated string literal", 7),
        ("SELECT 1 /* unterminated", "unterminated block comment", 9),
    ] {
        let started = Instant::now();
        let error = read_only
            .execute(statement, &HashMap::new())
            .await
            .expect_err("unterminated SQL must fail closed on a read-only connection");
        eprintln!(
            "[live] Apache AGE read-only unterminated guard for {statement:?} took {:?}: {error}",
            started.elapsed()
        );
        assert_eq!(
            error.code(),
            ErrorCode::UnterminatedQueryText,
            "unexpected unterminated error for {statement:?}: {error}"
        );
        match &error {
            NetError::UnterminatedQueryText(message) => {
                assert!(message.contains(construct), "{message}");
                assert!(
                    message.contains(&format!("byte offset {offset}")),
                    "{message}"
                );
            }
            other => panic!("unexpected unterminated error for {statement:?}: {other}"),
        }
    }
}
