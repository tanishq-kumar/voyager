use core::ops::Range;

/// Byte-offset span into the original `&str` (`start <= end <= u32::MAX`).
///
/// Both `start` and `end` are guaranteed to lie on UTF-8 character boundaries
/// of the source string passed to [`Lexer`](crate::Lexer).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    /// Inclusive starting byte offset.
    pub start: u32,
    /// Exclusive ending byte offset.
    pub end: u32,
}

impl Span {
    /// Creates a new [`Span`] from `start..end`.
    ///
    /// The caller must uphold `start <= end <= src.len()` and place both offsets
    /// on UTF-8 character boundaries of the source passed to
    /// [`Lexer`](crate::Lexer); otherwise [`Span::text`] panics while slicing
    /// `src`. The lexer and splitter always uphold this invariant.
    #[inline]
    pub const fn new(start: u32, end: u32) -> Self {
        Self { start, end }
    }

    /// Converts this span to a `core::ops::Range<usize>` for string slicing.
    #[inline]
    pub const fn as_range(self) -> Range<usize> {
        (self.start as usize)..(self.end as usize)
    }

    /// Returns the byte length of this span.
    ///
    /// An inverted span (`end < start`) saturates to `0` instead of panicking.
    #[inline]
    pub const fn len(self) -> usize {
        self.end.saturating_sub(self.start) as usize
    }

    /// Returns `true` when `start == end`.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.start == self.end
    }

    /// Returns the `&str` slice covered by this span in `src`.
    #[inline]
    pub fn text(self, src: &str) -> &str {
        &src[self.as_range()]
    }
}

/// A single lexed token carrying its [`TokenKind`] and byte [`Span`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token {
    /// Classification of the token.
    pub kind: TokenKind,
    /// Byte span of the token within the original source string.
    pub span: Span,
}

impl Token {
    /// Returns the exact source slice for this token.
    #[inline]
    pub fn text(self, src: &str) -> &str {
        self.span.text(src)
    }

    /// Returns `true` if this token is whitespace, newline, or comment trivia.
    #[inline]
    pub const fn is_trivia(self) -> bool {
        matches!(
            self.kind,
            TokenKind::Whitespace
                | TokenKind::Newline
                | TokenKind::LineComment
                | TokenKind::BlockComment { .. }
        )
    }

    /// Returns `true` if this token represents a lexical error.
    #[inline]
    pub const fn is_error(self) -> bool {
        matches!(self.kind, TokenKind::Error(_))
    }
}

/// Classification of a lexed token.
///
/// Keywords are emitted as [`TokenKind::Ident`] so callers can match them
/// case-insensitively without coupling lexer versions to grammar changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TokenKind {
    // --- Trivia ---
    /// Non-newline whitespace according to the active [`WhitespaceMode`](crate::WhitespaceMode).
    Whitespace,
    /// Line break (`\n`, `\r\n`, or `\r`).
    Newline,
    /// Single-line comment (`--...` or `//...`, excluding the trailing newline).
    LineComment,
    /// Block comment (`/* ... */`). `nested` is `true` when a nested `/*` was seen.
    BlockComment {
        /// Whether nested `/*` sequences were encountered inside the comment.
        nested: bool,
    },

    // --- Identifiers & Keywords ---
    /// Unquoted identifier or keyword.
    Ident,
    /// Quoted identifier: SQL `"..."` or `U&"..."`, or Cypher `` `...` ``.
    QuotedIdent,

    // --- Literals ---
    /// Integer literal (decimal, `0x...`, `0o...`, or `0b...`).
    IntLit,
    /// Floating-point or scientific-notation literal.
    FloatLit,
    /// Standard quoted string literal: SQL `'...'`, Cypher `'...'` or `"..."`.
    StringLit,
    /// PostgreSQL/DuckDB escape string literal: `E'...'` / `e'...'`.
    EscapeStringLit,
    /// PostgreSQL Unicode escape string literal: `U&'...'` / `u&'...'`.
    UnicodeStringLit,
    /// SQL bit-string literal: `B'...'` / `b'...'`.
    BitStringLit,
    /// SQL hex-string literal: `X'...'` / `x'...'`.
    HexStringLit,
    /// SQL national-character string literal: `N'...'` / `n'...'`.
    NationalStringLit,
    /// PostgreSQL/DuckDB dollar-quoted string literal (`$$...$$` or `$tag$...$tag$`).
    DollarStringLit {
        /// Byte length of the opening/closing `$tag$` delimiter (e.g. `2` for `$$`).
        tag_len: u32,
    },

    // --- Parameters ---
    /// Named parameter placeholder: `$name`.
    ///
    /// Cypher presets also emit this for digit-named and backtick-quoted names:
    /// `$1`, `$1abc`, `` $`a b` ``, and `` $`` ``. SQL presets emit `$1` as
    /// [`TokenKind::PositionalParam`] instead.
    NamedParam,
    /// Positional parameter placeholder: `$1`, `$2`, ...
    ///
    /// Emitted by SQL presets only; Cypher presets use
    /// [`TokenKind::NamedParam`] for `$1`.
    PositionalParam,
    /// Apache AGE outer SQL `%s` parameter placeholder.
    AgeParamPlaceholder,

    // --- Delimiters & Punctuation ---
    /// `(`
    LParen,
    /// `)`
    RParen,
    /// `[`
    LBracket,
    /// `]`
    RBracket,
    /// `{`
    LBrace,
    /// `}`
    RBrace,
    /// `,`
    Comma,
    /// `;`
    Semicolon,
    /// `.`
    Dot,
    /// `..`
    DotDot,
    /// `:`
    Colon,
    /// `::`
    ColonColon,
    /// `:=`
    ColonEq,

    // --- Operators ---
    /// `+`
    Plus,
    /// `+=`
    PlusEq,
    /// `-`
    Minus,
    /// `->`
    ArrowRight,
    /// `<-`
    ArrowLeft,
    /// `*`
    Star,
    /// `/`
    Slash,
    /// `%`
    Percent,
    /// `^`
    Caret,
    /// `|`
    Pipe,
    /// `||`
    PipePipe,
    /// `&`
    Amp,
    /// `&&`
    AmpAmp,
    /// `!`
    Bang,
    /// `!=`
    BangEq,
    /// `=`
    Eq,
    /// `=~`
    EqTilde,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `<>`
    LtGt,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `~`
    Tilde,
    /// `?`
    Question,
    /// `@`
    At,
    /// Bare `$` not starting a parameter or dollar-quoted string.
    Dollar,

    /// Any single unrecognized symbol or operator character (e.g. `#`).
    ///
    /// A server may reject this byte or assign it a different meaning, so
    /// callers building guardrails must treat `Symbol` as fail-closed too, not
    /// only [`TokenKind::Error`].
    Symbol,

    // --- Lexical Errors ---
    /// Lexical error (fail-closed) spanning to the failure boundary or EOF.
    Error(LexErrorKind),
}

/// Specific lexical error reported via [`TokenKind::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum LexErrorKind {
    /// Single- or double-quoted string literal reached EOF without closing.
    UnterminatedString,
    /// Quoted identifier (`"..."`, `U&"..."`, or `` `...` ``) reached EOF without closing.
    UnterminatedQuotedIdent,
    /// Dollar-quoted string (`$$...` or `$tag$...`) reached EOF without matching closing tag.
    UnterminatedDollarQuote,
    /// Block comment (`/* ...`) reached EOF without closing `*/`.
    UnterminatedBlockComment,
    /// Source length exceeds `u32::MAX` bytes.
    InputTooLarge,
}
