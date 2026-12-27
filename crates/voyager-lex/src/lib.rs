#![no_std]
#![forbid(unsafe_code)]
#![warn(missing_docs)]
#![cfg_attr(docsrs, feature(doc_cfg))]
#![doc = include_str!("../README.md")]
//!
//! ## Modules
//! - [`explain`]: Prefix unwrapping for `EXPLAIN`, `PROFILE` and `CYPHER <version>` headers.
#![cfg_attr(
    feature = "alloc",
    doc = "- [`pg_params`]: Shared PostgreSQL and Apache AGE placeholder rules and parameter messages."
)]
#![cfg_attr(
    feature = "alloc",
    doc = "- [`tokenize_vec`]: Collects a whole query's tokens into a `Vec<Token>`."
)]
//! - The lexer ([`Lexer`]), dialect presets ([`DialectConfig`]), statement splitter
//!   ([`split_statements`]) and token types are re-exported at the crate root.

#[cfg(feature = "alloc")]
extern crate alloc;

mod dialect;
pub mod explain;
mod lexer;
mod line_col;
#[cfg(feature = "alloc")]
#[cfg_attr(docsrs, doc(cfg(feature = "alloc")))]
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
#[cfg_attr(docsrs, doc(cfg(feature = "alloc")))]
pub fn tokenize_vec(src: &str, dialect: DialectConfig) -> alloc::vec::Vec<Token> {
    Lexer::new(src, dialect).collect()
}
