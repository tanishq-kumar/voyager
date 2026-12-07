use serde::Deserialize;
use voyager_lex::{
    DialectConfig, LexErrorKind, Lexer, Token, TokenKind, byte_offset_to_line_col,
    is_pg_dollar_tag, keywords, split_statements,
};

#[derive(Debug, Deserialize)]
struct ConformanceFile {
    cases: Vec<ConformanceCase>,
}

#[derive(Debug, Deserialize)]
struct ConformanceCase {
    id: String,
    dialect: String,
    input: String,
    expect_error: bool,
    source: String,
    #[serde(default)]
    expected_tokens: Option<Vec<ExpectedToken>>,
    #[serde(default)]
    expected_statements: Option<Vec<ExpectedStatement>>,
}

#[derive(Debug, Deserialize)]
struct ExpectedToken {
    kind: String,
    text: String,
    #[serde(default)]
    nested: Option<bool>,
    #[serde(default)]
    tag_len: Option<u32>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ExpectedStatement {
    text: String,
    has_code: bool,
    has_error: bool,
    terminated_by_semicolon: bool,
}

fn resolve_dialect(name: &str) -> DialectConfig {
    match name {
        "sql_postgres" => DialectConfig::SQL_POSTGRES,
        "sql_postgres_scs_off" => DialectConfig::SQL_POSTGRES_SCS_OFF,
        "sql_postgres_pgq" => DialectConfig::SQL_POSTGRES_PGQ,
        "sql_postgres_age" => DialectConfig::sql_postgres_age(true),
        "sql_duckdb" => DialectConfig::SQL_DUCKDB,
        "cypher_neo4j" => DialectConfig::CYPHER_NEO4J,
        "cypher_25" => DialectConfig::CYPHER_25,
        "cypher_memgraph" => DialectConfig::CYPHER_MEMGRAPH,
        "cypher_falkordb" => DialectConfig::CYPHER_FALKORDB,
        "cypher_age_body" => DialectConfig::CYPHER_AGE_BODY,
        "iso_gql" => DialectConfig::ISO_GQL,
        other => panic!("unknown dialect '{other}' in conformance_cases.json"),
    }
}

fn expected_kind(exp: &ExpectedToken) -> TokenKind {
    match exp.kind.as_str() {
        "Whitespace" => TokenKind::Whitespace,
        "Newline" => TokenKind::Newline,
        "LineComment" => TokenKind::LineComment,
        "BlockComment" => TokenKind::BlockComment {
            nested: exp.nested.expect("BlockComment requires nested field"),
        },
        "Ident" => TokenKind::Ident,
        "QuotedIdent" => TokenKind::QuotedIdent,
        "IntLit" => TokenKind::IntLit,
        "FloatLit" => TokenKind::FloatLit,
        "StringLit" => TokenKind::StringLit,
        "EscapeStringLit" => TokenKind::EscapeStringLit,
        "UnicodeStringLit" => TokenKind::UnicodeStringLit,
        "BitStringLit" => TokenKind::BitStringLit,
        "HexStringLit" => TokenKind::HexStringLit,
        "NationalStringLit" => TokenKind::NationalStringLit,
        "DollarStringLit" => TokenKind::DollarStringLit {
            tag_len: exp.tag_len.expect("DollarStringLit requires tag_len field"),
        },
        "NamedParam" => TokenKind::NamedParam,
        "PositionalParam" => TokenKind::PositionalParam,
        "AgeParamPlaceholder" => TokenKind::AgeParamPlaceholder,
        "LParen" => TokenKind::LParen,
        "RParen" => TokenKind::RParen,
        "LBracket" => TokenKind::LBracket,
        "RBracket" => TokenKind::RBracket,
        "LBrace" => TokenKind::LBrace,
        "RBrace" => TokenKind::RBrace,
        "Comma" => TokenKind::Comma,
        "Semicolon" => TokenKind::Semicolon,
        "Dot" => TokenKind::Dot,
        "DotDot" => TokenKind::DotDot,
        "Colon" => TokenKind::Colon,
        "ColonColon" => TokenKind::ColonColon,
        "ColonEq" => TokenKind::ColonEq,
        "Plus" => TokenKind::Plus,
        "PlusEq" => TokenKind::PlusEq,
        "Minus" => TokenKind::Minus,
        "ArrowRight" => TokenKind::ArrowRight,
        "ArrowLeft" => TokenKind::ArrowLeft,
        "Star" => TokenKind::Star,
        "Slash" => TokenKind::Slash,
        "Percent" => TokenKind::Percent,
        "Caret" => TokenKind::Caret,
        "Pipe" => TokenKind::Pipe,
        "PipePipe" => TokenKind::PipePipe,
        "Amp" => TokenKind::Amp,
        "AmpAmp" => TokenKind::AmpAmp,
        "Bang" => TokenKind::Bang,
        "BangEq" => TokenKind::BangEq,
        "Eq" => TokenKind::Eq,
        "EqTilde" => TokenKind::EqTilde,
        "Lt" => TokenKind::Lt,
        "LtEq" => TokenKind::LtEq,
        "LtGt" => TokenKind::LtGt,
        "Gt" => TokenKind::Gt,
        "GtEq" => TokenKind::GtEq,
        "Tilde" => TokenKind::Tilde,
        "Question" => TokenKind::Question,
        "At" => TokenKind::At,
        "Dollar" => TokenKind::Dollar,
        "Symbol" => TokenKind::Symbol,
        "Error" => {
            let err = match exp.error.as_deref() {
                Some("UnterminatedString") => LexErrorKind::UnterminatedString,
                Some("UnterminatedQuotedIdent") => LexErrorKind::UnterminatedQuotedIdent,
                Some("UnterminatedDollarQuote") => LexErrorKind::UnterminatedDollarQuote,
                Some("UnterminatedBlockComment") => LexErrorKind::UnterminatedBlockComment,
                Some("InputTooLarge") => LexErrorKind::InputTooLarge,
                other => panic!("unknown LexErrorKind {other:?}"),
            };
            TokenKind::Error(err)
        }
        other => panic!("unknown TokenKind '{other}'"),
    }
}

#[test]
fn token_size_fits_16_bytes() {
    assert!(
        core::mem::size_of::<Token>() <= 16,
        "Token must stay <= 16 bytes, got {}",
        core::mem::size_of::<Token>()
    );
}

#[test]
fn offline_conformance_cases() {
    let raw = include_str!("conformance_cases.json");
    let file: ConformanceFile = serde_json::from_str(raw).expect("valid conformance JSON");
    assert!(!file.cases.is_empty());

    for case in &file.cases {
        assert!(
            !case.source.is_empty(),
            "case '{}' must record a provenance/source note",
            case.id
        );
        let dialect = resolve_dialect(&case.dialect);
        let tokens: Vec<Token> = Lexer::new(&case.input, dialect).collect();

        // Contiguous partition & lossless round-trip check
        let mut offset = 0usize;
        let mut rebuilt = String::new();
        for tok in &tokens {
            assert_eq!(
                tok.span.start as usize, offset,
                "non-contiguous span in case '{}'",
                case.id
            );
            rebuilt.push_str(tok.text(&case.input));
            offset = tok.span.end as usize;
        }
        assert_eq!(offset, case.input.len(), "case '{}' ended early", case.id);
        assert_eq!(rebuilt, case.input, "case '{}' round-trip failed", case.id);

        let has_err = tokens.iter().any(|t| t.is_error());
        assert_eq!(
            has_err, case.expect_error,
            "case '{}' error expectation mismatch: tokens={tokens:?}",
            case.id
        );

        // Verify .non_trivia() matches filtering out is_trivia()
        let non_trivia_iter: Vec<Token> = Lexer::new(&case.input, dialect).non_trivia().collect();
        let non_trivia_manual: Vec<Token> =
            tokens.iter().copied().filter(|t| !t.is_trivia()).collect();
        assert_eq!(
            non_trivia_iter, non_trivia_manual,
            "case '{}' non_trivia mismatch",
            case.id
        );

        if let Some(expected) = &case.expected_tokens {
            assert_eq!(
                tokens.len(),
                expected.len(),
                "case '{}' token count mismatch.\nActual: {:?}\nExpected: {:?}",
                case.id,
                tokens
                    .iter()
                    .map(|t| (t.kind, t.text(&case.input)))
                    .collect::<Vec<_>>(),
                expected
            );
            for (idx, (actual, exp)) in tokens.iter().zip(expected.iter()).enumerate() {
                assert_eq!(
                    actual.kind,
                    expected_kind(exp),
                    "case '{}' token #{idx} kind mismatch",
                    case.id
                );
                assert_eq!(
                    actual.text(&case.input),
                    exp.text,
                    "case '{}' token #{idx} text mismatch",
                    case.id
                );
            }
        }

        if let Some(expected_stmts) = &case.expected_statements {
            let actual_stmts: Vec<_> = split_statements(&case.input, dialect).collect();
            assert_eq!(
                actual_stmts.len(),
                expected_stmts.len(),
                "case '{}' statement count mismatch: {actual_stmts:?}",
                case.id
            );
            for (idx, (act, exp)) in actual_stmts.iter().zip(expected_stmts.iter()).enumerate() {
                assert_eq!(
                    act.text(&case.input),
                    exp.text,
                    "case '{}' stmt #{idx} text mismatch",
                    case.id
                );
                assert_eq!(
                    act.has_code, exp.has_code,
                    "case '{}' stmt #{idx} has_code mismatch",
                    case.id
                );
                assert_eq!(
                    act.has_error, exp.has_error,
                    "case '{}' stmt #{idx} has_error mismatch",
                    case.id
                );
                assert_eq!(
                    act.terminated_by_semicolon, exp.terminated_by_semicolon,
                    "case '{}' stmt #{idx} terminated_by_semicolon mismatch",
                    case.id
                );
            }
        }
    }
}

#[test]
fn long_dollar_quote_tag_round_trips() {
    // PostgreSQL accepts tags far beyond the old `u16` cap (live-proven on
    // PostgreSQL 19 and 18.6 with 70 000- and 200 000-byte tags).
    let tag_body = "a".repeat(70_000);
    let tag = format!("${tag_body}$");
    let sql = format!("SELECT {tag}ok{tag}");
    let tokens: Vec<Token> = Lexer::new(&sql, DialectConfig::SQL_POSTGRES).collect();
    assert_eq!(
        tokens.len(),
        3,
        "expected SELECT, whitespace, dollar string"
    );
    assert_eq!(tokens[0].kind, TokenKind::Ident);
    assert_eq!(tokens[1].kind, TokenKind::Whitespace);
    assert_eq!(
        tokens[2].kind,
        TokenKind::DollarStringLit {
            tag_len: tag.len() as u32
        }
    );
    assert_eq!(tokens[2].text(&sql), format!("{tag}ok{tag}"));
    assert!(!tokens.iter().any(|t| t.is_error()));
}

#[test]
fn split_empty_segment_contract() {
    let dialect = DialectConfig::SQL_POSTGRES;
    let semicolons = ";;SELECT 1;";
    let segments: Vec<_> = split_statements(semicolons, dialect)
        .map(|s| (s.text(semicolons), s.has_code, s.terminated_by_semicolon))
        .collect();
    assert_eq!(
        segments,
        vec![
            ("", false, true),
            ("", false, true),
            ("SELECT 1", true, true),
        ]
    );

    let leading_trivia = "/*c*/; SELECT 1";
    let segments: Vec<_> = split_statements(leading_trivia, dialect)
        .map(|s| {
            (
                s.text(leading_trivia),
                s.has_code,
                s.terminated_by_semicolon,
            )
        })
        .collect();
    assert_eq!(
        segments,
        vec![("/*c*/", false, true), (" SELECT 1", true, false)]
    );

    let trailing = "SELECT 1;";
    let segments: Vec<_> = split_statements(trailing, dialect)
        .map(|s| (s.text(trailing), s.has_code, s.terminated_by_semicolon))
        .collect();
    assert_eq!(segments, vec![("SELECT 1", true, true)]);
}

#[test]
fn line_col_and_helpers() {
    let s = "SELECT 1\r\nFROM t\rWHERE x = 'é'";
    assert_eq!(byte_offset_to_line_col(s, 0), (1, 1));
    assert_eq!(byte_offset_to_line_col(s, 7), (1, 8));
    assert_eq!(byte_offset_to_line_col(s, 10), (2, 1));
    assert_eq!(byte_offset_to_line_col(s, 17), (3, 1));
    // 'é' is 2 bytes at offset 28..30; mid-codepoint offset 29 snaps backward safely
    assert_eq!(byte_offset_to_line_col(s, 29), (3, 12));
    assert_eq!(byte_offset_to_line_col(s, 999), (3, 14));

    assert!(is_pg_dollar_tag("$$"));
    assert!(is_pg_dollar_tag("$tag_1$"));
    assert!(is_pg_dollar_tag("$é$"));
    assert!(!is_pg_dollar_tag("$1$"));
    assert!(!is_pg_dollar_tag("tag"));

    assert!(keywords::is_sql_keyword("select"));
    assert!(keywords::is_sql_keyword("GRAPH_TABLE"));
    assert!(!keywords::is_sql_keyword("MATCH_NOT_A_KW"));
    assert!(keywords::is_cypher_keyword("labeled"));
    assert!(keywords::is_cypher_keyword("ACYCLIC"));
    assert!(!keywords::is_cypher_keyword("SELECT_NOT_CYPHER"));
}
