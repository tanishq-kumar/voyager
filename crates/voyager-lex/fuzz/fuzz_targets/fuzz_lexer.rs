#![no_main]

use libfuzzer_sys::fuzz_target;
use voyager_lex::{DialectConfig, Lexer, split_statements};

const DIALECTS: &[DialectConfig] = &[
    DialectConfig::SQL_POSTGRES,
    DialectConfig::SQL_POSTGRES_SCS_OFF,
    DialectConfig::SQL_DUCKDB,
    DialectConfig::CYPHER_NEO4J,
    DialectConfig::CYPHER_MEMGRAPH,
    DialectConfig::CYPHER_FALKORDB,
    DialectConfig::CYPHER_AGE_BODY,
    DialectConfig::ISO_GQL,
];

fuzz_target!(|data: &[u8]| {
    let Ok(src) = core::str::from_utf8(data) else {
        return;
    };

    for &dialect in DIALECTS {
        let mut cursor = 0usize;
        let mut lexer = Lexer::new(src, dialect);
        while let Some(tok) = lexer.next_token() {
            assert_eq!(tok.span.start as usize, cursor);
            assert!(tok.span.start < tok.span.end);
            let _ = tok.text(src);
            cursor = tok.span.end as usize;
        }
        assert_eq!(cursor, src.len());

        for stmt in split_statements(src, dialect) {
            let _ = stmt.text(src);
        }
    }
});
