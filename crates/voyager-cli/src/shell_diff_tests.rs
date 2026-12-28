use super::{multiple_statement_error, shell_dialect, statement_count};
use crate::error::Failure;
use crate::exec_cmd::{
    ResolvedConnection, ResolvedInput, enforce_analyze_governance, enforce_compiled_governance,
    enforce_raw_governance,
};
use crate::governance_diff_tests::legacy_5cd7a72 as frozen_gov_5cd7a72;
use crate::governance_diff_tests::{
    ExpectedDeltas, FrozenDiffState, python_layer_b_keys, record_frozen_diff,
};
use serde::Deserialize;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use voyager_drivers::CompiledQueryDriverExt;
use voyager_drivers::uri::ParsedUri;
use voyager_lex::DialectConfig;
use voyager_ogm::CompiledQuery;
use voyager_ogm::config::{ConfigLoadOptions, load_project_config};

mod legacy_5cd7a72 {
    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum WhitespaceMode {
        PostgresAscii,
        AsciiBasic,
        Unicode,
        DuckDb,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum DoubleQuoteMode {
        SqlQuotedIdent,
        CypherStringBackslash,
        CypherStringBackslashOrDoubled,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum BacktickMode {
        Disabled,
        DoubledEscape,
        NoEscape,
    }

    #[derive(Clone, Copy)]
    pub(super) struct FrozenDialect {
        pub(super) line_comment_dash_dash: bool,
        pub(super) line_comment_slash_slash: bool,
        pub(super) line_comment_ends_at_cr: bool,
        pub(super) nested_block_comments: bool,
        pub(super) dollar_quotes: bool,
        pub(super) dollar_in_ident_cont: bool,
        pub(super) high_bytes_in_ident: bool,
        pub(super) single_quote_backslash_escape: bool,
        pub(super) single_quote_doubled_escape: bool,
        pub(super) sql_prefixed_literals: bool,
        pub(super) dollar_digit_is_named: bool,
        pub(super) param_backtick_names: bool,
        pub(super) double_quote_mode: DoubleQuoteMode,
        pub(super) backtick_mode: BacktickMode,
        pub(super) whitespace_mode: WhitespaceMode,
    }

    impl FrozenDialect {
        pub(super) const SQL_POSTGRES: Self = Self {
            line_comment_dash_dash: true,
            line_comment_slash_slash: false,
            line_comment_ends_at_cr: true,
            nested_block_comments: true,
            dollar_quotes: true,
            dollar_in_ident_cont: true,
            high_bytes_in_ident: true,
            single_quote_backslash_escape: false,
            single_quote_doubled_escape: true,
            sql_prefixed_literals: true,
            dollar_digit_is_named: false,
            param_backtick_names: false,
            double_quote_mode: DoubleQuoteMode::SqlQuotedIdent,
            backtick_mode: BacktickMode::Disabled,
            whitespace_mode: WhitespaceMode::PostgresAscii,
        };

        pub(super) const SQL_POSTGRES_SCS_OFF: Self = Self {
            single_quote_backslash_escape: true,
            ..Self::SQL_POSTGRES
        };

        pub(super) const CYPHER_NEO4J: Self = Self {
            line_comment_dash_dash: false,
            line_comment_slash_slash: true,
            line_comment_ends_at_cr: true,
            nested_block_comments: false,
            dollar_quotes: false,
            dollar_in_ident_cont: false,
            high_bytes_in_ident: true,
            single_quote_backslash_escape: true,
            single_quote_doubled_escape: false,
            sql_prefixed_literals: false,
            dollar_digit_is_named: true,
            param_backtick_names: true,
            double_quote_mode: DoubleQuoteMode::CypherStringBackslash,
            backtick_mode: BacktickMode::DoubledEscape,
            whitespace_mode: WhitespaceMode::Unicode,
        };

        pub(super) const CYPHER_FALKORDB: Self = Self {
            line_comment_ends_at_cr: false,
            high_bytes_in_ident: false,
            backtick_mode: BacktickMode::NoEscape,
            whitespace_mode: WhitespaceMode::AsciiBasic,
            ..Self::CYPHER_NEO4J
        };

        pub(super) const CYPHER_AGE_BODY: Self = Self {
            single_quote_doubled_escape: true,
            double_quote_mode: DoubleQuoteMode::CypherStringBackslashOrDoubled,
            whitespace_mode: WhitespaceMode::PostgresAscii,
            ..Self::CYPHER_NEO4J
        };
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum TokKind {
        Trivia,
        Semicolon,
        Error,
        Code,
    }

    struct FrozenLexer<'a> {
        src: &'a str,
        bytes: &'a [u8],
        pos: usize,
        dialect: FrozenDialect,
        finished: bool,
    }

    impl<'a> FrozenLexer<'a> {
        fn new(src: &'a str, dialect: FrozenDialect) -> Self {
            Self {
                src,
                bytes: src.as_bytes(),
                pos: 0,
                dialect,
                finished: src.is_empty(),
            }
        }

        fn next_tok(&mut self) -> Option<TokKind> {
            if self.finished {
                return None;
            }
            if self.bytes.len() > u32::MAX as usize {
                self.pos = self.bytes.len();
                self.finished = true;
                return Some(TokKind::Error);
            }
            if self.pos >= self.bytes.len() {
                self.finished = true;
                return None;
            }
            let (kind, end) = self.scan_one(self.pos);
            self.pos = end;
            if self.pos >= self.bytes.len() {
                self.finished = true;
            }
            Some(kind)
        }

        fn scan_one(&self, start: usize) -> (TokKind, usize) {
            let bytes = self.bytes;
            let len = bytes.len();
            let b0 = bytes[start];

            if b0 == b'\n' {
                return (TokKind::Trivia, start + 1);
            }
            if b0 == b'\r' {
                let end = if bytes.get(start + 1) == Some(&b'\n') {
                    start + 2
                } else {
                    start + 1
                };
                return (TokKind::Trivia, end);
            }
            if let Some(ws_end) = self.scan_whitespace(start) {
                return (TokKind::Trivia, ws_end);
            }
            if b0 == b'-'
                && self.dialect.line_comment_dash_dash
                && bytes.get(start + 1) == Some(&b'-')
            {
                return (TokKind::Trivia, self.scan_line_comment(start + 2));
            }
            if b0 == b'/' {
                if self.dialect.line_comment_slash_slash && bytes.get(start + 1) == Some(&b'/') {
                    return (TokKind::Trivia, self.scan_line_comment(start + 2));
                }
                if bytes.get(start + 1) == Some(&b'*') {
                    return self.scan_block_comment(start);
                }
            }
            if self.dialect.sql_prefixed_literals
                && let Some(res) = self.try_scan_prefixed_literal(start)
            {
                return res;
            }
            if self.is_ident_start(start) {
                return (TokKind::Code, self.scan_ident(start));
            }
            if b0 == b'$' {
                return self.scan_dollar(start);
            }
            if b0 == b'\'' {
                return self.scan_quoted(
                    start + 1,
                    b'\'',
                    self.dialect.single_quote_backslash_escape,
                    self.dialect.single_quote_doubled_escape,
                );
            }
            if b0 == b'"' {
                return match self.dialect.double_quote_mode {
                    DoubleQuoteMode::SqlQuotedIdent => {
                        self.scan_quoted(start + 1, b'"', false, true)
                    }
                    DoubleQuoteMode::CypherStringBackslash => {
                        self.scan_quoted(start + 1, b'"', true, false)
                    }
                    DoubleQuoteMode::CypherStringBackslashOrDoubled => {
                        self.scan_quoted(start + 1, b'"', true, true)
                    }
                };
            }
            if b0 == b'`' {
                return match self.dialect.backtick_mode {
                    BacktickMode::Disabled => (TokKind::Code, start + 1),
                    BacktickMode::DoubledEscape => self.scan_quoted(start + 1, b'`', false, true),
                    BacktickMode::NoEscape => self.scan_quoted(start + 1, b'`', false, false),
                };
            }
            if b0.is_ascii_digit() {
                return (TokKind::Code, self.scan_number(start));
            }
            if b0 == b'.' {
                if bytes.get(start + 1) == Some(&b'.') {
                    return (TokKind::Code, start + 2);
                }
                if bytes.get(start + 1).is_some_and(u8::is_ascii_digit) {
                    return (TokKind::Code, self.scan_fraction_or_exp(start + 1, true));
                }
                return (TokKind::Code, start + 1);
            }
            let b1 = bytes.get(start + 1).copied();
            match (b0, b1) {
                (b';', _) => (TokKind::Semicolon, start + 1),
                (b':', Some(b':' | b'='))
                | (b'+', Some(b'='))
                | (b'-', Some(b'>'))
                | (b'|', Some(b'|'))
                | (b'&', Some(b'&'))
                | (b'!', Some(b'='))
                | (b'=', Some(b'~'))
                | (b'<', Some(b'-' | b'=' | b'>'))
                | (b'>', Some(b'=')) => (TokKind::Code, start + 2),
                _ => {
                    let end = if b0 < 0x80 {
                        start + 1
                    } else {
                        (start + self.char_len_at(start)).min(len)
                    };
                    (TokKind::Code, end)
                }
            }
        }

        fn char_len_at(&self, pos: usize) -> usize {
            self.src[pos..].chars().next().map_or(1, char::len_utf8)
        }

        fn scan_whitespace(&self, start: usize) -> Option<usize> {
            let bytes = self.bytes;
            let len = bytes.len();
            match self.dialect.whitespace_mode {
                WhitespaceMode::PostgresAscii => {
                    let mut i = start;
                    while i < len && matches!(bytes[i], b' ' | b'\t' | 0x0B | 0x0C) {
                        i += 1;
                    }
                    (i > start).then_some(i)
                }
                WhitespaceMode::AsciiBasic => {
                    let mut i = start;
                    while i < len && matches!(bytes[i], b' ' | b'\t') {
                        i += 1;
                    }
                    (i > start).then_some(i)
                }
                WhitespaceMode::Unicode => {
                    let mut i = start;
                    while i < len {
                        let b = bytes[i];
                        if b == b'\n' || b == b'\r' {
                            break;
                        }
                        if b < 0x80 {
                            if matches!(b, b' ' | b'\t' | 0x0B | 0x0C) {
                                i += 1;
                                continue;
                            }
                            break;
                        }
                        if let Some(ch) = self.src[i..].chars().next()
                            && ch.is_whitespace()
                        {
                            i += ch.len_utf8();
                            continue;
                        }
                        break;
                    }
                    (i > start).then_some(i)
                }
                WhitespaceMode::DuckDb => {
                    let mut i = start;
                    while i < len {
                        let b = bytes[i];
                        if b < 0x80 {
                            if matches!(b, b' ' | b'\t' | 0x0B | 0x0C) {
                                i += 1;
                                continue;
                            }
                            break;
                        }
                        if let Some(ch) = self.src[i..].chars().next()
                            && is_duckdb_whitespace(ch)
                        {
                            i += ch.len_utf8();
                            continue;
                        }
                        break;
                    }
                    (i > start).then_some(i)
                }
            }
        }

        fn scan_line_comment(&self, mut i: usize) -> usize {
            let bytes = self.bytes;
            let len = bytes.len();
            let stop_cr = self.dialect.line_comment_ends_at_cr;
            while i < len {
                let b = bytes[i];
                if b == b'\n' || (stop_cr && b == b'\r') {
                    break;
                }
                i += 1;
            }
            i
        }

        fn scan_block_comment(&self, start: usize) -> (TokKind, usize) {
            let bytes = self.bytes;
            let len = bytes.len();
            let allow_nest = self.dialect.nested_block_comments;
            let mut depth = 1usize;
            let mut i = start + 2;
            while i < len {
                if allow_nest && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        return (TokKind::Trivia, i);
                    }
                } else {
                    i += 1;
                }
            }
            (TokKind::Error, len)
        }

        fn try_scan_prefixed_literal(&self, start: usize) -> Option<(TokKind, usize)> {
            let bytes = self.bytes;
            let b0 = bytes[start];
            let b1 = bytes.get(start + 1).copied();
            match (b0, b1) {
                (b'E' | b'e', Some(b'\'')) => Some(self.scan_quoted(start + 2, b'\'', true, true)),
                (b'U' | b'u', Some(b'&')) => match bytes.get(start + 2).copied() {
                    Some(b'\'') => Some(self.scan_quoted(start + 3, b'\'', false, true)),
                    Some(b'"') => Some(self.scan_quoted(start + 3, b'"', false, true)),
                    _ => None,
                },
                (b'B' | b'b' | b'X' | b'x', Some(b'\'')) => {
                    Some(self.scan_quoted(start + 2, b'\'', false, true))
                }
                (b'N' | b'n', Some(b'\'')) => Some(self.scan_quoted(
                    start + 2,
                    b'\'',
                    self.dialect.single_quote_backslash_escape,
                    true,
                )),
                _ => None,
            }
        }

        fn scan_quoted(
            &self,
            mut i: usize,
            quote: u8,
            allow_backslash: bool,
            allow_doubled: bool,
        ) -> (TokKind, usize) {
            let bytes = self.bytes;
            let len = bytes.len();
            while i < len {
                let b = bytes[i];
                if allow_backslash && b == b'\\' {
                    if i + 1 < len {
                        i += 1 + self.char_len_at(i + 1);
                        continue;
                    }
                    return (TokKind::Error, len);
                }
                if b == quote {
                    if allow_doubled && bytes.get(i + 1) == Some(&quote) {
                        i += 2;
                        continue;
                    }
                    return (TokKind::Code, i + 1);
                }
                i += 1;
            }
            (TokKind::Error, len)
        }

        fn is_ident_start(&self, pos: usize) -> bool {
            let b = self.bytes[pos];
            if b < 0x80 {
                return b.is_ascii_alphabetic() || b == b'_';
            }
            if !self.dialect.high_bytes_in_ident {
                return false;
            }
            match self.dialect.whitespace_mode {
                WhitespaceMode::Unicode => self.src[pos..]
                    .chars()
                    .next()
                    .is_some_and(|c| !c.is_whitespace()),
                WhitespaceMode::DuckDb => self.src[pos..]
                    .chars()
                    .next()
                    .is_some_and(|c| !is_duckdb_whitespace(c)),
                WhitespaceMode::PostgresAscii | WhitespaceMode::AsciiBasic => true,
            }
        }

        fn scan_ident(&self, start: usize) -> usize {
            let bytes = self.bytes;
            let len = bytes.len();
            let dollar_cont = self.dialect.dollar_in_ident_cont;
            let high_bytes = self.dialect.high_bytes_in_ident;
            let unicode_ws = self.dialect.whitespace_mode == WhitespaceMode::Unicode;
            let duckdb_ws = self.dialect.whitespace_mode == WhitespaceMode::DuckDb;

            let mut i = start;
            if bytes[i] < 0x80 {
                i += 1;
            } else {
                i += self.char_len_at(i);
            }
            while i < len {
                let b = bytes[i];
                if b < 0x80 {
                    if b.is_ascii_alphanumeric() || b == b'_' || (dollar_cont && b == b'$') {
                        i += 1;
                        continue;
                    }
                    break;
                }
                if !high_bytes {
                    break;
                }
                if unicode_ws {
                    if let Some(ch) = self.src[i..].chars().next()
                        && !ch.is_whitespace()
                    {
                        i += ch.len_utf8();
                        continue;
                    }
                    break;
                }
                if duckdb_ws {
                    if let Some(ch) = self.src[i..].chars().next() {
                        if is_duckdb_whitespace(ch) {
                            break;
                        }
                        i += ch.len_utf8();
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i
        }

        fn scan_dollar(&self, start: usize) -> (TokKind, usize) {
            let bytes = self.bytes;
            let len = bytes.len();
            if self.dialect.dollar_quotes
                && let Some(tag_end) =
                    parse_dollar_quote_tag(bytes, start, self.dialect.high_bytes_in_ident)
            {
                let tag_len = tag_end - start;
                let tag = &bytes[start..tag_end];
                let mut scan = tag_end;
                while scan + tag_len <= len {
                    if &bytes[scan..scan + tag_len] == tag {
                        return (TokKind::Code, scan + tag_len);
                    }
                    scan += 1;
                }
                return (TokKind::Error, len);
            }
            let Some(&next) = bytes.get(start + 1) else {
                return (TokKind::Code, start + 1);
            };
            if self.dialect.param_backtick_names && next == b'`' {
                let allow_doubled = self.dialect.backtick_mode == BacktickMode::DoubledEscape;
                return self.scan_quoted(start + 2, b'`', false, allow_doubled);
            }
            if next.is_ascii_digit() {
                if self.dialect.dollar_digit_is_named {
                    return (TokKind::Code, self.scan_param_ident(start + 1));
                }
                let mut i = start + 2;
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                return (TokKind::Code, i);
            }
            if self.is_ident_start(start + 1) {
                return (TokKind::Code, self.scan_param_ident(start + 1));
            }
            (TokKind::Code, start + 1)
        }

        fn scan_param_ident(&self, start: usize) -> usize {
            let bytes = self.bytes;
            let len = bytes.len();
            let high_bytes = self.dialect.high_bytes_in_ident;
            let unicode_ws = self.dialect.whitespace_mode == WhitespaceMode::Unicode;
            let duckdb_ws = self.dialect.whitespace_mode == WhitespaceMode::DuckDb;
            let mut i = start;
            if bytes[i] < 0x80 {
                i += 1;
            } else {
                i += self.char_len_at(i);
            }
            while i < len {
                let b = bytes[i];
                if b < 0x80 {
                    if b.is_ascii_alphanumeric() || b == b'_' {
                        i += 1;
                        continue;
                    }
                    break;
                }
                if !high_bytes {
                    break;
                }
                if unicode_ws {
                    if let Some(ch) = self.src[i..].chars().next()
                        && !ch.is_whitespace()
                    {
                        i += ch.len_utf8();
                        continue;
                    }
                    break;
                }
                if duckdb_ws {
                    if let Some(ch) = self.src[i..].chars().next() {
                        if is_duckdb_whitespace(ch) {
                            break;
                        }
                        i += ch.len_utf8();
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i
        }

        fn scan_number(&self, start: usize) -> usize {
            let bytes = self.bytes;
            let len = bytes.len();
            if bytes[start] == b'0' && start + 2 < len {
                match bytes[start + 1] {
                    b'x' | b'X' if bytes[start + 2].is_ascii_hexdigit() => {
                        let mut i = start + 3;
                        while i < len && bytes[i].is_ascii_hexdigit() {
                            i += 1;
                        }
                        return i;
                    }
                    b'o' | b'O' if matches!(bytes[start + 2], b'0'..=b'7') => {
                        let mut i = start + 3;
                        while i < len && matches!(bytes[i], b'0'..=b'7') {
                            i += 1;
                        }
                        return i;
                    }
                    b'b' | b'B' if matches!(bytes[start + 2], b'0' | b'1') => {
                        let mut i = start + 3;
                        while i < len && matches!(bytes[i], b'0' | b'1') {
                            i += 1;
                        }
                        return i;
                    }
                    _ => {}
                }
            }
            let mut i = start + 1;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            self.scan_fraction_or_exp(i, false)
        }

        fn scan_fraction_or_exp(&self, mut i: usize, is_float: bool) -> usize {
            let bytes = self.bytes;
            let len = bytes.len();
            if !is_float && bytes.get(i) == Some(&b'.') && bytes.get(i + 1) != Some(&b'.') {
                let after_dot = bytes.get(i + 1).copied();
                let take_dot = match after_dot {
                    Some(b) if b.is_ascii_digit() => true,
                    Some(b'e' | b'E') => self.has_exponent_digits(i + 1),
                    Some(b) if b.is_ascii_alphabetic() || b == b'_' => false,
                    Some(b) if b >= 0x80 && self.dialect.high_bytes_in_ident => false,
                    _ => true,
                };
                if take_dot {
                    i += 1;
                    while i < len && bytes[i].is_ascii_digit() {
                        i += 1;
                    }
                }
            } else if is_float {
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(bytes.get(i), Some(b'e' | b'E')) && self.has_exponent_digits(i) {
                i += 1;
                if matches!(bytes.get(i), Some(b'+' | b'-')) {
                    i += 1;
                }
                while i < len && bytes[i].is_ascii_digit() {
                    i += 1;
                }
            }
            i
        }

        fn has_exponent_digits(&self, exp_pos: usize) -> bool {
            let bytes = self.bytes;
            match bytes.get(exp_pos + 1) {
                Some(b) if b.is_ascii_digit() => true,
                Some(b'+' | b'-') => bytes.get(exp_pos + 2).is_some_and(u8::is_ascii_digit),
                _ => false,
            }
        }
    }

    fn is_duckdb_whitespace(ch: char) -> bool {
        matches!(
            ch,
            '\u{00A0}' | '\u{2000}'
                ..='\u{200B}' | '\u{202F}' | '\u{205F}' | '\u{2060}' | '\u{3000}' | '\u{FEFF}'
        )
    }

    fn parse_dollar_quote_tag(bytes: &[u8], start: usize, high_bytes: bool) -> Option<usize> {
        if bytes.get(start) != Some(&b'$') {
            return None;
        }
        let first = *bytes.get(start + 1)?;
        if first == b'$' {
            return Some(start + 2);
        }
        if !(first.is_ascii_alphabetic() || first == b'_' || (high_bytes && first >= 0x80)) {
            return None;
        }
        let mut i = start + 2;
        while i < bytes.len() {
            let b = bytes[i];
            if b == b'$' {
                return Some(i + 1);
            }
            if !(b.is_ascii_alphanumeric() || b == b'_' || (high_bytes && b >= 0x80)) {
                return None;
            }
            i += 1;
        }
        None
    }

    pub(super) fn statement_count(text: &str, dialect: FrozenDialect) -> usize {
        if text.is_empty() {
            return 0;
        }
        let mut lexer = FrozenLexer::new(text, dialect);
        let mut count = 0usize;
        let mut has_code = false;
        let mut has_error = false;
        while let Some(tok) = lexer.next_tok() {
            match tok {
                TokKind::Semicolon => {
                    if has_code {
                        count += 1;
                    }
                    has_code = false;
                    has_error = false;
                }
                TokKind::Error => {
                    has_error = true;
                    has_code = true;
                }
                TokKind::Code => {
                    has_code = true;
                }
                TokKind::Trivia => {}
            }
        }
        if has_code || has_error {
            count += 1;
        }
        count
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum FrozenShellDialect {
        PostgresOn,
        PostgresOff,
        AgeOn,
        AgeOff,
        DuckDb,
        DuckPgq,
        FalkorDb,
        IsoGql,
        Cypher,
    }

    pub(super) fn shell_dialect_for(
        protocol: voyager_drivers::DatabaseProtocol,
        dialect: &str,
        age: bool,
        server_product: Option<&str>,
        standard_conforming_strings: bool,
    ) -> FrozenShellDialect {
        use voyager_drivers::DatabaseProtocol;

        let dialect = dialect.trim().to_ascii_lowercase();
        match protocol {
            DatabaseProtocol::Postgres => {
                if age {
                    if standard_conforming_strings {
                        FrozenShellDialect::AgeOn
                    } else {
                        FrozenShellDialect::AgeOff
                    }
                } else if standard_conforming_strings {
                    FrozenShellDialect::PostgresOn
                } else {
                    FrozenShellDialect::PostgresOff
                }
            }
            DatabaseProtocol::DuckDb => {
                // The shell cannot open embedded DuckDB today: the native client
                // rejects `duckdb://`, so these arms are unit-tested only.
                if matches!(dialect.as_str(), "duck_pgq" | "duckpgq") {
                    FrozenShellDialect::DuckPgq
                } else {
                    FrozenShellDialect::DuckDb
                }
            }
            DatabaseProtocol::Redis => FrozenShellDialect::FalkorDb,
            DatabaseProtocol::Bolt => {
                if matches!(dialect.as_str(), "iso_gql" | "gql") {
                    return FrozenShellDialect::IsoGql;
                }
                match dialect.as_str() {
                    "memgraph" => FrozenShellDialect::Cypher,
                    "falkordb" | "falkor" => FrozenShellDialect::FalkorDb,
                    "cypher" => match server_product {
                        Some(product) if product.to_ascii_lowercase().contains("memgraph") => {
                            FrozenShellDialect::Cypher
                        }
                        Some(product) if product.to_ascii_lowercase().contains("falkordb") => {
                            FrozenShellDialect::FalkorDb
                        }
                        _ => FrozenShellDialect::Cypher,
                    },
                    _ => FrozenShellDialect::Cypher,
                }
            }
            _ => FrozenShellDialect::Cypher,
        }
    }
}

#[derive(Deserialize)]
struct CorpusEntry {
    id: String,
    kind: String,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    surfaces: Option<Vec<String>>,
    #[serde(default)]
    dialect: Option<String>,
    #[serde(default)]
    explain_analyze: bool,
    #[serde(default)]
    statement: Option<String>,
    #[serde(default)]
    parameters: serde_json::Map<String, serde_json::Value>,
    #[serde(default)]
    contains_mutation: Option<bool>,
    #[serde(default)]
    contains_destructive_mutation: Option<bool>,
    #[serde(default)]
    mutation_clause: Option<String>,
    #[serde(default)]
    destructive_clause: Option<String>,
}

fn corpus_files() -> Vec<PathBuf> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut dirs = vec![root.join("test_data/governance_corpus")];
    if let Ok(extra) = std::env::var("VOYAGER_EXTRA_CORPUS_DIR")
        && !extra.trim().is_empty()
    {
        let extra = PathBuf::from(extra.trim());
        assert!(
            extra.is_dir(),
            "VOYAGER_EXTRA_CORPUS_DIR does not exist or is not a directory: {}",
            extra.display()
        );
        dirs.push(extra);
    }
    let mut files = Vec::new();
    for dir in dirs {
        if !dir.exists() {
            continue;
        }
        let mut entries: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"))
            .collect();
        entries.sort();
        files.extend(entries);
    }
    files
}

fn make_shell_conn(uri: &str, read_only: bool, protected: bool) -> ResolvedConnection {
    make_shell_conn_with_dialect(uri, None, read_only, protected)
}

fn make_shell_conn_with_dialect(
    uri: &str,
    dialect: Option<&str>,
    read_only: bool,
    protected: bool,
) -> ResolvedConnection {
    static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);
    let seq = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/shell-diff-tmp");
    let dir = root.join(format!("{}-{seq}", std::process::id()));
    let _ = fs::create_dir_all(&dir);
    let dialect_line = dialect
        .map(|value| format!("dialect = \"{value}\"\n"))
        .unwrap_or_default();
    fs::write(
        dir.join("voyager.toml"),
        format!(
            "[profiles.p]\nuri = \"{uri}\"\n{dialect_line}read_only = {read_only}\nprotected = {protected}\n"
        ),
    )
    .expect("write temp config");
    let cfg = load_project_config(
        &ConfigLoadOptions::new()
            .with_start_dir(Some(dir.clone()))
            .with_profile(Some("p".to_string()))
            .with_ignore_process_env(true),
    )
    .expect("load temp config");
    let _ = fs::remove_dir_all(&dir);
    ResolvedConnection {
        cfg,
        parsed: ParsedUri::parse(uri).unwrap(),
        read_only,
    }
}

fn failure_code(res: &Result<(), Failure>) -> Option<voyager_ogm::ErrorCode> {
    res.as_ref().err().map(|f| f.error_code)
}

fn dialect_config_label(dialect: DialectConfig) -> &'static str {
    if dialect == DialectConfig::SQL_POSTGRES {
        "postgres_on"
    } else if dialect == DialectConfig::SQL_POSTGRES_SCS_OFF {
        "postgres_off"
    } else if dialect == DialectConfig::sql_postgres_age(true) {
        "age_on"
    } else if dialect == DialectConfig::sql_postgres_age(false) {
        "age_off"
    } else if dialect == DialectConfig::SQL_DUCKDB {
        "duckdb"
    } else if dialect == DialectConfig::SQL_DUCKPGQ {
        "duckpgq"
    } else if dialect == DialectConfig::CYPHER_FALKORDB {
        "falkordb"
    } else if dialect == DialectConfig::ISO_GQL {
        "iso_gql"
    } else if dialect == DialectConfig::CYPHER_MEMGRAPH {
        "memgraph"
    } else if dialect == DialectConfig::CYPHER_NEO4J {
        "cypher"
    } else {
        "other"
    }
}

// Intentional differences from the frozen base shell preset selection:
// product-first selection overrides a conflicting explicit dialect, and the
// frozen Neo4j/Memgraph labels both collapse to `cypher`.
const ALLOWED_SHELL_DIALECT_DIFFS: &[(&str, bool, &str, &str, &str)] = &[
    ("bolt_plain", true, "Memgraph", "memgraph", "cypher"),
    ("bolt_plain", false, "Memgraph", "memgraph", "cypher"),
    ("bolt_cypher", true, "Memgraph", "memgraph", "cypher"),
    ("bolt_cypher", false, "Memgraph", "memgraph", "cypher"),
    ("bolt_memgraph", true, "none", "memgraph", "cypher"),
    ("bolt_memgraph", true, "Memgraph", "memgraph", "cypher"),
    ("bolt_memgraph", true, "Custom", "memgraph", "cypher"),
    ("bolt_memgraph", true, "FalkorDB", "falkordb", "cypher"),
    ("bolt_memgraph", false, "none", "memgraph", "cypher"),
    ("bolt_memgraph", false, "Memgraph", "memgraph", "cypher"),
    ("bolt_memgraph", false, "Custom", "memgraph", "cypher"),
    ("bolt_memgraph", false, "FalkorDB", "falkordb", "cypher"),
    ("bolt_falkordb", true, "Neo4j", "cypher", "falkordb"),
    ("bolt_falkordb", true, "Memgraph", "memgraph", "falkordb"),
    ("bolt_falkordb", false, "Neo4j", "cypher", "falkordb"),
    ("bolt_falkordb", false, "Memgraph", "memgraph", "falkordb"),
];

#[test]
fn shell_statement_count_and_governance_match_frozen_base_corpus() {
    let files = corpus_files();
    assert!(!files.is_empty());
    let mut checked = 0usize;
    let mut state = FrozenDiffState {
        observed_looser: std::collections::HashSet::new(),
        observed_stricter: std::collections::HashSet::new(),
        mismatches: Vec::new(),
    };
    let mut count_mismatches = Vec::new();
    let mut python_keys = std::collections::HashSet::new();
    let expected = ExpectedDeltas::load();
    let dialects = [
        (
            DialectConfig::CYPHER_NEO4J,
            legacy_5cd7a72::FrozenDialect::CYPHER_NEO4J,
        ),
        (
            DialectConfig::CYPHER_FALKORDB,
            legacy_5cd7a72::FrozenDialect::CYPHER_FALKORDB,
        ),
        (
            DialectConfig::CYPHER_AGE_BODY,
            legacy_5cd7a72::FrozenDialect::CYPHER_AGE_BODY,
        ),
        (
            DialectConfig::SQL_POSTGRES,
            legacy_5cd7a72::FrozenDialect::SQL_POSTGRES,
        ),
        (
            DialectConfig::SQL_POSTGRES_SCS_OFF,
            legacy_5cd7a72::FrozenDialect::SQL_POSTGRES_SCS_OFF,
        ),
    ];
    let shell_conns = [
        (
            "bolt_ro",
            make_shell_conn("bolt://127.0.0.1:1", true, false),
        ),
        (
            "bolt_prot",
            make_shell_conn("bolt://127.0.0.1:1", false, true),
        ),
        (
            "redis_ro",
            make_shell_conn("redis://127.0.0.1:1", true, false),
        ),
        (
            "redis_prot",
            make_shell_conn("redis://127.0.0.1:1", false, true),
        ),
        (
            "pg_ro",
            make_shell_conn("postgresql://voyager@127.0.0.1:1/db", true, false),
        ),
        (
            "pg_prot",
            make_shell_conn("postgresql://voyager@127.0.0.1:1/db", false, true),
        ),
        (
            "age_ro",
            make_shell_conn("age://voyager@127.0.0.1:1/db", true, false),
        ),
        (
            "age_prot",
            make_shell_conn("age://voyager@127.0.0.1:1/db", false, true),
        ),
    ];

    for (name, conn) in &shell_conns {
        if name.starts_with("pg_") {
            assert_eq!(
                shell_dialect(conn, None, false),
                DialectConfig::SQL_POSTGRES_SCS_OFF
            );
        } else if name.starts_with("age_") {
            assert_eq!(
                shell_dialect(conn, None, false),
                DialectConfig::sql_postgres_age(false)
            );
        }
    }

    for path in files {
        let text = fs::read_to_string(&path).unwrap();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let entry: CorpusEntry = serde_json::from_str(trimmed).unwrap();
            for key in python_layer_b_keys(
                &entry.id,
                &entry.kind,
                &entry.targets,
                entry.surfaces.as_ref(),
                entry.dialect.as_deref(),
                entry.explain_analyze,
            ) {
                python_keys.insert(key);
            }
            if entry
                .surfaces
                .as_ref()
                .is_some_and(|surfaces| !surfaces.iter().any(|value| value == "cli_exec"))
            {
                continue;
            }
            if entry.kind == "statement" {
                let Some(stmt) = entry.statement.as_deref() else {
                    continue;
                };
                for (live_d, frozen_d) in dialects {
                    let live = statement_count(stmt, live_d);
                    let frozen = legacy_5cd7a72::statement_count(stmt, frozen_d);
                    if live != frozen {
                        count_mismatches.push(format!(
                            "{}\t{}\tlivemut={live}\tfrozen={frozen}",
                            entry.id,
                            dialect_config_label(live_d)
                        ));
                    }
                    if live > 1 {
                        let err = multiple_statement_error(stmt, live);
                        assert_eq!(err.error_code, voyager_ogm::ErrorCode::ExecutionError);
                    }
                    checked += 1;
                }
                for (name, conn) in &shell_conns {
                    let raw_res = enforce_raw_governance(conn, "shell", stmt);
                    let frozen_raw =
                        frozen_gov_5cd7a72::enforce_raw_governance(conn, "shell", stmt);
                    record_frozen_diff(
                        "raw",
                        &entry.id,
                        name,
                        failure_code(&raw_res),
                        failure_code(&frozen_raw),
                        &expected,
                        &mut state,
                    );
                    let input = ResolvedInput {
                        statement: stmt.to_string(),
                        params: HashMap::new(),
                        compiled: None,
                    };
                    let analyze_res = enforce_analyze_governance(conn, "shell", &input, true);
                    let frozen_analyze =
                        frozen_gov_5cd7a72::enforce_analyze_governance(conn, "shell", &input, true);
                    record_frozen_diff(
                        "analyze",
                        &entry.id,
                        name,
                        failure_code(&analyze_res),
                        failure_code(&frozen_analyze),
                        &expected,
                        &mut state,
                    );
                    checked += 1;
                }
            } else if entry.kind == "compiled" {
                let Some(stmt) = entry.statement.as_deref() else {
                    continue;
                };
                let parameters = entry
                    .parameters
                    .iter()
                    .map(|(name, value)| (name.clone(), crate::exec_cmd::json_to_literal(value)))
                    .collect();
                let mut cq = CompiledQuery::new(stmt.to_string(), parameters);
                cq.contains_mutation = entry.contains_mutation;
                cq.contains_destructive_mutation = entry.contains_destructive_mutation;
                cq.mutation_clause = entry.mutation_clause.clone();
                cq.destructive_clause = entry.destructive_clause.clone();
                let input = ResolvedInput {
                    statement: stmt.to_string(),
                    params: cq.driver_params().unwrap_or_default(),
                    compiled: Some(cq.clone()),
                };
                for (name, conn) in &shell_conns {
                    let cur_comp = enforce_compiled_governance(conn, "shell", Some(&cq));
                    let frozen_comp =
                        frozen_gov_5cd7a72::enforce_compiled_governance(conn, "shell", Some(&cq));
                    record_frozen_diff(
                        "compiled",
                        &entry.id,
                        name,
                        failure_code(&cur_comp),
                        failure_code(&frozen_comp),
                        &expected,
                        &mut state,
                    );
                    let cur_an = enforce_analyze_governance(conn, "shell", &input, true);
                    let frozen_an =
                        frozen_gov_5cd7a72::enforce_analyze_governance(conn, "shell", &input, true);
                    record_frozen_diff(
                        "compiled_analyze",
                        &entry.id,
                        name,
                        failure_code(&cur_an),
                        failure_code(&frozen_an),
                        &expected,
                        &mut state,
                    );
                    checked += 1;
                }
            }
        }
    }
    assert!(
        count_mismatches.is_empty(),
        "unexpected shell count diffs ({}):\n{}",
        count_mismatches.len(),
        count_mismatches.join("\n")
    );
    assert!(
        state.mismatches.is_empty(),
        "unexpected shell governance diffs ({}):\n{}",
        state.mismatches.len(),
        state.mismatches.join("\n")
    );
    let targets = [
        "ro_neo4j",
        "prot_neo4j",
        "ro_falkor",
        "prot_falkor",
        "ro_pg",
        "prot_pg",
        "ro_age",
        "prot_age",
    ];
    let stale: Vec<String> = expected
        .stale_looser_keys(&state.observed_looser, "layer_b", &targets)
        .into_iter()
        .filter(|key| !python_keys.contains(key))
        .collect();
    assert!(
        stale.is_empty(),
        "stale shell looser keys never observed ({}):\n{}",
        stale.len(),
        stale.join("\n")
    );
    let stale_stricter: Vec<String> = expected
        .stale_stricter_keys(&state.observed_stricter, "layer_b", &targets)
        .into_iter()
        .filter(|key| !python_keys.contains(key))
        .collect();
    assert!(
        stale_stricter.is_empty(),
        "stale shell stricter keys never observed ({}):\n{}",
        stale_stricter.len(),
        stale_stricter.join("\n")
    );
    assert!(checked > 0);
}

fn frozen_shell_dialect_config(dialect: legacy_5cd7a72::FrozenShellDialect) -> DialectConfig {
    use legacy_5cd7a72::FrozenShellDialect as F;
    match dialect {
        F::PostgresOn => DialectConfig::SQL_POSTGRES,
        F::PostgresOff => DialectConfig::SQL_POSTGRES_SCS_OFF,
        F::AgeOn => DialectConfig::sql_postgres_age(true),
        F::AgeOff => DialectConfig::sql_postgres_age(false),
        F::DuckDb => DialectConfig::SQL_DUCKDB,
        F::DuckPgq => DialectConfig::SQL_DUCKPGQ,
        F::FalkorDb => DialectConfig::CYPHER_FALKORDB,
        F::IsoGql => DialectConfig::ISO_GQL,
        F::Cypher => DialectConfig::CYPHER_NEO4J,
    }
}

#[test]
fn shell_dialect_scs_and_bolt_product_profile_match_frozen_base() {
    let conns = [
        (
            "bolt_plain",
            make_shell_conn_with_dialect("bolt://127.0.0.1:1", None, false, true),
        ),
        (
            "bolt_cypher",
            make_shell_conn_with_dialect("bolt://127.0.0.1:1", Some("cypher"), false, true),
        ),
        (
            "bolt_falkordb",
            make_shell_conn_with_dialect("bolt://127.0.0.1:1", Some("falkordb"), false, true),
        ),
        (
            "bolt_memgraph",
            make_shell_conn_with_dialect("bolt://127.0.0.1:1", Some("memgraph"), false, true),
        ),
        (
            "pg_plain",
            make_shell_conn("postgresql://voyager@127.0.0.1:1/db", false, true),
        ),
        (
            "age_plain",
            make_shell_conn("age://voyager@127.0.0.1:1/db", false, true),
        ),
        (
            "duck_plain",
            make_shell_conn_with_dialect("duckdb://", None, false, true),
        ),
        (
            "duck_pgq",
            make_shell_conn_with_dialect("duckdb://", Some("duck_pgq"), false, true),
        ),
        (
            "duck_pgq_alias",
            make_shell_conn_with_dialect("duckdb://", Some("duckpgq"), false, true),
        ),
        (
            "duckdb_dialect",
            make_shell_conn_with_dialect("duckdb://", Some("duckdb"), false, true),
        ),
    ];
    let products = [
        None,
        Some("Neo4j"),
        Some("FalkorDB"),
        Some("Memgraph"),
        Some("Custom"),
    ];
    let mut checked = 0usize;
    let mut dialect_mismatches = Vec::new();
    for (name, conn) in &conns {
        for scs in [true, false] {
            for product in products {
                let live = shell_dialect(conn, product, scs);
                let frozen = legacy_5cd7a72::shell_dialect_for(
                    conn.parsed.protocol,
                    &conn.cfg.effective.dialect,
                    crate::exec_cmd::connection_uses_age(conn),
                    product,
                    scs,
                );
                let frozen_cfg = frozen_shell_dialect_config(frozen);
                if live != frozen_cfg {
                    let product_label = product.unwrap_or("none");
                    let live_label = dialect_config_label(live);
                    let frozen_label = dialect_config_label(frozen_cfg);
                    let allowed =
                        ALLOWED_SHELL_DIALECT_DIFFS
                            .iter()
                            .any(|&(n, s, p, live_e, frozen_e)| {
                                n == *name
                                    && s == scs
                                    && p == product_label
                                    && live_e == live_label
                                    && frozen_e == frozen_label
                            });
                    if !allowed {
                        dialect_mismatches.push(format!(
                            "{name}\tscs={scs}\tproduct={product_label}\tlive={live_label}\tfrozen={frozen_label}"
                        ));
                    }
                }
                checked += 1;
            }
        }
    }
    assert!(
        dialect_mismatches.is_empty(),
        "unexpected shell dialect diffs ({}):\n{}",
        dialect_mismatches.len(),
        dialect_mismatches.join("\n")
    );
    // Base 5cd7a72 maps `duck_pgq`/`duckpgq` to SQL_DUCKPGQ and other DuckDb
    // dialect strings to SQL_DUCKDB; the frozen copy keeps that arm distinct.
    for (dialect, expected) in [
        (
            Some("duck_pgq"),
            legacy_5cd7a72::FrozenShellDialect::DuckPgq,
        ),
        (Some("duckpgq"), legacy_5cd7a72::FrozenShellDialect::DuckPgq),
        (Some("duckdb"), legacy_5cd7a72::FrozenShellDialect::DuckDb),
        (None, legacy_5cd7a72::FrozenShellDialect::DuckDb),
    ] {
        for scs in [true, false] {
            for product in products {
                let frozen = legacy_5cd7a72::shell_dialect_for(
                    voyager_drivers::DatabaseProtocol::DuckDb,
                    dialect.unwrap_or(""),
                    false,
                    product,
                    scs,
                );
                assert_eq!(
                    frozen, expected,
                    "frozen DuckDb arm mismatch for {dialect:?}"
                );
                let conn = make_shell_conn_with_dialect("duckdb://", dialect, false, true);
                let live = shell_dialect(&conn, product, scs);
                let frozen_cfg = frozen_shell_dialect_config(frozen);
                if live != frozen_cfg {
                    let product_label = product.unwrap_or("none");
                    let live_label = dialect_config_label(live);
                    let frozen_label = dialect_config_label(frozen_cfg);
                    let allowed =
                        ALLOWED_SHELL_DIALECT_DIFFS
                            .iter()
                            .any(|&(n, s, p, live_e, frozen_e)| {
                                n == "duckdb_arm"
                                    && s == scs
                                    && p == product_label
                                    && live_e == live_label
                                    && frozen_e == frozen_label
                            });
                    assert!(
                        allowed,
                        "unexpected live DuckDb arm mismatch for {dialect:?} (scs={scs}, product={product:?}): live={live_label}, frozen={frozen_label}"
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 0);
}

#[test]
fn shell_dialect_prefers_confirmed_product_over_explicit_dialect() {
    let memgraph =
        make_shell_conn_with_dialect("bolt://127.0.0.1:1", Some("memgraph"), false, true);
    assert_eq!(
        shell_dialect(&memgraph, Some("FalkorDB/4.14.0"), true),
        DialectConfig::CYPHER_FALKORDB
    );
    assert_eq!(
        shell_dialect(&memgraph, Some("Neo4j/5.26.0"), true),
        DialectConfig::CYPHER_NEO4J
    );
    assert_eq!(
        shell_dialect(&memgraph, Some("Memgraph/3.14.0"), true),
        DialectConfig::CYPHER_MEMGRAPH
    );
    assert_eq!(
        shell_dialect(&memgraph, None, true),
        DialectConfig::CYPHER_MEMGRAPH
    );
    assert_eq!(
        shell_dialect(&memgraph, Some("CustomBolt/1.0"), true),
        DialectConfig::CYPHER_MEMGRAPH
    );
    let iso = make_shell_conn_with_dialect("bolt://127.0.0.1:1", Some("iso_gql"), false, true);
    assert_eq!(
        shell_dialect(&iso, Some("Neo4j/5.26.0"), true),
        DialectConfig::CYPHER_NEO4J
    );
    assert_eq!(
        shell_dialect(&iso, Some("FalkorDB/4.14.0"), true),
        DialectConfig::CYPHER_FALKORDB
    );
    assert_eq!(shell_dialect(&iso, None, true), DialectConfig::ISO_GQL);
}
