use super::*;
use crate::OutputFormat;
use crate::output::{ColorChoice, OutputSettings};
use reedline::{HistoryItem, SearchDirection, SearchQuery, ValidationResult};
#[cfg(feature = "redis")]
use voyager_drivers::AsyncConnection as _;
use voyager_drivers::ResultValue;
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
    voyager_ogm::spec::export::spec_from_ast(&arena, root)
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
            DialectConfig::CYPHER_NEO4J,
        ),
        (
            P::Bolt,
            "memgraph",
            false,
            None,
            true,
            DialectConfig::CYPHER_MEMGRAPH,
        ),
        (
            P::Bolt,
            "falkordb",
            false,
            Some("Neo4j"),
            true,
            DialectConfig::CYPHER_NEO4J,
        ),
        (
            P::Bolt,
            "falkordb",
            false,
            None,
            true,
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            P::Bolt,
            "falkor",
            false,
            Some("Neo4j"),
            true,
            DialectConfig::CYPHER_NEO4J,
        ),
        (
            P::Bolt,
            "falkor",
            false,
            None,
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
            DialectConfig::CYPHER_MEMGRAPH,
        ),
        (
            P::Bolt,
            "cypher_25",
            false,
            None,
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
fn server_product_wins_over_conflicting_explicit_dialect() {
    for dialect in ["falkordb", "falkor"] {
        let resolved = shell_dialect_for(
            voyager_drivers::DatabaseProtocol::Bolt,
            dialect,
            false,
            Some("Neo4j/5.26.0"),
            true,
        );
        assert_eq!(resolved, DialectConfig::CYPHER_NEO4J, "{dialect}");
    }
    let cases: [(&str, Option<&str>, DialectConfig); 6] = [
        (
            "memgraph",
            Some("FalkorDB/4.14.0"),
            DialectConfig::CYPHER_FALKORDB,
        ),
        (
            "memgraph",
            Some("Neo4j/5.26.0"),
            DialectConfig::CYPHER_NEO4J,
        ),
        ("iso_gql", Some("Neo4j/5.26.0"), DialectConfig::CYPHER_NEO4J),
        ("iso_gql", None, DialectConfig::ISO_GQL),
        ("memgraph", None, DialectConfig::CYPHER_MEMGRAPH),
        ("falkor", None, DialectConfig::CYPHER_FALKORDB),
    ];
    for (dialect, product, expected) in cases {
        assert_eq!(
            shell_dialect_for(
                voyager_drivers::DatabaseProtocol::Bolt,
                dialect,
                false,
                product,
                true,
            ),
            expected,
            "{dialect} product={product:?}"
        );
    }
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
    assert_eq!(
        parse_command(":describe Person"),
        Some(ShellCommand::Describe("Person".into()))
    );
    assert_eq!(
        parse_command(":describe :KNOWS"),
        Some(ShellCommand::Describe(":KNOWS".into()))
    );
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
        parse_command(":datatypes off"),
        Some(ShellCommand::Datatypes(Some("off".into())))
    );
    assert_eq!(
        parse_command(":expanded"),
        Some(ShellCommand::Expanded(None))
    );
    assert_eq!(
        parse_command(":expanded auto"),
        Some(ShellCommand::Expanded(Some("auto".into())))
    );
    assert_eq!(parse_command(":history"), Some(ShellCommand::History(None)));
    assert_eq!(
        parse_command(":history RETURN"),
        Some(ShellCommand::History(Some("RETURN".into())))
    );
    assert_eq!(
        parse_command(":rerun"),
        Some(ShellCommand::Rerun(String::new()))
    );
    assert_eq!(
        parse_command(":rerun 2"),
        Some(ShellCommand::Rerun("2".into()))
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
    assert_eq!(parse_command(":q"), Some(ShellCommand::Quit));
    assert_eq!(parse_command(":exit"), Some(ShellCommand::Quit));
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
    history
        .save(HistoryItem::from_command_line(":history"))
        .expect("save ignored history command");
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
    assert!(!should_record_history(":history"));
    assert!(!should_record_history(":history RETURN"));
    assert!(!should_record_history(":rerun"));
    assert!(!should_record_history(":rerun 2"));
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
        label_properties: BTreeMap::new(),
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
        label_properties: BTreeMap::new(),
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
        label_properties: BTreeMap::new(),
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
            label_properties: BTreeMap::new(),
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
        label_properties: BTreeMap::from([
            ("Person".to_string(), vec!["name".into(), "age".into()]),
            ("Company".to_string(), vec!["name".into()]),
        ]),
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
    let rerun = completer.complete(":rer", 4);
    assert_eq!(rerun.len(), 1);
    assert_eq!(rerun[0].value, ":rerun");
    assert_eq!(
        rerun[0].description.as_deref(),
        Some("Load a history entry into the prompt for editing")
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
    let data = completion_fixture();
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
        ":describe",
        ":describe Person",
        ":describe :KNOWS",
        ":describe Missing",
        ":expanded",
        ":expanded on",
        ":expanded auto",
        ":expanded off",
        ":history",
        ":history 2",
        ":history MATCH",
    ] {
        assert!(
            meta_line_submits_complete(line, false, &data),
            "{line:?} should submit on Enter"
        );
    }
    for line in [
        ":he",
        ":format j",
        ":timing o",
        ":expanded a",
        ":help bogus",
        ":zz",
        ":compile ",
        ":export ",
        ":describe ",
        ":describe Pe",
        "RETURN 1;",
    ] {
        assert!(
            !meta_line_submits_complete(line, false, &data),
            "{line:?} should accept the highlighted suggestion or submit normally"
        );
    }
    for line in [
        ":help ",
        ":timing ",
        ":format ",
        ":auto-refresh ",
        ":format json",
        ":describe Person",
    ] {
        assert!(
            !meta_line_submits_complete(line, true, &data),
            "{line:?} should accept the selected argument after menu navigation"
        );
    }
}

#[test]
fn meta_menu_hides_selection_only_for_optional_empty_arguments() {
    for line in [
        ":help ",
        ":timing ",
        ":format ",
        ":auto-refresh ",
        ":expanded ",
        ":datatypes ",
        ":history ",
        ":explain ",
        ":q ",
    ] {
        assert!(
            meta_line_hides_menu_selection(line),
            "{line:?} should draw no selection until the menu is navigated"
        );
    }
    for line in [
        ":help",
        ":format j",
        ":timing o",
        ":describe ",
        ":compile ",
        ":export ",
        ":describe Pe",
        "RETURN 1;",
    ] {
        assert!(
            !meta_line_hides_menu_selection(line),
            "{line:?} should keep the highlighted first suggestion"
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
    let datatypes = completer.complete(":datatypes ", ":datatypes ".len());
    assert_eq!(
        datatypes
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
fn describe_completion_suggests_labels_and_relationship_types() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let all = completer.complete(":describe ", ":describe ".len());
    assert_eq!(
        all.iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["Person", "Company", ":WORKS_AT", ":KNOWS"]
    );
    assert!(all.iter().all(|suggestion| suggestion.span.start == 10));
    let labels = completer.complete(":describe Per", ":describe Per".len());
    assert_eq!(labels.len(), 1);
    assert_eq!(labels[0].value, "Person");
    let relationships = completer.complete(":describe :K", ":describe :K".len());
    assert_eq!(relationships.len(), 1);
    assert_eq!(relationships[0].value, ":KNOWS");
    assert!(
        completer
            .complete(":describe Person ", ":describe Person ".len())
            .is_empty()
    );
    let exact_label = completer.complete(":describe Person", ":describe Person".len());
    assert_eq!(exact_label.len(), 1);
    assert_eq!(exact_label[0].value, "Person");
    let exact_relationship = completer.complete(":describe :KNOWS", ":describe :KNOWS".len());
    assert_eq!(exact_relationship.len(), 1);
    assert_eq!(exact_relationship[0].value, ":KNOWS");
    let data = completion_fixture();
    assert!(meta_arg_has_suggestions(":describe ", &data));
    assert!(meta_arg_has_suggestions(":describe Per", &data));
    assert!(meta_arg_has_suggestions(":describe :K", &data));
    assert!(!meta_arg_has_suggestions(":describe Missing", &data));
    assert!(!meta_arg_has_suggestions(":describe Person ", &data));
    assert!(!meta_arg_has_suggestions(":describe Person extra", &data));
}

#[test]
fn expanded_completion_offers_auto_on_off_and_history_has_no_argument_menu() {
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let all = completer.complete(":expanded ", ":expanded ".len());
    assert_eq!(
        all.iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["auto", "on", "off"]
    );
    let auto = completer.complete(":expanded a", ":expanded a".len());
    assert_eq!(auto.len(), 1);
    assert_eq!(auto[0].value, "auto");
    assert!(
        completer
            .complete(":expanded z", ":expanded z".len())
            .is_empty()
    );
    assert!(meta_arg_has_suggestions(
        ":expanded ",
        &completion_fixture()
    ));
    assert!(meta_arg_has_suggestions(
        ":expanded a",
        &completion_fixture()
    ));
    assert!(!meta_arg_has_suggestions(
        ":expanded z",
        &completion_fixture()
    ));
    assert!(
        completer
            .complete(":history ", ":history ".len())
            .is_empty()
    );
    assert!(
        completer
            .complete(":history M", ":history M".len())
            .is_empty()
    );
    assert!(completer.complete(":rerun ", ":rerun ".len()).is_empty());
    assert!(!meta_arg_has_suggestions(":rerun ", &completion_fixture()));
}

#[test]
fn meta_argument_completion_offers_and_submits_exact_matches() {
    let mut data = completion_fixture();
    data.labels = vec!["zz_fix704_P".into(), "zz_fix704_PQ".into()];
    data.relationship_types = vec!["ZZ_FIX704_REL".into(), "ZZ_FIX704_REL2".into()];
    let mut completer = ShellCompleter::new(
        Arc::new(RwLock::new(data.clone())),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let labels = completer.complete(":describe zz_fix704_P", ":describe zz_fix704_P".len());
    assert_eq!(
        labels
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["zz_fix704_P", "zz_fix704_PQ"]
    );
    let rels = completer.complete(":describe :ZZ_FIX704_REL", ":describe :ZZ_FIX704_REL".len());
    assert_eq!(
        rels.iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec![":ZZ_FIX704_REL", ":ZZ_FIX704_REL2"]
    );
    assert!(meta_line_submits_complete(
        ":describe zz_fix704_P",
        false,
        &data
    ));
    assert!(meta_line_submits_complete(
        ":describe :ZZ_FIX704_REL",
        false,
        &data
    ));
    assert!(!meta_line_submits_complete(
        ":describe zz_fix704_",
        false,
        &data
    ));
    assert!(!meta_line_submits_complete(
        ":describe zz_fix704_P",
        true,
        &data
    ));
    assert!(!meta_line_submits_complete(
        ":describe :ZZ_FIX704_REL",
        true,
        &data
    ));

    let fixture = completion_fixture();
    let mut completer = fixture_completer(DialectConfig::CYPHER_NEO4J);
    let help_colon = completer.complete(":help :format", ":help :format".len());
    assert_eq!(help_colon.len(), 1);
    assert_eq!(help_colon[0].value, ":format");
    let help_bare = completer.complete(":help format", ":help format".len());
    assert_eq!(help_bare.len(), 1);
    assert_eq!(help_bare[0].value, ":format");
    let format_exact = completer.complete(":format json", ":format json".len());
    assert_eq!(
        format_exact
            .iter()
            .map(|suggestion| suggestion.value.as_str())
            .collect::<Vec<_>>(),
        vec!["json", "jsonl"]
    );
    assert!(meta_line_submits_complete(":format json", false, &fixture));
    assert!(!meta_line_submits_complete(":format json", true, &fixture));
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
    let data = completion_fixture();
    assert!(meta_arg_has_suggestions(":help ", &data));
    assert!(meta_arg_has_suggestions(":help fo", &data));
    assert!(meta_arg_has_suggestions(":help :format", &data));
    assert!(!meta_arg_has_suggestions(":help :format ", &data));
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
    assert_eq!(meta_command_hint(":h"), None);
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
            label_properties: BTreeMap::new(),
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
fn property_completion_is_scoped_to_the_variable_label_when_known() {
    let data = CompletionData {
        labels: vec!["Person".into(), "Company".into()],
        relationship_types: Vec::new(),
        properties: vec!["name".into(), "age".into(), "industry".into()],
        label_properties: BTreeMap::from([
            ("Person".to_string(), vec!["name".into(), "age".into()]),
            (
                "Company".to_string(),
                vec!["industry".into(), "name".into()],
            ),
        ]),
        meta_commands: META_COMMANDS
            .iter()
            .map(|command| command.name.to_string())
            .collect(),
        params: Vec::new(),
        keywords: Vec::new(),
    };
    let mut completer = ShellCompleter::new(
        Arc::new(RwLock::new(data)),
        session_dialect(DialectConfig::CYPHER_NEO4J),
    );
    let mut values = |line: &str| {
        completer
            .complete(line, line.len())
            .into_iter()
            .map(|suggestion| suggestion.value)
            .collect::<Vec<_>>()
    };
    assert_eq!(values("MATCH (n:Person) RETURN n."), vec!["age", "name"]);
    assert_eq!(values("MATCH (n:Company) WHERE n.i"), vec!["industry"]);
    assert_eq!(
        values("MATCH (n:Person {name: 'Ada'}) RETURN n.na"),
        vec!["name"]
    );
    assert_eq!(values("MATCH (n:Person)\nRETURN n."), vec!["age", "name"]);
    assert_eq!(
        values("MATCH (n) WHERE n:Person RETURN n."),
        vec!["age", "name"]
    );
    assert_eq!(
        values("MATCH (n:Person:Company) RETURN n."),
        vec!["age", "industry", "name"]
    );
    // Label expressions and repeated bindings collect every positive label.
    for line in [
        "MATCH (n:Person|Company) RETURN n.",
        "MATCH (n:(Person|Company)) RETURN n.",
        "MATCH (n:Person&Company) RETURN n.",
        "MATCH (n:Person) MATCH (n:Company) RETURN n.",
        "MATCH (n:Person) OPTIONAL MATCH (n:Company) RETURN n.",
        "MATCH (n:Person) WHERE n:Company RETURN n.",
        "MATCH (n) WHERE n:Person OR n:Company RETURN n.",
    ] {
        assert_eq!(values(line), vec!["age", "industry", "name"], "{line}");
    }
    assert_eq!(
        values("MATCH (n:Person) RETURN n; MATCH (m:Company) RETURN m."),
        vec!["industry", "name"]
    );
    assert_eq!(values("MATCH (n:`Person`) RETURN n."), vec!["age", "name"]);
    // Negated labels never contribute properties.
    for line in [
        "MATCH (n:Person) WHERE NOT n:Company RETURN n.",
        "MATCH (n:Person) WHERE NOT (n:Company) RETURN n.",
        "MATCH (n:Person:!Company) RETURN n.",
    ] {
        assert_eq!(values(line), vec!["age", "name"], "{line}");
    }
    for line in [
        "MATCH (n:!Company) RETURN n.",
        "MATCH (n) WHERE NOT n:Company RETURN n.",
        "MATCH (p:Person) WITH p AS n RETURN n.",
        "MATCH (n:Person) WHERE n:$label RETURN n.",
    ] {
        assert_eq!(values(line), vec!["name", "age", "industry"], "{line}");
    }
    // An unlabeled or differently named variable keeps the global property list.
    assert_eq!(values("MATCH (n:Person) RETURN n. "), vec!["age", "name"]);
    assert_eq!(
        values("MATCH (n) RETURN n."),
        vec!["name", "age", "industry"]
    );
    assert_eq!(
        values("MATCH (n:Person) RETURN m."),
        vec!["name", "age", "industry"]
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
    assert_eq!(parse_command(":exit"), Some(ShellCommand::Quit));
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
    let text = render_shell_table(&out, &columns, &rows, &[], false, None, 44);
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
    assert_eq!(crate::table_fit::resolve_terminal_width(Some(10), None), 10);
    assert_eq!(crate::table_fit::resolve_terminal_width(Some(4), None), 5);
    assert_eq!(crate::table_fit::resolve_terminal_width(Some(5), None), 5);
    assert_eq!(
        crate::table_fit::resolve_terminal_width(None, Some("12")),
        12
    );
    assert_eq!(crate::table_fit::resolve_terminal_width(None, None), 80);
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
        let text = render_shell_table(&out, &columns, &rows, &[], false, None, width);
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
        let text = render_shell_table(&out, &columns, &rows, &[], false, None, width);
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
    let text = render_shell_table(&out, &columns, &rows, &[], false, None, 80);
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
    let text = render_shell_table(&out, &columns, &rows, &[], false, None, 100);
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
fn compact_node_prefers_identifying_properties_over_map_order() {
    use std::sync::Arc;
    use voyager_drivers::value::{ResultMap, ResultNode};
    let node = |entries: Vec<(&str, ResultValue)>| ResultNode {
        id: 1,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::from_entries(
            entries
                .into_iter()
                .map(|(key, value)| (Arc::from(key), value))
                .collect(),
        ),
        element_id: None,
    };
    let cases: Vec<(Vec<(&str, ResultValue)>, &str)> = vec![
        (
            vec![
                ("tag", ResultValue::Str("x".into())),
                ("age", ResultValue::Int(30)),
                ("name", ResultValue::Str("Ada".into())),
            ],
            "(:Person {name: \"Ada\", …})",
        ),
        (
            vec![
                ("tag", ResultValue::Str("x".into())),
                ("email", ResultValue::Str("ada@example.com".into())),
            ],
            "(:Person {email: \"ada@example.com\", …})",
        ),
        (
            vec![
                ("other", ResultValue::Str("x".into())),
                ("id", ResultValue::Int(7)),
            ],
            "(:Person {id: 7, …})",
        ),
        (
            vec![
                ("key", ResultValue::Str("k".into())),
                ("title", ResultValue::Str("T".into())),
            ],
            "(:Person {title: \"T\", …})",
        ),
        (
            vec![
                ("email", ResultValue::Str("e".into())),
                ("name", ResultValue::Str("N".into())),
            ],
            "(:Person {name: \"N\", …})",
        ),
        (
            vec![("tag", ResultValue::Str("x".into()))],
            "(:Person {tag: \"x\"})",
        ),
    ];
    for (entries, expected) in cases {
        assert_eq!(render::compact_node(&node(entries)), expected);
    }
}

#[test]
fn compact_path_cells_show_forward_reverse_and_folded_multi_hop_chains() {
    use std::sync::Arc;
    use voyager_drivers::value::{ResultMap, ResultNode, ResultPath, ResultRelationship};
    let node = |id: i64, label: &str, name: &str| ResultNode {
        id,
        labels: vec![Arc::from(label)],
        properties: ResultMap::from_entries(vec![(
            Arc::from("name"),
            ResultValue::Str(name.into()),
        )]),
        element_id: None,
    };
    let rel = |id: i64, start: i64, end: i64, rel_type: &str| ResultRelationship {
        id,
        start_node_id: start,
        end_node_id: end,
        rel_type: Arc::from(rel_type),
        properties: ResultMap::new(),
        element_id: None,
        start_element_id: None,
        end_element_id: None,
    };
    let cell = |path: ResultPath| render::interactive_cell(&ResultValue::Path(Box::new(path))).text;

    let forward = cell(ResultPath {
        nodes: vec![node(1, "Person", "Ada"), node(2, "Person", "Grace")],
        relationships: vec![rel(10, 1, 2, "KNOWS")],
    });
    assert_eq!(
        forward,
        "(:Person {name: \"Ada\"})-[:KNOWS]->(:Person {name: \"Grace\"})"
    );

    let reverse = cell(ResultPath {
        nodes: vec![node(1, "Person", "Ada"), node(2, "Person", "Grace")],
        relationships: vec![rel(10, 2, 1, "KNOWS")],
    });
    assert_eq!(
        reverse,
        "(:Person {name: \"Ada\"})<-[:KNOWS]-(:Person {name: \"Grace\"})"
    );

    let three_hops = cell(ResultPath {
        nodes: vec![
            node(1, "N", "N1"),
            node(2, "N", "N2"),
            node(3, "N", "N3"),
            node(4, "N", "N4"),
        ],
        relationships: vec![
            rel(10, 1, 2, "R1"),
            rel(11, 2, 3, "R2"),
            rel(12, 3, 4, "R3"),
        ],
    });
    assert_eq!(
        three_hops,
        "(:N {name: \"N1\"})-[:R1]->…(+1 hop)…-[:R3]->(:N {name: \"N4\"})"
    );

    let four_hops = cell(ResultPath {
        nodes: vec![
            node(10, "N", "N10"),
            node(11, "N", "N11"),
            node(12, "N", "N12"),
            node(13, "N", "N13"),
            node(14, "N", "N14"),
        ],
        relationships: vec![
            rel(20, 10, 11, "R1"),
            rel(21, 11, 12, "R2"),
            rel(22, 12, 13, "R3"),
            rel(23, 14, 13, "R4"),
        ],
    });
    assert_eq!(
        four_hops,
        "(:N {name: \"N10\"})-[:R1]->…(+2 hops)…<-[:R4]-(:N {name: \"N14\"})"
    );
}

#[test]
fn compact_cells_render_bytes_points_lists_and_maps() {
    use std::sync::Arc;
    use voyager_drivers::value::{Point2D, Point3D, ResultMap, ResultNode};
    let cell = |value: &ResultValue| render::interactive_cell(value).text;

    assert_eq!(
        cell(&ResultValue::Bytes(
            vec![0xde, 0xad, 0xbe, 0xef, 0x01].into_boxed_slice()
        )),
        "<5 bytes: deadbeef…>"
    );
    assert_eq!(
        cell(&ResultValue::Bytes(vec![0x01, 0x02].into_boxed_slice())),
        "<2 bytes: 0102>"
    );
    assert_eq!(
        cell(&ResultValue::Bytes(Vec::new().into_boxed_slice())),
        "<0 bytes>"
    );

    assert_eq!(
        cell(&ResultValue::Point2D(Box::new(Point2D {
            srid: 4326,
            x: 1.5,
            y: 2.0,
        }))),
        "point(x: 1.5, y: 2.0, srid: 4326)"
    );
    assert_eq!(
        cell(&ResultValue::Point3D(Box::new(Point3D {
            srid: 4979,
            x: 1.5,
            y: 2.0,
            z: 3.0,
        }))),
        "point(x: 1.5, y: 2.0, z: 3.0, srid: 4979)"
    );

    let seven_ints = ResultValue::List(
        (1..=7)
            .map(ResultValue::Int)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    assert_eq!(cell(&seven_ints), "[1, 2, 3, 4, 5, … (+2)]");
    assert_eq!(
        cell(&ResultValue::List(
            vec![ResultValue::Str("a".into()), ResultValue::Str("b".into())].into_boxed_slice()
        )),
        "[\"a\", \"b\"]"
    );
    assert_eq!(
        cell(&ResultValue::List(Vec::new().into_boxed_slice())),
        "[]"
    );

    let six_entries = ResultMap::from_entries(
        (1..=6)
            .map(|index| {
                (
                    Arc::from(format!("k{index}").as_str()),
                    ResultValue::Int(index),
                )
            })
            .collect::<Vec<_>>(),
    );
    assert_eq!(
        cell(&ResultValue::Map(six_entries)),
        "{k1: 1, k2: 2, k3: 3, k4: 4, k5: 5, … (+1)}"
    );
    let mixed_keys = ResultMap::from_entries(vec![
        (Arc::from("first name"), ResultValue::Str("Ada".into())),
        (Arc::from("count"), ResultValue::Int(2)),
    ]);
    assert_eq!(
        cell(&ResultValue::Map(mixed_keys)),
        "{\"first name\": \"Ada\", count: 2}"
    );

    let node = ResultNode {
        id: 1,
        labels: vec![Arc::from("N")],
        properties: ResultMap::from_entries(vec![(Arc::from("items"), seven_ints.clone())]),
        element_id: None,
    };
    assert_eq!(
        cell(&ResultValue::Node(Box::new(node))),
        "(:N {items: [1, 2, 3, 4, 5, … (+2)]})"
    );
}

#[test]
fn compact_cells_keep_datatype_labels_and_alignment() {
    use std::sync::Arc;
    use voyager_drivers::value::{Point2D, ResultMap, ResultNode, ResultPath};
    let out = interactive_out(true);
    let columns = vec![
        "p".to_string(),
        "b".to_string(),
        "pt".to_string(),
        "list".to_string(),
        "map".to_string(),
    ];
    let path = ResultValue::Path(Box::new(ResultPath {
        nodes: vec![ResultNode {
            id: 1,
            labels: vec![Arc::from("N")],
            properties: ResultMap::new(),
            element_id: None,
        }],
        relationships: Vec::new(),
    }));
    let rows = vec![vec![
        path,
        ResultValue::Bytes(vec![1, 2].into_boxed_slice()),
        ResultValue::Point2D(Box::new(Point2D {
            srid: 4326,
            x: 1.5,
            y: 2.0,
        })),
        ResultValue::List(vec![ResultValue::Int(1)].into_boxed_slice()),
        ResultValue::Map(ResultMap::new()),
    ]];
    let rendered = render_shell_table(&out, &columns, &rows, &[], true, None, 100);
    let plain = strip_ansi(&rendered);
    assert_type_cells(
        &plain,
        &["path", "bytes", "point", "list<int>", "map"],
        "compact cell datatypes",
    );
    assert!(plain.contains("(:N)"), "{plain}");
    assert!(plain.contains("<2 bytes: 0102>"), "{plain}");
    assert!(
        plain.contains("point(x: 1.5, y: 2.0, srid: 4326)"),
        "{plain}"
    );
    assert!(plain.contains("[1]"), "{plain}");
    assert!(plain.contains("{}"), "{plain}");
}

#[test]
fn compact_cells_keep_non_interactive_output_values_full() {
    use std::sync::Arc;
    use voyager_drivers::value::{Point2D, ResultMap, ResultNode, ResultPath};
    let node = ResultNode {
        id: 1,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::from_entries(vec![(
            Arc::from("name"),
            ResultValue::Str("Ada".into()),
        )]),
        element_id: Some(Arc::from("el-1")),
    };
    let path = ResultValue::Path(Box::new(ResultPath {
        nodes: vec![node],
        relationships: Vec::new(),
    }));
    let bytes = ResultValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef, 0x01].into_boxed_slice());
    let point = ResultValue::Point2D(Box::new(Point2D {
        srid: 4326,
        x: 1.5,
        y: 2.0,
    }));
    let list = ResultValue::List(
        (1..=7)
            .map(ResultValue::Int)
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let map = ResultValue::Map(ResultMap::from_entries(
        (1..=6)
            .map(|index| {
                (
                    Arc::from(format!("k{index}").as_str()),
                    ResultValue::Int(index),
                )
            })
            .collect::<Vec<_>>(),
    ));
    let columns = vec![
        "path".to_string(),
        "bytes".to_string(),
        "point".to_string(),
        "list".to_string(),
        "map".to_string(),
    ];
    let rows = vec![vec![path, bytes, point, list, map]];
    let out = output_with(false, false);

    let json = render_buffered_rows(&columns, &rows, QueryFormat::Json, None, &out);
    let parsed: serde_json::Value = serde_json::from_str(&json.text).expect("json output");
    let row = &parsed["rows"][0];
    assert_eq!(row["path"]["kind"], "path");
    assert_eq!(row["path"]["nodes"][0]["element_id"], "el-1");
    assert_eq!(
        row["bytes"],
        serde_json::json!([222, 173, 190, 239, 1]),
        "{}",
        json.text
    );
    assert_eq!(
        row["point"],
        serde_json::json!({"srid": 4326, "x": 1.5, "y": 2.0}),
        "{}",
        json.text
    );
    assert_eq!(
        row["list"],
        serde_json::json!([1, 2, 3, 4, 5, 6, 7]),
        "{}",
        json.text
    );
    assert_eq!(row["map"]["k6"], 6, "{}", json.text);

    let csv = render_buffered_rows(&columns, &rows, QueryFormat::Csv, None, &out);
    assert!(csv.text.contains("222,173,190,239,1"), "{}", csv.text);
    assert!(csv.text.contains("relationships"), "{}", csv.text);
    assert!(csv.text.contains("k6"), "{}", csv.text);
    let jsonl = render_buffered_rows(&columns, &rows, QueryFormat::Jsonl, None, &out);
    assert!(jsonl.text.contains("\"kind\":\"path\""), "{}", jsonl.text);
    assert!(jsonl.text.contains("[222,173,190,239,1]"), "{}", jsonl.text);
    assert!(jsonl.text.contains("\"k6\":6"), "{}", jsonl.text);

    for out in [output_with(false, true), output_with(true, false)] {
        let table = render_buffered_rows(&columns, &rows, QueryFormat::Table, None, &out);
        assert!(table.text.contains("\"kind\":\"path\""), "{}", table.text);
        assert!(table.text.contains("[222,173,190,239,1]"), "{}", table.text);
        assert!(table.text.contains("el-1"), "{}", table.text);
        assert!(!table.text.contains("deadbeef"), "{}", table.text);
        assert!(!table.text.contains("point(x:"), "{}", table.text);
        assert!(!table.text.contains("… (+"), "{}", table.text);
    }
}

#[tokio::test]
async fn compact_cells_keep_export_output_values_full() {
    use std::sync::Arc;
    use voyager_drivers::value::{Point2D, ResultMap, ResultNode, ResultPath};
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect export session");
    let columns = vec![
        "path".to_string(),
        "bytes".to_string(),
        "point".to_string(),
        "list".to_string(),
        "map".to_string(),
    ];
    let rows = vec![vec![
        ResultValue::Path(Box::new(ResultPath {
            nodes: vec![ResultNode {
                id: 1,
                labels: vec![Arc::from("Person")],
                properties: ResultMap::from_entries(vec![(
                    Arc::from("name"),
                    ResultValue::Str("Ada".into()),
                )]),
                element_id: None,
            }],
            relationships: Vec::new(),
        })),
        ResultValue::Bytes(vec![0xde, 0xad, 0xbe, 0xef, 0x01].into_boxed_slice()),
        ResultValue::Point2D(Box::new(Point2D {
            srid: 4326,
            x: 1.5,
            y: 2.0,
        })),
        ResultValue::List(
            (1..=7)
                .map(ResultValue::Int)
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        ),
        ResultValue::Map(ResultMap::from_entries(
            (1..=6)
                .map(|index| {
                    (
                        Arc::from(format!("k{index}").as_str()),
                        ResultValue::Int(index),
                    )
                })
                .collect::<Vec<_>>(),
        )),
    ]];
    session.last_result = Some(LastResult {
        columns,
        rows,
        column_hints: Vec::new(),
        statement: "RETURN path, bytes, point, list, map".to_string(),
    });
    let dir = std::env::temp_dir().join(unique("compact-export"));
    fs::create_dir_all(&dir).expect("create export dir");
    let path = dir.join("out.txt");
    let reply = submit(&mut session, &format!(":export {}", path.display())).await;
    assert_ok(&reply, ":export compact cells");
    let exported = fs::read_to_string(&path).expect("read export");
    assert!(exported.contains("\"kind\":\"path\""), "{exported}");
    assert!(exported.contains("[222,173,190,239,1]"), "{exported}");
    assert!(exported.contains("\"srid\":4326"), "{exported}");
    assert!(exported.contains("k6"), "{exported}");
    assert!(!exported.contains("deadbeef"), "{exported}");
    assert!(!exported.contains("point(x:"), "{exported}");
    session.shutdown().await;
    let _ = fs::remove_dir_all(&dir);
}

fn describe_test_schema() -> voyager_drivers::introspect::GraphSchema {
    use voyager_drivers::introspect::{
        ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, SchemaBuilder, SourceInfo,
    };
    let mut builder = SchemaBuilder::new();
    builder.declare_property_type(EntityKind::Node, "Person", "name", "STRING");
    builder.declare_property_type(EntityKind::Node, "Person", "age", "INTEGER");
    builder.add_property_type(EntityKind::Node, "Person", "email", Some("STRING"));
    builder.add_endpoint("KNOWS", Some("Person"), Some("Person"));
    builder.declare_property_type(EntityKind::Relationship, "KNOWS", "since", "INTEGER");
    builder.add_constraint(ConstraintEntry {
        entity: EntityKind::Node,
        label_or_type: "Person".to_string(),
        properties: vec!["email".to_string()],
        kind: ConstraintKind::Unique,
        property_type: None,
        name: Some("person_email".to_string()),
        engine_type: "UNIQUENESS".to_string(),
        confidence: None,
    });
    builder.add_constraint(ConstraintEntry {
        entity: EntityKind::Node,
        label_or_type: "Person".to_string(),
        properties: vec!["age".to_string()],
        kind: ConstraintKind::Type,
        property_type: Some("INTEGER".to_string()),
        name: Some("person_age_type".to_string()),
        engine_type: "TYPE".to_string(),
        confidence: None,
    });
    builder.add_index(IndexEntry {
        entity: EntityKind::Node,
        labels_or_types: vec!["Person".to_string()],
        properties: vec!["name".to_string()],
        index_type: "BTREE".to_string(),
        name: Some("person_name".to_string()),
        owning_constraint: None,
        engine_type: "BTREE".to_string(),
        options: None,
        confidence: None,
    });
    builder.add_index(IndexEntry {
        entity: EntityKind::Relationship,
        labels_or_types: vec!["KNOWS".to_string()],
        properties: vec!["since".to_string()],
        index_type: "BTREE".to_string(),
        name: Some("knows_since".to_string()),
        owning_constraint: None,
        engine_type: "BTREE".to_string(),
        options: None,
        confidence: None,
    });
    builder.finish(SourceInfo {
        engine: "neo4j".to_string(),
        server_version: Some("5.26.0".to_string()),
        edition: None,
        database: None,
        sample_size: 0,
    })
}

#[test]
fn describe_renders_label_and_relationship_from_cached_schema() {
    let schema = describe_test_schema();
    let label = render::describe_label(&schema, "Person").expect("label description");
    assert!(
        label.starts_with("label Person (3 properties, 2 constraints, 1 index)\n"),
        "{label}"
    );
    assert!(label.contains("properties (3):\n"), "{label}");
    assert!(label.contains("  age: INTEGER\n"), "{label}");
    assert!(label.contains("  email: STRING, unique\n"), "{label}");
    assert!(label.contains("  name: STRING, indexed BTREE\n"), "{label}");
    assert!(
        label.contains("  unique node Person(email) [person_email]\n"),
        "{label}"
    );
    assert!(
        label.contains("  type node Person(age) :: INTEGER [person_age_type]\n"),
        "{label}"
    );
    assert!(
        label.contains("  BTREE node Person(name) [person_name]\n"),
        "{label}"
    );

    let relationship =
        render::describe_relationship(&schema, "KNOWS").expect("relationship description");
    assert!(
        relationship.starts_with("relationship type KNOWS (1 property, 0 constraints, 1 index)\n"),
        "{relationship}"
    );
    assert!(
        relationship.contains("endpoints: (:Person)-[:KNOWS]->(:Person)\n"),
        "{relationship}"
    );
    assert!(
        relationship.contains("  since: INTEGER, indexed BTREE\n"),
        "{relationship}"
    );
    assert!(
        relationship.contains("constraints (0):\n  none\n"),
        "{relationship}"
    );
    assert!(
        relationship.contains("  BTREE relationship KNOWS(since) [knows_since]\n"),
        "{relationship}"
    );
    assert!(render::describe_label(&schema, "Missing").is_none());
    assert!(render::describe_relationship(&schema, "MISSING").is_none());
}

#[tokio::test]
async fn describe_meta_command_reports_errors_and_unavailable_engines() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect describe session");
    session.schema = Some(describe_test_schema());

    let label = submit(&mut session, ":describe Person").await;
    assert_ok(&label, ":describe label");
    assert!(
        label
            .stdout
            .starts_with("label Person (3 properties, 2 constraints, 1 index)\n"),
        "{label:?}"
    );
    let relationship = submit(&mut session, ":describe :KNOWS").await;
    assert_ok(&relationship, ":describe relationship");
    assert!(
        relationship.stdout.contains("relationship type KNOWS"),
        "{relationship:?}"
    );

    let unknown = submit(&mut session, ":describe Missing").await;
    assert!(unknown.stdout.is_empty(), "{unknown:?}");
    assert!(
        unknown.stderr.contains("unknown label `Missing`"),
        "{unknown:?}"
    );
    assert!(unknown.stderr.contains("INVALID_INPUT"), "{unknown:?}");
    let unknown_rel = submit(&mut session, ":describe :MISSING").await;
    assert!(unknown_rel.stdout.is_empty(), "{unknown_rel:?}");
    assert!(
        unknown_rel
            .stderr
            .contains("unknown relationship type `:MISSING`"),
        "{unknown_rel:?}"
    );
    let no_arg = submit(&mut session, ":describe").await;
    assert!(
        no_arg
            .stderr
            .contains(":describe expects a label or :REL_TYPE"),
        "{no_arg:?}"
    );
    let colon_only = submit(&mut session, ":describe :").await;
    assert!(
        colon_only
            .stderr
            .contains(":describe expects a relationship type after `:`"),
        "{colon_only:?}"
    );

    session.schema = None;
    session.schema_unavailable =
        Some("cannot introspect schema: live schema introspection is not supported".to_string());
    session.schema_unavailable_code = Some(voyager_ogm::ErrorCode::UnsupportedFeature);
    session.schema_unavailable_hint = None;
    let unavailable = submit(&mut session, ":describe Person").await;
    assert!(unavailable.stdout.is_empty(), "{unavailable:?}");
    assert!(
        unavailable.stderr.contains(":describe is unavailable"),
        "{unavailable:?}"
    );
    assert!(
        unavailable
            .stderr
            .contains("schema introspection is not supported by this engine"),
        "{unavailable:?}"
    );
    assert!(
        unavailable.stderr.contains("UNSUPPORTED_FEATURE"),
        "{unavailable:?}"
    );
    session.shutdown().await;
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
fn datatype_labels_cover_every_result_value_kind() {
    use std::sync::Arc;
    use voyager_drivers::value::{
        DurationParts, Point2D, Point3D, ResultDateTime, ResultMap, ResultNode, ResultPath,
        ResultRelationship, ResultStructure, ResultTimezone, ResultTypedText,
    };

    let node = ResultNode {
        id: 1,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::new(),
        element_id: None,
    };
    let relationship = ResultRelationship {
        id: 2,
        start_node_id: 1,
        end_node_id: 1,
        rel_type: Arc::from("KNOWS"),
        properties: ResultMap::new(),
        element_id: None,
        start_element_id: None,
        end_element_id: None,
    };
    let cases = vec![
        (ResultValue::Null, None),
        (ResultValue::Bool(true), Some("bool")),
        (ResultValue::Int(1), Some("int")),
        (ResultValue::Float(1.5), Some("float")),
        (
            ResultValue::Bytes(vec![1, 2].into_boxed_slice()),
            Some("bytes"),
        ),
        (ResultValue::Str("x".into()), Some("str")),
        (ResultValue::Decimal("1.20".into()), Some("decimal")),
        (ResultValue::Uuid([0; 16]), Some("uuid")),
        (ResultValue::Json("{}".into()), Some("json")),
        (ResultValue::Date(0), Some("date")),
        (ResultValue::LocalTime(0), Some("local_time")),
        (
            ResultValue::Time {
                nanoseconds: 0,
                tz_offset_seconds: 0,
            },
            Some("time"),
        ),
        (
            ResultValue::LocalDateTime {
                seconds: 0,
                nanoseconds: 0,
            },
            Some("local_datetime"),
        ),
        (
            ResultValue::DateTime(Box::new(ResultDateTime {
                seconds: 0,
                nanoseconds: 0,
                tz: ResultTimezone::Offset(0),
            })),
            Some("datetime"),
        ),
        (
            ResultValue::Duration(Box::new(DurationParts {
                months: 1,
                days: 2,
                seconds: 3,
                nanoseconds: 4,
            })),
            Some("duration"),
        ),
        (
            ResultValue::Point2D(Box::new(Point2D {
                srid: 4326,
                x: 0.0,
                y: 0.0,
            })),
            Some("point"),
        ),
        (
            ResultValue::Point3D(Box::new(Point3D {
                srid: 4979,
                x: 0.0,
                y: 0.0,
                z: 0.0,
            })),
            Some("point"),
        ),
        (
            ResultValue::List(vec![ResultValue::Int(1), ResultValue::Int(2)].into_boxed_slice()),
            Some("list<int>"),
        ),
        (
            ResultValue::List(
                vec![ResultValue::Int(1), ResultValue::Str("x".into())].into_boxed_slice(),
            ),
            Some("list"),
        ),
        (
            ResultValue::List(Vec::<ResultValue>::new().into_boxed_slice()),
            Some("list"),
        ),
        (
            ResultValue::List(vec![ResultValue::Int(1), ResultValue::Null].into_boxed_slice()),
            Some("list<int>"),
        ),
        (
            ResultValue::List(
                vec![ResultValue::List(
                    vec![ResultValue::Int(1)].into_boxed_slice(),
                )]
                .into_boxed_slice(),
            ),
            Some("list<list<int>>"),
        ),
        (ResultValue::Map(ResultMap::new()), Some("map")),
        (ResultValue::Node(Box::new(node.clone())), Some("node")),
        (
            ResultValue::Relationship(Box::new(relationship)),
            Some("relationship"),
        ),
        (
            ResultValue::Path(Box::new(ResultPath {
                nodes: vec![node],
                relationships: Vec::new(),
            })),
            Some("path"),
        ),
        (
            ResultValue::Structure(Box::new(ResultStructure {
                tag: 0x58,
                fields: Vec::new(),
            })),
            Some("struct"),
        ),
        (
            ResultValue::TypedText(Box::new(ResultTypedText {
                meta_type: "hugeint",
                text: "1".into(),
            })),
            Some("hugeint"),
        ),
    ];
    for (value, expected) in cases {
        let actual = render::ColumnType::from_value(&value).map(|kind| kind.label());
        assert_eq!(actual.as_deref(), expected, "{value:?}");
    }
}

#[test]
fn datatype_labels_cover_mixed_all_null_and_list_columns() {
    use voyager_drivers::value::ColumnHint;
    let rows = vec![
        vec![
            ResultValue::Null,
            ResultValue::Int(1),
            ResultValue::Int(1),
            ResultValue::List(vec![ResultValue::Int(1)].into_boxed_slice()),
        ],
        vec![
            ResultValue::Null,
            ResultValue::Str("x".into()),
            ResultValue::Float(1.5),
            ResultValue::List(vec![ResultValue::Str("x".into())].into_boxed_slice()),
        ],
        vec![
            ResultValue::Null,
            ResultValue::Null,
            ResultValue::Bool(true),
            ResultValue::List(vec![ResultValue::Int(2)].into_boxed_slice()),
        ],
    ];
    let labels = render::derive_column_types(4, &rows, &[])
        .into_iter()
        .map(|kind| kind.label())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        vec!["unknown", "int|str", "mixed", "list<int>|list<str>"]
    );

    let all_null = vec![vec![ResultValue::Null], vec![ResultValue::Null]];
    assert_eq!(
        render::ColumnType::for_column(Some(&ColumnHint::Auto), &all_null, 0).label(),
        "unknown"
    );
    assert_eq!(
        render::ColumnType::for_column(Some(&ColumnHint::Age), &all_null, 0).label(),
        "agtype"
    );
    let age_rows = vec![vec![ResultValue::Int(7)]];
    assert_eq!(
        render::ColumnType::for_column(Some(&ColumnHint::Age), &age_rows, 0).label(),
        "int"
    );
}

#[test]
fn datatype_row_uses_postgresql_declared_types_on_zero_row_results() {
    use voyager_drivers::value::ColumnHint;
    use voyager_drivers::value::arrow::EmptyColumnKind;
    let hints = vec![
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Int),
        ColumnHint::PgDecimal { typmod: Some(6) },
        ColumnHint::PgDecimalText,
        ColumnHint::PgLocalTimeUs,
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Bool),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Float),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Str),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Bytes),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Uuid),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Date),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::TimeTz),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampUs),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampTzUtc),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::DurationUs),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Json),
        ColumnHint::PgArray {
            depth: 1,
            elem_hint: Box::new(ColumnHint::PgEmptyTyped(EmptyColumnKind::Int)),
        },
        ColumnHint::JsonColumn { meta_type: None },
        ColumnHint::PgMixedArray {
            meta_type: Some("decimal"),
        },
        ColumnHint::PgUnknownText {
            type_name: Some("bit".into()),
        },
        ColumnHint::PgUnknownText { type_name: None },
        ColumnHint::Auto,
        ColumnHint::Age,
    ];
    let labels = render::derive_column_types(hints.len(), &[], &hints)
        .into_iter()
        .map(|kind| kind.label())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        vec![
            "int",
            "decimal",
            "decimal",
            "local_time",
            "bool",
            "float",
            "str",
            "bytes",
            "uuid",
            "date",
            "time",
            "local_datetime",
            "datetime",
            "duration",
            "json",
            "list<int>",
            "json",
            "list<decimal>",
            "bit",
            "str",
            "unknown",
            "agtype",
        ]
    );

    let out = interactive_out(true);
    let columns = vec![
        "id".to_string(),
        "amount".to_string(),
        "created_at".to_string(),
    ];
    let hints = vec![
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Int),
        ColumnHint::PgDecimal { typmod: None },
        ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampTzUtc),
    ];
    let text = render_shell_table(&out, &columns, &[], &hints, true, None, 80);
    let plain = strip_ansi(&text);
    assert_eq!(plain.lines().count(), 4, "{plain}");
    assert!(plain.contains("int"), "{plain}");
    assert!(plain.contains("decimal"), "{plain}");
    assert!(plain.contains("datetime"), "{plain}");
    assert!(text.contains("\x1b[2mint"), "{text:?}");
}

#[test]
fn datatype_row_right_aligns_numeric_columns_and_null() {
    let out = output_with(true, false);
    let columns = vec![
        "count".to_string(),
        "ratio".to_string(),
        "amount".to_string(),
        "label".to_string(),
    ];
    let rows = vec![
        vec![
            ResultValue::Int(5),
            ResultValue::Float(1.5),
            ResultValue::Decimal("12.50".into()),
            ResultValue::Str("x".into()),
        ],
        vec![
            ResultValue::Null,
            ResultValue::Float(100.25),
            ResultValue::Decimal("0.5".into()),
            ResultValue::Null,
        ],
    ];
    let text = render_shell_table(&out, &columns, &rows, &[], true, None, 80);
    assert!(
        text.contains("│     5 │    1.5 │   12.50 │ x     │"),
        "{text}"
    );
    assert!(
        text.contains("│  NULL │ 100.25 │     0.5 │ NULL  │"),
        "{text}"
    );
}

#[test]
fn numbers_render_raw_without_thousands_separators() {
    let out = output_with(true, false);
    let columns = vec!["n".to_string(), "d".to_string(), "f".to_string()];
    let rows = vec![vec![
        ResultValue::Int(1234567890),
        ResultValue::Decimal("9876543210.25".into()),
        ResultValue::Float(1234567.5),
    ]];
    let text = render_shell_table(&out, &columns, &rows, &[], true, None, 80);
    assert!(text.contains("1234567890"), "{text}");
    assert!(text.contains("9876543210.25"), "{text}");
    assert!(text.contains("1234567.5"), "{text}");
    assert!(!text.contains("1,234,567"), "{text}");
    assert!(!text.contains("9,876,543"), "{text}");
}

#[test]
fn datatypes_off_reproduces_the_previous_interactive_layout() {
    let out = interactive_out(true);
    let columns = vec!["name".to_string(), "age".to_string()];
    let rows = vec![
        vec![ResultValue::Str("Alice".into()), ResultValue::Int(30)],
        vec![ResultValue::Null, ResultValue::Int(25)],
    ];
    let headers = columns.iter().map(String::as_str).collect::<Vec<_>>();
    let cells = rows
        .iter()
        .map(|row| row.iter().map(render::interactive_cell).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let legacy = render::render_interactive_table(&out, &headers, &cells, 80).text;
    let off = render_shell_table(&out, &columns, &rows, &[], false, None, 80);
    assert_eq!(off, legacy);
    assert!(!off.contains("│ str"));
    let on = render_shell_table(&out, &columns, &rows, &[], true, None, 80);
    let on_plain = strip_ansi(&on);
    assert!(on_plain.contains("│ str"), "{on_plain}");
    assert!(on_plain.contains("│ int"), "{on_plain}");
}

#[test]
fn narrow_terminals_shorten_datatype_names_and_count_type_row_width() {
    use unicode_width::UnicodeWidthStr as _;
    use voyager_drivers::value::arrow::EmptyColumnKind;
    let out = output_with(true, false);
    let columns = vec!["created_at".to_string()];
    let rows = vec![vec![ResultValue::LocalDateTime {
        seconds: 0,
        nanoseconds: 0,
    }]];
    let narrow = render_shell_table(&out, &columns, &rows, &[], true, None, 14);
    let plain = strip_ansi(&narrow);
    assert!(plain.contains("local_dt"), "{plain}");
    assert!(!plain.contains("local_datetime"), "{plain}");
    for line in narrow.lines() {
        assert!(strip_ansi(line).width() <= 14, "{line:?}");
    }

    let columns = vec!["t".to_string()];
    let rows = vec![vec![ResultValue::Int(1)]];
    let wide = render_shell_table(
        &out,
        &columns,
        &rows,
        &[voyager_drivers::value::ColumnHint::PgEmptyTyped(
            EmptyColumnKind::TimestampUs,
        )],
        true,
        None,
        80,
    );
    assert!(wide.contains("local_datetime"), "{wide}");

    let columns = vec![
        "created_at".to_string(),
        "duration".to_string(),
        "relationship".to_string(),
    ];
    let rows = vec![vec![
        ResultValue::LocalDateTime {
            seconds: 0,
            nanoseconds: 0,
        },
        ResultValue::Duration(Box::new(voyager_drivers::value::DurationParts {
            months: 0,
            days: 1,
            seconds: 0,
            nanoseconds: 0,
        })),
        ResultValue::Null,
    ]];
    for width in [5, 6, 7, 10, 20, 40] {
        let text = render_shell_table(&out, &columns, &rows, &[], true, None, width);
        for line in text.lines() {
            assert!(strip_ansi(line).width() <= width, "width {width}: {line:?}");
        }
    }
}

#[test]
fn datatype_row_width_participates_in_column_dropping() {
    use voyager_drivers::value::ResultTypedText;
    let out = output_with(true, false);
    let columns = vec!["when".to_string(), "second".to_string()];
    let rows = vec![vec![
        ResultValue::TypedText(Box::new(ResultTypedText {
            meta_type: "local_datetime",
            text: "x".into(),
        })),
        ResultValue::Int(1),
    ]];
    let kept = strip_ansi(&render_shell_table(
        &out,
        &columns,
        &rows,
        &[],
        true,
        None,
        24,
    ));
    assert!(kept.contains("second"), "{kept}");
    assert!(!kept.contains("more columns"), "{kept}");
    // At 23 columns the full local_datetime label alone needs 14 cells, but
    // the local_dt short label plus the second column's `int` label fits, so
    // both columns stay visible.
    let short_labels_fit = strip_ansi(&render_shell_table(
        &out,
        &columns,
        &rows,
        &[],
        true,
        None,
        23,
    ));
    assert!(short_labels_fit.contains("second"), "{short_labels_fit}");
    assert!(short_labels_fit.contains("local_dt"), "{short_labels_fit}");
    assert!(
        !short_labels_fit.contains("more columns"),
        "{short_labels_fit}"
    );

    let dropped = strip_ansi(&render_shell_table(
        &out,
        &columns,
        &rows,
        &[],
        true,
        None,
        17,
    ));
    assert!(!dropped.contains("second"), "{dropped}");
    assert!(dropped.contains("1 more columns"), "{dropped}");
}

#[test]
fn typed_text_meta_types_normalize_like_declared_column_hints() {
    use voyager_drivers::value::arrow::EmptyColumnKind;
    use voyager_drivers::value::{ColumnHint, ResultTypedText};
    let typed = |meta_type: &'static str| {
        render::ColumnType::from_value(&ResultValue::TypedText(Box::new(ResultTypedText {
            meta_type,
            text: "x".into(),
        })))
        .expect("typed text column type")
    };
    let labels = [
        ("date", "date"),
        ("time", "local_time"),
        ("time_tz", "time"),
        ("local_datetime", "local_datetime"),
        ("datetime_tz", "datetime"),
        ("duration", "duration"),
        ("decimal", "decimal"),
        ("int", "int"),
        ("uuid", "uuid"),
        ("point", "point"),
        ("json", "json"),
        ("hugeint", "hugeint"),
        ("custom_type", "custom_type"),
    ];
    for (meta_type, expected) in labels {
        assert_eq!(typed(meta_type).label(), expected, "TypedText {meta_type}");
    }
    let declared_cases = [
        ("date", ColumnHint::PgEmptyTyped(EmptyColumnKind::Date)),
        ("time", ColumnHint::PgEmptyTyped(EmptyColumnKind::TimeUs)),
        ("time_tz", ColumnHint::PgEmptyTyped(EmptyColumnKind::TimeTz)),
        (
            "local_datetime",
            ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampUs),
        ),
        (
            "datetime_tz",
            ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampTzUtc),
        ),
        (
            "duration",
            ColumnHint::PgEmptyTyped(EmptyColumnKind::DurationUs),
        ),
        ("decimal", ColumnHint::PgDecimal { typmod: None }),
        ("uuid", ColumnHint::PgEmptyTyped(EmptyColumnKind::Uuid)),
    ];
    for (meta_type, hint) in declared_cases {
        let typed_kind = typed(meta_type);
        let declared = render::ColumnType::for_column(Some(&hint), &[], 0);
        assert_eq!(
            typed_kind.label(),
            declared.label(),
            "TypedText {meta_type} diverged from declared hint"
        );
        assert_eq!(
            typed_kind.is_right_aligned(),
            declared.is_right_aligned(),
            "TypedText {meta_type} alignment diverged from declared hint"
        );
    }
    assert!(typed("decimal").is_right_aligned());
    assert!(typed("int").is_right_aligned());
    assert!(typed("hugeint").is_right_aligned());
    assert!(!typed("time_tz").is_right_aligned());

    let out = output_with(true, false);
    let columns = vec!["t".to_string()];
    let rows = vec![vec![ResultValue::TypedText(Box::new(ResultTypedText {
        meta_type: "time_tz",
        text: "12:30:00+00".into(),
    }))]];
    let non_empty = strip_ansi(&render_shell_table(
        &out,
        &columns,
        &rows,
        &[],
        true,
        None,
        80,
    ));
    assert_type_cells(&non_empty, &["time"], "non-empty timetz");
    let zero_rows = strip_ansi(&render_shell_table(
        &out,
        &columns,
        &[],
        &[ColumnHint::PgEmptyTyped(EmptyColumnKind::TimeTz)],
        true,
        None,
        80,
    ));
    assert_type_cells(&zero_rows, &["time"], "zero-row timetz");
}

#[tokio::test]
async fn datatypes_meta_command_controls_the_type_row_and_alignment() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, true);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect interactive session");
    assert!(session.datatypes);
    let shown = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&shown, "interactive query");
    let shown_plain = strip_ansi(&shown.stdout);
    assert!(shown_plain.contains("│ str"), "{shown_plain}");
    assert!(shown_plain.contains("│ int"), "{shown_plain}");
    assert!(shown_plain.contains("  30 │"), "{shown_plain}");

    let state = submit(&mut session, ":datatypes").await;
    assert_ok(&state, ":datatypes");
    assert_eq!(state.stdout, "datatypes: on\n");
    let error = submit(&mut session, ":datatypes maybe").await;
    assert!(
        error
            .stderr
            .contains("datatypes expects on or off, not `maybe`"),
        "{error:?}"
    );

    let off = submit(&mut session, ":datatypes OFF").await;
    assert_ok(&off, ":datatypes OFF");
    assert_eq!(off.stdout, "datatypes: off\n");
    let hidden = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&hidden, "interactive query after off");
    let hidden_plain = strip_ansi(&hidden.stdout);
    assert!(!hidden_plain.contains("│ str"), "{hidden_plain}");
    assert!(!hidden_plain.contains("│ int"), "{hidden_plain}");
    session.shutdown().await;
}

#[test]
fn shell_config_datatypes_parses_defaults_and_rejects_unknown_keys() {
    let dir = std::env::temp_dir().join(unique("shellf703cfg"));
    fs::create_dir_all(&dir).expect("create config dir");
    let load = || {
        voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
            start_dir: Some(dir.clone()),
            user_config_path: Some(dir.join("missing-user.toml")),
            trust_file_path: Some(dir.join("trusted.toml")),
            ignore_process_env: true,
            ..voyager_ogm::config::ConfigLoadOptions::default()
        })
    };
    assert!(load().expect("default config").shell.datatypes);

    fs::write(dir.join("voyager.toml"), "[shell]\ndatatypes = false\n").expect("write config");
    assert!(!load().expect("datatypes false").shell.datatypes);

    fs::write(dir.join("voyager.toml"), "[shell]\nbogus = true\n")
        .expect("write unknown key config");
    let err = load().expect_err("unknown [shell] key");
    assert_eq!(err.code(), voyager_ogm::ErrorCode::ConfigError);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn datatypes_do_not_change_non_interactive_export_or_json_csv_output() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut table = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect non-color table session");
    let first = submit(&mut table, "RETURN 1 AS n;").await;
    assert_ok(&first, "first non-color query");
    assert_ok(
        &submit(&mut table, ":datatypes off").await,
        ":datatypes off",
    );
    let second = submit(&mut table, "RETURN 1 AS n;").await;
    assert_eq!(first.stdout, second.stdout);

    let export_dir = std::env::temp_dir().join(unique("shellf703export"));
    fs::create_dir_all(&export_dir).expect("create export dir");
    let on_path = export_dir.join("on.txt");
    let off_path = export_dir.join("off.txt");
    assert_ok(&submit(&mut table, ":datatypes on").await, ":datatypes on");
    assert_ok(
        &submit(&mut table, &format!(":export {}", off_path.display())).await,
        "export on",
    );
    assert_ok(
        &submit(&mut table, ":datatypes off").await,
        ":datatypes off",
    );
    assert_ok(
        &submit(&mut table, &format!(":export {}", on_path.display())).await,
        "export off",
    );
    assert_eq!(
        fs::read(&off_path).expect("read on export"),
        fs::read(&on_path).expect("read off export")
    );
    table.shutdown().await;

    for format in [QueryFormat::Json, QueryFormat::Jsonl, QueryFormat::Csv] {
        let out = session_out(false, OutputFormat::Text, true, false);
        let mut session = try_session_with(&stub.uri(), None, format, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {format:?} session: {error:?}"));
        let first = submit(&mut session, "RETURN 1 AS n;").await;
        assert_ok(&first, "first structured query");
        assert_ok(
            &submit(&mut session, ":datatypes off").await,
            ":datatypes off",
        );
        let second = submit(&mut session, "RETURN 1 AS n;").await;
        assert_eq!(first.stdout, second.stdout);
        assert!(
            !first.stdout.contains("│ str"),
            "{}",
            strip_ansi(&first.stdout)
        );
        session.shutdown().await;
    }
    let _ = fs::remove_dir_all(&export_dir);
}

#[test]
fn expanded_records_show_values_types_compact_cells_and_clipping() {
    use std::sync::Arc;
    use unicode_width::UnicodeWidthStr as _;
    use voyager_drivers::value::{ResultMap, ResultNode, ResultPath, ResultRelationship};
    let node_a = ResultNode {
        id: 1,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::from_entries(vec![(
            Arc::from("name"),
            ResultValue::Str("Ada".into()),
        )]),
        element_id: None,
    };
    let node_b = ResultNode {
        id: 3,
        labels: vec![Arc::from("Person")],
        properties: ResultMap::from_entries(vec![(
            Arc::from("name"),
            ResultValue::Str("Grace".into()),
        )]),
        element_id: None,
    };
    let relationship = ResultRelationship {
        id: 2,
        start_node_id: 1,
        end_node_id: 3,
        rel_type: Arc::from("KNOWS"),
        properties: ResultMap::new(),
        element_id: None,
        start_element_id: None,
        end_element_id: None,
    };
    let path = ResultPath {
        nodes: vec![node_a.clone(), node_b],
        relationships: vec![relationship],
    };
    let out = output_with(true, false);
    let columns = vec![
        "name".to_string(),
        "age".to_string(),
        "note".to_string(),
        "node".to_string(),
        "path".to_string(),
    ];
    let rows = vec![vec![
        ResultValue::Str("Ada".into()),
        ResultValue::Int(36),
        ResultValue::Null,
        ResultValue::Node(Box::new(node_a)),
        ResultValue::Path(Box::new(path)),
    ]];
    let options = |datatypes| ShellTableOptions {
        datatypes,
        expanded: ExpandedMode::On,
    };

    let with_types =
        render_shell_table_with_options(&out, &columns, &rows, &[], options(true), None, 100);
    let plain = strip_ansi(&with_types);
    assert_eq!(plain.lines().next().map(|line| line.width()), Some(100));
    assert!(plain.contains("─[ RECORD 1 ]"), "{plain}");
    for label in ["(str)", "(int)", "(unknown)", "(node)", "(path)"] {
        assert!(plain.contains(label), "missing {label} in:\n{plain}");
    }
    assert!(plain.contains("NULL"), "{plain}");
    assert!(plain.contains("(:Person {name: \"Ada\"})"), "{plain}");
    assert!(
        plain.contains("(:Person {name: \"Ada\"})-[:KNOWS]->(:Person {name: \"Grace\"})"),
        "{plain}"
    );

    let without_types =
        render_shell_table_with_options(&out, &columns, &rows, &[], options(false), None, 100);
    for label in ["(str)", "(int)", "(unknown)", "(node)", "(path)"] {
        assert!(!without_types.contains(label), "{without_types}");
    }
    assert!(without_types.contains("─[ RECORD 1 ]"), "{without_types}");
    assert!(without_types.contains("Ada"), "{without_types}");

    let narrow =
        render_shell_table_with_options(&out, &columns, &rows, &[], options(true), None, 30);
    for line in narrow.lines() {
        assert!(
            strip_ansi(line).width() <= 30,
            "expanded line overflowed: {line:?}"
        );
    }
    assert!(strip_ansi(&narrow).contains('…'), "{narrow}");

    let evil_rows = vec![vec![ResultValue::TypedText(Box::new(
        voyager_drivers::value::ResultTypedText {
            meta_type: "\u{1b}[31m",
            text: "x".into(),
        },
    ))]];
    let evil = render_shell_table_with_options(
        &out,
        &["t".to_string()],
        &evil_rows,
        &[],
        options(true),
        None,
        80,
    );
    assert!(!evil.contains('\u{1b}'), "{evil:?}");
}

#[test]
fn expanded_auto_switches_only_when_the_table_does_not_fit() {
    use unicode_width::UnicodeWidthStr as _;
    let out = output_with(true, false);
    let columns = vec!["name".to_string(), "bio".to_string()];
    let rows = vec![vec![
        ResultValue::Str("Ada".into()),
        ResultValue::Str("a very long biography value that cannot fit in a narrow terminal".into()),
    ]];
    for datatypes in [false, true] {
        let render = |expanded, width| {
            render_shell_table_with_options(
                &out,
                &columns,
                &rows,
                &[],
                ShellTableOptions {
                    datatypes,
                    expanded,
                },
                None,
                width,
            )
        };
        let off_wide = render(ExpandedMode::Off, 100);
        assert!(off_wide.contains('┌'), "{off_wide}");
        let auto_wide = render(ExpandedMode::Auto, 100);
        assert_eq!(auto_wide, off_wide);
        let on_wide = render(ExpandedMode::On, 100);
        assert!(on_wide.contains("─[ RECORD 1 ]"), "{on_wide}");
        assert!(!on_wide.contains('┌'), "{on_wide}");

        let auto_narrow = render(ExpandedMode::Auto, 30);
        assert!(auto_narrow.contains("─[ RECORD 1 ]"), "{auto_narrow}");
        assert!(!auto_narrow.contains('┌'), "{auto_narrow}");
        for line in auto_narrow.lines() {
            assert!(strip_ansi(line).width() <= 30, "{line:?}");
        }
        let off_narrow = render(ExpandedMode::Off, 30);
        assert!(off_narrow.contains('┌'), "{off_narrow}");
        assert!(!off_narrow.contains("RECORD"), "{off_narrow}");
    }
}

#[test]
fn expanded_on_with_zero_rows_keeps_the_normal_header_table() {
    use unicode_width::UnicodeWidthStr as _;
    let out = output_with(true, true);
    let columns = vec!["n".to_string(), "name".to_string()];
    let rows: Vec<Vec<ResultValue>> = Vec::new();
    for datatypes in [false, true] {
        for width in [10, 20, 30, 40] {
            let render = |expanded| {
                render_shell_table_with_options(
                    &out,
                    &columns,
                    &rows,
                    &[],
                    ShellTableOptions {
                        datatypes,
                        expanded,
                    },
                    None,
                    width,
                )
            };
            let off = strip_ansi(&render(ExpandedMode::Off));
            let auto = strip_ansi(&render(ExpandedMode::Auto));
            let on = strip_ansi(&render(ExpandedMode::On));
            assert!(off.contains('┌'), "{off}");
            assert_eq!(auto, off);
            assert_eq!(on, off);
            assert!(!on.contains("RECORD"), "{on}");
            for line in on.lines() {
                assert!(
                    line.width() <= width,
                    "zero-row line overflowed width {width}: {line:?}"
                );
            }
        }
    }
}

#[test]
fn expanded_narrow_widths_keep_values_for_ascii_cjk_emoji_and_many_columns() {
    use unicode_width::UnicodeWidthStr as _;
    let out = output_with(true, true);
    let check = |label: &str,
                 columns: &[String],
                 rows: &[Vec<ResultValue>],
                 expected: &[String]| {
        for datatypes in [false, true] {
            for width in [10, 20, 30, 40] {
                let rendered = render_shell_table_with_options(
                    &out,
                    columns,
                    rows,
                    &[],
                    ShellTableOptions {
                        datatypes,
                        expanded: ExpandedMode::On,
                    },
                    None,
                    width,
                );
                let plain = strip_ansi(&rendered);
                assert!(
                    plain.contains("─["),
                    "{label}: missing record header at width {width}:\n{plain}"
                );
                for line in plain.lines() {
                    assert!(
                        line.width() <= width,
                        "{label}: line overflowed width {width}: {line:?}"
                    );
                }
                for needle in expected {
                    assert!(
                        plain.contains(needle.as_str()),
                        "{label}: missing value {needle:?} at width {width}, datatypes={datatypes}:\n{plain}"
                    );
                }
            }
        }
    };
    let ascii_columns = vec!["name".to_string(), "note".to_string()];
    let ascii_rows = vec![vec![
        ResultValue::Str("Ada".into()),
        ResultValue::Str("ok".into()),
    ]];
    check(
        "ascii",
        &ascii_columns,
        &ascii_rows,
        &["name".to_string(), "Ada".to_string(), "ok".to_string()],
    );
    let long_columns = vec!["very_long_column_name".to_string(), "x".to_string()];
    let long_rows = vec![vec![
        ResultValue::Str("Ada".into()),
        ResultValue::Str("ok".into()),
    ]];
    check(
        "long-header",
        &long_columns,
        &long_rows,
        &["Ada".to_string(), "ok".to_string()],
    );
    let cjk_columns = vec!["名字".to_string(), "备注".to_string()];
    let cjk_rows = vec![vec![
        ResultValue::Str("你好".into()),
        ResultValue::Str("世界".into()),
    ]];
    check(
        "cjk",
        &cjk_columns,
        &cjk_rows,
        &["名字".to_string(), "你好".to_string(), "世界".to_string()],
    );
    let emoji_columns = vec!["icon".to_string(), "face".to_string()];
    let emoji_rows = vec![vec![
        ResultValue::Str("😀😀".into()),
        ResultValue::Str("🎉".into()),
    ]];
    check(
        "emoji",
        &emoji_columns,
        &emoji_rows,
        &["😀😀".to_string(), "🎉".to_string()],
    );
    let mut many_columns = Vec::new();
    let mut many_row = Vec::new();
    let mut many_expected = Vec::new();
    for index in 0..35 {
        many_columns.push(format!("column_{index:02}"));
        let value = format!("value_{index:02}");
        many_expected.push(value.clone());
        many_row.push(ResultValue::Str(value.into()));
    }
    check("many-columns", &many_columns, &[many_row], &many_expected);
}

#[tokio::test]
async fn expanded_meta_command_controls_the_record_view_and_rejects_invalid() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, true);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect interactive session");
    let default = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&default, "default table query");
    assert!(default.stdout.contains('┌'), "{}", default.stdout);
    assert!(!default.stdout.contains("RECORD"), "{}", default.stdout);

    let state = submit(&mut session, ":expanded").await;
    assert_ok(&state, ":expanded");
    assert_eq!(state.stdout, "expanded: off\n");
    let invalid = submit(&mut session, ":expanded wide").await;
    assert!(
        invalid
            .stderr
            .contains("expanded expects auto, on or off, not `wide`"),
        "{invalid:?}"
    );
    let on = submit(&mut session, ":expanded ON").await;
    assert_ok(&on, ":expanded ON");
    assert_eq!(on.stdout, "expanded: on\n");
    let shown = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&shown, "expanded query");
    let shown_plain = strip_ansi(&shown.stdout);
    assert!(shown_plain.contains("─[ RECORD 1 ]"), "{shown_plain}");
    assert!(shown_plain.contains("(str)"), "{shown_plain}");
    assert!(shown_plain.contains("(int)"), "{shown_plain}");
    assert!(!shown.stdout.contains('┌'), "{shown_plain}");

    let auto = submit(&mut session, ":expanded auto").await;
    assert_ok(&auto, ":expanded auto");
    assert_eq!(auto.stdout, "expanded: auto\n");
    let off = submit(&mut session, ":expanded off").await;
    assert_ok(&off, ":expanded off");
    assert_eq!(off.stdout, "expanded: off\n");
    let table = submit(&mut session, "RETURN 1 AS n;").await;
    assert_ok(&table, "table query after off");
    assert!(table.stdout.contains('┌'), "{}", table.stdout);
    assert!(!table.stdout.contains("RECORD"), "{}", table.stdout);
    session.shutdown().await;
}

#[tokio::test]
async fn expanded_does_not_change_non_interactive_export_or_json_csv_output() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    for (stdout_tty, color) in [(true, false), (false, false), (false, true)] {
        let out = session_out(false, OutputFormat::Text, stdout_tty, color);
        let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
            .await
            .expect("connect non-interactive table session");
        let before = submit(&mut session, "RETURN 1 AS n;").await;
        assert_ok(&before, "query before expanded");
        assert_ok(&submit(&mut session, ":expanded on").await, ":expanded on");
        let after = submit(&mut session, "RETURN 1 AS n;").await;
        assert_ok(&after, "query after expanded");
        assert_eq!(before.stdout, after.stdout);
        assert!(!after.stdout.contains("RECORD"), "{}", after.stdout);
        session.shutdown().await;
    }

    let out = session_out(false, OutputFormat::Text, true, false);
    let mut table = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect export table session");
    assert_ok(&submit(&mut table, "RETURN 1 AS n;").await, "export query");
    let export_dir = std::env::temp_dir().join(unique("shellexpandexport"));
    fs::create_dir_all(&export_dir).expect("create export dir");
    let off_path = export_dir.join("off.txt");
    let on_path = export_dir.join("on.txt");
    assert_ok(
        &submit(&mut table, &format!(":export {}", off_path.display())).await,
        "export off",
    );
    assert_ok(&submit(&mut table, ":expanded on").await, ":expanded on");
    assert_ok(
        &submit(&mut table, &format!(":export {}", on_path.display())).await,
        "export on",
    );
    assert_eq!(
        fs::read(&off_path).expect("read off export"),
        fs::read(&on_path).expect("read on export")
    );
    table.shutdown().await;
    let _ = fs::remove_dir_all(&export_dir);

    for format in [QueryFormat::Json, QueryFormat::Jsonl, QueryFormat::Csv] {
        let out = session_out(false, OutputFormat::Text, true, false);
        let mut session = try_session_with(&stub.uri(), None, format, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {format:?} session: {error:?}"));
        let before = submit(&mut session, "RETURN 1 AS n;").await;
        assert_ok(&before, "structured query before expanded");
        assert_ok(&submit(&mut session, ":expanded on").await, ":expanded on");
        let after = submit(&mut session, "RETURN 1 AS n;").await;
        assert_ok(&after, "structured query after expanded");
        assert_eq!(before.stdout, after.stdout);
        assert!(!after.stdout.contains("RECORD"), "{}", after.stdout);
        session.shutdown().await;
    }
}

#[tokio::test]
async fn history_command_lists_numbers_filters_and_limits_without_mutating() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect history session");
    let mut inner = FileBackedHistory::new(10).expect("in-memory history");
    for line in [
        "MATCH (n:Person)\nRETURN n;",
        "RETURN 1;",
        "MATCH (a)-[:KNOWS]->(b) RETURN b;",
        ":params {\"n\": 1}",
    ] {
        inner
            .save(HistoryItem::from_command_line(line))
            .expect("seed history item");
    }
    session.history = SharedHistory::new(FilteredHistory { inner });
    let before = session
        .history
        .entries_chronological()
        .expect("history before");

    let all = submit(&mut session, ":history").await;
    assert_ok(&all, ":history");
    assert_eq!(
        all.stdout,
        "1: MATCH (n:Person)\\nRETURN n;\n2: RETURN 1;\n3: MATCH (a)-[:KNOWS]->(b) RETURN b;\n4: :params {\"n\": 1}\n"
    );
    let filtered = submit(&mut session, ":history match").await;
    assert_ok(&filtered, ":history match");
    assert_eq!(
        filtered.stdout,
        "1: MATCH (n:Person)\\nRETURN n;\n3: MATCH (a)-[:KNOWS]->(b) RETURN b;\n"
    );
    let last_two = submit(&mut session, ":history 2").await;
    assert_ok(&last_two, ":history 2");
    assert_eq!(
        last_two.stdout,
        "3: MATCH (a)-[:KNOWS]->(b) RETURN b;\n4: :params {\"n\": 1}\n"
    );
    assert!(submit(&mut session, ":history 0").await.stdout.is_empty());
    assert!(submit(&mut session, ":history zzz").await.stdout.is_empty());
    let after = session
        .history
        .entries_chronological()
        .expect("history after");
    assert_eq!(before, after);
    assert_eq!(after.len(), 4);
    session.shutdown().await;
}

#[tokio::test]
async fn history_dedupes_exact_entries_and_counts_distinct_for_limit_and_filter() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect history session");
    let mut inner = FileBackedHistory::new(10).expect("in-memory history");
    for line in [
        "MATCH (n:Person)\nRETURN n;",
        "RETURN 1;",
        "MATCH (a)-[:KNOWS]->(b) RETURN b;",
        ":params {\"n\": 1}",
        "RETURN 1;",
        "MATCH (n:Person)\nRETURN n;",
    ] {
        inner
            .save(HistoryItem::from_command_line(line))
            .expect("seed history item");
    }
    session.history = SharedHistory::new(FilteredHistory { inner });
    let before = session
        .history
        .entries_chronological()
        .expect("history before");

    let all = submit(&mut session, ":history").await;
    assert_ok(&all, ":history");
    assert_eq!(
        all.stdout,
        "3: MATCH (a)-[:KNOWS]->(b) RETURN b;\n4: :params {\"n\": 1}\n5: RETURN 1;\n6: MATCH (n:Person)\\nRETURN n;\n"
    );
    let filtered = submit(&mut session, ":history match").await;
    assert_ok(&filtered, ":history match");
    assert_eq!(
        filtered.stdout,
        "3: MATCH (a)-[:KNOWS]->(b) RETURN b;\n6: MATCH (n:Person)\\nRETURN n;\n"
    );
    let filtered_dup = submit(&mut session, ":history return 1").await;
    assert_ok(&filtered_dup, ":history return 1");
    assert_eq!(filtered_dup.stdout, "5: RETURN 1;\n");
    let person = submit(&mut session, ":history person").await;
    assert_ok(&person, ":history person");
    assert_eq!(person.stdout, "6: MATCH (n:Person)\\nRETURN n;\n");
    let last_two = submit(&mut session, ":history 2").await;
    assert_ok(&last_two, ":history 2");
    assert_eq!(
        last_two.stdout,
        "5: RETURN 1;\n6: MATCH (n:Person)\\nRETURN n;\n"
    );
    let last_one = submit(&mut session, ":history 1").await;
    assert_ok(&last_one, ":history 1");
    assert_eq!(last_one.stdout, "6: MATCH (n:Person)\\nRETURN n;\n");
    let all_large = submit(&mut session, ":history 99").await;
    assert_ok(&all_large, ":history 99");
    assert_eq!(all_large.stdout, all.stdout);
    assert!(submit(&mut session, ":history 0").await.stdout.is_empty());
    let after = session
        .history
        .entries_chronological()
        .expect("history after");
    assert_eq!(before, after);
    assert_eq!(after.len(), 6);
    session.shutdown().await;
}

#[tokio::test]
async fn rerun_loads_history_entry_for_editing_without_executing_or_recording() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Text, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Table, &out)
        .await
        .expect("connect rerun session");
    let mut inner = FileBackedHistory::new(10).expect("in-memory history");
    for line in ["RETURN 1;", "MATCH (n)\nRETURN n;", "RETURN 1;"] {
        inner
            .save(HistoryItem::from_command_line(line))
            .expect("seed history item");
    }
    session.history = SharedHistory::new(FilteredHistory { inner });
    let before = session
        .history
        .entries_chronological()
        .expect("history before");

    let first = submit(&mut session, ":rerun 1").await;
    assert_ok(&first, ":rerun 1");
    assert!(first.stdout.is_empty());
    assert_eq!(first.prefill.as_deref(), Some("RETURN 1;"));

    let multiline = submit(&mut session, ":rerun 2").await;
    assert_ok(&multiline, ":rerun 2");
    assert_eq!(multiline.prefill.as_deref(), Some("MATCH (n)\nRETURN n;"));

    let duplicate_position = submit(&mut session, ":rerun 3").await;
    assert_ok(&duplicate_position, ":rerun 3");
    assert_eq!(duplicate_position.prefill.as_deref(), Some("RETURN 1;"));

    for (line, expected) in [
        (
            ":rerun",
            "rerun expects one history entry number; type :history for the numbers",
        ),
        (
            ":rerun 0",
            "rerun expects a positive history entry number, not `0`",
        ),
        (
            ":rerun -1",
            "rerun expects a positive history entry number, not `-1`",
        ),
        (
            ":rerun 1 extra",
            "rerun expects a positive history entry number, not `1 extra`",
        ),
        (
            ":rerun 4",
            "history entry 4 is out of range (1..=3); type :history for the numbers",
        ),
    ] {
        let reply = submit(&mut session, line).await;
        assert!(reply.prefill.is_none(), "{line} should not load a buffer");
        assert!(
            reply.stderr.contains(expected),
            "{line} error mismatch: {}",
            reply.stderr
        );
    }

    let after = session
        .history
        .entries_chronological()
        .expect("history after");
    assert_eq!(before, after);
    assert_eq!(after.len(), 3);
    session.shutdown().await;
}

#[test]
fn golden_non_interactive_table_output_bytes() {
    let out = output_with(false, false);
    let columns = vec!["name".to_string(), "age".to_string()];
    let rows = vec![
        vec![ResultValue::Str("Alice".into()), ResultValue::Int(30)],
        vec![ResultValue::Str("Bob".into()), ResultValue::Int(25)],
    ];
    let rendered = render_buffered_rows(&columns, &rows, QueryFormat::Table, None, &out);
    assert_eq!(rendered.text, "name   age\nAlice  30\nBob    25\n");
}

#[tokio::test]
async fn golden_export_table_csv_json_bytes() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let export_dir = std::env::temp_dir().join(unique("f703golden"));
    fs::create_dir_all(&export_dir).expect("create golden export dir");
    let cases = [
        (
            QueryFormat::Table,
            "table",
            "name   age\nAlice  30\nBob    25\n",
        ),
        (QueryFormat::Csv, "csv", "name,age\nAlice,30\nBob,25\n"),
        (
            QueryFormat::Json,
            "json",
            "{\"columns\":[\"name\",\"age\"],\"rows\":[{\"name\":\"Alice\",\"age\":30},{\"name\":\"Bob\",\"age\":25}],\"row_count\":2,\"truncated\":false,\"warnings\":[]}\n",
        ),
    ];
    for (format, name, expected) in cases {
        let out = session_out(false, OutputFormat::Text, false, false);
        let mut session = try_session_with(&stub.uri(), None, format, &out)
            .await
            .unwrap_or_else(|error| panic!("connect {format:?} session: {error:?}"));
        assert_ok(
            &submit(&mut session, "RETURN 1 AS n;").await,
            "golden export query",
        );
        let path = export_dir.join(name);
        assert_ok(
            &submit(&mut session, &format!(":export {}", path.display())).await,
            "golden export",
        );
        session.shutdown().await;
        let actual = fs::read_to_string(&path).expect("read golden export");
        assert_eq!(actual, expected, "{name} export bytes");
    }
    let _ = fs::remove_dir_all(&export_dir);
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

    let read = format_footer(1, &voyager_drivers::QuerySummary::default(), None, true);
    assert_eq!(read, "1 row");
    let read_many = format_footer(
        3,
        &voyager_drivers::QuerySummary::default(),
        Some(1.5),
        false,
    );
    assert_eq!(read_many, "3 rows | time: 1.500 ms");
    let reported_zero = format_footer(
        3,
        &voyager_drivers::QuerySummary::default(),
        Some(1.5),
        true,
    );
    assert_eq!(reported_zero, "3 rows | time: 1.500 ms (server: <1 ms)");
    let server = voyager_drivers::QuerySummary {
        execution_time_ms: 12,
        ..voyager_drivers::QuerySummary::default()
    };
    assert_eq!(
        format_footer(2, &server, Some(1.5), true),
        "2 rows | time: 1.500 ms (server: 12 ms)"
    );
    assert_eq!(
        format_footer(2, &server, Some(1.5), false),
        "2 rows | time: 1.500 ms"
    );
    assert_eq!(format_footer(2, &server, None, true), "2 rows");
    let write = voyager_drivers::QuerySummary {
        nodes_created: 2,
        relationships_created: 1,
        properties_set: 4,
        ..voyager_drivers::QuerySummary::default()
    };
    let write_footer = format_footer(0, &write, None, true);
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
        !reply.stderr.contains("time:"),
        "table timing with -q must not print a stderr time line: {}",
        reply.stderr
    );
    assert!(
        !reply.stdout.contains("time:"),
        "table timing with -q must not print a footer time line: {}",
        reply.stdout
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

fn completion_values(session: &ShellSession, line: &str) -> Vec<String> {
    let data = session
        .completion
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let mut completer = ShellCompleter::new(
        Arc::new(RwLock::new(data)),
        Arc::new(RwLock::new(session.dialect())),
    );
    completer
        .complete(line, line.len())
        .into_iter()
        .map(|suggestion| suggestion.value)
        .collect()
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

#[cfg(feature = "redis")]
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

#[cfg(feature = "redis")]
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

// ---------------------------------------------------------------------------
// Live shell datatype-row tests. Every test skips when its database port is
// unreachable unless VOYAGER_LIVE_REQUIRED turns it into a failure.
// ---------------------------------------------------------------------------

fn live_required_shell() -> bool {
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

fn require_live_shell(port: u16, label: &str) -> bool {
    if reachable(port) {
        return true;
    }
    let message = format!("{label} is not reachable on {}:{port}", live_host());
    assert!(
        !live_required_shell(),
        "VOYAGER_LIVE_REQUIRED is set, refusing to skip: {message}"
    );
    eprintln!("[SKIP] {message}");
    false
}

fn literal_to_json_live(value: &LiteralValue) -> serde_json::Value {
    match value {
        LiteralValue::Null => serde_json::Value::Null,
        LiteralValue::Bool(value) => serde_json::Value::Bool(*value),
        LiteralValue::Int64(value) => serde_json::json!(value),
        LiteralValue::Float64(value) => serde_json::Number::from_f64(*value)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        LiteralValue::String(value)
        | LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => serde_json::Value::String(value.clone()),
        LiteralValue::List(items) => {
            serde_json::Value::Array(items.iter().map(literal_to_json_live).collect())
        }
        LiteralValue::Map(entries) => serde_json::Value::Object(
            entries
                .iter()
                .map(|(key, value)| (key.clone(), literal_to_json_live(value)))
                .collect(),
        ),
        LiteralValue::Point2D { srid, x, y } => {
            serde_json::json!({"srid": srid, "x": x, "y": y})
        }
        LiteralValue::Point3D { srid, x, y, z } => {
            serde_json::json!({"srid": srid, "x": x, "y": y, "z": z})
        }
        LiteralValue::ParameterRef(name) => serde_json::Value::String(name.clone()),
    }
}

fn compile_live_query(
    dialect: voyager_ogm::Dialect,
    build: impl FnOnce(&mut QueryBuilder),
) -> (String, String) {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    let compiled = builder
        .compile(dialect, &voyager_ogm::CompileOptions::default())
        .expect("compile live shell query");
    let params = compiled
        .parameters
        .iter()
        .map(|(key, value)| (key.clone(), literal_to_json_live(value)))
        .collect::<serde_json::Map<_, _>>();
    (
        compiled.statement,
        serde_json::Value::Object(params).to_string(),
    )
}

async fn submit_compiled(session: &mut ShellSession, compiled: &(String, String)) -> ShellReply {
    let params = submit(session, &format!(":params {}", compiled.1)).await;
    assert_ok(&params, ":params for compiled query");
    submit(session, &terminated(compiled.0.clone())).await
}

fn assert_type_cells(plain: &str, expected: &[&str], what: &str) {
    let lines = plain
        .lines()
        .filter(|line| line.starts_with('│'))
        .collect::<Vec<_>>();
    let type_row = lines.get(1).unwrap_or_else(|| {
        panic!("{what}: no datatype row in output:\n{plain}");
    });
    let cells = type_row
        .split('│')
        .map(str::trim)
        .filter(|cell| !cell.is_empty())
        .collect::<Vec<_>>();
    assert_eq!(cells, expected, "{what}: type row mismatch in:\n{plain}");
}

#[tokio::test]
async fn live_shell_neo4j_inferred_datatypes_and_toggle() {
    let host = live_host();
    if !require_live_shell(7687, "Neo4j") {
        return;
    }
    let started = Instant::now();
    let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
    let label = unique("ZzF703Neo");
    let rel_type = unique("ZZ_F703_REL").to_ascii_uppercase();
    let out = session_out(false, OutputFormat::Text, true, true);
    let _guard = lock_live_shell().await;
    let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
        .await
        .expect("connect Neo4j shell");

    let create_a = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("a"),
            vec![label.clone()],
            vec![
                ("tag", LiteralValue::String("a".to_string())),
                ("name", LiteralValue::String("Ada".to_string())),
                ("birth_year", LiteralValue::Int64(1815)),
            ],
        );
    });
    let create_b = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("b"),
            vec![label.clone()],
            vec![
                ("tag", LiteralValue::String("b".to_string())),
                ("name", LiteralValue::String("Grace".to_string())),
            ],
        );
    });
    let create_rel = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node_with_props(
            Some("a"),
            vec![label.clone()],
            vec![("tag", LiteralValue::String("a".to_string()))],
        );
        b.r#match().node_with_props(
            Some("b"),
            vec![label.clone()],
            vec![("tag", LiteralValue::String("b".to_string()))],
        );
        b.create_relationship(
            "a",
            rel_type.clone(),
            voyager_ogm::ast::Direction::Outgoing,
            Some("r"),
            "b",
            vec![("since", LiteralValue::Int64(2020))],
        )
        .expect("relationship creation compiles");
    });
    for statement in [create_a, create_b, create_rel] {
        let reply = submit_compiled(&mut session, &statement).await;
        assert_ok(&reply, "Neo4j fixture setup");
    }

    let scalars = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let i = b.literal(LiteralValue::Int64(42));
        b.select_expr(i, Some("i"));
        let f = b.literal(LiteralValue::Float64(1.5));
        b.select_expr(f, Some("f"));
        let flag = b.literal(LiteralValue::Bool(true));
        b.select_expr(flag, Some("b"));
        let s = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(s, Some("s"));
        let big = b.literal(LiteralValue::Int64(1_234_567_890));
        b.select_expr(big, Some("big"));
    });
    let date_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let date = b.lit_date("1815-12-10").expect("date literal");
        b.select_expr(date, Some("d"));
        let lt = b.lit_localtime("12:30:00").expect("local time literal");
        b.select_expr(lt, Some("lt"));
        let t = b.lit_time("12:30:00Z").expect("time literal");
        b.select_expr(t, Some("t"));
    });
    let datetime_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let ldt = b
            .lit_localdatetime("1815-12-10T12:30:00")
            .expect("local datetime literal");
        b.select_expr(ldt, Some("ldt"));
        let dt = b
            .lit_datetime("1815-12-10T12:30:00Z")
            .expect("datetime literal");
        b.select_expr(dt, Some("dt"));
        let dur = b.lit_duration("P1Y2M3D").expect("duration literal");
        b.select_expr(dur, Some("dur"));
    });
    let list_map_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let ints = b.literal(LiteralValue::List(vec![
            LiteralValue::Int64(1),
            LiteralValue::Int64(2),
        ]));
        b.select_expr(ints, Some("ints"));
        let mixed = b.literal(LiteralValue::List(vec![
            LiteralValue::String("x".to_string()),
            LiteralValue::Int64(1),
        ]));
        b.select_expr(mixed, Some("mixed"));
        let map = b.literal(LiteralValue::Map(vec![(
            "k".to_string(),
            LiteralValue::Int64(1),
        )]));
        b.select_expr(map, Some("map"));
    });
    let graph_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match()
            .node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![("tag", LiteralValue::String("a".to_string()))],
            )
            .to(vec![rel_type.clone()], Some("r"))
            .node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![("tag", LiteralValue::String("b".to_string()))],
            );
        let a = b.ident("a");
        b.select_expr(a, Some("node"));
        let r = b.ident("r");
        b.select_expr(r, Some("rel"));
    });
    let cleanup = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node(Some("n"), vec![label.clone()]);
        b.detach_delete(vec!["n"]);
    });

    let scalars_reply = submit_compiled(&mut session, &scalars).await;
    assert_ok(&scalars_reply, "Neo4j scalars query");
    let date_reply = submit_compiled(&mut session, &date_query).await;
    assert_ok(&date_reply, "Neo4j date/time query");
    let datetime_reply = submit_compiled(&mut session, &datetime_query).await;
    assert_ok(&datetime_reply, "Neo4j datetime/duration query");
    let list_map_reply = submit_compiled(&mut session, &list_map_query).await;
    assert_ok(&list_map_reply, "Neo4j list/map query");
    let graph_reply = submit_compiled(&mut session, &graph_query).await;
    assert_ok(&graph_reply, "Neo4j node/relationship query");
    let cleanup_reply = submit_compiled(&mut session, &cleanup).await;
    assert_ok(&cleanup_reply, "Neo4j cleanup");

    assert_ok(
        &submit(&mut session, ":datatypes off").await,
        ":datatypes off",
    );
    let off_reply = submit_compiled(&mut session, &scalars).await;
    assert_ok(&off_reply, "Neo4j scalars after :datatypes off");
    session.shutdown().await;

    let scalars_plain = strip_ansi(&scalars_reply.stdout);
    assert_type_cells(
        &scalars_plain,
        &["int", "float", "bool", "str", "int"],
        "Neo4j scalars",
    );
    assert!(scalars_plain.contains("│  42 │"), "{scalars_plain}");
    assert!(scalars_plain.contains("1234567890"), "{scalars_plain}");
    assert!(!scalars_plain.contains("1,234,567,890"), "{scalars_plain}");
    let date_plain = strip_ansi(&date_reply.stdout);
    assert_type_cells(
        &date_plain,
        &["date", "local_time", "time"],
        "Neo4j date/time",
    );
    let datetime_plain = strip_ansi(&datetime_reply.stdout);
    assert_type_cells(
        &datetime_plain,
        &["local_datetime", "datetime", "duration"],
        "Neo4j datetime/duration",
    );
    let list_map_plain = strip_ansi(&list_map_reply.stdout);
    assert_type_cells(
        &list_map_plain,
        &["list<int>", "list", "map"],
        "Neo4j list/map",
    );
    let graph_plain = strip_ansi(&graph_reply.stdout);
    assert_type_cells(
        &graph_plain,
        &["node", "relationship"],
        "Neo4j node/relationship",
    );
    let off_plain = strip_ansi(&off_reply.stdout);
    assert!(
        !off_plain.lines().any(|line| line.starts_with("│ str")),
        "datatypes off kept the type row:\n{off_plain}"
    );

    let elapsed = started.elapsed();
    eprintln!(
        "live shell Neo4j inferred datatypes in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "Neo4j live datatype test returned suspiciously fast: {elapsed:?}"
    );
}

#[tokio::test]
async fn live_shell_memgraph_inferred_datatypes() {
    let host = live_host();
    if !require_live_shell(7688, "Memgraph") {
        return;
    }
    let started = Instant::now();
    let uri = format!("bolt://{host}:7688");
    let label = unique("ZzF703Mem");
    let out = session_out(false, OutputFormat::Text, true, true);
    let _guard = lock_live_shell().await;
    let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
        .await
        .expect("connect Memgraph shell");

    let create = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("n"),
            vec![label.clone()],
            vec![
                ("name", LiteralValue::String("Ada".to_string())),
                ("birth_year", LiteralValue::Int64(1815)),
            ],
        );
    });
    assert_ok(
        &submit_compiled(&mut session, &create).await,
        "Memgraph fixture setup",
    );
    let scalars = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let i = b.literal(LiteralValue::Int64(7));
        b.select_expr(i, Some("i"));
        let f = b.literal(LiteralValue::Float64(2.5));
        b.select_expr(f, Some("f"));
        let s = b.literal(LiteralValue::String("ada".to_string()));
        b.select_expr(s, Some("s"));
        let ints = b.literal(LiteralValue::List(vec![
            LiteralValue::Int64(1),
            LiteralValue::Int64(2),
        ]));
        b.select_expr(ints, Some("ints"));
        let map = b.literal(LiteralValue::Map(vec![(
            "k".to_string(),
            LiteralValue::Int64(1),
        )]));
        b.select_expr(map, Some("map"));
    });
    let node_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node_with_props(
            Some("n"),
            vec![label.clone()],
            Vec::<(&str, LiteralValue)>::new(),
        );
        let n = b.ident("n");
        b.select_expr(n, Some("node"));
    });
    let cleanup = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node(Some("n"), vec![label.clone()]);
        b.detach_delete(vec!["n"]);
    });

    let scalars_reply = submit_compiled(&mut session, &scalars).await;
    assert_ok(&scalars_reply, "Memgraph scalars query");
    let node_reply = submit_compiled(&mut session, &node_query).await;
    assert_ok(&node_reply, "Memgraph node query");
    assert_ok(
        &submit_compiled(&mut session, &cleanup).await,
        "Memgraph cleanup",
    );
    session.shutdown().await;

    assert_type_cells(
        &strip_ansi(&scalars_reply.stdout),
        &["int", "float", "str", "list<int>", "map"],
        "Memgraph scalars",
    );
    assert_type_cells(&strip_ansi(&node_reply.stdout), &["node"], "Memgraph node");

    let elapsed = started.elapsed();
    eprintln!(
        "live shell Memgraph inferred datatypes in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "Memgraph live datatype test returned suspiciously fast: {elapsed:?}"
    );
}

#[tokio::test]
async fn live_shell_property_completion_on_memgraph() {
    let host = live_host();
    if !require_live_shell(7688, "Memgraph") {
        return;
    }
    let started = Instant::now();
    let label = format!("zz_fix708_m_{}", unique("l"));
    let other = format!("zz_fix708_m_{}", unique("o"));
    let prop_a = "zz_fix708_alpha";
    let prop_b = "zz_fix708_beta";
    let prop_c = "zz_fix708_gamma";
    let uri = format!("bolt://{host}:7688");
    let out = session_out(false, OutputFormat::Text, true, true);
    let _guard = lock_live_shell().await;
    let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
        .await
        .expect("connect Memgraph shell");

    let create = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("n"),
            vec![label.clone()],
            vec![
                (prop_a, LiteralValue::String("a".to_string())),
                (prop_b, LiteralValue::Int64(7)),
            ],
        );
    });
    let create_other = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("n"),
            vec![other.clone()],
            vec![(prop_c, LiteralValue::String("c".to_string()))],
        );
    });
    assert_ok(
        &submit_compiled(&mut session, &create).await,
        "Memgraph property fixture",
    );
    assert_ok(
        &submit_compiled(&mut session, &create_other).await,
        "Memgraph second property fixture",
    );
    assert_ok(
        &submit(&mut session, ":refresh").await,
        "Memgraph property completion refresh",
    );

    let global = session
        .completion
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .properties
        .clone();
    for property in [prop_a, prop_b, prop_c] {
        assert!(
            global.iter().any(|key| key == property),
            "Memgraph completion missing {property}: {global:?}"
        );
    }
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{label}) RETURN n.")),
        vec![prop_a.to_string(), prop_b.to_string()]
    );
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{label}) RETURN n.zz_fix708_b")),
        vec![prop_b.to_string()]
    );
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{other}) RETURN n.")),
        vec![prop_c.to_string()]
    );

    let cleanup = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node(Some("n"), vec![label.clone()]);
        b.detach_delete(vec!["n"]);
    });
    let cleanup_other = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node(Some("n"), vec![other.clone()]);
        b.detach_delete(vec!["n"]);
    });
    assert_ok(
        &submit_compiled(&mut session, &cleanup).await,
        "Memgraph property cleanup",
    );
    assert_ok(
        &submit_compiled(&mut session, &cleanup_other).await,
        "Memgraph second property cleanup",
    );
    session.shutdown().await;

    let elapsed = started.elapsed();
    eprintln!(
        "live shell Memgraph property completion in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "Memgraph property completion test returned suspiciously fast: {elapsed:?}"
    );
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn live_shell_property_completion_on_falkordb() {
    let host = live_host();
    if !require_live_shell(6379, "FalkorDB") {
        return;
    }
    let started = Instant::now();
    let graph = unique("zz_fix708_falk");
    let label = format!("zz_fix708_f_{}", unique("l"));
    let other = format!("zz_fix708_f_{}", unique("o"));
    let prop_a = "zz_fix708_alpha";
    let prop_b = "zz_fix708_beta";
    let prop_c = "zz_fix708_gamma";
    let uri = format!("falkordb://{host}:6379?graph={graph}");
    let out = session_out(false, OutputFormat::Text, true, true);
    let _guard = lock_live_shell().await;
    let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
        .await
        .expect("connect FalkorDB shell");

    let create = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("n"),
            vec![label.clone()],
            vec![
                (prop_a, LiteralValue::String("a".to_string())),
                (prop_b, LiteralValue::Int64(7)),
            ],
        );
    });
    let create_other = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.create().node_with_props(
            Some("n"),
            vec![other.clone()],
            vec![(prop_c, LiteralValue::String("c".to_string()))],
        );
    });
    assert_ok(
        &submit_compiled(&mut session, &create).await,
        "FalkorDB property fixture",
    );
    assert_ok(
        &submit_compiled(&mut session, &create_other).await,
        "FalkorDB second property fixture",
    );
    assert_ok(
        &submit(&mut session, ":refresh").await,
        "FalkorDB property completion refresh",
    );

    let global = session
        .completion
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .properties
        .clone();
    for property in [prop_a, prop_b, prop_c] {
        assert!(
            global.iter().any(|key| key == property),
            "FalkorDB completion missing {property}: {global:?}"
        );
    }
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{label}) RETURN n.")),
        vec![prop_a.to_string(), prop_b.to_string()]
    );
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{label}) RETURN n.zz_fix708_b")),
        vec![prop_b.to_string()]
    );
    assert_eq!(
        completion_values(&session, &format!("MATCH (n:{other}) RETURN n.")),
        vec![prop_c.to_string()]
    );

    session.shutdown().await;
    let parsed = ParsedUri::parse(&uri).expect("parse FalkorDB property URI");
    if let Ok(mut connection) = voyager_drivers::RedisConnection::connect(&parsed).await {
        let _ = connection.graph_delete(&graph).await;
        let _ = connection.close().await;
    }

    let elapsed = started.elapsed();
    eprintln!(
        "live shell FalkorDB property completion in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "FalkorDB property completion test returned suspiciously fast: {elapsed:?}"
    );
}

#[tokio::test]
async fn live_shell_postgres19_and_age_declared_datatypes_on_zero_rows() {
    let host = live_host();
    let started = Instant::now();
    let mut ran_any = false;

    if require_live_shell(5456, "PostgreSQL 19") {
        ran_any = true;
        let uri = format!("postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph");
        let query = compile_live_query(voyager_ogm::Dialect::SqlPgq, |b| {
            b.r#return();
            let id = b.literal(LiteralValue::Int64(1));
            b.select_expr(id, Some("id"));
            let score = b.literal(LiteralValue::Float64(1.5));
            b.select_expr(score, Some("score"));
            let name = b.literal(LiteralValue::String("ada".to_string()));
            b.select_expr(name, Some("name"));
            let active = b.literal(LiteralValue::Bool(true));
            b.select_expr(active, Some("active"));
            let born = b.lit_date("1815-12-10").expect("date literal");
            b.select_expr(born, Some("born"));
            let seen = b
                .lit_localdatetime("1815-12-10T12:30:00")
                .expect("local datetime literal");
            b.select_expr(seen, Some("seen"));
            b.limit(0);
        });
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect PostgreSQL 19 shell");
        let reply = submit_compiled(&mut session, &query).await;
        assert_ok(&reply, "PostgreSQL 19 zero-row declared types");
        session.shutdown().await;

        let plain = strip_ansi(&reply.stdout);
        let type_row = plain
            .lines()
            .filter(|line| line.starts_with('│'))
            .nth(1)
            .unwrap_or_else(|| panic!("no type row in PostgreSQL 19 output:\n{plain}"));
        for label in ["int", "str", "bool", "date", "local_datetime"] {
            assert!(
                type_row.split('│').any(|cell| cell.trim() == label),
                "missing declared type {label} in:\n{plain}"
            );
        }
        assert!(
            type_row
                .split('│')
                .any(|cell| matches!(cell.trim(), "decimal" | "float")),
            "missing numeric declared type in:\n{plain}"
        );
        assert!(plain.contains("0 rows"), "{plain}");
    }

    if require_live_shell(5455, "Apache AGE") {
        ran_any = true;
        let graph = unique("zz_f703_age");
        let uri = format!("age://postgres:voyagerpass123@{host}:5455/voyager_graph");
        let query = compile_live_query(voyager_ogm::Dialect::age(&graph), |b| {
            b.r#return();
            let id = b.literal(LiteralValue::Int64(1));
            b.select_expr(id, Some("id"));
            let name = b.literal(LiteralValue::String("ada".to_string()));
            b.select_expr(name, Some("name"));
            b.limit(0);
        });
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Apache AGE shell");
        assert_ok(
            &submit(&mut session, &format!("SELECT create_graph('{graph}');")).await,
            "create AGE graph",
        );
        let reply = submit_compiled(&mut session, &query).await;
        assert_ok(&reply, "Apache AGE zero-row declared types");
        assert_ok(
            &submit(
                &mut session,
                &format!("SELECT drop_graph('{graph}', true);"),
            )
            .await,
            "drop AGE graph",
        );
        session.shutdown().await;

        let plain = strip_ansi(&reply.stdout);
        assert_type_cells(&plain, &["agtype", "agtype"], "Apache AGE zero rows");
        assert!(plain.contains("0 rows"), "{plain}");
    }

    if !ran_any {
        return;
    }
    let elapsed = started.elapsed();
    eprintln!(
        "live shell PostgreSQL 19/AGE declared datatypes in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "PostgreSQL 19/AGE live datatype test returned suspiciously fast: {elapsed:?}"
    );
}

#[tokio::test]
async fn live_shell_describe_on_neo4j_and_memgraph_and_compact_path_cells() {
    let host = live_host();
    let started = Instant::now();
    let mut ran_any = false;

    if require_live_shell(7687, "Neo4j") {
        ran_any = true;
        let label = format!("zz_feat704_{}", unique("n"));
        let rel_type = format!("ZZ_FEAT704_REL_{}", unique("r").to_ascii_uppercase());
        let constraint_name = format!("zz_feat704_c_{}", unique("c").to_ascii_lowercase());
        let index_name = format!("zz_feat704_i_{}", unique("i").to_ascii_lowercase());
        let rel_index_name = format!("zz_feat704_r_{}", unique("ri").to_ascii_lowercase());
        let email_a = format!("zz_feat704_a_{}@example.test", unique("e"));
        let email_b = format!("zz_feat704_b_{}@example.test", unique("e"));
        let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Neo4j shell");

        for statement in [
            format!(
                "CREATE CONSTRAINT {constraint_name} IF NOT EXISTS FOR (n:{label}) REQUIRE n.email IS UNIQUE;"
            ),
            format!("CREATE INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.name);"),
            format!(
                "CREATE INDEX {rel_index_name} IF NOT EXISTS FOR ()-[r:{rel_type}]-() ON (r.since);"
            ),
        ] {
            assert_ok(
                &submit(&mut session, &statement).await,
                "Neo4j describe fixture DDL",
            );
        }

        let create_a = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.create().node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![
                    ("email", LiteralValue::String(email_a.clone())),
                    ("name", LiteralValue::String("Ada".to_string())),
                    ("birth_year", LiteralValue::Int64(1815)),
                ],
            );
        });
        let create_b = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.create().node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![
                    ("email", LiteralValue::String(email_b.clone())),
                    ("name", LiteralValue::String("Grace".to_string())),
                    ("birth_year", LiteralValue::Int64(1906)),
                ],
            );
        });
        let create_rel = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.r#match().node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_a.clone()))],
            );
            b.r#match().node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_b.clone()))],
            );
            b.create_relationship(
                "a",
                rel_type.clone(),
                voyager_ogm::ast::Direction::Outgoing,
                Some("r"),
                "b",
                vec![("since", LiteralValue::Int64(2020))],
            )
            .expect("Neo4j path fixture relationship compiles");
        });
        for (statement, what) in [
            (&create_a, "Neo4j path fixture node a"),
            (&create_b, "Neo4j path fixture node b"),
            (&create_rel, "Neo4j path fixture relationship"),
        ] {
            assert_ok(&submit_compiled(&mut session, statement).await, what);
        }

        let path_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.r#match();
            b.path_variable("p");
            b.node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_a.clone()))],
            )
            .to(vec![rel_type.clone()], Some("r"))
            .node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_b.clone()))],
            );
            b.r#return();
            let p = b.ident("p");
            b.select_expr(p, Some("p"));
        });
        let path_reply = submit_compiled(&mut session, &path_query).await;
        assert_ok(&path_reply, "Neo4j live path query");
        let path_value = session
            .last_result
            .as_ref()
            .and_then(|result| result.rows.first())
            .and_then(|row| row.first())
            .cloned()
            .expect("Neo4j live path cell");
        assert!(
            matches!(path_value, ResultValue::Path(_)),
            "Neo4j live path query did not return a path: {path_value:?}"
        );
        let path_cell = render::interactive_cell(&path_value).text;
        assert_eq!(
            path_cell,
            format!(
                "(:{label} {{name: \"Ada\", …}})-[:{rel_type} {{since: 2020}}]->(:{label} {{name: \"Grace\", …}})"
            )
        );
        let path_plain = strip_ansi(&path_reply.stdout);
        assert!(
            path_plain.contains(&format!("(:{label} {{name: \"Ada\", …}})")),
            "{path_plain}"
        );
        assert!(!path_plain.contains("\"kind\":\"path\""), "{path_plain}");

        assert_ok(
            &submit(&mut session, ":refresh").await,
            "Neo4j describe refresh",
        );
        let label_reply = submit(&mut session, &format!(":describe {label}")).await;
        assert_ok(&label_reply, "Neo4j :describe label");
        let rel_reply = submit(&mut session, &format!(":describe :{rel_type}")).await;
        assert_ok(&rel_reply, "Neo4j :describe relationship");

        for statement in [
            format!("MATCH (n:{label}) DETACH DELETE n;"),
            format!("DROP INDEX {index_name} IF EXISTS;"),
            format!("DROP INDEX {rel_index_name} IF EXISTS;"),
            format!("DROP CONSTRAINT {constraint_name} IF EXISTS;"),
        ] {
            assert_ok(
                &submit(&mut session, &statement).await,
                "Neo4j describe cleanup",
            );
        }
        session.shutdown().await;

        let label_text = label_reply.stdout;
        assert!(
            label_text.contains(&format!(
                "label {label} (3 properties, 1 constraint, 2 indexes)"
            )),
            "{label_text}"
        );
        assert!(label_text.contains("email: STRING, unique"), "{label_text}");
        assert!(
            label_text.contains("name: STRING, indexed BTREE"),
            "{label_text}"
        );
        assert!(label_text.contains("birth_year: INTEGER"), "{label_text}");
        assert!(
            label_text.contains(&format!("unique node {label}(email)")),
            "{label_text}"
        );
        assert!(
            label_text.contains(&format!("BTREE node {label}(name)")),
            "{label_text}"
        );
        let rel_text = rel_reply.stdout;
        assert!(
            rel_text.contains(&format!(
                "relationship type {rel_type} (1 property, 0 constraints, 1 index)"
            )),
            "{rel_text}"
        );
        assert!(
            rel_text.contains(&format!("endpoints: (:{label})-[:{rel_type}]->(:{label})")),
            "{rel_text}"
        );
        assert!(
            rel_text.contains("since: INTEGER, indexed BTREE"),
            "{rel_text}"
        );
        assert!(
            rel_text.contains(&format!("BTREE relationship {rel_type}(since)")),
            "{rel_text}"
        );
    }

    if require_live_shell(7688, "Memgraph") {
        ran_any = true;
        let label = format!("zz_feat704_{}", unique("m"));
        let rel_type = format!("ZZ_FEAT704_MR_{}", unique("mr").to_ascii_uppercase());
        let email_a = format!("zz_feat704_a_{}@example.test", unique("e"));
        let email_b = format!("zz_feat704_b_{}@example.test", unique("e"));
        let uri = format!("bolt://{host}:7688");
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Memgraph shell");

        for statement in [
            format!("CREATE CONSTRAINT ON (n:{label}) ASSERT n.email IS UNIQUE;"),
            format!("CREATE CONSTRAINT ON (n:{label}) ASSERT n.birth_year IS TYPED INTEGER;"),
            format!("CREATE INDEX ON :{label}(name);"),
            format!("CREATE EDGE INDEX ON :{rel_type}(since);"),
        ] {
            assert_ok(
                &submit(&mut session, &statement).await,
                "Memgraph describe fixture DDL",
            );
        }
        let create_a = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.create().node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![
                    ("email", LiteralValue::String(email_a.clone())),
                    ("name", LiteralValue::String("Ada".to_string())),
                    ("birth_year", LiteralValue::Int64(1815)),
                ],
            );
        });
        let create_b = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.create().node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![
                    ("email", LiteralValue::String(email_b.clone())),
                    ("name", LiteralValue::String("Grace".to_string())),
                    ("birth_year", LiteralValue::Int64(1906)),
                ],
            );
        });
        let create_rel = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
            b.r#match().node_with_props(
                Some("a"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_a.clone()))],
            );
            b.r#match().node_with_props(
                Some("b"),
                vec![label.clone()],
                vec![("email", LiteralValue::String(email_b.clone()))],
            );
            b.create_relationship(
                "a",
                rel_type.clone(),
                voyager_ogm::ast::Direction::Outgoing,
                Some("r"),
                "b",
                vec![("since", LiteralValue::Int64(2020))],
            )
            .expect("Memgraph describe fixture relationship compiles");
        });
        for (statement, what) in [
            (&create_a, "Memgraph describe fixture node a"),
            (&create_b, "Memgraph describe fixture node b"),
            (&create_rel, "Memgraph describe fixture relationship"),
        ] {
            assert_ok(&submit_compiled(&mut session, statement).await, what);
        }

        assert_ok(
            &submit(&mut session, ":refresh").await,
            "Memgraph describe refresh",
        );
        let label_reply = submit(&mut session, &format!(":describe {label}")).await;
        assert_ok(&label_reply, "Memgraph :describe label");
        let rel_reply = submit(&mut session, &format!(":describe :{rel_type}")).await;
        assert_ok(&rel_reply, "Memgraph :describe relationship");

        for statement in [
            format!("MATCH (n:{label}) DETACH DELETE n;"),
            format!("DROP CONSTRAINT ON (n:{label}) ASSERT n.email IS UNIQUE;"),
            format!("DROP CONSTRAINT ON (n:{label}) ASSERT n.birth_year IS TYPED INTEGER;"),
            format!("DROP INDEX ON :{label}(name);"),
            format!("DROP EDGE INDEX ON :{rel_type}(since);"),
        ] {
            assert_ok(
                &submit(&mut session, &statement).await,
                "Memgraph describe cleanup",
            );
        }
        session.shutdown().await;

        let label_text = label_reply.stdout;
        assert!(
            label_text.contains(&format!("label {label} (3 properties, 2 constraints, ")),
            "{label_text}"
        );
        assert!(label_text.contains("email: STRING, unique"), "{label_text}");
        assert!(label_text.contains("birth_year: INTEGER"), "{label_text}");
        assert!(
            label_text.contains("name: STRING, indexed BTREE"),
            "{label_text}"
        );
        assert!(
            label_text.contains(&format!("unique node {label}(email)")),
            "{label_text}"
        );
        assert!(
            label_text.contains(&format!("type node {label}(birth_year) :: INTEGER")),
            "{label_text}"
        );
        let rel_text = rel_reply.stdout;
        assert!(
            rel_text.contains(&format!(
                "relationship type {rel_type} (1 property, 0 constraints, 1 index)"
            )),
            "{rel_text}"
        );
        assert!(
            rel_text.contains(&format!("endpoints: (:{label})-[:{rel_type}]->(:{label})")),
            "{rel_text}"
        );
        assert!(
            rel_text.contains("since: INTEGER, indexed BTREE"),
            "{rel_text}"
        );
        assert!(
            rel_text.contains(&format!("BTREE relationship {rel_type}(since)")),
            "{rel_text}"
        );
    }

    if !ran_any {
        return;
    }
    let elapsed = started.elapsed();
    eprintln!(
        "live shell describe on Neo4j/Memgraph and compact path in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "live describe/path test returned suspiciously fast: {elapsed:?}"
    );
}

#[cfg(feature = "redis")]
fn footer_server_ms(footer: &str) -> Option<u64> {
    let start = footer.find("(server: ")? + "(server: ".len();
    let rest = &footer[start..];
    let end = rest.find(" ms)")?;
    rest[..end].parse().ok()
}

#[cfg(feature = "redis")]
fn footer_has_server_time(footer: &str) -> bool {
    footer.contains("(server: <1 ms)") || footer_server_ms(footer).is_some_and(|server| server > 0)
}

#[cfg(feature = "redis")]
#[tokio::test]
async fn live_shell_server_timing_on_all_engines() {
    let host = live_host();
    let started = Instant::now();
    let mut ran_any = false;
    let small_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#return();
        let one = b.literal(LiteralValue::Int64(1));
        b.select_expr(one, Some("n"));
    });
    let large_query = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        let start = b.literal(LiteralValue::Int64(1));
        let end = b.literal(LiteralValue::Int64(200_000));
        let range = b.function("range", vec![start, end]);
        b.unwind(range, "x");
        b.r#return();
        let x = b.ident("x");
        let counted = b.function("count", vec![x]);
        b.select_expr(counted, Some("c"));
    });

    if require_live_shell(7687, "Neo4j") {
        ran_any = true;
        let uri = format!("bolt://neo4j:voyagerpass123@{host}:7687");
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Neo4j shell");
        assert_ok(&submit(&mut session, ":timing on").await, "Neo4j timing on");
        let small = submit_compiled(&mut session, &small_query).await;
        assert_ok(&small, "Neo4j RETURN 1 timing query");
        let small_plain = strip_ansi(&small.stdout);
        let small_footer = small_plain.lines().last().unwrap_or("");
        assert!(
            small_footer.contains("time: ") && small_footer.contains("(server: "),
            "Neo4j RETURN 1 footer missing server time:\n{small_plain}"
        );
        assert!(
            footer_has_server_time(small_footer),
            "Neo4j RETURN 1 server time was absent or zero: {small_footer:?}"
        );
        let reply = submit_compiled(&mut session, &large_query).await;
        assert_ok(&reply, "Neo4j server timing query");
        session.shutdown().await;
        let plain = strip_ansi(&reply.stdout);
        let footer = plain.lines().last().unwrap_or("");
        assert!(
            footer.contains("time: ") && footer.contains("(server: "),
            "Neo4j footer missing server time:\n{plain}"
        );
        assert!(
            footer_server_ms(footer).is_some_and(|server| server > 0),
            "Neo4j server time was absent or zero: {footer:?}"
        );
    }

    if require_live_shell(7688, "Memgraph") {
        ran_any = true;
        let uri = format!("bolt://{host}:7688");
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Memgraph shell");
        assert_ok(
            &submit(&mut session, ":timing on").await,
            "Memgraph timing on",
        );
        let small = submit_compiled(&mut session, &small_query).await;
        assert_ok(&small, "Memgraph RETURN 1 timing query");
        let small_plain = strip_ansi(&small.stdout);
        let small_footer = small_plain.lines().last().unwrap_or("");
        assert!(
            small_footer.contains("time: ") && small_footer.contains("(server: "),
            "Memgraph RETURN 1 footer missing server time:\n{small_plain}"
        );
        assert!(
            footer_has_server_time(small_footer),
            "Memgraph RETURN 1 server time was absent or zero: {small_footer:?}"
        );
        let reply = submit_compiled(&mut session, &large_query).await;
        assert_ok(&reply, "Memgraph server timing query");
        session.shutdown().await;
        let plain = strip_ansi(&reply.stdout);
        let footer = plain.lines().last().unwrap_or("");
        assert!(
            footer.contains("time: ") && footer.contains("(server: "),
            "Memgraph footer missing server time:\n{plain}"
        );
        assert!(
            footer_server_ms(footer).is_some_and(|server| server > 0),
            "Memgraph server time was absent or zero: {footer:?}"
        );
    }

    if require_live_shell(5456, "PostgreSQL 19") {
        ran_any = true;
        let uri = format!("postgresql://postgres:voyagerpass123@{host}:5456/voyager_graph");
        let query = compile_live_query(voyager_ogm::Dialect::SqlPgq, |b| {
            b.r#return();
            let delay = b.literal(LiteralValue::Float64(0.05));
            let slept = b.function("pg_sleep", vec![delay]);
            b.select_expr(slept, Some("s"));
        });
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect PostgreSQL 19 shell");
        assert_ok(
            &submit(&mut session, ":timing on").await,
            "PostgreSQL 19 timing on",
        );
        let reply = submit_compiled(&mut session, &query).await;
        assert_ok(&reply, "PostgreSQL 19 server timing query");
        session.shutdown().await;
        let plain = strip_ansi(&reply.stdout);
        let footer = plain.lines().last().unwrap_or("");
        assert!(
            footer.contains("time: "),
            "PostgreSQL 19 footer missing client time:\n{plain}"
        );
        assert!(
            !footer.contains("(server:") && footer_server_ms(footer).is_none(),
            "PostgreSQL 19 must not report client elapsed time as server time: {footer:?}"
        );
        let client_ms = footer
            .split("time: ")
            .nth(1)
            .and_then(|rest| rest.split(" ms").next())
            .and_then(|value| value.trim().parse::<f64>().ok());
        assert!(
            client_ms.is_some_and(|ms| ms >= 40.0),
            "PostgreSQL 19 client time did not include pg_sleep: {footer:?}"
        );
    }

    if require_live_shell(6379, "FalkorDB") {
        ran_any = true;
        let graph = unique("zz_feat705_falktiming");
        let uri = format!("falkordb://{host}:6379?graph={graph}");
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect FalkorDB shell");
        assert_ok(
            &submit(&mut session, ":timing on").await,
            "FalkorDB timing on",
        );
        let small = submit_compiled(&mut session, &small_query).await;
        assert_ok(&small, "FalkorDB RETURN 1 timing query");
        let small_plain = strip_ansi(&small.stdout);
        let small_footer = small_plain.lines().last().unwrap_or("");
        assert!(
            small_footer.contains("time: ") && small_footer.contains("(server: "),
            "FalkorDB RETURN 1 footer missing server time:\n{small_plain}"
        );
        assert!(
            footer_has_server_time(small_footer),
            "FalkorDB RETURN 1 server time was absent or zero: {small_footer:?}"
        );
        let reply = submit_compiled(&mut session, &large_query).await;
        assert_ok(&reply, "FalkorDB server timing query");
        session.shutdown().await;
        if let Ok(parsed) = ParsedUri::parse(&uri)
            && let Ok(mut connection) = voyager_drivers::RedisConnection::connect(&parsed).await
        {
            let _ = connection.execute_raw(&["GRAPH.DELETE", &graph]).await;
            let _ = connection.close().await;
        }
        let plain = strip_ansi(&reply.stdout);
        let footer = plain.lines().last().unwrap_or("");
        assert!(
            footer.contains("time: ") && footer.contains("(server: "),
            "FalkorDB footer missing server time:\n{plain}"
        );
        assert!(
            footer_server_ms(footer).is_some_and(|server| server > 0),
            "FalkorDB server time was absent or zero: {footer:?}"
        );
    }

    if require_live_shell(5455, "Apache AGE") {
        ran_any = true;
        let graph = unique("zz_feat705_agetiming");
        let uri = format!("age://postgres:voyagerpass123@{host}:5455/voyager_graph");
        let query = compile_live_query(voyager_ogm::Dialect::age(&graph), |b| {
            b.r#return();
            let one = b.literal(LiteralValue::Int64(1));
            b.select_expr(one, Some("n"));
        });
        let out = session_out(false, OutputFormat::Text, true, true);
        let _guard = lock_live_shell().await;
        let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
            .await
            .expect("connect Apache AGE shell");
        assert_ok(
            &submit(&mut session, &format!("SELECT create_graph('{graph}');")).await,
            "create Apache AGE timing graph",
        );
        assert_ok(
            &submit(&mut session, ":timing on").await,
            "Apache AGE timing on",
        );
        let reply = submit_compiled(&mut session, &query).await;
        assert_ok(&reply, "Apache AGE server timing query");
        assert_ok(
            &submit(
                &mut session,
                &format!("SELECT drop_graph('{graph}', true);"),
            )
            .await,
            "drop Apache AGE timing graph",
        );
        session.shutdown().await;
        let plain = strip_ansi(&reply.stdout);
        let footer = plain.lines().last().unwrap_or("");
        assert!(
            footer.contains("time: "),
            "Apache AGE footer missing client time:\n{plain}"
        );
        assert!(
            !footer.contains("(server:") && footer_server_ms(footer).is_none(),
            "Apache AGE must not report client elapsed time as server time: {footer:?}"
        );
    }

    if !ran_any {
        return;
    }
    let elapsed = started.elapsed();
    eprintln!("live shell server timing in {:.3}s", elapsed.as_secs_f64());
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "live server timing test returned suspiciously fast: {elapsed:?}"
    );
}

#[test]
fn expanded_records_keep_short_column_types_at_narrow_widths() {
    use unicode_width::UnicodeWidthStr as _;
    let out = output_with(true, false);
    let columns = vec!["very_long_column_name".to_string(), "id".to_string()];
    let rows = vec![vec![ResultValue::Str("value".into()), ResultValue::Int(7)]];
    let title = |width: usize| {
        format!(
            "{}{}",
            "─[ RECORD 1 ]",
            "─".repeat(width - "─[ RECORD 1 ]".width())
        )
    };

    let width20 = strip_ansi(&render_shell_table_with_options(
        &out,
        &columns,
        &rows,
        &[],
        ShellTableOptions {
            datatypes: true,
            expanded: ExpandedMode::On,
        },
        None,
        20,
    ));
    let expected20 = format!(
        "{}\nvery_long_column_na…\n  value\nid (int)\n  7\n",
        title(20)
    );
    assert_eq!(width20, expected20, "expanded output at width 20");

    let width40 = strip_ansi(&render_shell_table_with_options(
        &out,
        &columns,
        &rows,
        &[],
        ShellTableOptions {
            datatypes: true,
            expanded: ExpandedMode::On,
        },
        None,
        40,
    ));
    let expected40 = format!(
        "{}\nvery_long_column_name (str) │ value\nid                    (int) │ 7\n",
        title(40)
    );
    assert_eq!(width40, expected40, "expanded output at width 40");

    let width80 = strip_ansi(&render_shell_table_with_options(
        &out,
        &columns,
        &rows,
        &[],
        ShellTableOptions {
            datatypes: true,
            expanded: ExpandedMode::On,
        },
        None,
        80,
    ));
    let expected80 = format!(
        "{}\nvery_long_column_name (str) │ value\nid                    (int) │ 7\n",
        title(80)
    );
    assert_eq!(width80, expected80, "expanded output at width 80");
}

#[test]
fn interactive_table_uses_short_type_labels_before_dropping_columns() {
    use unicode_width::UnicodeWidthStr as _;
    use voyager_drivers::value::ColumnHint;
    use voyager_drivers::value::arrow::EmptyColumnKind;
    let out = output_with(true, false);
    let columns = vec!["when".to_string(), "second".to_string()];
    let rows = vec![vec![ResultValue::Null, ResultValue::Null]];
    let hints = vec![
        ColumnHint::PgEmptyTyped(EmptyColumnKind::TimestampUs),
        ColumnHint::PgEmptyTyped(EmptyColumnKind::Int),
    ];

    let width20 = strip_ansi(&render_shell_table(
        &out, &columns, &rows, &hints, true, None, 20,
    ));
    let expected20 = "┌─────────┬────────┐\n│ when    │ second │\n│ local_… │ int    │\n├─────────┼────────┤\n│ NULL    │   NULL │\n└─────────┴────────┘\ncells truncated; us…\n";
    assert_eq!(width20, expected20, "interactive table at width 20");

    let width40 = strip_ansi(&render_shell_table(
        &out, &columns, &rows, &hints, true, None, 40,
    ));
    let expected_wide = "┌────────────────┬────────┐\n│ when           │ second │\n│ local_datetime │ int    │\n├────────────────┼────────┤\n│ NULL           │   NULL │\n└────────────────┴────────┘\n";
    assert_eq!(width40, expected_wide, "interactive table at width 40");

    let width80 = strip_ansi(&render_shell_table(
        &out, &columns, &rows, &hints, true, None, 80,
    ));
    assert_eq!(width80, expected_wide, "interactive table at width 80");
    for (label, rendered, width) in [
        ("width 20", &width20, 20),
        ("width 40", &width40, 40),
        ("width 80", &width80, 80),
    ] {
        for line in rendered.lines() {
            assert!(line.width() <= width, "{label} line overflowed: {line:?}");
        }
    }
}

#[tokio::test]
async fn shell_json_result_keeps_startup_warnings_once() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(false, OutputFormat::Json, true, false);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect session");
    out.warn("cannot open shell history /bad/path: permission denied");

    let first = submit(&mut session, "RETURN 1 AS n;").await;
    let payload: serde_json::Value =
        serde_json::from_str(first.stdout.trim()).expect("first result JSON");
    assert!(
        payload["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning["message"]
                .as_str()
                .is_some_and(|message| message.contains("cannot open shell history")))),
        "startup warning was dropped from the first JSON result: {payload}"
    );

    let second = submit(&mut session, "RETURN 1 AS n;").await;
    let payload: serde_json::Value =
        serde_json::from_str(second.stdout.trim()).expect("second result JSON");
    assert_eq!(payload["warnings"], serde_json::json!([]), "{payload}");
    session.shutdown().await;
}

#[tokio::test]
async fn format_switch_updates_writer_capabilities_and_warnings() {
    let stub = voyager_drivers::BoltStubServer::start()
        .await
        .expect("start Bolt stub");
    let out = session_out(true, OutputFormat::Json, true, true);
    let mut session = try_session_with(&stub.uri(), None, QueryFormat::Json, &out)
        .await
        .expect("connect json session");
    assert_eq!(session.out().settings().format, OutputFormat::Json);
    assert!(!render::interactive_table_enabled(session.out()));

    assert_ok(
        &submit(&mut session, ":format table").await,
        ":format table",
    );
    assert_eq!(session.out().settings().format, OutputFormat::Text);
    assert!(render::interactive_table_enabled(session.out()));
    let columns = vec!["name".to_string(), "name".to_string()];
    let rows = vec![
        vec![
            ResultValue::Str("Alice".into()),
            ResultValue::Str("Bob".into()),
        ],
        vec![
            ResultValue::Str("Carol".into()),
            ResultValue::Str("Dave".into()),
        ],
    ];
    let rendered = render_shell_table_with_options(
        session.out(),
        &columns,
        &rows,
        &[],
        ShellTableOptions {
            datatypes: true,
            expanded: ExpandedMode::Off,
        },
        Some(1),
        80,
    );
    assert!(strip_ansi(&rendered).contains("│ str"), "{rendered}");
    let warnings = session.out().warning_values();
    assert!(
        warnings.iter().any(|warning| warning["message"]
            .as_str()
            .is_some_and(|message| message.contains("duplicate column names"))),
        "duplicate-column warning was not recorded after switching to table: {warnings:?}"
    );
    assert!(
        warnings
            .iter()
            .any(|warning| warning["code"] == "ROW_LIMIT_REACHED"),
        "row-limit warning was not recorded after switching to table: {warnings:?}"
    );

    assert_ok(&submit(&mut session, ":format json").await, ":format json");
    assert_eq!(session.out().settings().format, OutputFormat::Json);
    assert!(!render::interactive_table_enabled(session.out()));
    session.out().clear_warnings();
    let first = submit(&mut session, "RETURN 1 AS n;").await;
    let payload: serde_json::Value =
        serde_json::from_str(first.stdout.trim()).expect("JSON result after switching back");
    assert!(payload["warnings"].is_array(), "{payload}");
    session.shutdown().await;
}

#[test]
fn explain_plan_lines_preserve_repeated_lines_in_order() {
    let plan = serde_json::json!(["Produce", "ScanAll", "Filter", "ScanAll", "Produce"]);
    let lines = plan_rows(&plan);
    assert_eq!(
        line_list(lines.clone()),
        "Produce\nScanAll\nFilter\nScanAll\nProduce\n"
    );
    assert_eq!(list_lines(lines), "Filter\nProduce\nScanAll\n");
}

#[tokio::test]
async fn live_shell_memgraph_explain_preserves_plan_line_order() {
    let host = live_host();
    if !require_live_shell(7688, "Memgraph") {
        return;
    }
    let started = Instant::now();
    let uri = format!("bolt://{host}:7688");
    let out = session_out(false, OutputFormat::Text, true, false);
    let _guard = lock_live_shell().await;
    let mut session = try_session_with(&uri, None, QueryFormat::Table, &out)
        .await
        .expect("connect Memgraph shell");
    let (statement, params) = compile_live_query(voyager_ogm::Dialect::Cypher, |b| {
        b.r#match().node(Some("n"), vec!["ZzPlanOrderExplain"]);
        let n = b.ident("n");
        b.select_expr(n, Some("n"));
    });
    assert_ok(
        &submit(&mut session, &format!(":params {params}")).await,
        "Memgraph explain params",
    );
    let explain = submit(&mut session, &format!(":explain {statement}")).await;
    assert_ok(&explain, "Memgraph :explain");
    let lines = explain.stdout.lines().collect::<Vec<_>>();
    assert!(lines.len() >= 3, "expected a multi-line plan: {lines:?}");
    let produce = lines.iter().position(|line| line.contains("Produce"));
    let scan = lines.iter().position(|line| line.contains("ScanAll"));
    let once = lines.iter().position(|line| line.contains("Once"));
    assert!(
        matches!((produce, scan, once), (Some(p), Some(s), Some(o)) if p < s && s < o),
        "Memgraph plan lines were reordered: {lines:?}"
    );
    session.shutdown().await;
    let elapsed = started.elapsed();
    eprintln!(
        "live shell Memgraph :explain order in {:.3}s",
        elapsed.as_secs_f64()
    );
    assert!(
        elapsed >= std::time::Duration::from_millis(2),
        "Memgraph explain test returned suspiciously fast: {elapsed:?}"
    );
}
