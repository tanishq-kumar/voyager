#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![doc = include_str!("../README.md")]

#[cfg(feature = "alloc")]
extern crate alloc;

mod dialect;
pub mod explain;
mod lexer;
mod line_col;
#[cfg(feature = "alloc")]
pub mod pg_params;
mod split;
mod token;

pub use dialect::{BacktickMode, DialectConfig, DoubleQuoteMode, WhitespaceMode};
pub use explain::{ExplainPrefix, unwrap_cypher_prefix, unwrap_sql_explain};
pub use lexer::{Lexer, NonTrivia, is_pg_dollar_tag};
pub use line_col::byte_offset_to_line_col;
pub use split::{StatementSpan, StatementSplitter, split_statements};
pub use token::{LexErrorKind, Span, Token, TokenKind};

/// Tokenizes the entire source string into a `Vec<Token>`.
///
/// Requires the `alloc` (or default `std`) feature.
#[cfg(feature = "alloc")]
pub fn tokenize_vec(src: &str, dialect: DialectConfig) -> alloc::vec::Vec<Token> {
    Lexer::new(src, dialect).collect()
}
