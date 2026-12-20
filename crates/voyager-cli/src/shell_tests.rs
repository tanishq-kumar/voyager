use super::*;
use crate::OutputFormat;
use crate::output::{ColorChoice, OutputSettings};
use reedline::{HistoryItem, SearchDirection, SearchQuery, ValidationResult};
use voyager_drivers::{AsyncConnection as _, ResultValue};
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::builder::QueryBuilder;

fn call_union_spec_json() -> String {
    fn branch(value: i64) -> QueryBuilder {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(LiteralValue::Int64(value));
        builder.r#return().select_expr(literal, Some("v"));
        builder
    }

    let mut body = branch(1);
    body.union_all(branch(2));
    let mut query = QueryBuilder::new();
    query.call_subquery(body, Vec::new());
    query.r#return().field("v", "", None::<&str>);
    let (arena, root) = query.build();
    voyager_ogm::spec_export::spec_from_ast(&arena, root)
        .expect("export union-in-call query spec")
        .to_json_value()
        .to_string()
}

fn test_out() -> OutputWriter {
    OutputWriter::new(OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Never,
        true,
        false,
        true,
        Some(false),
    ))
}

fn interactive_out(color: bool) -> OutputWriter {
    output_with(true, color)
}

fn output_with(stdout_tty: bool, color: bool) -> OutputWriter {
    let mut settings = OutputSettings::resolve(
        OutputFormat::Text,
        if color {
            ColorChoice::Always
        } else {
            ColorChoice::Never
        },
        true,
        false,
        true,
        Some(color),
    );
    settings.stdout_tty = stdout_tty;
    OutputWriter::new(settings)
}

fn session_out(quiet: bool, format: OutputFormat, stdout_tty: bool, color: bool) -> OutputWriter {
    let mut settings = OutputSettings::resolve(
        format,
        if color {
            ColorChoice::Always
        } else {
            ColorChoice::Never
        },
        false,
        false,
        quiet,
        Some(color),
    );
    settings.stdout_tty = stdout_tty;
    OutputWriter::new(settings)
}

fn session_dialect(dialect: DialectConfig) -> Arc<RwLock<DialectConfig>> {
    Arc::new(RwLock::new(dialect))
}

#[test]
fn statement_terminator_ignores_strings_comments_and_dollar_quotes() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    assert!(statement_terminated("RETURN 1;", cypher));
    assert!(statement_terminated("RETURN 1;   ", cypher));
    assert!(statement_terminated("RETURN 1; // done", cypher));
    assert!(statement_terminated("RETURN 1; /* done */", cypher));
    assert!(!statement_terminated("RETURN ';'", cypher));
    assert!(!statement_terminated(
        "MATCH (n) WHERE n.name = 'x;",
        cypher
    ));
    assert!(!statement_terminated(
        "RETURN 1 // ; not a terminator",
        cypher
    ));
    assert!(!statement_terminated("/* ; */ RETURN 1", cypher));
    assert!(!statement_terminated("RETURN 1", cypher));
    assert!(statement_terminated(
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype);",
        DialectConfig::sql_postgres_age(true)
    ));
}

#[test]
fn dollar_quote_scanner_matches_the_opening_tag_and_identifier_dollars() {
    let sql = DialectConfig::SQL_POSTGRES;
    assert!(statement_terminated("SELECT $$a$x$b$$ AS v;", sql));
    assert_eq!(
        strip_terminator("SELECT $$a$x$;$$ AS v;", sql),
        "SELECT $$a$x$;$$ AS v"
    );
    assert!(!statement_terminated("SELECT $tag$..$other$..$tag$", sql));
    assert!(statement_terminated("SELECT $tag$..$other$..$tag$;", sql));
    assert_eq!(statement_count("SELECT $$a$x$b$$ AS v", sql), 1);
    assert!(!statement_terminated("RETURN foo$tag$bar", sql));
    assert!(statement_terminated("RETURN foo$tag$bar;", sql));
    assert_eq!(statement_count("RETURN foo$tag$bar", sql), 1);
}

#[test]
fn scanner_handles_escape_strings_and_nested_block_comments() {
    let sql = DialectConfig::SQL_POSTGRES;
    assert!(statement_terminated(r"SELECT E'a\';';", sql));
    assert!(statement_terminated(
        "SELECT 1 /* outer /* inner */ still outer */;",
        sql
    ));
    assert!(!statement_terminated(
        "SELECT 1 /* outer /* inner */ still outer */",
        sql
    ));
}

#[test]
fn scanner_counts_top_level_statements_and_ignores_trailing_comments() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    assert_eq!(statement_count("SELECT 1; SELECT 2", cypher), 2);
    assert_eq!(statement_count("SELECT 1; // trailing", cypher), 1);
    assert_eq!(statement_count("SELECT 1; /* trailing */", cypher), 1);
    assert_eq!(statement_count("// only a comment\n;", cypher), 0);
    assert_eq!(statement_count("SELECT 1;; SELECT 2;", cypher), 2);
    let sql = DialectConfig::SQL_POSTGRES;
    assert_eq!(statement_count("SELECT 1; -- trailing", sql), 1);
    assert_eq!(statement_count("-- only a comment\n;", sql), 0);
}

#[test]
fn strip_terminator_removes_only_the_submitting_semicolon() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    assert_eq!(strip_terminator("RETURN 1;", cypher), "RETURN 1");
    assert_eq!(
        strip_terminator("RETURN 1; // done", cypher),
        "RETURN 1 // done"
    );
    assert_eq!(strip_terminator("RETURN ';';", cypher), "RETURN ';'");
    let age = DialectConfig::sql_postgres_age(true);
    assert_eq!(
        strip_terminator(
            "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype);",
            age
        ),
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype)"
    );
}

#[test]
fn cypher_double_dash_is_an_operator_not_a_line_comment() {
    for dialect in [
        DialectConfig::CYPHER_NEO4J,
        DialectConfig::CYPHER_MEMGRAPH,
        DialectConfig::CYPHER_FALKORDB,
    ] {
        assert!(statement_terminated("MATCH (a)--(b) RETURN a;", dialect));
        assert!(!statement_terminated("MATCH (a)--(b) RETURN a", dialect));
        assert_eq!(
            strip_terminator("MATCH (a)--(b) RETURN a;", dialect),
            "MATCH (a)--(b) RETURN a"
        );
    }
    let sql = DialectConfig::SQL_POSTGRES;
    assert!(!statement_terminated("SELECT 1 -- ; still a comment", sql));
    assert!(statement_terminated("SELECT 1; -- trailing", sql));
}

#[test]
fn shell_dialect_maps_every_protocol_dialect_product_and_scs_arm() {
    use voyager_drivers::DatabaseProtocol as P;

    let cases = [
        (
            P::Postgres,
            "cypher",
            false,
            None,
            true,
            DialectConfig::sql_postgres(true),
        ),
        (
            P::Postgres,
            "sql_pgq",
            false,
            None,
            false,
            DialectConfig::sql_postgres(false),
        ),
        (
            P::Postgres,
            "iso_gql",
            false,
            None,
            true,
            DialectConfig::sql_postgres(true),
        ),
        (
            P::Postgres,
            "age",
            true,
            None,
            true,
            DialectConfig::sql_postgres_age(true),
        ),
        (
            P::Postgres,
            "age",
            true,
            None,
            false,
            DialectConfig::sql_postgres_age(false),
        ),
        (
            P::Postgres,
            "iso_gql",
            true,
            None,
            false,
            DialectConfig::sql_postgres_age(false),
        ),
        (
            P::DuckDb,
            "cypher",
            false,
            None,
            true,
            DialectConfig::SQL_DUCKDB,
        ),
        (
            P::DuckDb,
            "duck_pgq",
            false,
            None,
            true,
            DialectConfig::SQL_DUCKPGQ,
        ),
        (
            P::DuckDb,
            "duckpgq",
            false,
            None,
            true,
            DialectConfig::SQL_DUCKPGQ,
        ),
        (
            P::Redis,
            "cypher",
            false,
            None,
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Redis,
            "iso_gql",
            false,
            None,
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Bolt,
            "iso_gql",
            false,
            None,
            true,
            DialectConfig::ISO_GQL,
        ),
        (P::Bolt, "gql", false, None, true, DialectConfig::ISO_GQL),
        (
            P::Bolt,
            "memgraph",
            false,
            Some("Neo4j"),
            true,
            DialectConfig::CYPHER_MEMGRAPH,
        ),
        (
            P::Bolt,
            "falkordb",
            false,
            Some("Neo4j"),
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Bolt,
            "falkor",
            false,
            Some("Neo4j"),
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Bolt,
            "cypher",
            false,
            Some("Memgraph/2.20.0"),
            true,
            DialectConfig::CYPHER_MEMGRAPH,
        ),
        (
            P::Bolt,
            "cypher",
            false,
            Some("FalkorDB"),
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Bolt,
            "  Cypher ",
            false,
            Some("Neo4j/5.26.0"),
            true,
            DialectConfig::CYPHER_NEO4J,
        ),
        (
            P::Bolt,
            "cypher",
            false,
            None,
            true,
            DialectConfig::CYPHER_NEO4J,
        ),
        (
            P::Bolt,
            "cypher_25",
            false,
            Some("Memgraph"),
            true,
            DialectConfig::CYPHER_NEO4J,
        ),
    ];
    for (protocol, dialect, age, product, scs, expected) in cases {
        assert_eq!(
            shell_dialect_for(protocol, dialect, age, product, scs),
            expected,
            "{protocol:?} {dialect} age={age} product={product:?} scs={scs}"
        );
    }
}

#[test]
fn age_iso_gql_override_is_ignored_so_a_dollar_quoted_body_is_one_statement() {
    let dialect = shell_dialect_for(
        voyager_drivers::DatabaseProtocol::Postgres,
        "iso_gql",
        true,
        None,
        true,
    );
    assert_eq!(dialect, DialectConfig::sql_postgres_age(true));
    let statement = "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n; $$) AS (n agtype);";
    assert_eq!(statement_count(statement, dialect), 1);
    assert!(statement_terminated(statement, dialect));
}

#[test]
fn standard_conforming_strings_reload_trigger_follows_set_and_transaction_keywords() {
    let sql = DialectConfig::SQL_POSTGRES;
    for text in [
        "SET standard_conforming_strings = off;",
        "  set standard_conforming_strings = off;",
        "-- comment\nRESET standard_conforming_strings;",
        "/* c */ COMMIT;",
        "ROLLBACK;",
        "ABORT;",
        "END;",
        "DISCARD ALL;",
        "  discard all;",
        "SELECT set_config('standard_conforming_strings', 'off', false);",
        "SELECT SET_CONFIG('standard_conforming_strings', 'off', false);",
        "SELECT pg_catalog.set_config('standard_conforming_strings', 'off', false);",
    ] {
        assert!(
            should_reload_standard_conforming_strings(text, sql),
            "{text:?} must trigger a re-read"
        );
    }
    for text in [
        "SELECT 1;",
        "BEGIN;",
        "CREATE TABLE t (id int);",
        "SETTING up;",
        "SELECT 'set_config' AS x;",
        "SELECT \"set_config\" FROM t;",
        "-- set_config in a comment\nSELECT 1;",
    ] {
        assert!(
            !should_reload_standard_conforming_strings(text, sql),
            "{text:?} must not trigger a re-read"
        );
    }
}

#[test]
fn connection_level_failures_trigger_a_session_settings_reload() {
    use voyager_drivers::NetError;

    for error in [
        NetError::ConnectionFailed("reset by peer".into()),
        NetError::Closed("connection closed".into()),
        NetError::IoError(std::io::Error::other("socket")),
        NetError::ProtocolError("framing".into()),
        NetError::TlsError("handshake".into()),
    ] {
        assert!(is_connection_level_error(&error), "{error:?}");
    }
    for error in [
        NetError::ExecutionError("syntax error".into()),
        NetError::DatabaseError(Box::new(voyager_drivers::DatabaseErrorDetails::new(
            "bad query",
        ))),
        NetError::Timeout("query timeout".into()),
        NetError::Cancelled("by user".into()),
        NetError::PoolExhausted("waiting".into()),
        NetError::AuthenticationFailed("bad password".into()),
    ] {
        assert!(!is_connection_level_error(&error), "{error:?}");
    }
}

#[test]
fn profile_labels_the_lexer_rules_in_use() {
    assert_eq!(
        lexer_label(DialectConfig::SQL_POSTGRES),
        "postgresql (standard_conforming_strings on)"
    );
    assert_eq!(
        lexer_label(DialectConfig::SQL_POSTGRES_SCS_OFF),
        "postgresql (standard_conforming_strings off)"
    );
    assert_eq!(
        lexer_label(DialectConfig::sql_postgres_age(true)),
        "apache age (standard_conforming_strings on)"
    );
    assert_eq!(
        lexer_label(DialectConfig::sql_postgres_age(false)),
        "apache age (standard_conforming_strings off)"
    );
    assert_eq!(lexer_label(DialectConfig::SQL_DUCKDB), "duckdb");
    assert_eq!(lexer_label(DialectConfig::CYPHER_FALKORDB), "falkordb");
    assert_eq!(lexer_label(DialectConfig::ISO_GQL), "iso_gql");
    assert_eq!(lexer_label(DialectConfig::CYPHER_NEO4J), "cypher");
    assert_eq!(lexer_label(DialectConfig::CYPHER_MEMGRAPH), "cypher");
}

#[test]
fn explicit_falkordb_dialect_wins_over_the_neo4j_server_product() {
    let dialect = shell_dialect_for(
        voyager_drivers::DatabaseProtocol::Bolt,
        "falkordb",
        false,
        Some("Neo4j/5.26.0"),
        true,
    );
    assert_eq!(dialect, DialectConfig::CYPHER_FALKORDB);
    assert_ne!(dialect, DialectConfig::CYPHER_NEO4J);
    let alias = shell_dialect_for(
        voyager_drivers::DatabaseProtocol::Bolt,
        "falkor",
        false,
        Some("Neo4j"),
        true,
    );
    assert_eq!(alias, DialectConfig::CYPHER_FALKORDB);
    let inferred = shell_dialect_for(
        voyager_drivers::DatabaseProtocol::Bolt,
        "cypher",
        false,
        Some("Neo4j/5.26.0"),
        true,
    );
    assert_eq!(inferred, DialectConfig::CYPHER_NEO4J);
}

#[test]
fn statement_buffer_uses_the_current_session_dialect() {
    let mut buffer = StatementBuffer::new(DialectConfig::SQL_POSTGRES);
    assert!(buffer.push(r"SELECT 'a\'' AS x;").is_none());
    buffer.clear();
    buffer.set_dialect(DialectConfig::SQL_POSTGRES_SCS_OFF);
    assert_eq!(
        buffer.push(r"SELECT 'a\'' AS x;").as_deref(),
        Some(r"SELECT 'a\'' AS x")
    );
}

#[test]
fn non_breaking_space_terminates_only_where_it_is_whitespace() {
    for sql in [
        DialectConfig::SQL_POSTGRES,
        DialectConfig::SQL_POSTGRES_SCS_OFF,
        DialectConfig::sql_postgres_age(true),
        DialectConfig::CYPHER_FALKORDB,
    ] {
        assert!(
            !statement_terminated("SELECT 1;\u{00a0}", sql),
            "{sql:?} must not accept NBSP as whitespace"
        );
    }
    for cypher in [
        DialectConfig::CYPHER_NEO4J,
        DialectConfig::CYPHER_MEMGRAPH,
        DialectConfig::ISO_GQL,
    ] {
        assert!(
            statement_terminated("RETURN 1;\u{00a0}", cypher),
            "{cypher:?} treats NBSP as whitespace"
        );
    }
}

#[test]
fn block_comments_follow_each_engines_nesting_rule() {
    for sql in [DialectConfig::SQL_POSTGRES, DialectConfig::SQL_DUCKDB] {
        assert!(!statement_terminated("SELECT 1 /* a /* b */ ;", sql));
        assert!(statement_terminated("SELECT 1 /* a /* b */ */;", sql));
    }
    for cypher in [
        DialectConfig::CYPHER_NEO4J,
        DialectConfig::CYPHER_MEMGRAPH,
        DialectConfig::CYPHER_FALKORDB,
        DialectConfig::ISO_GQL,
    ] {
        assert!(statement_terminated("SELECT 1 /* a /* b */ ;", cypher));
    }
}

#[test]
fn postgres_string_prefixes_and_standard_conforming_strings_decide_escapes() {
    let scs_on = DialectConfig::SQL_POSTGRES;
    let scs_off = DialectConfig::SQL_POSTGRES_SCS_OFF;
    assert!(statement_terminated(r"SELECT E'a\';';", scs_on));
    assert!(statement_terminated(r"SELECT E'a\';';", scs_off));
    assert!(statement_terminated(r"SELECT 'a\';';", scs_off));
    assert!(!statement_terminated(r"SELECT 'a\';';", scs_on));
    for prefixed in [
        "SELECT U&'d\\0061t\\+000061';",
        "SELECT B'1010';",
        "SELECT X'1f';",
        "SELECT N'text';",
    ] {
        assert!(statement_terminated(prefixed, scs_on), "{prefixed}");
    }
}

#[test]
fn unterminated_constructs_are_never_complete() {
    let sql = DialectConfig::SQL_POSTGRES;
    for text in [
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT $$unterminated",
        "SELECT /* unterminated",
    ] {
        assert!(!statement_terminated(text, sql), "{text}");
    }
    let cypher = DialectConfig::CYPHER_NEO4J;
    for text in [
        "RETURN 'unterminated",
        "RETURN \"unterminated",
        "RETURN `unterminated",
        "RETURN /* unterminated",
    ] {
        assert!(!statement_terminated(text, cypher), "{text}");
    }
}

fn validator_complete(dialect: DialectConfig, text: &str) -> bool {
    let validator = StatementValidator::new(session_dialect(dialect));
    matches!(validator.validate(text), ValidationResult::Complete)
}

#[test]
fn statement_validator_submits_empty_meta_and_complete_statements() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    assert!(validator_complete(cypher, ""));
    assert!(validator_complete(cypher, "   \n\t"));
    assert!(validator_complete(cypher, ":help"));
    assert!(validator_complete(cypher, "  :begin"));
    assert!(validator_complete(cypher, ":nope"));
    assert!(validator_complete(cypher, "RETURN 1;"));
    assert!(validator_complete(cypher, "MATCH (n)\nRETURN n;"));
    assert!(!validator_complete(cypher, "RETURN 1"));
    assert!(!validator_complete(cypher, "MATCH (n)\nRETURN n"));
    assert!(!validator_complete(cypher, "RETURN 1\n"));
}

#[test]
fn statement_validator_keeps_strings_comments_and_quotes_open() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    for text in [
        "RETURN 'unterminated",
        "RETURN \"unterminated",
        "RETURN `unterminated",
        "RETURN /* unterminated",
        "RETURN ';'",
        "RETURN 'a; b'",
        "RETURN // ; comment",
    ] {
        assert!(!validator_complete(cypher, text), "{text}");
    }
    assert!(validator_complete(cypher, "RETURN ';';"));
    assert!(validator_complete(cypher, "RETURN 1; // trailing"));

    let sql = DialectConfig::SQL_POSTGRES;
    for text in [
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT $$unterminated",
        "SELECT /* unterminated",
        "SELECT ';'",
        "SELECT $$a; b$$",
        "SELECT 1 -- ; still a comment",
    ] {
        assert!(!validator_complete(sql, text), "{text}");
    }
    assert!(validator_complete(sql, "SELECT ';';"));
    assert!(validator_complete(sql, "SELECT 1; -- trailing"));
}

#[test]
fn statement_validator_follows_each_dialect_lexical_rules() {
    for cypher in [
        DialectConfig::CYPHER_NEO4J,
        DialectConfig::CYPHER_MEMGRAPH,
        DialectConfig::CYPHER_FALKORDB,
    ] {
        assert!(
            validator_complete(cypher, "MATCH (a)--(b) RETURN a;"),
            "{cypher:?}"
        );
        assert!(
            !validator_complete(cypher, "RETURN 1 // ; still a comment"),
            "{cypher:?}"
        );
        assert!(
            validator_complete(cypher, "RETURN 1 /* a /* b */ ;"),
            "{cypher:?}"
        );
    }
    let gql = DialectConfig::ISO_GQL;
    assert!(!validator_complete(gql, "MATCH (a)--(b) RETURN a;"));
    assert!(!validator_complete(gql, "RETURN 1 // ; still a comment"));
    assert!(!validator_complete(gql, "RETURN 1 -- ; still a comment"));
    assert!(validator_complete(gql, "RETURN 1; -- trailing"));
    assert!(validator_complete(gql, "RETURN 1 /* a /* b */ ;"));
    assert!(validator_complete(gql, "RETURN 'it''s;';"));
    assert!(validator_complete(
        DialectConfig::CYPHER_NEO4J,
        "RETURN 1 // no CR\rRETURN 2;"
    ));
    assert!(!validator_complete(
        DialectConfig::CYPHER_FALKORDB,
        "RETURN 1 // no CR\rRETURN 2;"
    ));
    for sql in [
        DialectConfig::SQL_POSTGRES,
        DialectConfig::SQL_DUCKDB,
        DialectConfig::sql_postgres_age(true),
    ] {
        assert!(
            !validator_complete(sql, "SELECT 1 -- ; still a comment"),
            "{sql:?}"
        );
        assert!(
            !validator_complete(sql, "SELECT 1 /* a /* b */ ;"),
            "{sql:?}"
        );
    }
    assert!(validator_complete(
        DialectConfig::SQL_POSTGRES,
        "SELECT 1 /* a /* b */ */;"
    ));
    assert!(!validator_complete(
        DialectConfig::SQL_POSTGRES,
        r"SELECT 'a\';';"
    ));
    assert!(validator_complete(
        DialectConfig::SQL_POSTGRES_SCS_OFF,
        r"SELECT 'a\';';"
    ));
    let age = DialectConfig::sql_postgres_age(true);
    assert!(validator_complete(
        age,
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype);"
    ));
    assert!(!validator_complete(
        age,
        "SELECT * FROM cypher('g', $$ RETURN 1; $$) AS (x agtype)"
    ));
    assert!(!validator_complete(DialectConfig::SQL_DUCKDB, "SELECT 1"));
}

#[test]
fn terminal_protocols_are_disabled_for_dumb_and_unset_term() {
    use std::ffi::OsStr;
    assert!(!terminal_protocols_supported(None));
    assert!(!terminal_protocols_supported(Some(OsStr::new(""))));
    assert!(!terminal_protocols_supported(Some(OsStr::new("dumb"))));
    assert!(!terminal_protocols_supported(Some(OsStr::new("DUMB"))));
    assert!(terminal_protocols_supported(Some(OsStr::new(
        "xterm-256color"
    ))));
    assert!(terminal_protocols_supported(Some(OsStr::new("vt100"))));
}

#[test]
fn shell_prompt_multiline_indicator_aligns_under_the_primary_indicator() {
    let prompt = ShellPrompt {
        label: "voyager[default:bolt]".to_string(),
    };
    let indicator = prompt.render_prompt_multiline_indicator();
    assert!(indicator.ends_with("... "), "{indicator:?}");
    assert_eq!(
        indicator.find("..."),
        Some("voyager[default:bolt]".len()),
        "{indicator:?}"
    );
}

#[test]
fn crlf_line_endings_follow_the_dialect_comment_rules() {
    let sql = DialectConfig::SQL_POSTGRES;
    assert!(statement_terminated("SELECT 1; -- comment\r\n", sql));
    assert!(!statement_terminated("SELECT 1 -- comment ;\r\n", sql));
    assert!(statement_terminated("SELECT 1 -- comment\r\n;", sql));
    let cypher = DialectConfig::CYPHER_NEO4J;
    assert!(statement_terminated("MATCH (a)--(b)\r\nRETURN a;", cypher));
    assert!(statement_terminated("RETURN 1; // comment\r\n", cypher));
    // A bare `\r` ends a `//` comment on Neo4j but not on FalkorDB, which is
    // the preset difference the bare-`bolt://` product mapping must preserve.
    let falkor = DialectConfig::CYPHER_FALKORDB;
    let car = "RETURN 1; // comment\rRETURN 1 AS x;";
    assert_eq!(statement_count(car, falkor), 1);
    assert_eq!(statement_count(car, cypher), 2);
}

#[test]
fn statement_buffer_accumulates_until_a_terminator() {
    let mut buffer = StatementBuffer::new(DialectConfig::CYPHER_NEO4J);
    assert_eq!(buffer.push("MATCH (n)"), None);
    assert_eq!(
        buffer.push("RETURN n.name;"),
        Some("MATCH (n)\nRETURN n.name".into())
    );
    assert!(buffer.is_empty());
    assert_eq!(buffer.push(";"), None);
    assert!(buffer.is_empty());
    assert_eq!(buffer.push("RETURN 1;"), Some("RETURN 1".into()));
}

#[test]
fn statement_buffer_uses_the_engine_lexical_rules() {
    let mut cypher_buffer = StatementBuffer::new(DialectConfig::CYPHER_NEO4J);
    assert_eq!(cypher_buffer.push("MATCH (a)--(b)"), None);
    assert_eq!(
        cypher_buffer.push("RETURN a;"),
        Some("MATCH (a)--(b)\nRETURN a".into())
    );

    let mut sql_buffer = StatementBuffer::new(DialectConfig::SQL_POSTGRES);
    assert_eq!(sql_buffer.push("SELECT E'a;"), None);
    assert_eq!(sql_buffer.push("b';"), Some("SELECT E'a;\nb'".into()));

    let mut dollar_buffer = StatementBuffer::new(DialectConfig::SQL_POSTGRES);
    assert_eq!(dollar_buffer.push("SELECT $$a;"), None);
    assert_eq!(dollar_buffer.push("b$$;"), Some("SELECT $$a;\nb$$".into()));
}

#[test]
fn buffered_statements_are_never_unterminated() {
    fn has_unterminated(text: &str, dialect: DialectConfig) -> bool {
        Lexer::new(text, dialect).any(|token| {
            matches!(
                token.kind,
                TokenKind::Error(
                    LexErrorKind::UnterminatedString
                        | LexErrorKind::UnterminatedQuotedIdent
                        | LexErrorKind::UnterminatedDollarQuote
                        | LexErrorKind::UnterminatedBlockComment
                )
            )
        })
    }

    let pieces = [
        "SELECT",
        " ",
        "1",
        ";",
        "'",
        "\"",
        "`",
        "$$",
        "/*",
        "*/",
        "--",
        "//",
        "\\",
        "\n",
        "\r\n",
        "é",
        "e\u{301}",
        "日本語",
        "\u{00a0}",
        "\u{200b}",
    ];
    let dialects = [
        DialectConfig::SQL_POSTGRES,
        DialectConfig::SQL_POSTGRES_SCS_OFF,
        DialectConfig::SQL_DUCKDB,
        DialectConfig::CYPHER_NEO4J,
        DialectConfig::CYPHER_MEMGRAPH,
        DialectConfig::CYPHER_FALKORDB,
        DialectConfig::ISO_GQL,
    ];
    let mut seed = 0x5eed_u64;
    for dialect in dialects {
        for _ in 0..250 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let length = (seed as usize % 12) + 1;
            let mut text = String::new();
            for _ in 0..length {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push_str(pieces[seed as usize % pieces.len()]);
            }
            let mut buffer = StatementBuffer::new(dialect);
            for line in text.split_inclusive('\n') {
                if let Some(statement) = buffer.push(line) {
                    assert!(
                        !has_unterminated(&statement, dialect),
                        "{dialect:?} returned unterminated statement {statement:?} from {text:?}"
                    );
                }
            }
        }
    }

    // Engine-complete text from the D1 (line comments), D2 (block-comment
    // nesting) and D3 (string prefixes and standard_conforming_strings) corpus:
    // every preset must submit exactly one non-empty statement.
    let complete = [
        (DialectConfig::SQL_POSTGRES, "SELECT 1 /* a /* b */ */;"),
        (DialectConfig::SQL_POSTGRES, "SELECT 1; -- trailing"),
        (DialectConfig::SQL_POSTGRES, r"SELECT 'a\' AS x;"),
        (DialectConfig::SQL_POSTGRES_SCS_OFF, r"SELECT 'a\'' AS x;"),
        (DialectConfig::SQL_POSTGRES_SCS_OFF, r"SELECT E'a\';';"),
        (DialectConfig::SQL_DUCKDB, "SELECT B'1010' AS x;"),
        (
            DialectConfig::sql_postgres_age(true),
            "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n; $$) AS (n agtype);",
        ),
        (DialectConfig::CYPHER_NEO4J, "MATCH (a)--(b) RETURN a;"),
        (DialectConfig::CYPHER_MEMGRAPH, "MATCH (a)--(b) RETURN a;"),
        (DialectConfig::CYPHER_FALKORDB, "MATCH (a)--(b) RETURN a;"),
        (
            DialectConfig::CYPHER_FALKORDB,
            "RETURN 1; // no CR\rRETURN 2;",
        ),
        (DialectConfig::CYPHER_NEO4J, "SELECT 1 /* a /* b */ ;"),
        (DialectConfig::CYPHER_NEO4J, r"RETURN 'a\'' AS x;"),
        (DialectConfig::ISO_GQL, "RETURN 1;"),
        (DialectConfig::ISO_GQL, "RETURN 1 /* a /* b */;"),
    ];
    for (dialect, text) in complete {
        let mut buffer = StatementBuffer::new(dialect);
        let statement = buffer
            .push(text)
            .unwrap_or_else(|| panic!("{dialect:?} did not submit complete text {text:?}"));
        assert!(!statement.trim().is_empty(), "{dialect:?} {text:?}");
        assert_eq!(
            statement_count(&statement, dialect),
            1,
            "{dialect:?} complete text {text:?} produced {statement:?}"
        );
        assert!(
            !has_unterminated(&statement, dialect),
            "{dialect:?} returned unterminated statement {statement:?}"
        );
    }
}

#[test]
fn every_meta_command_is_parsed() {
    assert_eq!(parse_command(":schema"), Some(ShellCommand::Schema));
    assert_eq!(parse_command(":labels"), Some(ShellCommand::Labels));
    assert_eq!(parse_command(":rels"), Some(ShellCommand::Rels));
    assert_eq!(parse_command(":indexes"), Some(ShellCommand::Indexes));
    assert_eq!(parse_command(":profile"), Some(ShellCommand::Profile));
    assert_eq!(
        parse_command(":format json"),
        Some(ShellCommand::Format(Some("json".into())))
    );
    assert_eq!(
        parse_command(":params {\"n\": 1}"),
        Some(ShellCommand::Params(Some("{\"n\": 1}".into())))
    );
    assert_eq!(parse_command(":begin"), Some(ShellCommand::Begin));
    assert_eq!(parse_command(":commit"), Some(ShellCommand::Commit));
    assert_eq!(parse_command(":rollback"), Some(ShellCommand::Rollback));
    assert_eq!(
        parse_command(":compile spec.json"),
        Some(ShellCommand::Compile("spec.json".into()))
    );
    assert_eq!(
        parse_command(":explain MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: false,
            query: "MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":explain --analyze MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: true,
            query: "MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":explain --analyzeXYZ MATCH (n) RETURN n"),
        Some(ShellCommand::Explain {
            analyze: false,
            query: "--analyzeXYZ MATCH (n) RETURN n".into()
        })
    );
    assert_eq!(
        parse_command(":schema extra"),
        Some(ShellCommand::Usage(
            ":schema does not take arguments; got `extra`".into()
        ))
    );
    assert_eq!(
        parse_command(":quit now"),
        Some(ShellCommand::Usage(
            ":quit does not take arguments; got `now`".into()
        ))
    );
    assert_eq!(
        parse_command(":timing on"),
        Some(ShellCommand::Timing(Some("on".into())))
    );
    assert_eq!(
        parse_command(":limit 0"),
        Some(ShellCommand::Limit(Some("0".into())))
    );
    assert_eq!(
        parse_command(":export out.csv"),
        Some(ShellCommand::Export("out.csv".into()))
    );
    assert_eq!(parse_command(":refresh"), Some(ShellCommand::Refresh));
    assert_eq!(parse_command(":help"), Some(ShellCommand::Help(None)));
    assert_eq!(
        parse_command(":help format"),
        Some(ShellCommand::Help(Some("format".into())))
    );
    assert_eq!(
        parse_command(":help :format"),
        Some(ShellCommand::Help(Some(":format".into())))
    );
    assert_eq!(
        parse_command(":help format extra"),
        Some(ShellCommand::Usage(
            ":help expects at most one command name; got `format extra`".into()
        ))
    );
    assert_eq!(parse_command(":quit"), Some(ShellCommand::Quit));
    assert_eq!(
        parse_command(":nope"),
        Some(ShellCommand::Unknown(":nope".into()))
    );
    assert_eq!(parse_command("RETURN 1;"), None);
}

#[test]
fn filtered_history_keeps_multiline_statements_as_one_entry_and_drops_credentials() {
    let mut history = FilteredHistory {
        inner: FileBackedHistory::new(10).expect("in-memory history"),
    };
    let safe = "MATCH (n)\nRETURN n.name;";
    let credential_line = "MATCH (n)\nWHERE n.password = 'hunter2'\nRETURN n;";
    let credential_params = ":params {\"token\": \"x\"}\nRETURN 1;";
    let credential_uri = "MATCH (n)\n// bolt://neo4j:secret@host:7687\nRETURN n;";
    for entry in [safe, credential_line, credential_params, credential_uri] {
        history
            .save(HistoryItem::from_command_line(entry))
            .expect("save history item");
    }
    let entries = history
        .search(SearchQuery::everything(SearchDirection::Forward, None))
        .expect("search history");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].command_line, safe);
    assert_eq!(entries[0].command_line.lines().count(), 2);
}

#[test]
fn history_filter_drops_credentials_but_keeps_queries() {
    assert!(should_record_history("MATCH (n:Person) RETURN n.name;"));
    assert!(should_record_history(":begin"));
    assert!(should_record_history(":params {\"n\": 1}"));
    assert!(should_record_history(
        "MATCH (n) WHERE n.bio CONTAINS 'password' RETURN n;"
    ));
    assert!(should_record_history(
        "RETURN 'https://example.com/path' AS url;"
    ));
    assert!(!should_record_history(
        ":connect bolt://neo4j:secret@host:7687"
    ));
    assert!(!should_record_history(
        "CREATE (n:User {password: 'x'}) RETURN n;"
    ));
    assert!(!should_record_history("CREATE (n:User {pwd: 'x'})"));
    assert!(!should_record_history(":params {\"api_key\": \"x\"}"));
    assert!(!should_record_history(":params {\"pwd\": \"hunter2\"}"));
    assert!(!should_record_history(":params {\"private\": true}"));
    assert!(!should_record_history(":params {\"key\": \"x\"}"));
    assert!(!should_record_history(":quit"));
    assert!(!should_record_history(":exit"));
    assert!(!should_record_history("  "));
}

#[test]
fn history_path_stays_under_the_data_directory() {
    let base = Path::new("/home/example/.local/share");
    assert_eq!(
        history_path(base, "default"),
        base.join("voyager").join("history-default.txt")
    );
    let parsed = ParsedUri::parse("bolt://neo4j:secret@example:7687").expect("uri");
    let key = history_key(None, &parsed, None);
    assert!(!key.contains("secret"));
    assert!(key.starts_with("default-"));
    let key = history_key(Some("my profile/one"), &parsed, None);
    assert!(key.starts_with("my_profile_one-"));
    let one = history_key(Some("local"), &parsed, Some(Path::new("/project/one")));
    let two = history_key(Some("local"), &parsed, Some(Path::new("/project/two")));
    assert_ne!(one, two);
    assert!(!one.contains("secret"));
}

#[cfg(unix)]
#[test]
fn history_file_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let base = std::env::temp_dir().join(format!("voyager-shell495-hist-{}", unique("h")));
    let path = history_path(&base, "test");
    let history = create_history(&path).expect("create history");
    let mode = fs::metadata(&path)
        .expect("history metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);
    drop(history);
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn completion_candidates_include_schema_and_meta_commands() {
    let data = CompletionData {
        labels: vec!["Person".into(), "Company".into()],
        relationship_types: vec!["WORKS_AT".into()],
        properties: vec!["name".into(), "age".into()],
        meta_commands: META_COMMANDS
            .iter()
            .map(|item| item.name.to_string())
            .collect(),
        params: vec!["limit".into()],
        keywords: vec!["MATCH".into(), "RETURN".into()],
    };
    assert_eq!(data.schema_matches("Per"), vec!["Person".to_string()]);
    assert_eq!(data.schema_matches("wor"), vec!["WORKS_AT".to_string()]);
    assert_eq!(data.schema_matches("na"), vec!["name".to_string()]);
    assert_eq!(data.meta_matches(":refr"), vec![":refresh".to_string()]);
}

#[test]
fn completer_returns_a_suggestion_span_and_value() {
    let data = CompletionData {
        labels: vec!["Person".into()],
        relationship_types: Vec::new(),
        properties: vec!["name".into()],
        meta_commands: META_COMMANDS
            .iter()
            .map(|item| item.name.to_string())
            .collect(),
        params: Vec::new(),
        keywords: vec!["MATCH".into(), "RETURN".into()],
    };
    let mut completer = ShellCompleter::new(
        Arc::new(RwLock::new(data)),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let suggestions = completer.complete("MATCH (n:Per", "MATCH (n:Per".len());
    assert_eq!(suggestions.len(), 1);
    assert_eq!(suggestions[0].value, "Person");
    assert_eq!(suggestions[0].span, Span::new(9, 12));
    let meta = completer.complete(":refr", 5);
    assert_eq!(meta[0].value, ":refresh");
    assert_eq!(meta[0].span, Span::new(0, 5));
}

#[test]
fn completer_suppresses_query_completions_inside_quoted_or_comment_tokens() {
    let data = CompletionData {
        labels: vec!["Person".into()],
        relationship_types: Vec::new(),
        properties: vec!["name".into()],
        meta_commands: META_COMMANDS
            .iter()
            .map(|item| item.name.to_string())
            .collect(),
        params: Vec::new(),
        keywords: vec!["MATCH".into(), "RETURN".into()],
    };
    let mut cypher = ShellCompleter::new(
        Arc::new(RwLock::new(data.clone())),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    for line in [
        "RETURN 'Per",
        "RETURN \"Per",
        "RETURN `Per",
        "RETURN /* Per",
        "RETURN // Per",
    ] {
        assert!(cypher.complete(line, line.len()).is_empty(), "{line:?}");
    }
    let ok = cypher.complete("RETURN n.na", "RETURN n.na".len());
    assert_eq!(ok[0].value, "name");

    let mut sql = ShellCompleter::new(
        Arc::new(RwLock::new(data)),
        session_dialect(DialectConfig::SQL_POSTGRES),
    );
    for line in [
        "SELECT 'Per",
        "SELECT \"Per",
        "SELECT $$Per",
        "SELECT /* Per",
        "SELECT -- Per",
    ] {
        assert!(sql.complete(line, line.len()).is_empty(), "{line:?}");
    }

    let mut dollar = ShellCompleter::new(
        Arc::new(RwLock::new(CompletionData {
            labels: vec!["Person".into()],
            relationship_types: Vec::new(),
            properties: Vec::new(),
            meta_commands: META_COMMANDS
                .iter()
                .map(|item| item.name.to_string())
                .collect(),
            params: Vec::new(),
            keywords: Vec::new(),
        })),
        session_dialect(DialectConfig::SQL_POSTGRES),
    );
    assert!(dollar.complete("SELECT $$Per", 12).is_empty());
}

fn completion_fixture() -> CompletionData {
    CompletionData {
        labels: vec!["Person".into(), "Company".into()],
        relationship_types: vec!["WORKS_AT".into(), "KNOWS".into()],
        properties: vec!["name".into(), "age".into()],
        meta_commands: META_COMMANDS
            .iter()
            .map(|command| command.name.to_string())
            .collect(),
        params: vec!["limit".into(), "name".into()],
        keywords: vec!["MATCH".into(), "MERGE".into(), "RETURN".into()],
    }
}

fn fixture_completer(dialect: DialectConfig) -> ShellCompleter {
    ShellCompleter::new(
        Arc::new(RwLock::new(completion_fixture())),
        session_dialect(dialect),
    )
}

#[test]
fn suggestions_complete_meta_commands_with_descriptions() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let all = completer.complete(":", 1);
    assert_eq!(all.len(), META_COMMANDS.len());
    assert!(
        all.iter()
            .all(|suggestion| suggestion.description.is_some())
    );
    let schema = all
        .iter()
        .find(|suggestion| suggestion.value == ":schema")
        .expect(":schema suggestion");
    assert_eq!(
        schema.description.as_deref(),
        Some("Print the cached live schema")
    );
    let timing = completer.complete(":ti", 3);
    assert_eq!(timing.len(), 1);
    assert_eq!(timing[0].value, ":timing");
    assert_eq!(
        timing[0].description.as_deref(),
        Some("Show or toggle per-query timing")
    );
    assert!(completer.complete(":zzz", 4).is_empty());

    let exact = completer.complete(":help", 5);
    assert_eq!(exact.len(), 1);
    assert_eq!(exact[0].value, ":help");
    assert_eq!(
        exact[0].description.as_deref(),
        Some("Show this help or details for one command")
    );
    assert!(!exact[0].append_whitespace);
    assert!(timing[0].append_whitespace);
    let exact_refresh = completer.complete(":auto-refresh", 13);
    assert_eq!(exact_refresh.len(), 1);
    assert_eq!(exact_refresh[0].value, ":auto-refresh");
    let quit_alias = completer.complete(":q", 2);
    assert_eq!(quit_alias.len(), 1);
    assert_eq!(quit_alias[0].value, ":quit");
}

#[test]
fn complete_meta_lines_submit_without_accepting_a_suggestion() {
    for line in [
        ":help",
        ":quit",
        ":q",
        ":auto-refresh",
        ":auto-refresh on",
        ":format json",
        ":help format",
        ":help :format",
        ":help ",
        ":auto-refresh ",
        ":format ",
        ":timing ",
        ":params ",
        ":limit ",
        ":explain ",
    ] {
        assert!(
            meta_line_submits_complete(line, false),
            "{line:?} should submit on Enter"
        );
    }
    for line in [
        ":he",
        ":format j",
        ":timing o",
        ":help bogus",
        ":zz",
        ":compile ",
        ":export ",
        "RETURN 1;",
    ] {
        assert!(
            !meta_line_submits_complete(line, false),
            "{line:?} should accept the highlighted suggestion or submit normally"
        );
    }
    for line in [":help ", ":timing ", ":format ", ":auto-refresh "] {
        assert!(
            !meta_line_submits_complete(line, true),
            "{line:?} should accept the selected argument after menu navigation"
        );
    }
}

#[test]
fn query_line_enter_accepts_selection_only_from_the_tab_menu() {
    assert!(!query_line_accepts_menu_selection(None));
    assert!(query_line_accepts_menu_selection(Some(COMPLETION_MENU)));
    assert!(!query_line_accepts_menu_selection(Some(OFFER_MENU)));
    assert!(!query_line_accepts_menu_selection(Some(SOFT_MENU)));
}

#[test]
fn line_tracker_tracks_the_active_menu_name() {
    let mut tracker = LineTracker::default();
    tracker.set_menu_active(OFFER_MENU, true);
    assert_eq!(tracker.active_menu, Some(OFFER_MENU));
    tracker.set_menu_active(COMPLETION_MENU, false);
    assert_eq!(tracker.active_menu, Some(OFFER_MENU));
    tracker.set_menu_active(OFFER_MENU, false);
    assert_eq!(tracker.active_menu, None);
    tracker.set_menu_active(COMPLETION_MENU, true);
    assert_eq!(tracker.active_menu, Some(COMPLETION_MENU));
}

#[test]
fn suggestions_complete_meta_command_arguments() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let formats = completer.complete(":format ", ":format ".len());
    assert_eq!(
        formats
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["table", "json", "jsonl", "csv"]
    );
    let json_like = completer.complete(":format j", ":format j".len());
    assert_eq!(
        json_like
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["json", "jsonl"]
    );
    let timing = completer.complete(":timing ", ":timing ".len());
    assert_eq!(
        timing
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["on", "off"]
    );
    assert!(
        completer
            .complete(":timing maybe", ":timing maybe".len())
            .is_empty()
    );
    assert!(
        completer
            .complete(":format x", ":format x".len())
            .is_empty()
    );
    assert!(completer.complete(":schema ", ":schema ".len()).is_empty());
    assert!(
        completer
            .complete(":format json ", ":format json ".len())
            .is_empty(),
        "a completed argument must not re-offer options"
    );
    assert!(
        completer
            .complete(":timing on ", ":timing on ".len())
            .is_empty()
    );
}

#[test]
fn suggestions_complete_help_command_names() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let all = completer.complete(":help ", ":help ".len());
    assert_eq!(all.len(), META_COMMANDS.len());
    assert!(
        all.iter()
            .all(|suggestion| suggestion.value.starts_with(':') && suggestion.description.is_some())
    );
    let colon = completer.complete(":help :f", ":help :f".len());
    assert_eq!(colon.len(), 1);
    assert_eq!(colon[0].value, ":format");
    assert_eq!(colon[0].span, Span::new(6, 8));
    let bare = completer.complete(":help fo", ":help fo".len());
    assert_eq!(bare.len(), 1);
    assert_eq!(bare[0].value, ":format");
    assert_eq!(bare[0].span, Span::new(6, 8));
    assert!(
        completer
            .complete(":help :format ", ":help :format ".len())
            .is_empty()
    );
    assert!(
        completer
            .complete(":help zzz", ":help zzz".len())
            .is_empty()
    );
    assert!(meta_arg_has_suggestions(":help "));
    assert!(meta_arg_has_suggestions(":help fo"));
    assert!(!meta_arg_has_suggestions(":help :format"));
    assert!(!meta_arg_has_suggestions(":help :format "));
}

#[test]
fn meta_completion_and_hint_are_case_sensitive_like_parsing() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    assert!(completer.complete(":HE", 3).is_empty());
    assert!(completer.complete(":Help", 5).is_empty());
    assert_eq!(completer.complete(":he", 3)[0].value, ":help");
    assert!(completer.complete(":Format ", ":Format ".len()).is_empty());
    assert!(parse_command(":HE").is_some());
    assert!(matches!(
        parse_command(":HE"),
        Some(ShellCommand::Unknown(_))
    ));
    assert_eq!(meta_command_hint(":he").as_deref(), Some("lp"));
    assert_eq!(meta_command_hint(":HE"), None);
    assert_eq!(meta_command_hint(":p"), None);
    assert_eq!(meta_command_hint(":"), None);
}

#[test]
fn completion_skips_invalid_param_names_and_positional_placeholders() {
    let fixture = completion_fixture();
    let mut cypher = ShellCompleter::new(
        Arc::new(RwLock::new(CompletionData {
            params: vec![
                "good".into(),
                "a b".into(),
                "1bad".into(),
                "`quoted`".into(),
                "_ok".into(),
            ],
            ..fixture.clone()
        })),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let suggestions = cypher.complete("RETURN $", "RETURN $".len());
    let values = suggestions
        .iter()
        .map(|suggestion| suggestion.value.as_str())
        .collect::<Vec<_>>();
    assert_eq!(values, vec!["$good", "$_ok"], "{values:?}");

    let sql = DialectConfig::SQL_POSTGRES;
    let mut sql_completer =
        ShellCompleter::new(Arc::new(RwLock::new(fixture)), session_dialect(sql));
    for line in ["SELECT $1", "SELECT $2"] {
        assert!(
            sql_completer.complete(line, line.len()).is_empty(),
            "positional param offered suggestions: {line}"
        );
    }
    let middle = "SELECT $2 + 1";
    let end_of_param = middle.find("$2").expect("param") + 2;
    assert!(sql_completer.complete(middle, end_of_param).is_empty());
    let mut age = ShellCompleter::new(
        Arc::new(RwLock::new(CompletionData {
            labels: vec!["Person".into()],
            relationship_types: Vec::new(),
            properties: Vec::new(),
            meta_commands: META_COMMANDS
                .iter()
                .map(|item| item.name.to_string())
                .collect(),
            params: Vec::new(),
            keywords: vec!["MATCH".into(), "RETURN".into()],
        })),
        session_dialect(DialectConfig::sql_postgres_age(true)),
    );
    let line = "SELECT * FROM cypher('g', $$ RETURN 1 $$) AS (v agtype) WHERE 1 = %s";
    assert!(
        age.complete(line, line.len()).is_empty(),
        "AGE %s placeholder offered suggestions"
    );
}

#[test]
fn suggestions_are_aware_of_query_context() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);

    let labels = completer.complete("MATCH (n:", "MATCH (n:".len());
    assert_eq!(
        labels
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Person", "Company"]
    );
    let one_label = completer.complete("MATCH (n:Per", "MATCH (n:Per".len());
    assert_eq!(one_label[0].value, "Person");
    assert!(
        completer
            .complete("MATCH (n:ZZZ", "MATCH (n:ZZZ".len())
            .is_empty()
    );

    let rels = completer.complete("MATCH ()-[r:", "MATCH ()-[r:".len());
    assert_eq!(
        rels.iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["WORKS_AT", "KNOWS"]
    );
    let one_rel = completer.complete("MATCH ()-[r:K", "MATCH ()-[r:K".len());
    assert_eq!(one_rel[0].value, "KNOWS");

    let props = completer.complete("MATCH (n) RETURN n.", "MATCH (n) RETURN n.".len());
    assert_eq!(
        props
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["name", "age"]
    );
    let one_prop = completer.complete("MATCH (n) RETURN n.na", "MATCH (n) RETURN n.na".len());
    assert_eq!(one_prop[0].value, "name");

    let params = completer.complete("RETURN $", "RETURN $".len());
    assert_eq!(
        params
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["$limit", "$name"]
    );
    let one_param = completer.complete("RETURN $na", "RETURN $na".len());
    assert_eq!(one_param[0].value, "$name");
    assert!(
        completer
            .complete("RETURN $zzz", "RETURN $zzz".len())
            .is_empty()
    );

    let keywords = completer.complete("MAT", 3);
    assert_eq!(keywords[0].value, "MATCH");
    assert!(completer.complete("ZZZ", 3).is_empty());
    assert!(
        completer
            .complete("RETURN 'MAT", "RETURN 'MAT".len())
            .is_empty()
    );
    assert!(
        completer
            .complete("RETURN 1 // MAT", "RETURN 1 // MAT".len())
            .is_empty()
    );
}

#[test]
fn meta_command_table_drives_help_completion_and_parsing() {
    let out = test_out();
    let help = help::render_help(&out, 120);
    for command in META_COMMANDS {
        assert!(!command.description.is_empty(), "{}", command.name);
        assert!(!command.arguments.is_empty(), "{}", command.name);
        assert!(
            !matches!(parse_command(command.name), Some(ShellCommand::Unknown(_))),
            "{}",
            command.name
        );
        assert!(help.contains(command.name), "{}", help);
        assert!(help.contains(command.description), "{}", help);
    }
    assert!(parse_command(":q").is_some());
    assert!(help.contains(":auto-refresh"));
    assert!(help.contains("Editing"), "{help}");
}

#[test]
fn help_rendering_fits_every_width_and_lists_each_command_once() {
    use unicode_width::UnicodeWidthStr as _;
    let out = interactive_out(true);
    for width in [40, 60, 80, 120] {
        let help = help::render_help(&out, width);
        assert!(help.contains('\u{1b}'), "colour was not applied: {help}");
        for line in help.lines() {
            let plain = strip_ansi(line);
            assert!(
                plain.width() <= width,
                "width {width} overflowed ({} > {width}): {plain:?}",
                plain.width()
            );
        }
        for command in META_COMMANDS {
            assert_eq!(
                help.matches(command.name).count(),
                1,
                "width {width}: {} should appear exactly once:\n{help}",
                command.name
            );
        }
    }
}

#[test]
fn help_rendering_groups_commands_and_lists_editing_keys() {
    let out = test_out();
    let help = help::render_help(&out, 120);
    let lines = help.lines().map(str::trim).collect::<Vec<_>>();
    let mut headings = MetaGroup::ALL
        .iter()
        .map(|group| group.heading())
        .collect::<Vec<_>>();
    headings.push("Editing");
    let mut positions = Vec::new();
    for heading in &headings {
        let position = lines
            .iter()
            .position(|line| line == heading)
            .unwrap_or_else(|| panic!("missing heading {heading} in:\n{help}"));
        positions.push(position);
    }
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "headings out of order in:\n{help}"
    );
    for (index, group) in MetaGroup::ALL.iter().enumerate() {
        let start = positions[index];
        let end = positions[index + 1];
        for command in META_COMMANDS
            .iter()
            .filter(|command| command.group == *group)
        {
            let position = help
                .lines()
                .position(|line| line.trim_start().starts_with(command.usage))
                .unwrap_or_else(|| panic!("missing {} in:\n{help}", command.name));
            assert!(
                position > start && position < end,
                "{} is not under {}:\n{help}",
                command.name,
                group.heading()
            );
        }
    }
    let editing = &help[help.find("Editing").unwrap_or(0)..];
    let editing_flat = editing.split_whitespace().collect::<Vec<_>>().join(" ");
    for key in [
        "Enter / ;",
        "...",
        "Up / Down",
        "Tab",
        "Backspace / Delete",
        "Right / End",
        "Esc",
        "Ctrl-R",
        "Ctrl-C",
        "Ctrl-D",
        "Paste",
    ] {
        assert!(
            editing_flat.contains(key),
            "missing editing key {key} in:\n{help}"
        );
    }
    for fact in [
        "outside strings and comments",
        "continuation prompt",
        "first or last line",
        "completion menu",
        "inline hint",
        "Search history",
        "clear the whole current input",
        "delete the character under the cursor",
        "press Ctrl-C to discard it, then Ctrl-D",
        "bracketed paste",
        "TERM set and not dumb",
        "pasted newline is submitted as Enter",
        "terminal's own shortcuts",
        "click-to-cursor markers",
    ] {
        assert!(
            editing_flat.contains(fact),
            "missing editing fact {fact:?} in:\n{help}"
        );
    }
}

#[test]
fn help_rendering_has_no_ansi_when_color_is_disabled() {
    let out = output_with(true, false);
    let help = help::render_help(&out, 80);
    assert!(!help.contains('\u{1b}'), "{help:?}");
    assert!(help.contains("Meta-commands:"), "{help}");
    assert!(help.contains("Editing"), "{help}");
}

#[test]
fn help_for_one_command_shows_usage_description_and_arguments() {
    use unicode_width::UnicodeWidthStr as _;
    let out = test_out();
    let format = help::render_command_help(&out, 80, "format").expect("format help");
    let with_colon = help::render_command_help(&out, 80, ":format").expect(":format help");
    assert_eq!(format, with_colon);
    assert!(
        format.contains(":format [table|json|jsonl|csv]"),
        "{format}"
    );
    assert!(format.contains("Show or set the result format"), "{format}");
    assert!(format.contains("Arguments"), "{format}");
    assert!(format.contains("table, json, jsonl or csv"), "{format}");
    for line in format.lines() {
        assert!(strip_ansi(line).width() <= 80, "{line:?}");
    }
    let quit = help::render_command_help(&out, 80, "q").expect("alias help");
    assert!(quit.contains(":quit"), "{quit}");
    assert!(quit.contains("Alias"), "{quit}");
    let error = help::render_command_help(&out, 80, "bogus").expect_err("unknown help target");
    assert!(error.contains("unknown meta-command `:bogus`"), "{error}");
    assert!(!error.contains("Schema"), "{error}");
    let error = help::render_command_help(&out, 80, ":bogus").expect_err("unknown :bogus");
    assert!(error.contains("unknown meta-command `:bogus`"), "{error}");
}

#[test]
fn keyword_sets_depend_on_the_dialect() {
    let cypher = keywords_for("cypher", voyager_drivers::DatabaseProtocol::Bolt);
    assert!(cypher.iter().any(|word| word == "MATCH"));
    assert!(!cypher.iter().any(|word| word == "SELECT"));
    let sql = keywords_for("sql_pgq", voyager_drivers::DatabaseProtocol::Postgres);
    assert!(sql.iter().any(|word| word == "SELECT"));
    assert!(sql.iter().any(|word| word == "MATCH"));
}

#[test]
fn ansi_follows_the_resolved_color_settings() {
    let plain = test_out();
    assert!(!ansi_enabled(&plain));
    let colored = OutputWriter::new(OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Always,
        false,
        false,
        false,
        None,
    ));
    assert!(ansi_enabled(&colored));
}

#[test]
fn highlighter_preserves_the_input_text() {
    let highlighter = KeywordHighlighter::new(
        keywords_for("cypher", voyager_drivers::DatabaseProtocol::Bolt),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    for line in [
        "MATCH (n:Person) WHERE n.name = 'Ada' RETURN n",
        "// comment with RETURN",
        "/* block */ RETURN 1",
    ] {
        let styled = highlighter.highlight(line, 0);
        let rendered = styled
            .buffer
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<String>();
        assert_eq!(rendered, line);
    }
}

#[test]
fn highlighter_follows_engine_comment_and_string_tokens() {
    let cypher = KeywordHighlighter::new(
        keywords_for("cypher", voyager_drivers::DatabaseProtocol::Bolt),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let styled = cypher.highlight("MATCH (a)--(b) RETURN a", 0);
    assert!(
        styled
            .buffer
            .iter()
            .all(|(_, text)| !text.contains("--(b)"))
    );

    let sql = KeywordHighlighter::new(
        keywords_for("sql_pgq", voyager_drivers::DatabaseProtocol::Postgres),
        session_dialect(DialectConfig::SQL_POSTGRES),
    );
    let styled = sql.highlight("SELECT 'a\\' RETURN 1", 0);
    assert!(styled.buffer.iter().any(|(_, text)| text == "RETURN"));
    let styled = sql.highlight("SELECT 1 -- comment", 0);
    assert!(styled.buffer.iter().any(|(_, text)| text == "-- comment"));
}

#[test]
fn highlighter_leaves_meta_inline_hints_to_the_hinter() {
    let highlighter = KeywordHighlighter::new(
        keywords_for("cypher", voyager_drivers::DatabaseProtocol::Bolt),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let styled = highlighter.highlight(":he", 3);
    assert_eq!(styled.raw_string(), ":he");
    assert_eq!(meta_command_hint(":he").as_deref(), Some("lp"));
    assert_eq!(meta_command_hint(":HE"), None);
    assert_eq!(meta_command_hint(":help"), None);
}

#[test]
fn buffered_rows_use_the_shared_row_cap_and_warning() {
    let out = test_out();
    let columns = vec!["name".to_string()];
    let rows = vec![
        vec![ResultValue::Str("a".into())],
        vec![ResultValue::Str("b".into())],
        vec![ResultValue::Str("c".into())],
    ];
    let rendered = render_buffered_rows(&columns, &rows, QueryFormat::Table, Some(2), &out);
    assert!(rendered.text.contains('a'));
    assert!(rendered.text.contains('b'));
    assert!(!rendered.text.contains('c'));
    assert!(
        out.warning_values()
            .iter()
            .any(|warning| warning["code"] == "ROW_LIMIT_REACHED")
    );
}

#[test]
fn table_output_escapes_terminal_control_and_renders_cell_newlines() {
    let out = test_out();
    let headers = ["h\u{1b}]0;title\u{7}"];
    let rows = vec![
        vec!["\u{1b}]52;c;YQ==\u{7}".to_string()],
        vec!["\u{1b}[31mRED\u{1b}[0m".to_string()],
        vec!["\u{9b}31mC1\u{9b}0m".to_string()],
        vec!["line1\nline2".to_string()],
    ];
    let text = out.render_table_plain(&headers, &rows);
    assert!(!text.contains('\u{1b}'), "raw escape: {text:?}");
    assert!(!text.contains('\u{7}'), "raw bell: {text:?}");
    assert!(!text.contains('\u{9b}'), "raw C1 CSI: {text:?}");
    assert!(text.contains("\\u{1b}"), "{text:?}");
    assert!(text.contains("\\u{7}"), "{text:?}");
    assert!(text.contains("\\u{9b}"), "{text:?}");
    assert!(text.contains("line1\\nline2"), "{text:?}");
}

#[test]
fn table_width_uses_unicode_display_cells() {
    use unicode_width::UnicodeWidthStr as _;
    let mut settings = OutputSettings::resolve(
        OutputFormat::Text,
        ColorChoice::Never,
        true,
        false,
        true,
        Some(false),
    );
    settings.stdout_tty = true;
    let out = OutputWriter::new(settings);
    let text = out.render_table(
        &["cjk", "emoji", "combining"],
        &[vec!["日本語".into(), "😀🎉".into(), "e\u{301}".into()]],
    );
    let widths = text.lines().map(|line| line.width()).collect::<Vec<_>>();
    assert!(widths.windows(2).all(|pair| pair[0] == pair[1]), "{text}");
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[test]
fn interactive_table_omits_the_empty_data_row_when_there_are_no_rows() {
    let out = interactive_out(false);
    let empty = render::render_interactive_table(&out, &["name", "age"], &[], 80);
    assert_eq!(empty.text.lines().count(), 3, "{}", empty.text);
    assert!(empty.text.starts_with('┌'), "{}", empty.text);
    assert!(empty.text.contains("name"), "{}", empty.text);
    assert!(!empty.text.contains('├'), "{}", empty.text);
    assert!(empty.text.trim_end().ends_with('┘'), "{}", empty.text);

    let rows = vec![vec![
        render::TableCell {
            text: "Alice".to_string(),
            null: false,
        },
        render::TableCell {
            text: "30".to_string(),
            null: false,
        },
    ]];
    let filled = render::render_interactive_table(&out, &["name", "age"], &rows, 80);
    assert!(filled.text.contains('├'), "{}", filled.text);
    assert!(filled.text.contains("Alice"), "{}", filled.text);
    assert!(filled.text.lines().count() >= 5, "{}", filled.text);
}

#[test]
fn interactive_table_truncates_wide_cells_and_points_at_full_formats() {
    use unicode_width::UnicodeWidthStr as _;
    let out = interactive_out(true);
    let columns = vec!["name".to_string(), "bio".to_string()];
    let rows = vec![vec![
        ResultValue::Str("Ada Lovelace".into()),
        ResultValue::Str("a very long biography that cannot fit in a narrow terminal".into()),
    ]];
    let text = render_shell_table(&out, &columns, &rows, None, 44);
    assert!(text.contains('…'), "{text}");
    assert!(text.contains(":format json"), "{text}");
    assert!(text.contains(":export"), "{text}");
    assert!(
        text.lines().all(|line| strip_ansi(line).width() <= 44),
        "{text}"
    );
}

#[test]
fn terminal_width_keeps_narrow_columns_below_twenty() {
    assert_eq!(render::resolve_terminal_width(Some(10), None), 10);
    assert_eq!(render::resolve_terminal_width(Some(4), None), 5);
    assert_eq!(render::resolve_terminal_width(Some(5), None), 5);
    assert_eq!(render::resolve_terminal_width(None, Some("12")), 12);
    assert_eq!(render::resolve_terminal_width(None, None), 80);
}

#[test]
fn interactive_table_fits_widths_five_to_seven_and_expands_tabs() {
    use unicode_width::UnicodeWidthStr as _;
    let out = interactive_out(true);
    let columns = vec!["head\ter".to_string(), "second".to_string()];
    let rows = vec![vec![
        ResultValue::Str("a\tb".into()),
        ResultValue::Str("tab\tvalue".into()),
    ]];
    for width in [5, 6, 7] {
        let text = render_shell_table(&out, &columns, &rows, None, width);
        assert!(!text.contains('\t'), "width {width}: {text:?}");
        for line in text.lines() {
            let plain = strip_ansi(line);
            let line_width = plain.width();
            assert!(
                line_width <= width,
                "width {width} exceeded ({line_width}): {plain:?}\n{text}"
            );
        }
        assert!(text.contains('…'), "width {width}: {text}");
    }
}

#[test]
fn interactive_table_never_overflows_narrow_widths_with_cjk_and_emoji() {
    use unicode_width::UnicodeWidthStr as _;
    let out = interactive_out(true);
    let columns = vec![
        "名前".to_string(),
        "emoji".to_string(),
        "detail".to_string(),
    ];
    let rows = vec![vec![
        ResultValue::Str("日本語のテキスト".into()),
        ResultValue::Str("😀🎉🚀".into()),
        ResultValue::Str(
            "a very long detail value that is deliberately wider than any tested terminal width"
                .repeat(2)
                .into(),
        ),
    ]];
    for width in [5, 6, 7, 10, 40, 80] {
        let text = render_shell_table(&out, &columns, &rows, None, width);
        for line in text.lines() {
            let plain = strip_ansi(line);
            let line_width = plain.width();
            assert!(
                line_width <= width,
                "width {width} exceeded ({line_width}): {plain:?}\n{text}"
            );
        }
        assert!(text.contains('…'), "width {width}: {text}");
        if width <= 10 {
            if width == 10 {
                assert!(
                    text.contains("more"),
                    "width 10 did not drop columns: {text}"
                );
            }
        } else {
            assert!(text.contains("日本語"), "width {width}: {text}");
            assert!(text.contains('😀'), "width {width}: {text}");
        }
    }
}

#[test]
fn interactive_table_renders_null_dimmed_and_distinct_from_the_string_null() {
    let out = interactive_out(true);
    let columns = vec!["a".to_string(), "b".to_string()];
    let rows = vec![vec![ResultValue::Null, ResultValue::Str("NULL".into())]];
    let text = render_shell_table(&out, &columns, &rows, None, 80);
    assert!(text.contains("\x1b[2mNULL\x1b[0m"), "{text:?}");
    assert!(text.contains("│ NULL │"), "{text:?}");
    assert_eq!(text.matches("NULL").count(), 2, "{text:?}");
    assert_eq!(text.matches("\x1b[2mNULL").count(), 1, "{text:?}");
}

#[test]
fn interactive_table_renders_compact_nodes_and_relationships() {
    use std::sync::Arc;
    use voyager_drivers::value::{ResultMap, ResultNode, ResultRelationship};
    let node = ResultNode {
        id: 1,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::from_entries(vec![
            (Arc::from("name"), ResultValue::Str("Ada".into())),
            (Arc::from("age"), ResultValue::Int(36)),
        ]),
        element_id: None,
    };
    let rel = ResultRelationship {
        id: 2,
        start_node_id: 1,
        end_node_id: 3,
        rel_type: Arc::from("KNOWS"),
        properties: ResultMap::from_entries(vec![(Arc::from("since"), ResultValue::Int(2020))]),
        element_id: None,
        start_element_id: None,
        end_element_id: None,
    };
    let rows = vec![vec![
        ResultValue::Node(Box::new(node)),
        ResultValue::Relationship(Box::new(rel)),
    ]];
    let out = interactive_out(true);
    let columns = vec!["node".to_string(), "rel".to_string()];
    let text = render_shell_table(&out, &columns, &rows, None, 100);
    assert!(text.contains("(:Person {name: \"Ada\", …})"), "{text}");
    assert!(text.contains("[:KNOWS {since: 2020}]"), "{text}");
    assert!(!text.contains("element_id"), "{text}");

    let json = render_buffered_rows(&columns, &rows, QueryFormat::Json, None, &out);
    assert!(json.text.contains("\"kind\":\"node\""), "{}", json.text);
    assert!(json.text.contains("\"age\":36"), "{}", json.text);
    assert!(
        json.text.contains("\"kind\":\"relationship\""),
        "{}",
        json.text
    );
}

#[test]
fn non_tty_and_no_color_table_output_stays_on_the_shared_renderer() {
    let node = ResultValue::Node(Box::new(voyager_drivers::value::ResultNode {
        id: 1,
        labels: vec![std::sync::Arc::from("Person")],
        properties: voyager_drivers::value::ResultMap::from_entries(vec![(
            std::sync::Arc::from("name"),
            ResultValue::Str("Ada".into()),
        )]),
        element_id: None,
    }));
    let columns = vec!["person".to_string()];
    let rows = vec![vec![node]];
    let json_header = &columns[0];
    let no_color = output_with(true, false);
    let rendered = render_buffered_rows(&columns, &rows, QueryFormat::Table, None, &no_color);
    assert!(
        rendered.text.contains("\"kind\":\"node\""),
        "{}",
        rendered.text
    );
    assert!(!rendered.text.contains('…'), "{}", rendered.text);
    assert!(!render::interactive_table_enabled(&no_color));

    let non_tty = output_with(false, true);
    assert!(!render::interactive_table_enabled(&non_tty));
    let exported = no_color.render_table_plain(
        &[json_header.as_str()],
        &[vec![cell_text(&rows[0][0], "NULL")]],
    );
    assert!(exported.contains("\"kind\":\"node\""), "{exported}");
    assert!(!exported.contains('…'), "{exported}");
}

#[test]
fn shell_errors_drop_the_shell_prefix_and_avoid_a_second_caret_block() {
    let plain =
        Failure::new(voyager_ogm::ErrorCode::InvalidInput, "bad flag").with_command("shell");
    assert_eq!(
        format_shell_failure(&plain),
        "error: bad flag (INVALID_INPUT)"
    );

    let with_caret = Failure::new(
        voyager_ogm::ErrorCode::ExecutionError,
        "Syntax error\n  1 | MATCH (n) RETRUN n\n    |           ^",
    )
    .with_command("shell")
    .with_statement("MATCH (n) RETRUN n")
    .with_position(serde_json::json!({"offset": 10, "line": 1, "column": 11}));
    let rendered = format_shell_failure(&with_caret);
    assert!(rendered.starts_with("error: Syntax error"), "{rendered}");
    assert!(!rendered.contains("error: shell:"), "{rendered}");
    assert_eq!(
        rendered.matches("MATCH (n) RETRUN n").count(),
        1,
        "{rendered}"
    );
    assert_eq!(rendered.matches('^').count(), 1, "{rendered}");
}

#[test]
fn multiple_top_level_statements_use_the_execution_error() {
    assert_eq!(
        statement_count("SELECT 1; SELECT 2", DialectConfig::SQL_POSTGRES),
        2
    );
    let error = multiple_statement_error("SELECT 1; SELECT 2", 2);
    assert_eq!(error.error_code, voyager_ogm::ErrorCode::ExecutionError);
    assert!(error.format_text().contains("EXECUTION_ERROR"), "{error:?}");
    assert!(
        error.format_text().contains("multiple statements"),
        "{error:?}"
    );
}

#[test]
fn shell_governance_refuses_a_destructive_statement_on_a_protected_profile() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("bolt://localhost".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("bolt://localhost").expect("uri"),
        read_only: false,
    };
    for statement in [
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) SET n += {p: null}",
        "MATCH (n) SET n += {p: null + 0}",
        "MATCH (n) SET n += $map",
        "MATCH (n) SET n.p = null + 0",
        "MATCH (n) SET n.p = $val",
    ] {
        let error = enforce_raw_governance(&resolved, "shell", statement)
            .expect_err("protected shell must refuse destructive statements");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked,
            "{statement}: {error:?}"
        );
        assert!(
            error.format_text().starts_with("error: shell: "),
            "{statement}: {error:?}"
        );
        assert!(
            error
                .format_text()
                .contains("DESTRUCTIVE_OPERATION_BLOCKED"),
            "{statement}: {error:?}"
        );
    }
    for statement in [
        "MATCH (n) SET n.p = 1 RETURN n",
        "MATCH (n) SET n += {p: 1} RETURN n",
    ] {
        enforce_raw_governance(&resolved, "shell", statement)
            .expect("non-destructive writes must stay allowed in the shell");
    }
}

#[test]
fn shell_governance_refuses_data_modifying_sql_ctes_on_a_protected_profile() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("age://localhost/voyager_graph".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("age://localhost/voyager_graph").expect("uri"),
        read_only: false,
    };
    for statement in [
        "WITH u AS (UPDATE zz_fix576_t SET email = NULL WHERE id = 1 RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (DELETE FROM zz_fix576_t RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET email = NULL RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (MERGE INTO zz_fix576_t USING zz_fix576_s ON zz_fix576_t.id = zz_fix576_s.id WHEN MATCHED THEN UPDATE SET email = NULL RETURNING *) SELECT 1",
    ] {
        let error = enforce_raw_governance(&resolved, "shell", statement)
            .expect_err("protected shell must refuse data-modifying CTEs");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked,
            "{statement}: {error:?}"
        );
    }
}

#[test]
fn shell_analyze_governance_uses_the_shell_command_label() {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(std::env::temp_dir()),
        ignore_process_env: true,
        uri: Some("bolt://localhost".to_string()),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("config");
    let mut cfg = cfg;
    cfg.effective.protected = true;
    cfg.effective.allow_destructive = false;
    let resolved = ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse("bolt://localhost").expect("uri"),
        read_only: false,
    };
    let input = ResolvedInput {
        statement: "CREATE (n)".to_string(),
        params: std::collections::HashMap::new(),
        compiled: None,
    };
    let error = enforce_analyze_governance(&resolved, "shell", &input, true)
        .expect_err("protected shell must refuse raw --analyze");
    assert_eq!(
        error.error_code,
        voyager_ogm::ErrorCode::DestructiveOperationBlocked
    );
    assert!(
        error.format_text().starts_with("error: shell: "),
        "{error:?}"
    );
}

#[test]
fn warnings_can_be_scoped_to_one_result() {
    use crate::output::CodedWarning;
    let out = test_out();
    out.record_warning(CodedWarning::coded("OLD", "from an earlier result"));
    assert_eq!(out.warning_values().len(), 1);
    out.clear_warnings();
    assert!(out.warning_values().is_empty());
}

#[test]
fn format_names_round_trip() {
    for format in [
        QueryFormat::Table,
        QueryFormat::Json,
        QueryFormat::Jsonl,
        QueryFormat::Csv,
    ] {
        assert_eq!(format_from_name(format_name(format)), Some(format));
    }
}

#[test]
fn auto_refresh_triggers_detect_schema_keywords_outside_strings_and_comments() {
    let cypher = DialectConfig::CYPHER_NEO4J;
    for statement in [
        "CREATE (n:Person)",
        "MATCH (n) MERGE (m:Person)",
        "DROP INDEX idx",
        "ALTER TABLE t ADD COLUMN c int",
        "PROFILE CREATE (n:Person)",
    ] {
        assert!(
            statement_may_change_schema(statement, cypher, false),
            "{statement}"
        );
    }
    for statement in [
        "MATCH (n) RETURN n",
        "RETURN 'CREATE' AS text",
        "MATCH (n) // DROP INDEX\nRETURN n",
        "MATCH (n) /* MERGE */ RETURN n",
        "RETURN \"ALTER\"",
        "RETURN n.create",
        "RETURN 1 AS drop",
        "SET n.merge = 1",
        "RETURN {create: 1}",
        "MATCH (n:CREATE) RETURN n",
        "RETURN `CREATE`",
        "RETURN 1 /* DROP */ AS x",
        "// ALTER\nRETURN 1",
        "EXPLAIN CREATE (n:Person)",
        "/* c */ explain merge (n:Person)",
    ] {
        assert!(
            !statement_may_change_schema(statement, cypher, false),
            "{statement}"
        );
    }
    assert!(statement_may_change_schema(
        "SELECT 1; -- DROP TABLE t\nCREATE TABLE t (id int)",
        DialectConfig::SQL_POSTGRES,
        true
    ));
    assert!(!statement_may_change_schema(
        "SELECT 'DROP TABLE t' AS sql",
        DialectConfig::SQL_POSTGRES,
        true
    ));

    let age = DialectConfig::sql_postgres_age(true);
    for statement in [
        "SELECT * FROM cypher('g', $$ CREATE (n:Person) $$) AS (n agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $tag$ MERGE (n:Person) $tag$) AS (n agtype)",
        "SELECT * FROM cypher('g', $$ DROP INDEX idx $$) AS (n agtype)",
        "SELECT * FROM cypher('g', $c$ ALTER TABLE t ADD COLUMN c int $c$) AS (n agtype)",
    ] {
        assert!(
            statement_may_change_schema(statement, age, true),
            "{statement}"
        );
    }
    for statement in [
        "SELECT $tag$ CREATE (n:Person) $tag$ AS text",
        "SELECT 'CREATE TABLE t' AS sql",
        "SELECT foo('g', $$ CREATE (n:Person) $$) AS (n agtype)",
        "SELECT * FROM cypher('g', $$ RETURN n.create $$) AS (n agtype)",
        "SELECT * FROM cypher('g', $$ RETURN 1 AS drop $$) AS (n agtype)",
        "SELECT * FROM cypher('g', $$ EXPLAIN CREATE (n:Person) $$) AS (n agtype)",
        "EXPLAIN SELECT * FROM cypher('g', $$ CREATE (n:Person) $$) AS (n agtype)",
    ] {
        assert!(
            !statement_may_change_schema(statement, age, true),
            "{statement}"
        );
    }
    assert!(!statement_may_change_schema(
        "SELECT * FROM cypher('g', $$ CREATE (n:Person) $$) AS (n agtype)",
        age,
        false
    ));
}

#[test]
fn auto_refresh_triggers_detect_schema_summary_counters() {
    let mut summary = voyager_drivers::QuerySummary::default();
    assert!(!summary_changes_schema(&summary));
    summary.properties_set = 5;
    summary.nodes_deleted = 2;
    assert!(!summary_changes_schema(&summary));
    for mutate in [
        (|s: &mut voyager_drivers::QuerySummary| s.labels_added = 1) as fn(&mut _),
        |s| s.indexes_added = 1,
        |s| s.constraints_added = 1,
        |s| s.nodes_created = 1,
        |s| s.relationships_created = 1,
    ] {
        let mut summary = voyager_drivers::QuerySummary::default();
        mutate(&mut summary);
        assert!(summary_changes_schema(&summary));
    }
}

#[test]
fn prompt_shows_the_detected_engine_and_state_markers() {
    use voyager_drivers::{DatabaseProtocol, ServerInfo};
    let neo4j = ServerInfo {
        product: Some("Neo4j/5.26.0".to_string()),
        ..ServerInfo::default()
    };
    let memgraph = ServerInfo {
        product: Some("Memgraph".to_string()),
        ..ServerInfo::default()
    };
    let falkor = ServerInfo {
        product: Some("FalkorDB".to_string()),
        ..ServerInfo::default()
    };
    let unknown = ServerInfo {
        product: Some("SomeDB/1.0".to_string()),
        ..ServerInfo::default()
    };
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Bolt, false, Some(&neo4j)),
        "neo4j"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Bolt, false, Some(&memgraph)),
        "memgraph"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Redis, false, Some(&falkor)),
        "falkordb"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Bolt, false, Some(&unknown)),
        "bolt"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Bolt, false, None),
        "bolt"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Postgres, false, None),
        "postgres"
    );
    assert_eq!(
        shell_engine_name(DatabaseProtocol::Postgres, true, None),
        "age"
    );
    for engine in ["neo4j", "memgraph", "falkordb", "postgres", "age"] {
        assert_eq!(
            format_prompt_label("default", engine, false, false),
            format!("voyager[default:{engine}]")
        );
    }
    assert_eq!(
        format_prompt_label("local", "neo4j", true, true),
        "voyager[local:neo4j][*][ro]"
    );
}

#[test]
fn banner_and_footer_formatting_cover_reads_writes_and_timing() {
    let banner = banner_text(
        false,
        "0.6.0",
        "neo4j",
        Some("5.26.0"),
        None,
        Some((2, 3, 4)),
        None,
    )
    .expect("banner");
    assert_eq!(banner.lines().count(), 2, "{banner}");
    assert!(banner.contains("0.6.0"), "{banner}");
    assert!(banner.contains("neo4j"), "{banner}");
    assert!(banner.contains("5.26.0"), "{banner}");
    assert!(banner.contains("2 labels"), "{banner}");
    assert!(banner.contains(":help"), "{banner}");
    assert!(
        banner_text(
            true,
            "0.6.0",
            "neo4j",
            Some("5.26.0"),
            None,
            Some((2, 3, 4)),
            None,
        )
        .is_none()
    );
    let unavailable =
        banner_text(false, "0.6.0", "age", Some("17.0"), None, None, None).expect("banner");
    assert!(unavailable.contains("schema: n/a"), "{unavailable}");
    assert!(!unavailable.contains("0 labels"), "{unavailable}");

    let singletons = banner_text(
        false,
        "0.6.0",
        "memgraph",
        Some("3.14.0"),
        None,
        Some((1, 1, 1)),
        None,
    )
    .expect("banner");
    assert!(singletons.contains("1 label,"), "{singletons}");
    assert!(singletons.contains("1 relationship type,"), "{singletons}");
    assert!(singletons.contains("1 property key |"), "{singletons}");

    let falkor = banner_text(
        false,
        "0.6.0",
        "falkordb",
        Some("8.10.2"),
        Some("6.0.4"),
        Some((2, 3, 0)),
        None,
    )
    .expect("banner");
    assert!(
        falkor.contains("falkordb 6.0.4 (server 8.10.2)"),
        "{falkor}"
    );
    assert!(!falkor.contains("falkordb | server 8.10.2"), "{falkor}");

    let missing_graph = banner_text(
        false,
        "0.6.0",
        "postgres",
        Some("19beta3"),
        None,
        None,
        Some(SCHEMA_MISSING_GRAPH_HINT),
    )
    .expect("banner");
    assert!(missing_graph.contains("schema: n/a"), "{missing_graph}");
    assert!(missing_graph.contains("?graph=<name>"), "{missing_graph}");
    assert!(missing_graph.contains("--graph-name"), "{missing_graph}");
    assert_eq!(missing_graph.lines().count(), 2, "{missing_graph}");

    let read = format_footer(1, &voyager_drivers::QuerySummary::default(), None);
    assert_eq!(read, "1 row");
    let read_many = format_footer(3, &voyager_drivers::QuerySummary::default(), Some(1.5));
    assert_eq!(read_many, "3 rows | time: 1.500 ms");
    let write = voyager_drivers::QuerySummary {
        nodes_created: 2,
        relationships_created: 1,
        properties_set: 4,
        ..voyager_drivers::QuerySummary::default()
    };
    let write_footer = format_footer(0, &write, None);
    assert_eq!(
        write_footer,
        "0 rows | nodes created: 2 | relationships created: 1 | properties set: 4"
    );
}

#[test]
fn shell_config_auto_refresh_merges_and_rejects_unknown_keys() {
    let dir = std::env::temp_dir().join(unique("shell668cfg"));
    fs::create_dir_all(&dir).expect("create config dir");
    fs::write(dir.join("voyager.toml"), "[shell]\nauto_refresh = true\n").expect("write config");
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(dir.clone()),
        user_config_path: Some(dir.join("missing-user.toml")),
        trust_file_path: Some(dir.join("trusted.toml")),
        ignore_process_env: true,
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect("load config");
    assert!(cfg.shell.auto_refresh);

    fs::write(dir.join("voyager.toml"), "[shell]\nbogus = true\n").expect("write config");
    let err = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        start_dir: Some(dir.clone()),
        user_config_path: Some(dir.join("missing-user.toml")),
        trust_file_path: Some(dir.join("trusted.toml")),
        ignore_process_env: true,
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .expect_err("unknown [shell] key");
    assert_eq!(err.code(), voyager_ogm::ErrorCode::ConfigError);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn auto_refresh_defers_inside_a_transaction_and_hints_only_once_when_off() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect session");
    session.auto_refresh = true;
    assert_ok(&submit(&mut session, ":begin").await, ":begin");
    assert_ok(
        &submit(&mut session, "CREATE (n:ZzAutoDeferred);").await,
        "create in transaction",
    );
    assert!(
        session.pending_auto_refresh,
        "refresh must wait for :commit"
    );
    assert_ok(&submit(&mut session, ":rollback").await, ":rollback");
    assert!(
        !session.pending_auto_refresh,
        "rollback must drop the deferred refresh"
    );

    assert_ok(&submit(&mut session, ":begin").await, ":begin again");
    assert_ok(
        &submit(&mut session, "CREATE (n:ZzAutoCommitted);").await,
        "create before commit",
    );
    assert!(session.pending_auto_refresh);
    assert_ok(&submit(&mut session, ":commit").await, ":commit");
    assert!(
        !session.pending_auto_refresh,
        "commit must consume the deferred refresh"
    );
    session.shutdown().await;

    let mut plain = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect plain session");
    assert!(!plain.auto_refresh);
    let first = submit(&mut plain, "CREATE (n:ZzAutoHint);").await;
    assert!(
        first.stderr_dim.contains("hint: schema may have changed"),
        "{first:?}"
    );
    let second = submit(&mut plain, "CREATE (n:ZzAutoHintTwo);").await;
    assert!(
        !second.stderr_dim.contains("hint: schema may have changed"),
        "{second:?}"
    );
    plain.shutdown().await;
}

#[tokio::test]
async fn table_footer_is_chrome_for_no_color_quiet_and_non_table_formats() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");

    let no_color = session_out(false, OutputFormat::Text, true, false);
    let mut table = try_session_with(&stub.uri(), None, QueryFormat::Table, &no_color)
        .await
        .expect("connect table session");
    let shown = submit(&mut table, ":timing on").await;
    assert_ok(&shown, ":timing on");
    let reply = submit(&mut table, "RETURN 1 AS n;").await;
    assert_ok(&reply, "table query");
    assert!(
        reply
            .stdout
            .lines()
            .last()
            .is_some_and(|line| line.contains("row") && line.contains("time:")),
        "NO_COLOR table footer missing: {}",
        reply.stdout
    );
    table.shutdown().await;

    let quiet = session_out(true, OutputFormat::Text, true, false);
    let mut quiet_table = try_session_with(&stub.uri(), None, QueryFormat::Table, &quiet)
        .await
        .expect("connect quiet table session");
    let _ = submit(&mut quiet_table, ":timing on").await;
    let reply = submit(&mut quiet_table, "RETURN 1 AS n;").await;
    assert!(!reply.stderr.contains("error:"), "{reply:?}");
    assert!(
        !reply.stdout.lines().any(|line| line.contains(" row")),
        "-q must suppress the table footer: {}",
        reply.stdout
    );
    assert!(
        reply.stderr.contains("time:"),
        "table timing with -q should keep the old stderr line: {}",
        reply.stderr
    );
    quiet_table.shutdown().await;

    for format in [QueryFormat::Json, QueryFormat::Jsonl, QueryFormat::Csv] {
        let format_name = format_name(format);
        let out = session_out(false, OutputFormat::Text, true, false);
        let mut session = try_session_with(&stub.uri(), None, format, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {format_name} session: {error:?}"));
        let _ = submit(&mut session, ":timing on").await;
        let reply = submit(&mut session, "RETURN 1 AS n;").await;
        assert!(!reply.stderr.contains("error:"), "{reply:?}");
        assert!(
            reply.stderr.contains("time:"),
            "{format_name} lost the stderr timing line: {}",
            reply.stderr
        );
        assert!(
            !reply.stdout.lines().any(|line| line.contains(" row")),
            "{format_name} must not render the table footer: {}",
            reply.stdout
        );
        session.shutdown().await;
    }
}

#[tokio::test]
async fn failed_auto_refresh_warns_on_stderr_even_in_json_mode() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Json, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect json session");
    assert_ok(
        &submit(&mut session, ":auto-refresh on").await,
        ":auto-refresh on",
    );
    session.resolved.parsed = ParsedUri::parse("bolt://127.0.0.1:1").expect("unreachable uri");
    let reply = submit(&mut session, "CREATE (n:ZzAutoRefreshFail);").await;
    assert!(!reply.stderr.contains("error:"), "{reply:?}");
    assert!(
        reply.stderr.contains("auto-refresh failed"),
        "JSON mode swallowed the refresh failure warning: {reply:?}"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn quiet_suppresses_auto_refresh_output_but_prints_errors() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(true, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect quiet session");

    let hinted = submit(&mut session, "CREATE (n:ZzQuietHint);").await;
    assert_ok(&hinted, "create with auto-refresh off");
    assert!(
        !hinted.stderr_dim.contains("hint: schema may have changed"),
        "-q must suppress the off-state hint: {hinted:?}"
    );

    let error = submit(&mut session, ":bogus").await;
    assert!(
        error.stderr.contains("error:") && error.stderr.contains("unknown meta-command"),
        "-q must still print errors: {error:?}"
    );

    assert_ok(
        &submit(&mut session, ":auto-refresh on").await,
        ":auto-refresh on",
    );
    {
        let mut data = session
            .completion
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        data.labels.push("zz_shell668_quiet_fake".to_string());
    }
    let refreshed = submit(&mut session, "CREATE (n:ZzQuietRefresh);").await;
    assert_ok(&refreshed, "create with auto-refresh on");
    assert!(
        !refreshed.stderr_dim.contains("schema refreshed:"),
        "-q must suppress the schema refreshed summary: {refreshed:?}"
    );
    assert!(
        !session
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .labels
            .contains(&"zz_shell668_quiet_fake".to_string()),
        "the schema refresh must still run under -q"
    );

    session.resolved.parsed = ParsedUri::parse("bolt://127.0.0.1:1").expect("unreachable uri");
    let failed = submit(&mut session, "CREATE (n:ZzQuietFailure);").await;
    assert!(!failed.stderr.contains("error:"), "{failed:?}");
    assert!(
        !failed.stderr.contains("warning:") && !failed.stderr.contains("auto-refresh failed"),
        "-q must suppress the auto-refresh failure warning: {failed:?}"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn unsupported_introspection_disables_auto_refresh_and_marks_schema_unavailable() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Json, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect session");
    session.schema_unavailable = None;
    session.auto_refresh = true;
    let unsupported = Failure::new(
        voyager_ogm::ErrorCode::UnsupportedFeature,
        "cannot introspect schema: SomeDB",
    );
    session.note_schema_failure(&unsupported);
    assert!(session.schema_unavailable.is_some());
    assert!(!session.auto_refresh);
    assert!(
        session.banner_text().contains("schema: n/a"),
        "{}",
        session.banner_text()
    );

    session.warn_startup_refresh_failure(true, &unsupported);
    let warnings = out.warning_values();
    assert!(
        warnings.iter().any(|warning| warning["message"]
            .as_str()
            .is_some_and(|message| message.contains("schema introspection is not supported"))),
        "startup warning missing: {warnings:?}"
    );
    assert!(
        !warnings.iter().any(|warning| warning["message"]
            .as_str()
            .is_some_and(|message| message.contains("cannot introspect schema"))),
        "startup warning repeated the raw introspection error: {warnings:?}"
    );

    let auto = submit(&mut session, ":auto-refresh on").await;
    assert!(auto.stdout.contains("auto-refresh: off"), "{auto:?}");
    assert!(
        auto.stderr
            .contains("schema introspection is not supported"),
        "{auto:?}"
    );
    assert_eq!(auto.stderr.matches("warning:").count(), 1, "{auto:?}");
    assert!(!session.auto_refresh);

    for statement in [
        "CREATE (n:ZzUnavailableOne);",
        "CREATE (n:ZzUnavailableTwo);",
    ] {
        let reply = submit(&mut session, statement).await;
        assert!(!reply.stderr.contains("warning:"), "{statement}: {reply:?}");
        assert!(
            !reply.stderr_dim.contains("hint:"),
            "{statement}: {reply:?}"
        );
        assert!(
            !reply.stderr_dim.contains("schema refreshed:"),
            "{statement}: {reply:?}"
        );
    }
    session.shutdown().await;

    let out = session_out(false, OutputFormat::Json, true, false);
    let mut other = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect other session");
    other.schema_unavailable = None;
    other.auto_refresh = true;
    other.note_schema_failure(&Failure::new(
        voyager_ogm::ErrorCode::ExecutionError,
        "transient introspection error",
    ));
    assert!(other.schema_unavailable.is_none());
    assert!(other.auto_refresh);
    other.shutdown().await;

    let quiet_out = session_out(true, OutputFormat::Json, true, false);
    let mut quiet = try_session_with(&stub.uri(), None, QueryFormat::Json, &quiet_out)
        .await
        .expect("connect quiet session");
    quiet.schema_unavailable = None;
    quiet.note_schema_failure(&unsupported);
    let quiet_auto = submit(&mut quiet, ":auto-refresh on").await;
    assert!(
        quiet_auto.stdout.contains("auto-refresh: off"),
        "{quiet_auto:?}"
    );
    assert!(quiet_auto.stderr.is_empty(), "{quiet_auto:?}");
    quiet.shutdown().await;
}

#[tokio::test]
async fn missing_pgq_graph_uri_marks_schema_unavailable_with_hint() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Json, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect session");
    session.schema_unavailable = None;
    session.schema_unavailable_code = None;
    session.schema_unavailable_hint = None;
    session.auto_refresh = true;
    let failure = Failure::new(
        voyager_ogm::ErrorCode::InvalidUri,
        "cannot introspect schema: add ?graph=<name> to the URI",
    );
    session.note_schema_failure(&failure);
    assert!(session.schema_unavailable.is_some());
    assert!(!session.auto_refresh);
    let banner = session.banner_text();
    assert!(banner.contains("schema: n/a"), "{banner}");
    assert!(banner.contains("?graph=<name>"), "{banner}");
    assert!(banner.contains("--graph-name"), "{banner}");

    let refresh = submit(&mut session, ":refresh").await;
    assert!(
        refresh.stderr.contains("INVALID_URI") || !refresh.stderr.is_empty(),
        "{refresh:?}"
    );
    let err = session
        .refresh_schema()
        .await
        .expect_err("unavailable schema");
    assert_eq!(err.error_code, voyager_ogm::ErrorCode::InvalidUri);
    let auto = submit(&mut session, ":auto-refresh on").await;
    assert!(auto.stdout.contains("auto-refresh: off"), "{auto:?}");
    assert!(auto.stderr.contains("?graph=<name>"), "{auto:?}");
    assert!(
        !auto.stderr.contains("not supported by this engine"),
        "{auto:?}"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn timing_and_auto_refresh_arguments_are_case_insensitive() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let mut session = live_session(&stub.uri()).await;
    for (line, expected) in [
        (":timing ON", "timing: on"),
        (":timing Off", "timing: off"),
        (":timing TRUE", "timing: on"),
        (":timing 0", "timing: off"),
    ] {
        let reply = submit(&mut session, line).await;
        assert_ok(&reply, line);
        assert!(reply.stdout.contains(expected), "{line}: {reply:?}");
    }
    for (line, expected) in [
        (":auto-refresh ON", "auto-refresh: on"),
        (":auto-refresh Off", "auto-refresh: off"),
        (":auto-refresh TRUE", "auto-refresh: on"),
        (":auto-refresh 0", "auto-refresh: off"),
    ] {
        let reply = submit(&mut session, line).await;
        assert_ok(&reply, line);
        assert!(reply.stdout.contains(expected), "{line}: {reply:?}");
    }
    session.shutdown().await;
}

#[tokio::test]
async fn unknown_bolt_product_prompt_and_banner_show_bolt() {
    let stub = voyager_drivers::BoltStubServer::start_with_server("SomeDB/1.0", "bolt-1")
        .await
        .expect("start unknown-product Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect unknown-product session");
    assert!(
        session.prompt_label().contains(":bolt]"),
        "{}",
        session.prompt_label()
    );
    let banner = session.banner_text();
    assert!(banner.contains("| bolt |"), "{banner}");
    assert!(!banner.contains("neo4j"), "{banner}");
    session.shutdown().await;
}

// ---------------------------------------------------------------------------
// Live processor tests. Every test skips when its database port is unreachable.
// Objects are prefixed with `zz_shell668_` and removed at the end.
// ---------------------------------------------------------------------------

fn live_host() -> String {
    std::env::var("VOYAGER_TEST_HOST").unwrap_or_else(|_| "127.0.0.1".to_string())
}

fn reachable(port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let host = live_host();
    let Ok(addresses) = (host.as_str(), port).to_socket_addrs() else {
        return false;
    };
    addresses.into_iter().any(|address| {
        TcpStream::connect_timeout(&address, std::time::Duration::from_millis(500)).is_ok()
    })
}

fn unique(tag: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.subsec_nanos())
        .unwrap_or_default();
    format!("{tag}{}x{nanos}", std::process::id())
}

async fn try_live_session(uri: &str) -> Result<ShellSession, Failure> {
    try_live_session_with_dialect(uri, None).await
}

async fn try_live_session_with_dialect(
    uri: &str,
    dialect: Option<&str>,
) -> Result<ShellSession, Failure> {
    try_session_with(uri, dialect, QueryFormat::Json, &test_out()).await
}

async fn try_session_with(
    uri: &str,
    dialect: Option<&str>,
    format: QueryFormat,
    out: &OutputWriter,
) -> Result<ShellSession, Failure> {
    let start = std::env::temp_dir().join(format!("voyager-shell495-{}", unique("cfg")));
    let _ = fs::create_dir_all(&start);
    let mut cfg =
        voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
            start_dir: Some(start.clone()),
            ignore_process_env: true,
            uri: Some(uri.to_string()),
            ..voyager_ogm::config::ConfigLoadOptions::default()
        })
        .expect("load isolated project config");
    if let Some(dialect) = dialect {
        cfg.effective.dialect = dialect.to_string();
    }
    let parsed = ParsedUri::parse(uri).expect("parse live URI");
    let resolved = ResolvedConnection {
        cfg,
        parsed,
        read_only: false,
    };
    let args = ShellArgs {
        connection: crate::exec_cmd::ConnectionArgs::default(),
        guardrails: crate::exec_cmd::GuardrailArgs::default(),
        format: Some(format),
        limit: Some(50),
        timeout: Some("30s".to_string()),
        auto_refresh: false,
        no_auto_refresh: false,
    };
    ShellSession::connect(resolved, &args, out).await
}

async fn live_session(uri: &str) -> ShellSession {
    try_live_session(uri)
        .await
        .expect("connect live shell session")
}

/// Live shell tests share the process-wide Ctrl-C cancel handle, so run them
/// one at a time. Without this a cancellation test could abort another engine's
/// query, and parallel catalog work makes slow-query cancellation flaky.
async fn lock_live_shell() -> tokio::sync::SemaphorePermit<'static> {
    static LOCK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    LOCK.acquire().await.expect("live shell lock")
}

async fn submit(session: &mut ShellSession, line: &str) -> ShellReply {
    session.submit_line(line).await
}

fn assert_ok(reply: &ShellReply, what: &str) {
    assert!(
        reply.stderr.is_empty(),
        "{what} failed: {}\nstdout: {}",
        reply.stderr,
        reply.stdout
    );
}

#[tokio::test]
async fn live_shell_neo4j_query_explain_and_begin_rollback() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let label = unique("ZzShell495Neo");
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    assert!(
        created.stdout.contains("\"name\":\"a\""),
        "{}",
        created.stdout
    );
    let refresh = submit(&mut session, ":refresh").await;
    assert_ok(&refresh, ":refresh");
    assert!(
        session
            .completion
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .labels
            .contains(&label),
        "schema autocomplete did not pick up {label}"
    );

    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let schema = submit(&mut session, ":schema").await;
    assert_ok(&schema, ":schema");
    assert!(schema.stdout.contains(&label), "{}", schema.stdout);
    let labels = submit(&mut session, ":labels").await;
    assert_ok(&labels, ":labels");
    assert!(labels.stdout.contains(&label), "{}", labels.stdout);
    let rels = submit(&mut session, ":rels").await;
    assert_ok(&rels, ":rels");
    let indexes = submit(&mut session, ":indexes").await;
    assert_ok(&indexes, ":indexes");
    let profile = submit(&mut session, ":profile").await;
    assert_ok(&profile, ":profile");
    assert!(profile.stdout.contains("profile:"), "{}", profile.stdout);
    assert!(
        profile.stdout.contains("lexer: cypher\n"),
        "{}",
        profile.stdout
    );
    let help = submit(&mut session, ":help").await;
    assert_ok(&help, ":help");
    assert!(help.stdout.contains(":begin"), "{}", help.stdout);

    let params = submit(&mut session, ":params {\"n\": 1}").await;
    assert_ok(&params, ":params");
    let param_query = submit(&mut session, "RETURN $n AS n;").await;
    assert_ok(&param_query, "parameter query");
    assert!(
        param_query.stdout.contains("\"n\":1"),
        "{}",
        param_query.stdout
    );
    let params_clear = submit(&mut session, ":params clear").await;
    assert_ok(&params_clear, ":params clear");

    let timing = submit(&mut session, ":timing on").await;
    assert_ok(&timing, ":timing on");
    let timed = submit(&mut session, "RETURN 1 AS n;").await;
    assert!(timed.stdout.contains("\"n\":1"), "{}", timed.stdout);
    assert!(timed.stderr.contains("time:"), "{}", timed.stderr);
    let timing_off = submit(&mut session, ":timing off").await;
    assert_ok(&timing_off, ":timing off");

    let limit = submit(&mut session, ":limit 1").await;
    assert_ok(&limit, ":limit 1");
    let limited = submit(&mut session, "UNWIND range(1, 3) AS x RETURN x;").await;
    assert_ok(&limited, "limited query");
    assert!(
        limited.stdout.contains("\"truncated\":true"),
        "{}",
        limited.stdout
    );
    let unlimited = submit(&mut session, ":limit 0").await;
    assert_ok(&unlimited, ":limit 0");

    let spec = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../spec/vectors/valid/basic-match-return.json");
    let compile = submit(&mut session, &format!(":compile {}", spec.display())).await;
    assert_ok(&compile, ":compile");
    assert!(compile.stdout.contains("MATCH"), "{}", compile.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    assert!(begin.stdout.contains("open"), "{}", begin.stdout);
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'rolled'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");
    assert!(
        rollback.stdout.contains("rolled back"),
        "{}",
        rollback.stdout
    );
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after rollback");
    assert!(count.stdout.contains("\"c\":1"), "{}", count.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin again");
    let committed = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'committed'}});"),
    )
    .await;
    assert_ok(&committed, "transaction create for commit");
    let commit = submit(&mut session, ":commit").await;
    assert_ok(&commit, ":commit");
    assert!(commit.stdout.contains("committed"), "{}", commit.stdout);
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after commit");
    assert!(count.stdout.contains("\"c\":2"), "{}", count.stdout);

    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty(), "explain printed no plan");

    let table = submit(&mut session, ":format table").await;
    assert_ok(&table, ":format table");
    let table_query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name ORDER BY name;"),
    )
    .await;
    assert_ok(&table_query, "table query");
    assert!(table_query.stdout.contains('a'), "{}", table_query.stdout);
    let export_path = std::env::temp_dir().join(unique("shell495-export"));
    let export = submit(&mut session, &format!(":export {}", export_path.display())).await;
    assert_ok(&export, ":export");
    let exported = fs::read_to_string(&export_path).expect("read exported result");
    assert!(exported.contains('a'), "{exported}");
    assert!(!exported.contains('\u{1b}'), "export must be plain text");
    let _ = fs::remove_file(&export_path);
    let json = submit(&mut session, ":format json").await;
    assert_ok(&json, ":format json");

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin before quit");
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'quit-rollback'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create before quit");
    let quit = submit(&mut session, ":quit").await;
    assert!(quit.quit, "{quit:?}");
    assert!(quit.stderr.contains("rolling back"), "{quit:?}");
    session.shutdown().await;
    let mut verify = live_session(&uri).await;
    let count = submit(
        &mut verify,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after quit rollback");
    assert!(count.stdout.contains("\"c\":0"), "{}", count.stdout);
    let cleanup = submit(&mut verify, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup after quit");
    verify.shutdown().await;
}

#[tokio::test]
async fn live_shell_meta_command_errors_use_the_shared_renderer() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;

    let cases = [
        ("format xml", "format must be table, json, jsonl or csv"),
        (
            "limit nope",
            "limit expects a non-negative integer, not `nope`",
        ),
        (
            "bogus",
            "unknown meta-command `:bogus`; type :help for the list",
        ),
        ("timing maybe", "timing expects on or off, not `maybe`"),
        ("commit", "no open transaction"),
        ("rollback", "no open transaction"),
        ("export", "export expects a file path"),
        ("explain", "explain expects a query or a previous statement"),
    ];
    for (line, message) in cases {
        let reply = submit(&mut session, &format!(":{line}")).await;
        assert!(reply.stdout.is_empty(), "{line}: {reply:?}");
        assert_eq!(
            reply.stderr,
            format!("error: {message} (INVALID_INPUT)"),
            "{line}: {reply:?}"
        );
    }

    let params = submit(&mut session, ":params nope").await;
    assert!(params.stdout.is_empty(), "{params:?}");
    assert!(
        params
            .stderr
            .starts_with("error: params expects a JSON object: "),
        "{params:?}"
    );
    assert!(params.stderr.ends_with(" (INVALID_INPUT)"), "{params:?}");

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let again = submit(&mut session, ":begin").await;
    assert_eq!(
        again.stderr, "error: a transaction is already open (INVALID_INPUT)",
        "{again:?}"
    );
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_memgraph_query_explain_and_begin_rollback() {
    if !reachable(7688) {
        eprintln!("[SKIP] Memgraph is not reachable on {}:7688", live_host());
        return;
    }
    let label = unique("ZzShell495Mem");
    let uri = format!("bolt://{}:7688", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inserted = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'rolled'}});"),
    )
    .await;
    assert_ok(&inserted, "transaction create");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");
    let count = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN count(*) AS c;"),
    )
    .await;
    assert_ok(&count, "count after rollback");
    assert!(count.stdout.contains("\"c\":1"), "{}", count.stdout);

    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
}

fn compiled_create_label(label: &str) -> String {
    let mut builder = QueryBuilder::new();
    builder.create().node(Some("n"), vec![label]);
    builder
        .compile(
            voyager_ogm::Dialect::Cypher,
            &voyager_ogm::CompileOptions::default(),
        )
        .expect("compile label create")
        .statement
}

fn compiled_delete_label(label: &str) -> String {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("n"), vec![label])
        .detach_delete(vec!["n"]);
    builder
        .compile(
            voyager_ogm::Dialect::Cypher,
            &voyager_ogm::CompileOptions::default(),
        )
        .expect("compile label delete")
        .statement
}

fn terminated(statement: String) -> String {
    if statement.trim_end().ends_with(';') {
        statement
    } else {
        format!("{statement};")
    }
}

fn compiled_create_label_age(graph: &str, label: &str) -> String {
    let mut builder = QueryBuilder::new();
    builder.create().node(Some("n"), vec![label]);
    terminated(
        builder
            .compile(
                voyager_ogm::Dialect::age(graph),
                &voyager_ogm::CompileOptions::default(),
            )
            .expect("compile AGE label create")
            .statement,
    )
}

fn compiled_delete_label_age(graph: &str, label: &str) -> String {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("n"), vec![label])
        .detach_delete(vec!["n"]);
    terminated(
        builder
            .compile(
                voyager_ogm::Dialect::age(graph),
                &voyager_ogm::CompileOptions::default(),
            )
            .expect("compile AGE label delete")
            .statement,
    )
}

#[tokio::test]
async fn live_shell_auto_refresh_creates_and_removes_a_label() {
    let host = live_host();
    let engines = [
        (
            7687,
            "Neo4j",
            format!("bolt://neo4j:voyagerpass123@{host}:7687"),
        ),
        (7688, "Memgraph", format!("bolt://{host}:7688")),
    ];
    for (port, name, uri) in engines {
        if !reachable(port) {
            eprintln!("[SKIP] {name} is not reachable on {host}:{port}");
            continue;
        }
        let started = Instant::now();
        let label = format!("zz_shell668_{}", unique("label"));
        let _guard = lock_live_shell().await;
        let out = session_out(false, OutputFormat::Text, true, false);
        let mut session = try_session_with(&uri, None, QueryFormat::Json, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {name} shell: {error:?}"));
        let auto = submit(&mut session, ":auto-refresh on").await;
        assert_ok(&auto, ":auto-refresh on");
        assert!(auto.stdout.contains("on"), "{}", auto.stdout);

        let create_statement = format!("{};", compiled_create_label(&label));
        let created = submit(&mut session, &create_statement).await;
        assert_ok(&created, "create labelled node");
        assert!(
            created.stderr_dim.contains("schema refreshed:"),
            "auto-refresh did not print a schema summary on {name}: {created:?}"
        );
        assert!(
            session
                .completion
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .labels
                .contains(&label),
            "auto-refresh did not add label {label} on {name}"
        );

        let delete_statement = format!("{};", compiled_delete_label(&label));
        let removed = submit(&mut session, &delete_statement).await;
        assert_ok(&removed, "remove labelled node");
        let refreshed = submit(&mut session, ":refresh").await;
        assert_ok(&refreshed, ":refresh after delete");
        let labels = submit(&mut session, ":labels").await;
        assert_ok(&labels, ":labels after delete");
        assert!(
            !labels.stdout.lines().any(|line| line.trim() == label),
            "label {label} was not removed on {name}: {}",
            labels.stdout
        );
        session.shutdown().await;
        let elapsed = started.elapsed();
        eprintln!(
            "live shell auto-refresh creates and removes label on {name} in {:.3}s",
            elapsed.as_secs_f64()
        );
        assert!(
            elapsed >= std::time::Duration::from_millis(2),
            "{name} live test returned suspiciously fast: {elapsed:?}"
        );
    }
}

#[tokio::test]
async fn live_shell_age_auto_refresh_triggers_on_cypher_body() {
    let host = live_host();
    let port = 5455;
    if !reachable(port) {
        eprintln!("[SKIP] Apache AGE is not reachable on {host}:{port}");
        return;
    }
    let started = Instant::now();
    let graph = format!("zz_shell668_{}", unique("agegraph"));
    let label = format!("zz_shell668_{}", unique("agelabel"));
    let uri = format!("age://postgres:voyagerpass123@{host}:{port}/voyager_graph");
    let _guard = lock_live_shell().await;
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&uri, None, QueryFormat::Json, &out)
        .await
        .expect("connect AGE shell");
    assert!(
        session.banner_text().contains("schema: n/a"),
        "AGE banner must report schema unavailable: {}",
        session.banner_text()
    );
    assert_ok(
        &submit(&mut session, &format!("SELECT create_graph('{graph}');")).await,
        "create AGE graph",
    );
    let auto = submit(&mut session, ":auto-refresh on").await;
    assert!(
        auto.stdout.contains("auto-refresh: off"),
        "AGE auto-refresh must stay off: {auto:?}"
    );
    assert!(
        auto.stderr
            .contains("schema introspection is not supported"),
        "AGE auto-refresh on should explain why it stays off: {auto:?}"
    );
    assert_eq!(auto.stderr.matches("warning:").count(), 1, "{auto:?}");
    assert!(!session.auto_refresh);

    let mut warnings = 0usize;
    let created = submit(&mut session, &compiled_create_label_age(&graph, &label)).await;
    warnings += created.stderr.matches("warning:").count();
    assert!(
        !created.stderr.contains("error:"),
        "create labelled AGE vertex failed: {created:?}"
    );
    let second = submit(&mut session, &compiled_create_label_age(&graph, &label)).await;
    warnings += second.stderr.matches("warning:").count();
    assert!(
        !second.stderr.contains("error:"),
        "second labelled AGE vertex failed: {second:?}"
    );
    let removed = submit(&mut session, &compiled_delete_label_age(&graph, &label)).await;
    warnings += removed.stderr.matches("warning:").count();
    assert!(
        !removed.stderr.contains("error:"),
        "remove labelled AGE vertex failed: {removed:?}"
    );
    assert!(
        warnings <= 1,
        "AGE printed {warnings} warnings across several schema-changing statements"
    );
    for reply in [&created, &second, &removed] {
        assert!(!reply.stderr_dim.contains("hint:"), "{reply:?}");
        assert!(!reply.stderr_dim.contains("schema refreshed:"), "{reply:?}");
    }
    let cleanup = submit(
        &mut session,
        &format!("SELECT drop_graph('{graph}', true);"),
    )
    .await;
    assert!(
        !cleanup.stderr.contains("error:"),
        "drop AGE graph failed: {cleanup:?}"
    );
    session.shutdown().await;
    let elapsed = started.elapsed();
    eprintln!(
        "live shell auto-refresh AGE cypher() trigger in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "Apache AGE live test returned suspiciously fast: {elapsed:?}"
    );
}

#[tokio::test]
async fn live_shell_banner_reports_postgres_and_age_server_versions() {
    let host = live_host();
    let engines = [
        (
            5455,
            "age",
            format!("age://postgres:voyagerpass123@{host}:5455/voyager_graph"),
        ),
        (
            5456,
            "postgres",
            format!("postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph"),
        ),
    ];
    for (port, engine, uri) in engines {
        if !reachable(port) {
            eprintln!("[SKIP] {engine} is not reachable on {host}:{port}");
            continue;
        }
        let _guard = lock_live_shell().await;
        let out = session_out(false, OutputFormat::Text, true, true);
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {engine} shell: {error:?}"));
        let version = session
            .server_info
            .as_ref()
            .and_then(|info| info.version.clone())
            .unwrap_or_else(|| panic!("{engine} server_info has no server_version"));
        let banner = session.banner_text();
        assert!(
            banner.contains(&format!("| {engine} | server {version}")),
            "{engine} banner did not reuse server_version: {banner:?}"
        );
        assert!(!banner.contains("server unknown"), "{banner:?}");
        session.shutdown().await;
    }
}

#[tokio::test]
async fn live_shell_falkordb_query_explain_and_transaction_error() {
    if !reachable(6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {}:6379", live_host());
        return;
    }
    let graph = unique("zz_shell495_falk");
    let label = unique("ZzShell495Falk");
    let uri = format!("falkordb://{}:6379?graph={graph}", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (n:{label} {{name: 'a'}}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&created, "create");
    let query = submit(
        &mut session,
        &format!("MATCH (n:{label}) RETURN n.name AS name;"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("\"a\""), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert!(
        !begin.stderr.is_empty() && begin.stdout.is_empty(),
        "FalkorDB :begin must report a coded error, got {begin:?}"
    );
    let explain = submit(
        &mut session,
        &format!(":explain MATCH (n:{label}) RETURN n;"),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
    if let Ok(parsed) = ParsedUri::parse(&uri)
        && let Ok(mut connection) = voyager_drivers::RedisConnection::connect(&parsed).await
    {
        let _ = connection.execute_raw(&["GRAPH.DELETE", &graph]).await;
        let _ = connection.close().await;
    }
}

#[tokio::test]
async fn live_shell_age_query_explain_and_begin_rollback() {
    if !reachable(5455) {
        eprintln!("[SKIP] Apache AGE is not reachable on {}:5455", live_host());
        return;
    }
    let graph = unique("zz_shell495_age");
    let label = unique("ZzShell495Age");
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let setup = submit(&mut session, &format!("SELECT create_graph('{graph}');")).await;
    assert_ok(&setup, "create graph");
    let create = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ CREATE (n:{label} {{name: 'a'}}) RETURN n $$) AS (n agtype);"
        ),
    )
    .await;
    assert_ok(&create, "create vertex");
    let query = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n.name $$) AS (name agtype);"
        ),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains("a"), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inside = submit(
        &mut session,
        &format!(
            "SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n.name $$) AS (name agtype);"
        ),
    )
    .await;
    assert_ok(&inside, "query in transaction");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    let explain = submit(
        &mut session,
        &format!(
            ":explain SELECT * FROM cypher('{graph}', $$ MATCH (n:{label}) RETURN n $$) AS (n agtype)"
        ),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    let cleanup = submit(
        &mut session,
        &format!("SELECT drop_graph('{graph}', true);"),
    )
    .await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_pg19_query_explain_and_begin_rollback() {
    if !reachable(5456) {
        eprintln!(
            "[SKIP] PostgreSQL 19 is not reachable on {}:5456",
            live_host()
        );
        return;
    }
    let graph = unique("zz_shell495_pg");
    let table = unique("zz_shell495_pg_t");
    let label = unique("ZzShell495Pg");
    let uri = format!(
        "postgresql://postgres:voyagerpass123@{}:5456/voyager_graph?graph={graph}",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    for statement in [
        format!("DROP PROPERTY GRAPH IF EXISTS {graph};"),
        format!("DROP TABLE IF EXISTS {table};"),
        format!("CREATE TABLE {table} (id int primary key, name text);"),
        format!("INSERT INTO {table} VALUES (1, 'a');"),
        format!(
            "CREATE PROPERTY GRAPH {graph} VERTEX TABLES ({table} LABEL \"{label}\" PROPERTIES (id, name));"
        ),
    ] {
        let reply = submit(&mut session, &statement).await;
        assert_ok(&reply, &statement);
    }
    let query = submit(
        &mut session,
        &format!("SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name));"),
    )
    .await;
    assert_ok(&query, "query");
    assert!(query.stdout.contains('a'), "{}", query.stdout);

    let begin = submit(&mut session, ":begin").await;
    assert_ok(&begin, ":begin");
    let inside = submit(
        &mut session,
        &format!("SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name));"),
    )
    .await;
    assert_ok(&inside, "query in transaction");
    let rollback = submit(&mut session, ":rollback").await;
    assert_ok(&rollback, ":rollback");

    let explain = submit(
        &mut session,
        &format!(
            ":explain SELECT * FROM GRAPH_TABLE ({graph} MATCH (p IS \"{label}\") COLUMNS (p.name))"
        ),
    )
    .await;
    assert_ok(&explain, ":explain");
    assert!(!explain.stdout.trim().is_empty());

    for statement in [
        format!("DROP PROPERTY GRAPH IF EXISTS {graph};"),
        format!("DROP TABLE IF EXISTS {table};"),
    ] {
        let reply = submit(&mut session, &statement).await;
        assert_ok(&reply, &statement);
    }
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_neo4j_double_dash_relationship_completes_a_statement() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let label = unique("ZzLexCliNeo");
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let created = submit(
        &mut session,
        &format!("CREATE (a:{label} {{name: 'a'}})-[:KNOWS]->(b:{label} {{name: 'b'}});"),
    )
    .await;
    assert_ok(&created, "create relationship");
    // The OGM emitter always writes `-[]-`, so the shell's `--` operator path
    // can only be exercised with the user text the shell actually receives.
    let query = submit(
        &mut session,
        &format!(
            "MATCH (a:{label} {{name: 'a'}})--(b:{label} {{name: 'b'}}) RETURN b.name AS name;"
        ),
    )
    .await;
    assert_ok(&query, "double-dash relationship query");
    assert!(query.stdout.contains("\"name\":\"b\""), "{}", query.stdout);
    let cleanup = submit(&mut session, &format!("MATCH (n:{label}) DETACH DELETE n;")).await;
    assert_ok(&cleanup, "cleanup");
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_age_statement_split_across_lines_with_a_dollar_quote() {
    if !reachable(5455) {
        eprintln!("[SKIP] Apache AGE is not reachable on {}:5455", live_host());
        return;
    }
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    // The shell receives raw user text; this is the PostgreSQL dollar-quoted
    // literal the scanner must keep together across lines.
    let first = submit(&mut session, "SELECT").await;
    assert_ok(&first, "first line");
    assert!(first.stdout.is_empty(), "{}", first.stdout);
    let second = submit(&mut session, "$$a;b$$ AS v;").await;
    assert_ok(&second, "second line");
    assert!(second.stdout.contains("\"v\":\"a;b\""), "{}", second.stdout);
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_age_follows_the_server_standard_conforming_strings() {
    if !reachable(5455) {
        eprintln!("[SKIP] Apache AGE is not reachable on {}:5455", live_host());
        return;
    }
    let uri = format!(
        "age://postgres:voyagerpass123@{}:5455/voyager_graph",
        live_host()
    );
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    assert_eq!(session.dialect(), DialectConfig::sql_postgres_age(true));

    let off = submit(&mut session, "SET standard_conforming_strings = off;").await;
    assert_ok(&off, "set standard_conforming_strings off");
    assert_eq!(
        session.dialect(),
        DialectConfig::sql_postgres_age(false),
        "the shell must re-read the server value after SET"
    );
    // The shell pins one connection, so running more statements than the old
    // pool's default size cannot silently switch to a fresh `on` connection.
    for _ in 0..12 {
        let reply = submit(&mut session, "SELECT 1 AS n;").await;
        assert_ok(&reply, "statement while standard_conforming_strings is off");
    }
    assert_eq!(
        session.dialect(),
        DialectConfig::sql_postgres_age(false),
        "the server value must survive more statements than the old pool size"
    );
    // An idle pause longer than the pool's default test-on-acquire threshold
    // must not change the lexer either.
    tokio::time::sleep(std::time::Duration::from_secs(20)).await;
    let after_idle = submit(&mut session, "SELECT 2 AS n;").await;
    assert_ok(&after_idle, "statement after an idle pause");
    assert_eq!(
        session.dialect(),
        DialectConfig::sql_postgres_age(false),
        "the server value must survive an idle pause"
    );
    assert_eq!(
        session.client.pool().metrics().connections_created,
        1,
        "the shell must keep one pinned physical connection"
    );
    let first = submit(&mut session, r"SELECT 'a\'' AS x").await;
    assert_ok(&first, "first line with scs off");
    assert!(first.stdout.is_empty(), "{}", first.stdout);
    let second = submit(&mut session, ";").await;
    assert_ok(&second, "second line with scs off");
    assert!(second.stdout.contains("\"x\":\"a'\""), "{}", second.stdout);

    let on = submit(&mut session, "SET standard_conforming_strings = on;").await;
    assert_ok(&on, "restore standard_conforming_strings on");
    assert_eq!(session.dialect(), DialectConfig::sql_postgres_age(true));
    // With the default `on` rule the backslash is an ordinary character, so
    // this needs no second line and the value keeps the backslash.
    let restored = submit(&mut session, r"SELECT 'a\' AS x;").await;
    assert_ok(&restored, "default on rule after restore");
    assert!(
        restored.stdout.contains("\"x\":\"a\\\\\""),
        "{}",
        restored.stdout
    );

    // A connection-level failure may replace the physical connection, so the
    // shell must read the server value again instead of keeping `off`.
    let off_again = submit(&mut session, "SET standard_conforming_strings = off;").await;
    assert_ok(&off_again, "set standard_conforming_strings off again");
    assert_eq!(session.dialect(), DialectConfig::sql_postgres_age(false));
    let terminated = submit(
        &mut session,
        "SELECT pg_terminate_backend(pg_backend_pid());",
    )
    .await;
    assert!(
        !terminated.stderr.is_empty(),
        "terminating the backend must report a connection-level error: {}",
        terminated.stdout
    );
    assert_eq!(
        session.dialect(),
        DialectConfig::sql_postgres_age(true),
        "the shell must re-read the server value after a connection-level failure"
    );
    let after_reconnect = submit(&mut session, "SELECT 1 AS n;").await;
    assert_ok(&after_reconnect, "query after the connection was replaced");
    assert_eq!(session.dialect(), DialectConfig::sql_postgres_age(true));
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_explicit_memgraph_dialect_uses_its_preset() {
    if !reachable(7688) {
        eprintln!("[SKIP] Memgraph is not reachable on {}:7688", live_host());
        return;
    }
    let uri = format!("bolt://{}:7688", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session_with_dialect(&uri, Some("memgraph")).await;
    assert_eq!(session.dialect(), DialectConfig::CYPHER_MEMGRAPH);
    let reply = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&reply, "explicit memgraph query");
    assert!(reply.stdout.contains("\"n\":1"), "{}", reply.stdout);
    session.shutdown().await;
}

async fn live_session_with_dialect(uri: &str, dialect: Option<&str>) -> ShellSession {
    try_live_session_with_dialect(uri, dialect)
        .await
        .expect("connect live shell session")
}

#[tokio::test]
async fn live_shell_bare_bolt_falkordb_uses_the_handshake_product_preset() {
    if !reachable(7689) {
        eprintln!(
            "[SKIP] FalkorDB Bolt is not reachable on {}:7689",
            live_host()
        );
        return;
    }
    let uri = format!("bolt://{}:7689", live_host());
    let _guard = lock_live_shell().await;
    let mut session = match try_live_session(&uri).await {
        Ok(session) => session,
        Err(error) => {
            eprintln!(
                "[SKIP] FalkorDB Bolt on {}:7689 accepts TCP but not a Bolt session: {}",
                live_host(),
                error.message
            );
            return;
        }
    };
    assert_eq!(session.dialect(), DialectConfig::CYPHER_FALKORDB);
    // On FalkorDB a bare `\r` does not end a `//` comment, so everything after
    // the first terminator stays in the comment and this is one statement.
    // Under the Neo4j preset the `\r` would end it and trip the two-statement
    // check instead.
    let reply = submit(
        &mut session,
        "RETURN 42 AS x; // keep going\rRETURN 1 AS y;",
    )
    .await;
    assert_ok(&reply, "FalkorDB product-preset query");
    assert!(reply.stdout.contains("\"x\":42"), "{}", reply.stdout);
    assert!(!reply.stdout.contains("\"y\""), "{}", reply.stdout);
    let begin = submit(&mut session, ":begin").await;
    assert!(
        !begin.stderr.is_empty() && begin.stdout.is_empty(),
        "FalkorDB over Bolt :begin must report an error, got {begin:?}"
    );
    assert!(
        begin.stderr.contains("UNSUPPORTED_FEATURE"),
        "{}",
        begin.stderr
    );
    assert!(begin.stderr.contains("Bolt"), "{}", begin.stderr);
    assert!(begin.stderr.contains("ROLLBACK"), "{}", begin.stderr);
    assert!(
        session.tx.is_none(),
        "no transaction may be open after refusal"
    );
    let spec = call_union_spec_json();
    let compile = submit(&mut session, &format!(":compile {spec}")).await;
    assert!(
        compile.stdout.is_empty() && compile.stderr.contains("UNSUPPORTED_FEATURE"),
        "FalkorDB over Bolt :compile must refuse the gated shape without sending it: {compile:?}"
    );
    session.shutdown().await;
}

#[tokio::test]
async fn live_shell_compile_uses_connected_falkordb_module_version() {
    if !reachable(6379) {
        eprintln!("[SKIP] FalkorDB is not reachable on {}:6379", live_host());
        return;
    }
    let graph = unique("zz_feat611_shellcompile");
    let uri = format!("redis://{}:6379/{graph}", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session_with_dialect(&uri, Some("falkordb")).await;
    let spec = call_union_spec_json();
    let compile = submit(&mut session, &format!(":compile {spec}")).await;
    assert_ok(&compile, ":compile union-in-call");
    assert!(compile.stdout.contains("UNION"), "{}", compile.stdout);
    session.shutdown().await;
    let parsed = ParsedUri::parse(&uri).expect("parse redis uri");
    if let Ok(mut conn) = voyager_drivers::redis::RedisConnection::connect(&parsed).await {
        let graph_name = conn.default_graph().to_string();
        let _ = conn.graph_delete(&graph_name).await;
        let _ = conn.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_shell_ctrl_c_cancels_a_slow_neo4j_query() {
    if !reachable(7687) {
        eprintln!("[SKIP] Neo4j is not reachable on {}:7687", live_host());
        return;
    }
    let uri = format!("bolt://neo4j:voyagerpass123@{}:7687", live_host());
    let _guard = lock_live_shell().await;
    let mut session = live_session(&uri).await;
    let cancellable = std::thread::spawn(|| {
        // The guard is installed just before the query is sent; poll until the
        // processor owns it so a loaded CI host cannot race the first attempt.
        for _ in 0..600 {
            std::thread::sleep(std::time::Duration::from_millis(50));
            if crate::exec_cmd::request_active_cancel() {
                return true;
            }
        }
        false
    });
    let reply = submit(
        &mut session,
        "UNWIND range(1, 1000000000) AS x WITH x WHERE x % 10000 = 0 RETURN x;",
    )
    .await;
    let signalled = cancellable.join().expect("cancel thread");
    assert!(signalled, "no active query handle was installed");
    assert!(
        reply.stderr.to_ascii_uppercase().contains("CANCELLED"),
        "slow query was not cancelled: {:?}",
        reply
    );
    session.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shell_compile_bolt_unknown_product_and_server_info_error_fail_closed() {
    let guarded = call_union_spec_json();
    let plain = serde_json::json!({
        "spec_version": 1,
        "spec_revision": 1,
        "matches": [{"paths": [[["node", "n", ["Person"]]]]}],
        "projections": [["field", "n", "name", null]]
    })
    .to_string();

    // 1. Bolt stub reporting product=None fails closed for a guarded shape and compiles plain specs.
    let unknown_stub = voyager_drivers::BoltStubServer::start_with_server("", "bolt-1")
        .await
        .expect("start unknown-product Bolt stub");
    let mut unknown_session = live_session(&unknown_stub.uri()).await;
    let refused = submit(&mut unknown_session, &format!(":compile {guarded}")).await;
    assert!(refused.stdout.is_empty(), "{refused:?}");
    assert!(
        refused.stderr.contains("UNSUPPORTED_FEATURE"),
        "{refused:?}"
    );
    assert!(
        refused.stderr.contains("server product is unknown"),
        "{refused:?}"
    );
    assert!(refused.stderr.contains("--engine"), "{refused:?}");
    let allowed_plain = submit(&mut unknown_session, &format!(":compile {plain}")).await;
    assert_ok(&allowed_plain, ":compile plain spec on unknown Bolt");
    assert!(allowed_plain.stdout.contains("MATCH"), "{allowed_plain:?}");
    unknown_session.shutdown().await;

    // 2. Startup server_info error kept on ShellSession treats product as unknown and fails closed.
    let neo4j_stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Neo4j Bolt stub");
    let mut session = live_session(&neo4j_stub.uri()).await;

    // Known Neo4j compiles guarded shape cleanly.
    let neo4j_compile = submit(&mut session, &format!(":compile {guarded}")).await;
    assert_ok(&neo4j_compile, ":compile union-in-call on known Neo4j");
    assert!(neo4j_compile.stdout.contains("UNION"), "{neo4j_compile:?}");

    // Simulated startup server_info() failure fails closed and preserves error detail.
    session.server_info = None;
    session.server_info_error = Some("simulated server_info failure".to_string());
    let err_compile = submit(&mut session, &format!(":compile {guarded}")).await;
    assert!(err_compile.stdout.is_empty(), "{err_compile:?}");
    assert!(
        err_compile.stderr.contains("UNSUPPORTED_FEATURE"),
        "{err_compile:?}"
    );
    assert!(
        err_compile.stderr.contains("simulated server_info failure"),
        "{err_compile:?}"
    );
    assert!(err_compile.stderr.contains("--engine"), "{err_compile:?}");
    session.shutdown().await;

    // 3. Explicit falkordb dialect with missing server_info targets FalkorDB guard.
    let mut fk_session = live_session_with_dialect(&neo4j_stub.uri(), Some("falkordb")).await;
    fk_session.server_info = None;
    fk_session.server_info_error = Some("simulated server_info failure".to_string());
    let fk_compile = submit(&mut fk_session, &format!(":compile {guarded}")).await;
    assert!(fk_compile.stdout.is_empty(), "{fk_compile:?}");
    assert!(
        fk_compile.stderr.contains("UNSUPPORTED_FEATURE"),
        "{fk_compile:?}"
    );
    assert!(fk_compile.stderr.contains("4.22.6"), "{fk_compile:?}");
    fk_session.shutdown().await;
}
