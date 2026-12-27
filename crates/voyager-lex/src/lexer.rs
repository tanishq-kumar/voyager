use core::iter::FusedIterator;

use crate::dialect::{BacktickMode, DialectConfig, DoubleQuoteMode, WhitespaceMode};
use crate::token::{LexErrorKind, Span, Token, TokenKind};

impl WhitespaceMode {
    fn is_unicode_whitespace(self, ch: char) -> bool {
        match self {
            Self::Unicode => ch.is_whitespace() || matches!(ch, '\u{001C}'..='\u{001F}'),
            Self::UnicodeNoControls => ch.is_whitespace(),
            Self::MemgraphUnicode => {
                ch != '\u{0085}'
                    && (ch.is_whitespace() || matches!(ch, '\u{001C}'..='\u{001F}' | '\u{180E}'))
            }
            Self::PostgresAscii | Self::AsciiBasic | Self::DuckDb => ch.is_whitespace(),
        }
    }
}

/// Zero-copy, pull-based lexer over a UTF-8 query string.
#[derive(Debug, Clone)]
pub struct Lexer<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    dialect: DialectConfig,
    finished: bool,
}

impl<'a> Lexer<'a> {
    /// Creates a new lexer over `src` using the specified `dialect`.
    #[inline]
    pub fn new(src: &'a str, dialect: DialectConfig) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            dialect,
            finished: src.is_empty(),
        }
    }

    /// Returns the original source slice being lexed.
    #[inline]
    pub const fn source(&self) -> &'a str {
        self.src
    }

    /// Returns the active [`DialectConfig`].
    #[inline]
    pub const fn dialect(&self) -> DialectConfig {
        self.dialect
    }

    /// Returns the current unconsumed byte offset within the source string.
    #[inline]
    pub const fn position(&self) -> usize {
        self.pos
    }

    /// Wraps this lexer in an adapter that skips all trivia tokens.
    #[inline]
    pub fn non_trivia(self) -> NonTrivia<'a> {
        NonTrivia { inner: self }
    }

    /// Advances by one token, returning `None` once EOF has been reached.
    pub fn next_token(&mut self) -> Option<Token> {
        if self.finished {
            return None;
        }
        if self.bytes.len() > u32::MAX as usize {
            self.pos = self.bytes.len();
            self.finished = true;
            return Some(Token {
                kind: TokenKind::Error(LexErrorKind::InputTooLarge),
                span: Span::new(0, floor_char_boundary(self.src, u32::MAX as usize) as u32),
            });
        }
        if self.pos >= self.bytes.len() {
            self.finished = true;
            return None;
        }

        let start = self.pos;
        let (kind, end) = self.scan_one(start);
        self.pos = end;
        if self.pos >= self.bytes.len() {
            self.finished = true;
        }

        Some(Token {
            kind,
            span: Span::new(start as u32, end as u32),
        })
    }

    fn scan_one(&self, start: usize) -> (TokenKind, usize) {
        let bytes = self.bytes;
        let len = bytes.len();
        let b0 = bytes[start];

        // 1. Newlines (`\n`, `\r\n`, `\r`).
        if b0 == b'\n' {
            return (TokenKind::Newline, start + 1);
        }
        if b0 == b'\r' {
            let end = if bytes.get(start + 1) == Some(&b'\n') {
                start + 2
            } else {
                start + 1
            };
            return (TokenKind::Newline, end);
        }

        // 2. Non-newline whitespace.
        if let Some(ws_end) = self.scan_whitespace(start) {
            return (TokenKind::Whitespace, ws_end);
        }

        // 3. Comments (`--`, `//`, `/* ... */`).
        if b0 == b'-' && self.dialect.line_comment_dash_dash && bytes.get(start + 1) == Some(&b'-')
        {
            return (TokenKind::LineComment, self.scan_line_comment(start + 2));
        }
        if b0 == b'/' {
            if self.dialect.line_comment_slash_slash && bytes.get(start + 1) == Some(&b'/') {
                return (TokenKind::LineComment, self.scan_line_comment(start + 2));
            }
            if bytes.get(start + 1) == Some(&b'*') {
                return self.scan_block_comment(start);
            }
        }

        // 4. Prefixed SQL string / identifier literals (`E'...'`, `U&'...'`, `U&"..."`, `B'...'`, `X'...'`, `N'...'`).
        if self.dialect.sql_prefixed_literals
            && let Some(res) = self.try_scan_prefixed_literal(start)
        {
            return res;
        }

        // 5. Unquoted identifiers (must precede `$` check when `dollar_in_ident_cont` is enabled
        //    so `x$$` stays a single identifier rather than opening a dollar quote).
        if self.is_ident_start(start) {
            let end = self.scan_ident(start);
            return (TokenKind::Ident, end);
        }

        // 6. Dollar-quoted strings, `$name` / `$1` parameters, and bare `$`.
        if b0 == b'$' {
            return self.scan_dollar(start);
        }

        // 7. Single-quoted string `'...'`.
        if b0 == b'\'' {
            return self.scan_quoted(
                start + 1,
                b'\'',
                self.dialect.single_quote_backslash_escape,
                self.dialect.single_quote_doubled_escape,
                TokenKind::StringLit,
                LexErrorKind::UnterminatedString,
            );
        }

        // 8. Double-quoted token `"..."`.
        if b0 == b'"' {
            return match self.dialect.double_quote_mode {
                DoubleQuoteMode::SqlQuotedIdent => self.scan_quoted(
                    start + 1,
                    b'"',
                    false,
                    true,
                    TokenKind::QuotedIdent,
                    LexErrorKind::UnterminatedQuotedIdent,
                ),
                DoubleQuoteMode::CypherStringBackslash => self.scan_quoted(
                    start + 1,
                    b'"',
                    true,
                    false,
                    TokenKind::StringLit,
                    LexErrorKind::UnterminatedString,
                ),
                DoubleQuoteMode::CypherStringBackslashOrDoubled => self.scan_quoted(
                    start + 1,
                    b'"',
                    true,
                    true,
                    TokenKind::StringLit,
                    LexErrorKind::UnterminatedString,
                ),
            };
        }

        // 9. Backtick-quoted identifier `` `...` ``.
        if b0 == b'`' {
            return match self.dialect.backtick_mode {
                BacktickMode::Disabled => (TokenKind::Symbol, start + 1),
                BacktickMode::DoubledEscape => self.scan_quoted(
                    start + 1,
                    b'`',
                    false,
                    true,
                    TokenKind::QuotedIdent,
                    LexErrorKind::UnterminatedQuotedIdent,
                ),
                BacktickMode::NoEscape => self.scan_quoted(
                    start + 1,
                    b'`',
                    false,
                    false,
                    TokenKind::QuotedIdent,
                    LexErrorKind::UnterminatedQuotedIdent,
                ),
            };
        }

        // 10. Numbers (`IntLit` / `FloatLit`), including `.5` vs `..` vs `.`.
        if b0.is_ascii_digit() {
            return self.scan_number(start);
        }
        if b0 == b'.' {
            if bytes.get(start + 1) == Some(&b'.') {
                return (TokenKind::DotDot, start + 2);
            }
            if bytes.get(start + 1).is_some_and(u8::is_ascii_digit) {
                return self.scan_fraction_or_exp(start + 1, true);
            }
            return (TokenKind::Dot, start + 1);
        }

        // 11. Punctuation & operators.
        let b1 = bytes.get(start + 1).copied();
        match (b0, b1) {
            (b'(', _) => (TokenKind::LParen, start + 1),
            (b')', _) => (TokenKind::RParen, start + 1),
            (b'[', _) => (TokenKind::LBracket, start + 1),
            (b']', _) => (TokenKind::RBracket, start + 1),
            (b'{', _) => (TokenKind::LBrace, start + 1),
            (b'}', _) => (TokenKind::RBrace, start + 1),
            (b',', _) => (TokenKind::Comma, start + 1),
            (b';', _) => (TokenKind::Semicolon, start + 1),
            (b':', Some(b':')) => (TokenKind::ColonColon, start + 2),
            (b':', Some(b'=')) => (TokenKind::ColonEq, start + 2),
            (b':', _) => (TokenKind::Colon, start + 1),
            (b'+', Some(b'=')) => (TokenKind::PlusEq, start + 2),
            (b'+', _) => (TokenKind::Plus, start + 1),
            (b'-', Some(b'>')) => (TokenKind::ArrowRight, start + 2),
            (b'-', _) => (TokenKind::Minus, start + 1),
            (b'*', _) => (TokenKind::Star, start + 1),
            (b'/', _) => (TokenKind::Slash, start + 1),
            (b'%', Some(b's')) if self.dialect.age_percent_placeholder => {
                (TokenKind::AgeParamPlaceholder, start + 2)
            }
            (b'%', _) => (TokenKind::Percent, start + 1),
            (b'^', _) => (TokenKind::Caret, start + 1),
            (b'|', Some(b'|')) => (TokenKind::PipePipe, start + 2),
            (b'|', _) => (TokenKind::Pipe, start + 1),
            (b'&', Some(b'&')) => (TokenKind::AmpAmp, start + 2),
            (b'&', _) => (TokenKind::Amp, start + 1),
            (b'!', Some(b'=')) => (TokenKind::BangEq, start + 2),
            (b'!', _) => (TokenKind::Bang, start + 1),
            (b'=', Some(b'~')) => (TokenKind::EqTilde, start + 2),
            (b'=', _) => (TokenKind::Eq, start + 1),
            (b'<', Some(b'-')) => (TokenKind::ArrowLeft, start + 2),
            (b'<', Some(b'=')) => (TokenKind::LtEq, start + 2),
            (b'<', Some(b'>')) => (TokenKind::LtGt, start + 2),
            (b'<', _) => (TokenKind::Lt, start + 1),
            (b'>', Some(b'=')) => (TokenKind::GtEq, start + 2),
            (b'>', _) => (TokenKind::Gt, start + 1),
            (b'~', _) => (TokenKind::Tilde, start + 1),
            (b'?', _) => (TokenKind::Question, start + 1),
            (b'@', _) => (TokenKind::At, start + 1),
            _ => {
                let end = if b0 < 0x80 {
                    start + 1
                } else {
                    (start + self.char_len_at(start)).min(len)
                };
                (TokenKind::Symbol, end)
            }
        }
    }

    #[inline]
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
            WhitespaceMode::Unicode
            | WhitespaceMode::UnicodeNoControls
            | WhitespaceMode::MemgraphUnicode => {
                let mode = self.dialect.whitespace_mode;
                let mut i = start;
                while i < len {
                    let b = bytes[i];
                    if b == b'\n' || b == b'\r' {
                        break;
                    }
                    if b < 0x80 {
                        if b == b' ' || b == b'\t' || b == 0x0B || b == 0x0C {
                            i += 1;
                            continue;
                        }
                        if matches!(
                            mode,
                            WhitespaceMode::Unicode | WhitespaceMode::MemgraphUnicode
                        ) && (0x1C..=0x1F).contains(&b)
                        {
                            i += 1;
                            continue;
                        }
                        break;
                    }
                    if let Some(ch) = self.src[i..].chars().next()
                        && mode.is_unicode_whitespace(ch)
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

    fn scan_block_comment(&self, start: usize) -> (TokenKind, usize) {
        let bytes = self.bytes;
        let len = bytes.len();
        let allow_nest = self.dialect.nested_block_comments;
        let mut depth = 1usize;
        let mut nested = false;
        let mut i = start + 2;

        while i < len {
            if allow_nest && bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                depth += 1;
                nested = true;
                i += 2;
            } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return (TokenKind::BlockComment { nested }, i);
                }
            } else {
                i += 1;
            }
        }

        (
            TokenKind::Error(LexErrorKind::UnterminatedBlockComment),
            len,
        )
    }

    fn try_scan_prefixed_literal(&self, start: usize) -> Option<(TokenKind, usize)> {
        let bytes = self.bytes;
        let b0 = bytes[start];
        let b1 = bytes.get(start + 1).copied();
        match (b0, b1) {
            (b'E' | b'e', Some(b'\'')) => Some(self.scan_quoted(
                start + 2,
                b'\'',
                true,
                true,
                TokenKind::EscapeStringLit,
                LexErrorKind::UnterminatedString,
            )),
            (b'U' | b'u', Some(b'&')) => match bytes.get(start + 2).copied() {
                Some(b'\'') => Some(self.scan_quoted(
                    start + 3,
                    b'\'',
                    false,
                    true,
                    TokenKind::UnicodeStringLit,
                    LexErrorKind::UnterminatedString,
                )),
                Some(b'"') => Some(self.scan_quoted(
                    start + 3,
                    b'"',
                    false,
                    true,
                    TokenKind::QuotedIdent,
                    LexErrorKind::UnterminatedQuotedIdent,
                )),
                _ => None,
            },
            (b'B' | b'b', Some(b'\'')) => Some(self.scan_quoted(
                start + 2,
                b'\'',
                false,
                true,
                TokenKind::BitStringLit,
                LexErrorKind::UnterminatedString,
            )),
            (b'X' | b'x', Some(b'\'')) => Some(self.scan_quoted(
                start + 2,
                b'\'',
                false,
                true,
                TokenKind::HexStringLit,
                LexErrorKind::UnterminatedString,
            )),
            (b'N' | b'n', Some(b'\'')) => Some(self.scan_quoted(
                start + 2,
                b'\'',
                self.dialect.single_quote_backslash_escape,
                true,
                TokenKind::NationalStringLit,
                LexErrorKind::UnterminatedString,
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
        ok_kind: TokenKind,
        err_kind: LexErrorKind,
    ) -> (TokenKind, usize) {
        let bytes = self.bytes;
        let len = bytes.len();

        while i < len {
            let b = bytes[i];
            if allow_backslash && b == b'\\' {
                if i + 1 < len {
                    i += 1 + self.char_len_at(i + 1);
                    continue;
                }
                return (TokenKind::Error(err_kind), len);
            }
            if b == quote {
                if allow_doubled && bytes.get(i + 1) == Some(&quote) {
                    i += 2;
                    continue;
                }
                return (ok_kind, i + 1);
            }
            i += 1;
        }

        (TokenKind::Error(err_kind), len)
    }

    #[inline]
    fn is_ident_start(&self, pos: usize) -> bool {
        let b = self.bytes[pos];
        if b < 0x80 {
            return b.is_ascii_alphabetic() || b == b'_';
        }
        if !self.dialect.high_bytes_in_ident {
            return false;
        }
        match self.dialect.whitespace_mode {
            WhitespaceMode::Unicode
            | WhitespaceMode::UnicodeNoControls
            | WhitespaceMode::MemgraphUnicode => self.src[pos..]
                .chars()
                .next()
                .is_some_and(|c| !self.dialect.whitespace_mode.is_unicode_whitespace(c)),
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
        let mode = self.dialect.whitespace_mode;
        let unicode_ws = matches!(
            mode,
            WhitespaceMode::Unicode
                | WhitespaceMode::UnicodeNoControls
                | WhitespaceMode::MemgraphUnicode
        );
        let duckdb_ws = mode == WhitespaceMode::DuckDb;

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
                    && !mode.is_unicode_whitespace(ch)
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

    fn scan_dollar(&self, start: usize) -> (TokenKind, usize) {
        let bytes = self.bytes;
        let len = bytes.len();

        if self.dialect.dollar_quotes
            && let Some(tag_end) =
                parse_dollar_quote_tag(bytes, start, self.dialect.high_bytes_in_ident)
        {
            // `next_token` rejects inputs longer than `u32::MAX`, so the tag
            // length always fits in `u32`.
            let tag_len = (tag_end - start) as u32;
            let tag_len_usize = tag_len as usize;
            let tag = &bytes[start..tag_end];
            let mut scan = tag_end;
            while scan + tag_len_usize <= len {
                if &bytes[scan..scan + tag_len_usize] == tag {
                    return (TokenKind::DollarStringLit { tag_len }, scan + tag_len_usize);
                }
                scan += 1;
            }
            return (TokenKind::Error(LexErrorKind::UnterminatedDollarQuote), len);
        }

        let Some(&next) = bytes.get(start + 1) else {
            return (TokenKind::Dollar, start + 1);
        };

        if self.dialect.param_backtick_names && next == b'`' {
            let allow_doubled = self.dialect.backtick_mode == BacktickMode::DoubledEscape;
            return self.scan_quoted(
                start + 2,
                b'`',
                false,
                allow_doubled,
                TokenKind::NamedParam,
                LexErrorKind::UnterminatedQuotedIdent,
            );
        }

        if next.is_ascii_digit() {
            if self.dialect.dollar_digit_is_named {
                return (TokenKind::NamedParam, self.scan_param_ident(start + 1));
            }
            let mut i = start + 2;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            return (TokenKind::PositionalParam, i);
        }

        if self.is_ident_start(start + 1) {
            let end = self.scan_param_ident(start + 1);
            return (TokenKind::NamedParam, end);
        }

        (TokenKind::Dollar, start + 1)
    }

    fn scan_param_ident(&self, start: usize) -> usize {
        let bytes = self.bytes;
        let len = bytes.len();
        let high_bytes = self.dialect.high_bytes_in_ident;
        let mode = self.dialect.whitespace_mode;
        let unicode_ws = matches!(
            mode,
            WhitespaceMode::Unicode
                | WhitespaceMode::UnicodeNoControls
                | WhitespaceMode::MemgraphUnicode
        );
        let duckdb_ws = mode == WhitespaceMode::DuckDb;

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
                    && !mode.is_unicode_whitespace(ch)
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

    fn scan_number(&self, start: usize) -> (TokenKind, usize) {
        let bytes = self.bytes;
        let len = bytes.len();

        // Check `0x...`, `0o...`, `0b...` integer literals.
        if bytes[start] == b'0' && start + 2 < len {
            match bytes[start + 1] {
                b'x' | b'X' if bytes[start + 2].is_ascii_hexdigit() => {
                    let mut i = start + 3;
                    while i < len && bytes[i].is_ascii_hexdigit() {
                        i += 1;
                    }
                    return (TokenKind::IntLit, i);
                }
                b'o' | b'O' if matches!(bytes[start + 2], b'0'..=b'7') => {
                    let mut i = start + 3;
                    while i < len && matches!(bytes[i], b'0'..=b'7') {
                        i += 1;
                    }
                    return (TokenKind::IntLit, i);
                }
                b'b' | b'B' if matches!(bytes[start + 2], b'0' | b'1') => {
                    let mut i = start + 3;
                    while i < len && matches!(bytes[i], b'0' | b'1') {
                        i += 1;
                    }
                    return (TokenKind::IntLit, i);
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

    fn scan_fraction_or_exp(&self, mut i: usize, mut is_float: bool) -> (TokenKind, usize) {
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
                is_float = true;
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
            is_float = true;
            i += 1;
            if matches!(bytes.get(i), Some(b'+' | b'-')) {
                i += 1;
            }
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
        }

        let kind = if is_float {
            TokenKind::FloatLit
        } else {
            TokenKind::IntLit
        };
        (kind, i)
    }

    #[inline]
    fn has_exponent_digits(&self, exp_pos: usize) -> bool {
        let bytes = self.bytes;
        match bytes.get(exp_pos + 1) {
            Some(b) if b.is_ascii_digit() => true,
            Some(b'+' | b'-') => bytes.get(exp_pos + 2).is_some_and(u8::is_ascii_digit),
            _ => false,
        }
    }
}

impl Iterator for Lexer<'_> {
    type Item = Token;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.next_token()
    }
}

impl FusedIterator for Lexer<'_> {}

/// Iterator adapter over [`Lexer`] that skips trivia tokens.
#[derive(Debug, Clone)]
pub struct NonTrivia<'a> {
    inner: Lexer<'a>,
}

impl<'a> NonTrivia<'a> {
    /// Returns the underlying lexer's current byte offset.
    #[inline]
    pub const fn position(&self) -> usize {
        self.inner.position()
    }

    /// Returns the original source slice being lexed.
    #[inline]
    pub const fn source(&self) -> &'a str {
        self.inner.source()
    }
}

impl Iterator for NonTrivia<'_> {
    type Item = Token;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.find(|&tok| !tok.is_trivia())
    }
}

impl FusedIterator for NonTrivia<'_> {}

#[inline]
pub(crate) fn floor_char_boundary(src: &str, offset: usize) -> usize {
    let mut idx = offset.min(src.len());
    while idx > 0 && !src.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// DuckDB whitespace beyond ASCII space, `\t`, `\v`, and `\f`.
///
/// Verified by `tests/duckdb_whitespace_sweep.py`, which sweeps every `Cf`,
/// `Zs`, `Zl`, `Zp`, and `Cc` code point against the embedded engine.
#[inline]
fn is_duckdb_whitespace(ch: char) -> bool {
    matches!(
        ch,
        '\u{00A0}' | '\u{2000}'
            ..='\u{200B}' | '\u{202F}' | '\u{205F}' | '\u{2060}' | '\u{3000}' | '\u{FEFF}'
    )
}

#[inline]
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

/// Returns `true` when `tag` is a valid PostgreSQL dollar-quote delimiter (`$$` or `$ident$`).
///
/// Supports non-ASCII UTF-8 tag bytes matching PostgreSQL's scanner.
#[inline]
pub fn is_pg_dollar_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    parse_dollar_quote_tag(bytes, 0, true) == Some(bytes.len())
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "alloc")]
    use super::Lexer;
    use super::floor_char_boundary;
    #[cfg(feature = "alloc")]
    use crate::dialect::DialectConfig;
    #[cfg(feature = "alloc")]
    use crate::token::{LexErrorKind, TokenKind};
    #[cfg(feature = "alloc")]
    extern crate std;
    #[cfg(feature = "alloc")]
    use alloc::{format, vec, vec::Vec};
    #[cfg(feature = "alloc")]
    use std::println;

    #[test]
    fn floor_char_boundary_snaps_mid_character_offsets() {
        let src = "aé";
        assert_eq!(floor_char_boundary(src, 0), 0);
        assert_eq!(floor_char_boundary(src, 1), 1);
        assert_eq!(floor_char_boundary(src, 2), 1);
        assert_eq!(floor_char_boundary(src, 3), 3);
        assert_eq!(floor_char_boundary(src, 99), 3);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn national_string_literals_follow_single_quote_backslash_escape() {
        // scs=off: the backslash escapes the quote, so the literal stays open
        // until the final quote.
        let scs_off: Vec<_> = Lexer::new("N'a\\'b'", DialectConfig::SQL_POSTGRES_SCS_OFF)
            .map(|token| token.kind)
            .collect();
        assert_eq!(scs_off, vec![TokenKind::NationalStringLit]);

        // scs=on: the backslash is literal, the quote after it closes the
        // literal, and the trailing `b'` is an unterminated bit-string literal.
        let scs_on: Vec<_> = Lexer::new("N'a\\'b'", DialectConfig::SQL_POSTGRES)
            .map(|token| token.kind)
            .collect();
        assert_eq!(scs_on.len(), 2, "{scs_on:?}");
        assert_eq!(scs_on[0], TokenKind::NationalStringLit);
        assert!(
            matches!(
                scs_on[1],
                TokenKind::Error(LexErrorKind::UnterminatedString)
            ),
            "{scs_on:?}"
        );

        // A semicolon inside the escaped quote stays inside the literal on scs=off.
        let scs_off_semicolon: Vec<_> =
            Lexer::new("N'a\\';b'", DialectConfig::SQL_POSTGRES_SCS_OFF)
                .map(|token| token.kind)
                .collect();
        assert_eq!(scs_off_semicolon, vec![TokenKind::NationalStringLit]);
    }

    #[cfg(feature = "alloc")]
    #[test]
    fn unicode_whitespace_modes_match_engine_sweeps() {
        fn kinds(src: &str, dialect: DialectConfig) -> Vec<TokenKind> {
            Lexer::new(src, dialect).map(|token| token.kind).collect()
        }
        let separators = "MATCH\u{1c}(n)";
        for dialect in [
            DialectConfig::CYPHER_NEO4J,
            DialectConfig::CYPHER_MEMGRAPH,
            DialectConfig::ISO_GQL,
        ] {
            assert_eq!(
                kinds(separators, dialect),
                vec![
                    TokenKind::Ident,
                    TokenKind::Whitespace,
                    TokenKind::LParen,
                    TokenKind::Ident,
                    TokenKind::RParen
                ]
            );
        }
        let relate = kinds(separators, DialectConfig::CYPHER_RELATE);
        assert!(!relate.contains(&TokenKind::Whitespace), "{relate:?}");

        let mongolian = "MATCH\u{180e}(n)";
        assert_eq!(
            kinds(mongolian, DialectConfig::CYPHER_MEMGRAPH),
            vec![
                TokenKind::Ident,
                TokenKind::Whitespace,
                TokenKind::LParen,
                TokenKind::Ident,
                TokenKind::RParen
            ]
        );
        assert!(!kinds(mongolian, DialectConfig::CYPHER_NEO4J).contains(&TokenKind::Whitespace));
        assert!(!kinds(mongolian, DialectConfig::CYPHER_RELATE).contains(&TokenKind::Whitespace));

        let nel = "MATCH\u{0085}(n)";
        assert!(kinds(nel, DialectConfig::CYPHER_NEO4J).contains(&TokenKind::Whitespace));
        assert!(kinds(nel, DialectConfig::CYPHER_RELATE).contains(&TokenKind::Whitespace));
        assert!(!kinds(nel, DialectConfig::CYPHER_MEMGRAPH).contains(&TokenKind::Whitespace));

        let cr_comment = "// comment\rRETURN 1";
        let falkor = kinds(cr_comment, DialectConfig::CYPHER_FALKORDB);
        assert_eq!(falkor, vec![TokenKind::LineComment]);
        let neo4j = kinds(cr_comment, DialectConfig::CYPHER_NEO4J);
        assert!(neo4j.contains(&TokenKind::Ident));
    }

    #[cfg(feature = "alloc")]
    #[test]
    #[ignore = "invoked by tests/duckdb_whitespace_sweep.py"]
    fn duckdb_whitespace_dump() {
        for cp in 0..=0x10FFFF {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let input = format!("DROP{ch}TABLE");
            let kinds: Vec<TokenKind> = Lexer::new(&input, DialectConfig::SQL_DUCKDB)
                .map(|token| token.kind)
                .collect();
            let separates = kinds.len() == 3
                && kinds[0] == TokenKind::Ident
                && kinds[2] == TokenKind::Ident
                && matches!(kinds[1], TokenKind::Whitespace | TokenKind::Newline);
            if separates {
                println!("DUCKDB_WS U+{cp:04X}");
            }
        }
    }
}
