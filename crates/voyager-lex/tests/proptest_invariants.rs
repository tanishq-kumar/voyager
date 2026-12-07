use proptest::prelude::*;
use voyager_lex::{DialectConfig, Lexer, Token, TokenKind, split_statements};

const ALL_PRESETS: &[DialectConfig] = &[
    DialectConfig::SQL_POSTGRES,
    DialectConfig::SQL_POSTGRES_SCS_OFF,
    DialectConfig::SQL_POSTGRES_PGQ,
    DialectConfig::sql_postgres_age(true),
    DialectConfig::sql_postgres_age(false),
    DialectConfig::SQL_DUCKDB,
    DialectConfig::CYPHER_NEO4J,
    DialectConfig::CYPHER_25,
    DialectConfig::CYPHER_MEMGRAPH,
    DialectConfig::CYPHER_FALKORDB,
    DialectConfig::CYPHER_AGE_BODY,
    DialectConfig::ISO_GQL,
];

fn query_like_string() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just("SELECT ".to_string()),
            Just("RETURN ".to_string()),
            Just("MATCH ".to_string()),
            Just("'a''b'".to_string()),
            Just("'a\\'b'".to_string()),
            Just("\"x\"".to_string()),
            Just("`y``z`".to_string()),
            Just("$$a;b$$".to_string()),
            Just("$é$x$é$".to_string()),
            Just("E'a\\'b'".to_string()),
            Just("U&'a''b'".to_string()),
            Just("-- c\n".to_string()),
            Just("// c\r".to_string()),
            Just("/* a /* b */ c */".to_string()),
            Just(";\n".to_string()),
            Just("->".to_string()),
            Just("<-".to_string()),
            Just("..".to_string()),
            Just("::".to_string()),
            Just("$param ".to_string()),
            Just("$1 ".to_string()),
            Just("%s ".to_string()),
            Just("\x0b".to_string()),
            Just("\u{00a0}".to_string()),
            Just("café".to_string()),
            any::<String>(),
        ],
        0..12,
    )
    .prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn spans_partition_contiguously_and_round_trip(input in query_like_string()) {
        for &dialect in ALL_PRESETS {
            let tokens: Vec<Token> = Lexer::new(&input, dialect).collect();
            let mut cursor = 0usize;
            let mut concatenated = String::with_capacity(input.len());

            for tok in &tokens {
                let start = tok.span.start as usize;
                let end = tok.span.end as usize;
                prop_assert_eq!(start, cursor);
                prop_assert!(start < end, "empty token {:?} on {:?}", tok, input);
                prop_assert!(input.is_char_boundary(start));
                prop_assert!(input.is_char_boundary(end));
                concatenated.push_str(tok.text(&input));
                cursor = end;
            }

            prop_assert_eq!(cursor, input.len());
            prop_assert_eq!(&concatenated, &input);

            // Re-lexing the concatenation of token texts produces the exact same stream.
            let relexed: Vec<Token> = Lexer::new(&concatenated, dialect).collect();
            prop_assert_eq!(relexed, tokens);
        }
    }

    #[test]
    fn arbitrary_utf8_never_panics(input in any::<String>()) {
        for &dialect in ALL_PRESETS {
            let mut lexer = Lexer::new(&input, dialect);
            let mut count = 0usize;
            while let Some(tok) = lexer.next_token() {
                let _ = tok.text(&input);
                count += 1;
                prop_assert!(count <= input.len() + 1);
            }
            prop_assert_eq!(lexer.position(), input.len());

            // split_statements also terminates cleanly and keeps spans on
            // character boundaries without panicking.
            for stmt in split_statements(&input, dialect) {
                prop_assert!(input.is_char_boundary(stmt.span.start as usize));
                prop_assert!(input.is_char_boundary(stmt.span.end as usize));
                let _ = stmt.text(&input);
            }
        }
    }

    #[test]
    fn non_trivia_stream_unaffected_by_trivia_edits(
        input in query_like_string(),
        replacement_ws in prop_oneof![Just(" "), Just("\t"), Just("\n"), Just("  \r\n  ")],
    ) {
        for &dialect in ALL_PRESETS {
            let original: Vec<Token> = Lexer::new(&input, dialect).collect();
            let orig_non_trivia: Vec<(TokenKind, String)> = original
                .iter()
                .filter(|t| !t.is_trivia())
                .map(|t| (t.kind, t.text(&input).to_string()))
                .collect();

            // Replace every trivia token with a canonical whitespace/newline token,
            // preserving any line comment boundary by using a newline when needed.
            let mut edited = String::new();
            for tok in &original {
                if tok.is_trivia() {
                    if matches!(tok.kind, TokenKind::LineComment) {
                        edited.push_str(" /* edited */\n");
                    } else if matches!(tok.kind, TokenKind::BlockComment { nested: false }) {
                        edited.push_str(" /* x */ ");
                    } else if matches!(tok.kind, TokenKind::BlockComment { nested: true }) {
                        edited.push_str(" /* /* x */ */ ");
                    } else {
                        edited.push_str(replacement_ws);
                    }
                } else {
                    edited.push_str(tok.text(&input));
                }
            }

            let edited_non_trivia: Vec<(TokenKind, String)> = Lexer::new(&edited, dialect)
                .non_trivia()
                .map(|t| (t.kind, t.text(&edited).to_string()))
                .collect();

            prop_assert_eq!(edited_non_trivia, orig_non_trivia);
        }
    }

    #[test]
    fn semicolons_inside_literals_and_comments_do_not_split(
        payload in "[A-Za-z0-9_; ]{0,40}",
    ) {
        let sql = format!("SELECT '{}', $${}$$, /* ; {}; */ 1", payload.replace('\'', "''"), payload.replace('$', ""), payload.replace("/*", "").replace("*/", ""));
        let stmts: Vec<_> = split_statements(&sql, DialectConfig::SQL_POSTGRES)
            .filter(|s| s.has_code)
            .collect();
        prop_assert_eq!(stmts.len(), 1);
        prop_assert!(!stmts[0].has_error);
        prop_assert!(!stmts[0].terminated_by_semicolon);
    }
}
