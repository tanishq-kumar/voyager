/// Whitespace recognition rules per database engine.
///
/// `\n` and `\r` are always emitted as [`TokenKind::Newline`](crate::TokenKind::Newline)
/// before this mode is consulted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WhitespaceMode {
    /// `' '`, `\t`, `\x0b` (`\v`), and `\x0c` (`\f`); non-ASCII bytes are not whitespace.
    ///
    /// Matches PostgreSQL and Apache AGE SQL scanners.
    PostgresAscii,
    /// `' '` and `\t` only (`\v`, `\f`, and NBSP are rejected as symbols).
    ///
    /// Matches FalkorDB.
    AsciiBasic,
    /// Unicode `White_Space` according to `char::is_whitespace` plus ASCII
    /// `U+001C`–`U+001F`: `\t` through `\r`, `' '`, `\u{001C}`–`\u{001F}`,
    /// `\u{00A0}`, `\u{1680}`, `\u{2000}`–`\u{200A}`, `\u{2028}`, `\u{2029}`,
    /// `\u{202F}`, `\u{205F}`, and `\u{3000}`.
    ///
    /// This is an approximation of Neo4j 5/25 and ISO GQL. Both versions treat
    /// U+001C–U+001F as whitespace. Neo4j 5.26 rejects U+0085 (NEL) while
    /// Neo4j 2026.04 accepts it; this mode accepts NEL, so it matches 2026.04
    /// and fails closed on 5.26 (the server rejects the input). Both directions
    /// are separators, never identifier bytes.
    Unicode,
    /// Unicode `White_Space` according to `char::is_whitespace`, excluding the
    /// ASCII separators `U+001C`–`U+001F`.
    ///
    /// Matches embedded Relate 1.0.1 (`tests/relate_whitespace_sweep.py`): it
    /// accepts the 25 Unicode white-space characters including U+0085 and
    /// rejects U+001C–U+001F and U+180E.
    UnicodeNoControls,
    /// Memgraph 3.14 openCypher whitespace: Unicode `White_Space` plus ASCII
    /// `U+001C`–`U+001F` and U+180E, excluding U+0085 (NEL).
    ///
    /// Pinned by `tests/memgraph_whitespace_sweep.py` (U+000D is skipped there
    /// because Memgraph crashes on a bare carriage return).
    MemgraphUnicode,
    /// The DuckDB whitespace set: `' '`, `\t`, `\v`, `\f`, `\u{00A0}`,
    /// `\u{2000}`–`\u{200B}`, `\u{202F}`, `\u{205F}`, `\u{2060}` (WORD JOINER),
    /// `\u{3000}`, and `\u{FEFF}`.
    ///
    /// Matches DuckDB 2.0.1 and deliberately excludes OGHAM, U+180E, NEL,
    /// U+2028/U+2029, and U+001C–U+001F, which DuckDB rejects. The completeness
    /// check is `tests/duckdb_whitespace_sweep.py`, which sweeps every `Cf`,
    /// `Zs`, `Zl`, `Zp`, and `Cc` code point against the embedded engine and
    /// compares the result with `is_duckdb_whitespace`.
    DuckDb,
}

/// Double-quoted token rules (`"..."`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DoubleQuoteMode {
    /// SQL (`"..."` is a [`TokenKind::QuotedIdent`](crate::TokenKind::QuotedIdent), escaped only by `""`).
    SqlQuotedIdent,
    /// Neo4j, Memgraph, FalkorDB (`"..."` is a [`TokenKind::StringLit`](crate::TokenKind::StringLit), escaped only by `\"`).
    CypherStringBackslash,
    /// Apache AGE `cypher()` body (`"..."` is a [`TokenKind::StringLit`](crate::TokenKind::StringLit), escaped by `\"` and `""`).
    CypherStringBackslashOrDoubled,
}

/// Backtick-quoted identifier rules (`` `...` ``).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BacktickMode {
    /// Backticks are not quoted identifiers (emitted as [`TokenKind::Symbol`](crate::TokenKind::Symbol)).
    Disabled,
    /// Neo4j, Apache AGE, ISO GQL, and DuckDB: `` `...` `` is a [`TokenKind::QuotedIdent`](crate::TokenKind::QuotedIdent), escaped by `` `` ``.
    DoubledEscape,
    /// FalkorDB: `` `...` `` is a [`TokenKind::QuotedIdent`](crate::TokenKind::QuotedIdent) with no internal escape.
    NoEscape,
}

/// Dialect parameters governing lexical tokenization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct DialectConfig {
    /// Whether `--` starts a line comment.
    pub line_comment_dash_dash: bool,
    /// Whether `//` starts a line comment.
    pub line_comment_slash_slash: bool,
    /// Whether bare `\r` terminates a line comment (`false` on FalkorDB).
    pub line_comment_ends_at_cr: bool,
    /// Whether `/* ... */` block comments nest (`true` in SQL, `false` in Cypher/ISO GQL).
    pub nested_block_comments: bool,
    /// Whether `$$...$$` and `$tag$...$tag$` dollar-quoted strings are recognized.
    pub dollar_quotes: bool,
    /// Whether `$` can continue an unquoted identifier (e.g. PostgreSQL `x$$`).
    pub dollar_in_ident_cont: bool,
    /// Whether non-ASCII bytes (`>= 0x80`) start and continue unquoted identifiers (and dollar tags).
    pub high_bytes_in_ident: bool,
    /// Whether `\` escapes inside plain `'...'` literals (`false` for PostgreSQL `scs = on`).
    pub single_quote_backslash_escape: bool,
    /// Whether `''` escapes inside plain `'...'` literals (`true` for SQL and AGE `cypher()`).
    pub single_quote_doubled_escape: bool,
    /// Whether SQL prefixed literals (`E'...'`, `U&'...'`, `U&"..."`, `B'...'`, `X'...'`, `N'...'`) are recognized.
    pub sql_prefixed_literals: bool,
    /// Whether `%s` is emitted as [`TokenKind::AgeParamPlaceholder`](crate::TokenKind::AgeParamPlaceholder).
    pub age_percent_placeholder: bool,
    /// Whether `$` followed by ASCII digits is a named parameter (`$1`) rather than [`TokenKind::PositionalParam`](crate::TokenKind::PositionalParam).
    pub dollar_digit_is_named: bool,
    /// Whether `$` followed by a backtick-quoted name (`` $`a b` ``) is a [`TokenKind::NamedParam`](crate::TokenKind::NamedParam).
    pub param_backtick_names: bool,
    /// Behaviour for `"..."` tokens.
    pub double_quote_mode: DoubleQuoteMode,
    /// Behaviour for `` `...` `` tokens.
    pub backtick_mode: BacktickMode,
    /// Whitespace classification rules.
    pub whitespace_mode: WhitespaceMode,
}

impl DialectConfig {
    /// PostgreSQL (`standard_conforming_strings = on`), including PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build).
    pub const SQL_POSTGRES: Self = Self {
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
        age_percent_placeholder: false,
        dollar_digit_is_named: false,
        param_backtick_names: false,
        double_quote_mode: DoubleQuoteMode::SqlQuotedIdent,
        backtick_mode: BacktickMode::Disabled,
        whitespace_mode: WhitespaceMode::PostgresAscii,
    };

    /// PostgreSQL with `standard_conforming_strings = off` (PostgreSQL 18 / Apache AGE).
    pub const SQL_POSTGRES_SCS_OFF: Self = Self {
        single_quote_backslash_escape: true,
        ..Self::SQL_POSTGRES
    };

    /// PostgreSQL SQL/PGQ (experimental; lexically identical to [`Self::SQL_POSTGRES`]; tested against a PostgreSQL 19 Beta 1-3 build).
    pub const SQL_POSTGRES_PGQ: Self = Self::SQL_POSTGRES;

    /// DuckDB / DuckPGQ SQL dialect (`$` continues identifiers, DuckDB Unicode
    /// whitespace, and backtick identifiers with `` `` `` escaping).
    ///
    /// DuckDB positional parameters do not always end at the first non-digit:
    /// the server binds `SELECT $1_2` as parameter `12`, while this lexer emits
    /// `PositionalParam("$1")` followed by `Ident("_2")`. The divergence is
    /// harmless while DuckDB parameters are bound positionally.
    pub const SQL_DUCKDB: Self = Self {
        backtick_mode: BacktickMode::DoubledEscape,
        whitespace_mode: WhitespaceMode::DuckDb,
        ..Self::SQL_POSTGRES
    };

    /// Alias for [`Self::SQL_DUCKDB`].
    pub const SQL_DUCKPGQ: Self = Self::SQL_DUCKDB;

    /// Neo4j openCypher 5 / Cypher 25 dialect.
    pub const CYPHER_NEO4J: Self = Self {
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
        age_percent_placeholder: false,
        dollar_digit_is_named: true,
        param_backtick_names: true,
        double_quote_mode: DoubleQuoteMode::CypherStringBackslash,
        backtick_mode: BacktickMode::DoubledEscape,
        whitespace_mode: WhitespaceMode::Unicode,
    };

    /// Alias for [`Self::CYPHER_NEO4J`] (Neo4j 5).
    pub const CYPHER_NEO4J_5: Self = Self::CYPHER_NEO4J;

    /// Neo4j Cypher 25 (lexically identical to [`Self::CYPHER_NEO4J`]).
    pub const CYPHER_25: Self = Self::CYPHER_NEO4J;

    /// Memgraph 3.14 openCypher dialect (whitespace pinned by the live sweep).
    pub const CYPHER_MEMGRAPH: Self = Self {
        whitespace_mode: WhitespaceMode::MemgraphUnicode,
        ..Self::CYPHER_NEO4J
    };

    /// Embedded Relate openCypher dialect (whitespace/comments/quotes pinned by the embedded sweep).
    pub const CYPHER_RELATE: Self = Self {
        whitespace_mode: WhitespaceMode::UnicodeNoControls,
        ..Self::CYPHER_NEO4J
    };

    /// FalkorDB openCypher dialect (`//` ignores bare `\r`, no backtick escaping, basic ASCII whitespace).
    pub const CYPHER_FALKORDB: Self = Self {
        line_comment_ends_at_cr: false,
        high_bytes_in_ident: false,
        backtick_mode: BacktickMode::NoEscape,
        whitespace_mode: WhitespaceMode::AsciiBasic,
        ..Self::CYPHER_NEO4J
    };

    /// Apache AGE `cypher(...)` body dialect (accepts both `\'` and `''`, `\"` and `""`, `PostgresAscii` whitespace).
    pub const CYPHER_AGE_BODY: Self = Self {
        single_quote_doubled_escape: true,
        double_quote_mode: DoubleQuoteMode::CypherStringBackslashOrDoubled,
        whitespace_mode: WhitespaceMode::PostgresAscii,
        ..Self::CYPHER_NEO4J
    };

    /// ISO GQL dialect (supports both `--` and `//` line comments, `\'` and `''`, non-nested `/* */`).
    pub const ISO_GQL: Self = Self {
        line_comment_dash_dash: true,
        single_quote_doubled_escape: true,
        ..Self::CYPHER_NEO4J
    };

    /// Returns the PostgreSQL preset for the given `standard_conforming_strings` setting.
    #[inline]
    pub const fn sql_postgres(standard_conforming_strings: bool) -> Self {
        if standard_conforming_strings {
            Self::SQL_POSTGRES
        } else {
            Self::SQL_POSTGRES_SCS_OFF
        }
    }

    /// Returns the outer Apache AGE SQL preset (`%s` placeholder enabled) for the given `standard_conforming_strings` setting.
    #[inline]
    pub const fn sql_postgres_age(standard_conforming_strings: bool) -> Self {
        let mut cfg = Self::sql_postgres(standard_conforming_strings);
        cfg.age_percent_placeholder = true;
        cfg
    }
}
