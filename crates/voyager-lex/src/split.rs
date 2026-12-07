use core::iter::FusedIterator;

use crate::dialect::DialectConfig;
use crate::lexer::{Lexer, floor_char_boundary};
use crate::token::{Span, TokenKind};

/// Byte span of a single top-level statement produced by [`split_statements`].
///
/// The span starts at the end of the previous top-level `;` (or byte `0`), so
/// it includes the leading trivia of the statement, and it excludes the
/// terminating `;` itself. See [`split_statements`] for the empty-segment contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub struct StatementSpan {
    /// Byte span covering the statement segment (excluding any trailing `;`).
    pub span: Span,
    /// Whether the statement contains at least one non-trivia token (excluding `;`).
    pub has_code: bool,
    /// Whether a lexical error token occurred inside this statement.
    pub has_error: bool,
    /// Whether this statement was terminated by a top-level `;`.
    pub terminated_by_semicolon: bool,
}

impl StatementSpan {
    /// Returns the source slice covered by this statement span.
    #[inline]
    pub fn text(self, src: &str) -> &str {
        self.span.text(src)
    }
}

/// Zero-copy iterator splitting a query script into top-level [`StatementSpan`] segments.
#[derive(Debug, Clone)]
pub struct StatementSplitter<'a> {
    lexer: Lexer<'a>,
    src_len: usize,
    stmt_start: usize,
    has_code: bool,
    has_error: bool,
    done: bool,
}

impl<'a> StatementSplitter<'a> {
    fn new(src: &'a str, dialect: DialectConfig) -> Self {
        Self {
            lexer: Lexer::new(src, dialect),
            src_len: src.len(),
            stmt_start: 0,
            has_code: false,
            has_error: false,
            done: src.is_empty(),
        }
    }
}

impl Iterator for StatementSplitter<'_> {
    type Item = StatementSpan;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        for tok in &mut self.lexer {
            if matches!(tok.kind, TokenKind::Semicolon) {
                let item = StatementSpan {
                    span: Span::new(self.stmt_start as u32, tok.span.start),
                    has_code: self.has_code,
                    has_error: self.has_error,
                    terminated_by_semicolon: true,
                };
                self.stmt_start = tok.span.end as usize;
                self.has_code = false;
                self.has_error = false;
                return Some(item);
            }
            if tok.is_error() {
                self.has_error = true;
                self.has_code = true;
            } else if !tok.is_trivia() {
                self.has_code = true;
            }
        }

        self.done = true;
        if self.has_code || self.has_error {
            let src = self.lexer.source();
            let end = floor_char_boundary(src, self.src_len.min(u32::MAX as usize));
            let start = self.stmt_start.min(end);
            return Some(StatementSpan {
                span: Span::new(start as u32, end as u32),
                has_code: self.has_code,
                has_error: self.has_error,
                terminated_by_semicolon: false,
            });
        }

        None
    }
}

impl FusedIterator for StatementSplitter<'_> {}

/// Splits `src` into top-level statement spans using `dialect` lexical rules.
///
/// Semicolons inside comments, quoted strings, quoted identifiers, and
/// dollar-quoted strings are ignored. Unterminated constructs propagate
/// `has_error = true` so callers can fail closed.
///
/// # Empty segments
///
/// Every top-level `;` yields a segment, including empty and trivia-only ones
/// (`has_code == false`). Consequently `;SELECT 1` yields an empty segment
/// followed by `SELECT 1`, and `;;` yields two empty segments. A trailing `;`
/// does **not** yield an extra empty final segment, so `SELECT 1;` yields one
/// segment. Callers that ask "is this exactly one statement?" or count
/// statements must filter on `has_code`; a bare `count() > 1` rejects
/// `;SELECT 1` and counts comments as statements.
///
/// The segment span includes leading trivia up to the previous `;` and
/// excludes the terminating `;`. Statements containing a lexical error are
/// returned with `has_error = true` and `has_code = true`.
#[inline]
pub fn split_statements(src: &str, dialect: DialectConfig) -> StatementSplitter<'_> {
    StatementSplitter::new(src, dialect)
}
