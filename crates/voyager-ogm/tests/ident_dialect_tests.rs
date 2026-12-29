//! Per-dialect identifier validation and quoting tests.

use proptest::prelude::*;
use voyager_lex::{DialectConfig, Lexer, TokenKind};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::SqlPgqEmitter;
use voyager_ogm::emitters::ddl::{
    emit_node_constraint_ddl, emit_node_drop_constraint_ddl, emit_node_drop_index_ddl,
    emit_node_drop_index_ddl_with_graph, emit_node_index_ddl, emit_node_index_ddl_with_graph,
};
use voyager_ogm::error::{Error, ErrorCode};
use voyager_ogm::ident::{self, IdentKind};
use voyager_ogm::schema::{FieldDescriptor, FieldType, FullTextIndexConfig, NodeSchema};
use voyager_ogm::visitor::AstVisitor;

fn token_texts(source: &str, dialect: DialectConfig) -> Vec<(TokenKind, String)> {
    Lexer::new(source, dialect)
        .non_trivia()
        .map(|token| (token.kind, token.text(source).to_string()))
        .collect()
}

fn assert_single_identifier(source: &str, dialect: DialectConfig, allow_literal: bool) {
    let tokens = token_texts(source, dialect);
    assert_eq!(
        tokens.len(),
        1,
        "expected one token for {source:?}, got {tokens:?}"
    );
    let (kind, text) = &tokens[0];
    assert_eq!(text, source);
    assert!(
        matches!(kind, TokenKind::Ident | TokenKind::QuotedIdent)
            || (allow_literal && matches!(kind, TokenKind::StringLit)),
        "unexpected token kind {kind:?} for {source:?}"
    );
}

#[test]
fn cypher_quoting_balances_plain_and_quoted_names() {
    assert_eq!(ident::cypher::quote_ident("Person").unwrap(), "Person");
    assert_eq!(
        ident::cypher::quote_ident("Order Item").unwrap(),
        "`Order Item`"
    );
    assert_eq!(ident::cypher::quote_ident("we`ird").unwrap(), "`we``ird`");
    assert_eq!(
        ident::cypher::quote_ident_always("Person").unwrap(),
        "`Person`"
    );
    for rejected in ["", "a\0b", "a\nb", "a\rb", r"bad\u0060", r"bad\U00000060"] {
        let err = ident::cypher::quote_ident(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
    for accepted in ["", "a\nb", "a\rb"] {
        assert_eq!(
            ident::cypher::quote_ident_always(accepted).unwrap(),
            format!("`{}`", accepted)
        );
    }
    assert_eq!(ident::cypher::quote_ident_always("").unwrap(), "``");
    assert_eq!(ident::cypher::quote_ident_always("a\nb").unwrap(), "`a\nb`");
    for rejected in ["a\0b", r"bad\u0060", r"bad\U00000060"] {
        let err = ident::cypher::quote_ident_always(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
}

#[test]
fn falkordb_quoting_uses_ascii_plain_names_and_no_escape_backticks() {
    assert_eq!(ident::falkordb::quote_ident("Person").unwrap(), "Person");
    assert_eq!(ident::falkordb::quote_ident("Üser").unwrap(), "`Üser`");
    assert_eq!(
        ident::falkordb::quote_ident("with space").unwrap(),
        "`with space`"
    );
    for rejected in ["", "a\0b", "a`b"] {
        let err = ident::falkordb::quote_ident(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
    assert!(ident::falkordb::validate_graph_name("zz_graph-a.b").is_ok());
    assert!(ident::falkordb::validate_graph_name("a").is_ok());
    assert!(ident::falkordb::validate_graph_name(&"a".repeat(128)).is_ok());
    for rejected in [
        "",
        "bad graph",
        "bad;graph",
        "bad'graph",
        "graph\0name",
        "graph\nname",
        &"a".repeat(129),
    ] {
        assert!(
            ident::falkordb::validate_graph_name(rejected).is_err(),
            "{rejected:?}"
        );
    }
    assert_eq!(ident::falkordb::quote_string_literal("").unwrap(), "\"\"");
    assert!(ident::falkordb::quote_string_literal("a\0b").is_err());
}

#[test]
fn sql_pgq_quoting_always_double_quotes_and_preserves_valid_quoted_segments() {
    assert_eq!(
        ident::sql_pgq::quote_ident("My Table").unwrap(),
        "\"My Table\""
    );
    assert_eq!(ident::sql_pgq::quote_ident("a\"b").unwrap(), "\"a\"\"b\"");
    for rejected in ["", "a\0b"] {
        let err = ident::sql_pgq::quote_ident(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
    let qualified = ident::sql_pgq::quote_qualified_ident_preserving_valid_quoted;
    assert_eq!(
        qualified("public.MyTable").unwrap(),
        "\"public\".\"MyTable\""
    );
    assert_eq!(qualified("\"MixedCase\"").unwrap(), "\"MixedCase\"");
    assert_eq!(qualified("\"a\"\"b\"").unwrap(), "\"a\"\"b\"");
    assert_eq!(qualified("a.\"b\"\"c\"").unwrap(), "\"a\".\"b\"\"c\"");
    assert_eq!(qualified("a.b.c").unwrap(), "\"a\".\"b\".\"c\"");
    assert_eq!(
        qualified("\"malformed\"x").unwrap(),
        "\"\"\"malformed\"\"x\""
    );
    assert_eq!(qualified("a.\"b.c\"").unwrap(), "\"a\".\"\"\"b\".\"c\"\"\"");
    assert_eq!(qualified("\"a.b\"").unwrap(), "\"\"\"a\".\"b\"\"\"");
    for rejected in ["", "a..b", ".a", "a.", "a\0b"] {
        let err = qualified(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
    assert!(ident::sql_pgq::validate_graph_name("Graph_123").is_ok());
    assert!(ident::sql_pgq::validate_graph_name("a").is_ok());
    for rejected in ["", "1abc", "a-b", "a.b", "a b", "graph\n", &"a".repeat(64)] {
        assert!(
            ident::sql_pgq::validate_graph_name(rejected).is_err(),
            "{rejected:?}"
        );
    }
    assert!(ident::sql_pgq::validate_pg_regconfig("English").is_ok());
    assert!(ident::sql_pgq::validate_pg_regconfig("pg_catalog.english").is_ok());
    for rejected in ["", "bad analyzer", "schema.a.b", "a\n"] {
        assert!(
            ident::sql_pgq::validate_pg_regconfig(rejected).is_err(),
            "{rejected:?}"
        );
    }
    assert_eq!(
        ident::sql_pgq::dollar_quote("SELECT 1", "voyager"),
        "$voyager$SELECT 1$voyager$"
    );
    let collision = ident::sql_pgq::dollar_quote("x $voyager$ y", "voyager");
    assert!(collision.starts_with("$voyager_1$"));
    assert!(collision.ends_with("$voyager_1$"));
}

#[test]
fn sql_pgq_and_duckdb_object_quoting_handles_lowercase_mixed_case_reserved_and_non_plain() {
    // 1. Lowercase plain non-reserved names stay unquoted (byte-identical).
    for name in ["uq_user_email", "idx_user_age", "_seq_1", "user_pkey"] {
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Constraint, name).unwrap(),
            name
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, name).unwrap(),
            name
        );
    }

    // 2. Mixed-case names are double-quoted to preserve case.
    for name in [
        "uq_user_firstName",
        "idx_User_email",
        "User",
        "seq_Places_id",
    ] {
        let expected = format!("\"{name}\"");
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Constraint, name).unwrap(),
            expected
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Sequence, name).unwrap(),
            expected
        );
    }

    // 3. All keywords (reserved and unreserved) are double-quoted per engine.
    for kw in [
        "select",
        "order",
        "constraint",
        "concurrently",
        "table",
        "user",
        "update",
        "delete",
        "copy",
        "merge",
        "set",
        "alter",
        "truncate",
        "execute",
        "call",
        "match",
    ] {
        let expected = format!("\"{kw}\"");
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, kw).unwrap(),
            expected
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, kw).unwrap(),
            expected
        );
    }
    // Engine-specific keywords:
    // - "return" and "graph" are PostgreSQL keywords but not DuckDB keywords.
    for pg_only in ["return", "graph"] {
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, pg_only).unwrap(),
            format!("\"{pg_only}\"")
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, pg_only).unwrap(),
            pg_only
        );
    }
    // - "pivot" and "qualify" are DuckDB keywords but not PostgreSQL keywords.
    for duck_only in ["pivot", "qualify"] {
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, duck_only).unwrap(),
            format!("\"{duck_only}\"")
        );
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, duck_only).unwrap(),
            duck_only
        );
    }

    // 4. Non-plain names are double-quoted with embedded quotes doubled.
    for (raw, expected) in [
        ("uq-user email", "\"uq-user email\""),
        ("1abc", "\"1abc\""),
        ("a\"b", "\"a\"\"b\""),
        ("Setúbal", "\"Setúbal\""),
    ] {
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, raw).unwrap(),
            expected
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, raw).unwrap(),
            expected
        );
    }

    // 5. Empty, NUL, and line breaks are rejected with InvalidInput.
    for invalid in ["", "a\0b", "a\nb", "a\rb"] {
        assert_eq!(
            ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, invalid)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidInput
        );
        assert_eq!(
            ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, invalid)
                .unwrap_err()
                .code(),
            ErrorCode::InvalidInput
        );
    }

    // 6. End-to-end DDL emitter check: lowercase plain stays unquoted, camelCase & reserved quoted.
    let node = NodeSchema::new("User", vec!["User".to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
        .with_field(FieldDescriptor::new("email", FieldType::String).unique())
        .with_field(FieldDescriptor::new("firstName", FieldType::String).unique())
        .with_field(FieldDescriptor::new("age", FieldType::Int64).indexed())
        .with_field(FieldDescriptor::new("nickName", FieldType::String).indexed())
        .with_fulltext_index(FullTextIndexConfig::new(
            "select",
            vec!["firstName".to_string()],
        ));

    let pg_constraints = emit_node_constraint_ddl(&node, "postgres", false).unwrap();
    assert_eq!(pg_constraints.len(), 2);
    let pg_email_uq = pg_constraints
        .iter()
        .find(|s| s.contains("uq_user_email"))
        .unwrap();
    assert!(pg_email_uq.contains("WHERE conname = 'uq_user_email'"));
    assert!(pg_email_uq.contains("ADD CONSTRAINT uq_user_email UNIQUE (\"email\")"));
    let pg_first_uq = pg_constraints
        .iter()
        .find(|s| s.contains("uq_user_firstName"))
        .unwrap();
    assert!(pg_first_uq.contains("WHERE conname = 'uq_user_firstName'"));
    assert!(pg_first_uq.contains("ADD CONSTRAINT \"uq_user_firstName\" UNIQUE (\"firstName\")"));

    let pg_drop_constraints = emit_node_drop_constraint_ddl(&node, "postgres", false).unwrap();
    assert!(
        pg_drop_constraints
            .contains(&"ALTER TABLE \"user\" DROP CONSTRAINT IF EXISTS uq_user_email;".to_string())
    );
    assert!(pg_drop_constraints.contains(
        &"ALTER TABLE \"user\" DROP CONSTRAINT IF EXISTS \"uq_user_firstName\";".to_string()
    ));

    let pg_indexes = emit_node_index_ddl(&node, "postgres").unwrap();
    assert!(
        pg_indexes.contains(
            &"CREATE INDEX IF NOT EXISTS idx_user_age ON \"user\" (\"age\");".to_string()
        )
    );
    assert!(pg_indexes.contains(
        &"CREATE INDEX IF NOT EXISTS \"idx_user_nickName\" ON \"user\" (\"nickName\");".to_string()
    ));
    assert!(
        pg_indexes
            .iter()
            .any(|s| s.starts_with("CREATE INDEX IF NOT EXISTS \"select\" ON \"user\" USING gin"))
    );

    let pg_drop_indexes = emit_node_drop_index_ddl(&node, "postgres").unwrap();
    assert!(pg_drop_indexes.contains(&"DROP INDEX IF EXISTS idx_user_age;".to_string()));
    assert!(pg_drop_indexes.contains(&"DROP INDEX IF EXISTS \"idx_user_nickName\";".to_string()));
    assert!(pg_drop_indexes.contains(&"DROP INDEX IF EXISTS \"select\";".to_string()));

    let duck_constraints = emit_node_constraint_ddl(&node, "duckdb", false).unwrap();
    assert!(duck_constraints.contains(
        &"CREATE UNIQUE INDEX IF NOT EXISTS uq_user_email ON \"user\" (\"email\");".to_string()
    ));
    assert!(
        duck_constraints.contains(
            &"CREATE UNIQUE INDEX IF NOT EXISTS \"uq_user_firstName\" ON \"user\" (\"firstName\");"
                .to_string()
        )
    );

    let duck_drop_constraints = emit_node_drop_constraint_ddl(&node, "duckdb", false).unwrap();
    assert!(duck_drop_constraints.contains(&"DROP INDEX IF EXISTS uq_user_email;".to_string()));
    assert!(
        duck_drop_constraints.contains(&"DROP INDEX IF EXISTS \"uq_user_firstName\";".to_string())
    );

    let duck_indexes = emit_node_index_ddl(&node, "duckdb").unwrap();
    assert!(
        duck_indexes.contains(
            &"CREATE INDEX IF NOT EXISTS idx_user_age ON \"user\" (\"age\");".to_string()
        )
    );
    assert!(duck_indexes.contains(
        &"CREATE INDEX IF NOT EXISTS \"idx_user_nickName\" ON \"user\" (\"nickName\");".to_string()
    ));

    let age_ft_node = NodeSchema::new("User", vec!["User".to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::String).primary_key())
        .with_fulltext_index(FullTextIndexConfig::new(
            "idx_User_firstName_fts",
            vec!["firstName".to_string()],
        ));
    let age_indexes =
        emit_node_index_ddl_with_graph(&age_ft_node, "age", Some("age_graph")).unwrap();
    assert!(age_indexes[0].starts_with(
        "CREATE INDEX IF NOT EXISTS \"idx_User_firstName_fts\" ON \"age_graph\".\"User\""
    ));
    let age_drop_indexes =
        emit_node_drop_index_ddl_with_graph(&age_ft_node, "age", Some("age_graph")).unwrap();
    assert_eq!(
        age_drop_indexes,
        vec!["DROP INDEX IF EXISTS \"age_graph\".\"idx_User_firstName_fts\";"]
    );
}

#[test]
fn duckdb_and_age_and_iso_gql_helpers_follow_their_rules() {
    assert_eq!(ident::duckdb::quote_ident("col").unwrap(), "\"col\"");
    assert_eq!(
        ident::duckdb::quote_ident("we\"ird").unwrap(),
        "\"we\"\"ird\""
    );
    assert!(ident::duckdb::quote_ident("").is_err());
    assert!(ident::duckdb::quote_ident("a\0b").is_err());
    assert!(ident::duckdb::validate_graph_name("zz_graph").is_ok());
    for rejected in ["", "1g", "g-1", "g.dot", "g\n", "g'quote", &"a".repeat(64)] {
        let err = ident::duckdb::validate_graph_name(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
        assert!(err.to_string().contains("DuckPGQ"), "{err}");
        if rejected.contains('\'') {
            assert!(err.to_string().contains("quote"), "{err}");
        }
    }

    assert!(ident::age::validate_graph_name("age_graph").is_ok());
    assert!(ident::age::validate_graph_name("zz_rev728-a.b").is_ok());
    assert!(ident::age::validate_graph_name("zz_rev728_Mixed").is_ok());
    assert!(ident::age::validate_graph_name("zz_x.a").is_ok());
    assert!(ident::age::validate_graph_name("zz_x..a").is_ok());
    assert!(ident::age::validate_graph_name("zz_x-.a").is_ok());
    assert!(ident::age::validate_graph_name("zz_x_").is_ok());
    assert!(ident::age::validate_graph_name("zz_x0").is_ok());
    assert!(ident::age::validate_graph_name("g-1").is_ok());
    assert!(ident::age::validate_graph_name(&"a".repeat(63)).is_ok());
    for rejected in [
        "",
        "a",
        "ab",
        "1g",
        "g-1-",
        "g.dot-",
        "zz_x.",
        "g.dot.",
        "g-1.",
        "g\n",
        &"a".repeat(64),
    ] {
        let err = ident::age::validate_graph_name(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
        assert!(err.to_string().contains("3-63"), "{err}");
    }
    assert_eq!(
        ident::age::quote_graph_name_literal("age_graph").unwrap(),
        "'age_graph'"
    );
    assert_eq!(
        ident::age::quote_graph_name_literal("zz_rev728-a.b").unwrap(),
        "'zz_rev728-a.b'"
    );
    assert_eq!(
        ident::age::quote_graph_name_schema("age_graph").unwrap(),
        "\"age_graph\""
    );
    assert_eq!(
        ident::age::quote_graph_name_schema("zz_rev728-a.b").unwrap(),
        "\"zz_rev728-a.b\""
    );
    assert_eq!(
        ident::age::quote_ident("Label Name").unwrap(),
        "\"Label Name\""
    );
    assert!(ident::age::validate_analyzer("English").is_ok());

    assert_eq!(ident::iso_gql::quote_ident("Person").unwrap(), "Person");
    assert_eq!(
        ident::iso_gql::quote_ident("Person Name").unwrap(),
        "\"Person Name\""
    );
    assert_eq!(
        ident::iso_gql::quote_ident_always("Person").unwrap(),
        "\"Person\""
    );
    assert_eq!(ident::iso_gql::quote_ident("a|b").unwrap(), "\"a|b\"");
    assert_eq!(ident::iso_gql::quote_ident("a\\b").unwrap(), "\"a\\b\"");
    assert!(ident::iso_gql::quote_ident("a\"b").is_err());
    assert!(ident::iso_gql::quote_ident("a\\").is_err());
    assert!(ident::iso_gql::quote_ident_always("a\"b").is_err());
    for rejected in ["", "a\0b", "a\nb", "a\rb"] {
        assert!(
            ident::iso_gql::quote_ident(rejected).is_err(),
            "{rejected:?}"
        );
    }
    assert!(ident::iso_gql::validate_graph_type_name("Person").is_ok());
    assert!(ident::iso_gql::validate_graph_type_name("").is_err());
}

#[test]
fn common_savepoint_rule_matches_main_acceptance() {
    assert!(ident::validate_savepoint_name("sp_1").is_ok());
    assert!(ident::validate_savepoint_name("_").is_ok());
    assert!(ident::validate_savepoint_name(&"a".repeat(63)).is_ok());
    assert!(ident::validate_savepoint_name(&"a".repeat(1024)).is_ok());
    for rejected in ["", "1sp", "sp-1", "sp 1", "sp\n", "spé"] {
        let err = ident::validate_savepoint_name(rejected).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{rejected:?}");
    }
    assert!(!ident::is_plain_identifier("1abc"));
    assert!(ident::is_plain_identifier("Ünïcode"));
    assert!(ident::is_ascii_plain_identifier("Ascii_1"));
    assert!(!ident::is_ascii_plain_identifier("Ünïcode"));
    assert!(ident::is_dotted_identifier("date.truncate"));
}

#[test]
fn special_identifier_characters_relex_as_one_identifier_or_fail_before_emission() {
    let payloads = [
        "a'b",
        "a\"b",
        "a`b",
        "a;DROP TABLE t",
        "a--comment",
        "a//comment",
        "a/*comment*/",
        "a(b)",
        "a{b}",
        "a:b",
        "a.b",
        "a$b",
        "a$$b",
        "a\0b",
        "a\nb",
        "a\rb",
        "a\u{1c}b",
        "a\\u0060b",
        "a\\U00000060b",
    ];
    for payload in payloads {
        match ident::sql_pgq::quote_ident(payload) {
            Ok(quoted) => assert_single_identifier(&quoted, DialectConfig::SQL_POSTGRES, false),
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::duckdb::quote_ident(payload) {
            Ok(quoted) => assert_single_identifier(&quoted, DialectConfig::SQL_DUCKDB, false),
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::cypher::quote_ident(payload) {
            Ok(quoted) => assert_single_identifier(&quoted, DialectConfig::CYPHER_NEO4J, false),
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::falkordb::quote_ident(payload) {
            Ok(quoted) => assert_single_identifier(&quoted, DialectConfig::CYPHER_FALKORDB, false),
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::iso_gql::quote_ident(payload) {
            Ok(quoted) => {
                assert_eq!(
                    quoted,
                    if voyager_ogm::ident::is_plain_identifier(payload) {
                        payload.to_string()
                    } else {
                        format!("\"{}\"", payload.replace('"', "\"\""))
                    }
                );
                assert_single_identifier(&quoted, DialectConfig::ISO_GQL, true);
            }
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::iso_gql::quote_ident_always(payload) {
            Ok(quoted) => {
                assert_eq!(quoted, format!("\"{}\"", payload.replace('"', "\"\"")));
                assert_single_identifier(&quoted, DialectConfig::ISO_GQL, true);
            }
            Err(err) => assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    for payload in [
        "a'b", "a\"b", "a`b", "a;b", "a--b", "a//b", "a/*b*/", "a(b)", "a{b}", "a:b", "a\0b",
        "a\nb", "a\rb", "a\u{1c}b",
    ] {
        let err = ident::sql_pgq::validate_graph_name(payload).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        let err = ident::duckdb::validate_graph_name(payload).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput);
    }
    assert!(ident::age::validate_graph_name("a--b").is_ok());
    for payload in [
        "a'b", "a\"b", "a`b", "a;b", "a//b", "a/*b*/", "a(b)", "a{b}", "a:b", "a\0b", "a\nb",
        "a\rb", "a\u{1c}b",
    ] {
        let err = ident::age::validate_graph_name(payload).unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidInput);
    }
    for payload in [
        "a'b", "a\"b", "a`b", "a;b", "a//b", "a/*b*/", "a(b)", "a{b}", "a:b", "a$b", "a\0b",
        "a\nb", "a\rb", "a b",
    ] {
        assert!(
            ident::falkordb::validate_graph_name(payload).is_err(),
            "{payload:?}"
        );
    }
    assert!(ident::falkordb::validate_graph_name("a-b.c").is_ok());
    assert!(ident::sql_pgq::validate_graph_name("ok_graph").is_ok());
    assert!(!ident::sql_pgq::validate_graph_name("ok_graph\n").is_ok());
}

#[test]
fn emitters_reject_special_graph_names_before_writing_a_statement() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("n"), vec!["Person"])
        .field("n", "name", None::<String>);
    let (arena, root) = builder.build();

    for name in ["bad'graph", "bad;graph", "bad\ngraph", "graph\0name"] {
        let err = SqlPgqEmitter::new(name)
            .visit_query(&arena, root)
            .expect_err("SQL/PGQ rejects invalid graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        assert!(err.to_string().contains("Invalid graph name"), "{err}");

        let err = voyager_ogm::AgeEmitter::new(name)
            .visit_query(&arena, root)
            .expect_err("AGE rejects invalid graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        assert!(err.to_string().contains("Invalid graph name"), "{err}");
        assert!(err.to_string().contains("Apache AGE"), "{err}");
    }
    for name in ["g", "g2", "graph-", "zz_x."] {
        let err = voyager_ogm::AgeEmitter::new(name)
            .visit_query(&arena, root)
            .expect_err("AGE rejects short or trailing-dot/hyphen graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{name}: {err}");
    }
    for name in ["zz_graph-a.b", "zz_graph_Mixed", "zz_x.a"] {
        let compiled = voyager_ogm::AgeEmitter::new(name)
            .visit_query(&arena, root)
            .expect("AGE accepts dots, hyphens and mixed case");
        assert!(
            compiled
                .statement
                .starts_with(&format!("SELECT * FROM cypher('{name}',")),
            "{}",
            compiled.statement
        );
    }

    let node = voyager_ogm::schema::NodeSchema::new("Person", vec!["Person".to_string()])
        .with_field(
            voyager_ogm::schema::FieldDescriptor::new("id", voyager_ogm::schema::FieldType::Int64)
                .primary_key(),
        );
    for name in [
        "bad'graph",
        "bad;graph",
        "bad\ngraph",
        "graph\0name",
        "bad-name",
    ] {
        let err =
            voyager_ogm::emit_pgq_property_graph_ddl_with_dialect(name, &[&node], &[], "duckdb")
                .expect_err("DuckPGQ rejects invalid graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        assert!(err.to_string().contains("DuckPGQ"), "{err}");
    }
    for name in [
        "bad:graph",
        "bad;graph",
        "bad'graph",
        "graph\0name",
        "bad/graph",
        "Ünïcode",
    ] {
        let err =
            voyager_ogm::emit_node_constraint_ddl_with_graph(&node, "falkordb", false, Some(name))
                .expect_err("FalkorDB text constraints reject invalid graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput);
        assert!(err.to_string().contains("Invalid graph name"), "{err}");
    }
    for name in ["g", "g2", "graph-", "zz_x."] {
        let err = voyager_ogm::emit_node_index_ddl_with_graph(&node, "age", Some(name))
            .expect_err("AGE DDL rejects short or trailing-dot/hyphen graph names");
        assert_eq!(err.code(), ErrorCode::InvalidInput, "{name}: {err}");
    }
    let weird_node =
        voyager_ogm::schema::NodeSchema::new("Pérson;DROP", vec!["Pérson;DROP".into()]).with_field(
            voyager_ogm::schema::FieldDescriptor::new(
                "weird\"prop",
                voyager_ogm::schema::FieldType::String,
            )
            .primary_key(),
        );
    let err = voyager_ogm::emit_node_constraint_ddl_with_graph(
        &weird_node,
        "falkordb",
        false,
        Some("zz_graph"),
    )
    .expect_err("FalkorDB GRAPH.CONSTRAINT rejects non-plain ASCII label and property tokens");
    assert_eq!(err.code(), ErrorCode::InvalidInput);
}

#[cfg(feature = "serde")]
mod fixture_parity {
    use serde_json::Value;
    use sha2::{Digest, Sha256};
    use std::collections::{BTreeMap, HashMap};
    use std::fs;
    use std::path::{Path, PathBuf};
    use voyager_ogm::spec::{SpecCompileOptions, compile};

    const DIALECTS: [&str; 7] = [
        "cypher",
        "cypher_25",
        "falkordb",
        "age",
        "iso_gql",
        "sql_pgq",
        "duck_pgq",
    ];

    fn repo_root() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn collect_json_files(dir: &Path, files: &mut Vec<PathBuf>) {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", dir.display()))
            .map(|entry| entry.expect("directory entry").path())
            .collect();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                collect_json_files(&path, files);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "json")
            {
                files.push(path);
            }
        }
    }

    fn compile_case(spec: &Value, dialect: &str) -> Value {
        let options = SpecCompileOptions::new().with_use_cache(false);
        match compile(spec, dialect, &options) {
            Ok(result) => {
                let parameters: BTreeMap<String, Value> = result
                    .compiled
                    .parameters
                    .iter()
                    .map(|(key, value)| {
                        (
                            key.clone(),
                            serde_json::to_value(value).expect("compiled parameter serializes"),
                        )
                    })
                    .collect();
                serde_json::json!({
                    "ok": true,
                    "statement": result.compiled.statement,
                    "parameters": parameters,
                })
            }
            Err(error) => serde_json::json!({
                "ok": false,
                "error": format!("{}|{}|{:?}", error.code().as_str(), error.message(), error.path()),
            }),
        }
    }

    fn record(
        groups: &mut HashMap<(String, &'static str), (usize, Sha256)>,
        group: &str,
        dialect: &'static str,
        relative: &str,
        value: &Value,
    ) {
        let entry = groups
            .entry((group.to_string(), dialect))
            .or_insert_with(|| (0, Sha256::new()));
        entry.0 += 1;
        let key = format!("{relative}::{dialect}");
        entry.1.update(key.as_bytes());
        entry.1.update(b"\t");
        entry.1.update(
            serde_json::to_string(value)
                .expect("compile result serializes")
                .as_bytes(),
        );
        entry.1.update(b"\n");
    }

    fn hex_digest(hasher: Sha256) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    #[test]
    fn all_existing_spec_fixtures_compile_byte_identically() {
        let root = repo_root();
        let snapshot_path = root.join("crates/voyager-ogm/tests/data/ident_main_output.json");
        let expected: BTreeMap<String, Value> =
            serde_json::from_str(&fs::read_to_string(&snapshot_path).unwrap_or_else(|error| {
                panic!("cannot read {}: {error}", snapshot_path.display())
            }))
            .expect("snapshot JSON");

        let mut groups: HashMap<(String, &'static str), (usize, Sha256)> = HashMap::new();
        for sub in ["valid", "invalid"] {
            let group = format!("spec/vectors/{sub}");
            let dir = root.join("spec/vectors").join(sub);
            let mut files = Vec::new();
            collect_json_files(&dir, &mut files);
            for path in files {
                let document: Value =
                    serde_json::from_str(&fs::read_to_string(&path).expect("read vector"))
                        .expect("vector JSON");
                let Some(spec) = document.get("spec") else {
                    continue;
                };
                let relative = path
                    .strip_prefix(&root)
                    .expect("path under repo root")
                    .to_string_lossy()
                    .replace('\\', "/");
                for dialect in DIALECTS {
                    let value = compile_case(spec, dialect);
                    record(&mut groups, &group, dialect, &relative, &value);
                }
            }
        }

        let corpus = root.join("spec/corpus");
        let mut corpus_files = Vec::new();
        collect_json_files(&corpus, &mut corpus_files);
        for path in corpus_files {
            if path
                .file_name()
                .is_some_and(|name| name == "query.spec.json")
            {
                let spec: Value =
                    serde_json::from_str(&fs::read_to_string(&path).expect("read query spec"))
                        .expect("query spec JSON");
                let relative = path
                    .strip_prefix(&root)
                    .expect("path under repo root")
                    .to_string_lossy()
                    .replace('\\', "/");
                for dialect in DIALECTS {
                    let value = compile_case(&spec, dialect);
                    record(&mut groups, "spec/corpus", dialect, &relative, &value);
                }
            }
        }

        let mut actual = BTreeMap::new();
        for ((group, dialect), (cases, hasher)) in groups {
            actual.insert(
                format!("{group}::{dialect}"),
                serde_json::json!({"cases": cases, "sha256": hex_digest(hasher)}),
            );
        }
        assert_eq!(
            actual, expected,
            "compiled output differs from recorded main output; regenerate ident_main_output.json"
        );
    }
}

#[test]
fn rust_validation_error_is_invalid_input() {
    let err = ident::falkordb::validate_graph_name("").unwrap_err();
    assert!(matches!(err, Error::InvalidInput(_)));
    assert_eq!(err.code(), ErrorCode::InvalidInput);
}

#[cfg(feature = "serde")]
#[test]
fn spec_compile_preserves_invalid_input_error_code_for_graph_names() {
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["field", "p", "name", null]]
    });
    for (dialect, bad_name) in [
        ("age", "g2"),
        ("age", "zz_x."),
        ("age", "graph-"),
        ("sql_pgq", "bad-name"),
        ("duck_pgq", "bad.name"),
    ] {
        let opts = voyager_ogm::spec::SpecCompileOptions::new()
            .with_graph_name(Some(bad_name.to_string()))
            .with_use_cache(false);
        let err = voyager_ogm::spec::compile(&spec, dialect, &opts)
            .expect_err("spec compile should reject invalid graph name");
        assert_eq!(
            err.code(),
            ErrorCode::InvalidInput,
            "dialect={dialect} bad_name={bad_name}: {err}"
        );
    }
    let ok_opts = voyager_ogm::spec::SpecCompileOptions::new()
        .with_graph_name(Some("zz_x.a".to_string()))
        .with_use_cache(false);
    let ok = voyager_ogm::spec::compile(&spec, "age", &ok_opts).expect("AGE accepts zz_x.a");
    assert!(
        ok.compiled
            .statement
            .starts_with("SELECT * FROM cypher('zz_x.a',")
    );
}

fn arbitrary_text() -> impl Strategy<Value = String> {
    proptest::collection::vec(proptest::char::any(), 0..10)
        .prop_map(|chars| chars.into_iter().collect())
}

proptest! {
    #[test]
    fn sql_pgq_quote_ident_round_trips(ident in arbitrary_text()) {
        match ident::sql_pgq::quote_ident(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                prop_assert!(!ident.contains('\0'));
                assert_single_identifier(&quoted, DialectConfig::SQL_POSTGRES, false);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    #[test]
    fn duckdb_quote_ident_round_trips(ident in arbitrary_text()) {
        match ident::duckdb::quote_ident(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                prop_assert!(!ident.contains('\0'));
                assert_single_identifier(&quoted, DialectConfig::SQL_DUCKDB, false);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    #[test]
    fn cypher_quote_ident_round_trips(ident in arbitrary_text()) {
        match ident::cypher::quote_ident(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                assert_single_identifier(&quoted, DialectConfig::CYPHER_NEO4J, false);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::cypher::quote_ident_always(&ident) {
            Ok(quoted) => {
                assert_single_identifier(&quoted, DialectConfig::CYPHER_NEO4J, false);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    #[test]
    fn falkordb_quote_ident_round_trips(ident in arbitrary_text()) {
        match ident::falkordb::quote_ident(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                prop_assert!(!ident.contains('`'));
                assert_single_identifier(&quoted, DialectConfig::CYPHER_FALKORDB, false);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    #[test]
    fn iso_gql_quote_ident_round_trips(ident in arbitrary_text()) {
        match ident::iso_gql::quote_ident(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                prop_assert_eq!(
                    &quoted,
                    &if voyager_ogm::ident::is_plain_identifier(&ident) {
                        ident.clone()
                    } else {
                        format!("\"{}\"", ident.replace('"', "\"\""))
                    }
                );
                assert_single_identifier(&quoted, DialectConfig::ISO_GQL, true);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
        match ident::iso_gql::quote_ident_always(&ident) {
            Ok(quoted) => {
                prop_assert!(!ident.is_empty());
                prop_assert_eq!(
                    &quoted,
                    &format!("\"{}\"", ident.replace('"', "\"\""))
                );
                assert_single_identifier(&quoted, DialectConfig::ISO_GQL, true);
            }
            Err(err) => prop_assert_eq!(err.code(), ErrorCode::InvalidInput),
        }
    }

    #[test]
    fn qualified_sql_quote_round_trips_segments(
        segments in proptest::collection::vec("[^.\u{0}]{1,6}", 1..4)
    ) {
        let joined = segments.join(".");
        let quoted = ident::sql_pgq::quote_qualified_ident_preserving_valid_quoted(&joined)
            .expect("non-empty segments without NUL are accepted");
        let tokens = token_texts(&quoted, DialectConfig::SQL_POSTGRES);
        prop_assert_eq!(tokens.len(), segments.len() * 2 - 1);
        for pair in tokens.chunks(2) {
            prop_assert!(matches!(pair[0].0, TokenKind::QuotedIdent));
            if pair.len() == 2 {
                prop_assert!(matches!(pair[1].0, TokenKind::Dot));
            }
        }
    }
}
