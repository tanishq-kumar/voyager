//! Flag-only lexical safety net and Unicode identifier anomaly checks.

use voyager_lex::{DialectConfig, Span, Token, TokenKind};

/// Unicode 17.0.0 `Default_Ignorable_Code_Point` ranges from `DerivedCoreProperties.txt`
/// (matching `unicode-ident` 1.0.24's Unicode 17.0.0 tables, with contiguous ranges merged).
const DEFAULT_IGNORABLE_RANGES: &[(char, char)] = &[
    ('\u{00AD}', '\u{00AD}'),
    ('\u{034F}', '\u{034F}'),
    ('\u{061C}', '\u{061C}'),
    ('\u{115F}', '\u{1160}'),
    ('\u{17B4}', '\u{17B5}'),
    ('\u{180B}', '\u{180F}'),
    ('\u{200B}', '\u{200F}'),
    ('\u{202A}', '\u{202E}'),
    ('\u{2060}', '\u{206F}'),
    ('\u{3164}', '\u{3164}'),
    ('\u{FE00}', '\u{FE0F}'),
    ('\u{FEFF}', '\u{FEFF}'),
    ('\u{FFA0}', '\u{FFA0}'),
    ('\u{FFF0}', '\u{FFF8}'),
    ('\u{1BCA0}', '\u{1BCA3}'),
    ('\u{1D173}', '\u{1D17A}'),
    ('\u{E0000}', '\u{E0FFF}'),
];

pub(crate) fn is_default_ignorable(ch: char) -> bool {
    if ch < '\u{00AD}' {
        return false;
    }
    DEFAULT_IGNORABLE_RANGES
        .binary_search_by(|&(start, end)| {
            if ch < start {
                std::cmp::Ordering::Greater
            } else if ch > end {
                std::cmp::Ordering::Less
            } else {
                std::cmp::Ordering::Equal
            }
        })
        .is_ok()
}

pub(crate) fn is_unicode_ident_char(ch: char) -> bool {
    // Reject every `Default_Ignorable_Code_Point` alongside non-`XID_Continue` characters so
    // invisible format/combining/filler code points cannot glue keywords inside unquoted tokens.
    unicode_ident::is_xid_continue(ch) && !is_default_ignorable(ch)
}

pub(crate) fn is_valid_unquoted_ident(word: &str, allow_dollar: bool) -> bool {
    if word.is_ascii() {
        return true;
    }
    let mut chars = word.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start =
        (unicode_ident::is_xid_start(first) || first == '_' || (allow_dollar && first == '$'))
            && !is_default_ignorable(first);
    valid_start && chars.all(|ch| is_unicode_ident_char(ch) || (allow_dollar && ch == '$'))
}

pub(crate) fn is_valid_named_param(text: &str) -> bool {
    if text.is_ascii() || text.starts_with("$`") {
        return true;
    }
    let rest = text.strip_prefix('$').unwrap_or(text);
    let mut chars = rest.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    let valid_start =
        (unicode_ident::is_xid_start(first) || first == '_' || first.is_ascii_digit())
            && !is_default_ignorable(first);
    valid_start && chars.all(is_unicode_ident_char)
}

pub(crate) fn span_is_ignored(span: Span, ignored_spans: &[Span]) -> bool {
    ignored_spans
        .iter()
        .any(|ignored| ignored.start <= span.start && span.end <= ignored.end)
}

pub(crate) fn token_has_lexical_anomaly(
    tok: Token,
    src: &str,
    dialect: DialectConfig,
    ignored_anomaly_spans: &[Span],
) -> bool {
    match tok.kind {
        TokenKind::Ident => {
            !is_valid_unquoted_ident(tok.text(src), dialect.dollar_in_ident_cont)
                && !span_is_ignored(tok.span, ignored_anomaly_spans)
        }
        TokenKind::NamedParam => {
            !is_valid_named_param(tok.text(src))
                && !span_is_ignored(tok.span, ignored_anomaly_spans)
        }
        _ => false,
    }
}

pub(crate) fn collect_cypher_backtick_spans(tokens: &[Token], src: &str) -> Vec<Span> {
    tokens
        .iter()
        .filter(|tok| {
            tok.kind == TokenKind::QuotedIdent
                || (tok.kind == TokenKind::NamedParam && tok.text(src).starts_with("$`"))
        })
        .map(|tok| tok.span)
        .collect()
}

pub(crate) fn collect_sql_dollar_spans(tokens: &[Token]) -> Vec<Span> {
    tokens
        .iter()
        .filter(|tok| matches!(tok.kind, TokenKind::DollarStringLit { .. }))
        .map(|tok| tok.span)
        .collect()
}

/// Returns `true` when `tokens` under a non-dollar-quoting dialect contains a numeric
/// literal immediately adjacent to `$` / `$name` (e.g. `SELECT 1$$INSERT ...$$`), so
/// classifiers fail closed instead of letting `$word` hide inside a `NamedParam`.
pub(crate) fn has_suspicious_dollar_adjacency(
    tokens: &[Token],
    dialect: DialectConfig,
    ignored_anomaly_spans: &[Span],
) -> bool {
    if dialect.dollar_quotes {
        return false;
    }
    tokens.windows(2).any(|pair| {
        let prev = pair[0];
        let curr = pair[1];
        prev.span.end == curr.span.start
            && matches!(prev.kind, TokenKind::IntLit | TokenKind::FloatLit)
            && matches!(curr.kind, TokenKind::Dollar | TokenKind::NamedParam)
            && !span_is_ignored(prev.span, ignored_anomaly_spans)
    })
}

/// Splits `text` into ASCII identifier/keyword subwords.
pub(crate) fn ascii_ident_subwords(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|s| !s.is_empty())
}

pub(crate) fn base_statement_word_subwords(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|s| !s.is_empty())
}

/// Clause words that the flag-only sub-word scan reports as destructive on their own.
pub(crate) const DESTRUCTIVE_CLAUSE_KEYWORDS: &[&str] = &["DELETE", "REMOVE", "DROP", "TRUNCATE"];

/// Returns `true` for a clause word that the flag-only sub-word scan reports as
/// destructive on its own.
pub(crate) fn is_destructive_clause_word(word: &str) -> bool {
    DESTRUCTIVE_CLAUSE_KEYWORDS
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_ignorable_table_is_sorted_disjoint_and_complete() {
        assert!(!DEFAULT_IGNORABLE_RANGES.is_empty());
        for pair in DEFAULT_IGNORABLE_RANGES {
            assert!(pair.0 <= pair.1, "inverted range: {pair:?}");
        }
        for win in DEFAULT_IGNORABLE_RANGES.windows(2) {
            let (_, prev_end) = win[0];
            let (next_start, _) = win[1];
            assert!(
                u32::from(prev_end) + 1 < u32::from(next_start),
                "ranges must be strictly sorted, disjoint, and merged: {:?} vs {:?}",
                win[0],
                win[1]
            );
        }

        let raw_table = include_str!("../../tests/data/unicode_17_0_0_default_ignorable.txt");
        let mut expected_ranges: Vec<(u32, u32)> = Vec::new();
        for line in raw_table.lines() {
            let trimmed = line.split('#').next().unwrap_or("").trim();
            if trimmed.is_empty() {
                continue;
            }
            let range_part = trimmed.split(';').next().expect("range column").trim();
            let (start, end) = match range_part.split_once("..") {
                Some((s, e)) => (
                    u32::from_str_radix(s.trim(), 16).expect("hex start"),
                    u32::from_str_radix(e.trim(), 16).expect("hex end"),
                ),
                None => {
                    let cp = u32::from_str_radix(range_part, 16).expect("hex code point");
                    (cp, cp)
                }
            };
            if let Some(prev) = expected_ranges.last_mut()
                && prev.1 + 1 == start
            {
                prev.1 = end;
            } else {
                expected_ranges.push((start, end));
            }
        }
        assert_eq!(DEFAULT_IGNORABLE_RANGES.len(), expected_ranges.len());
        for (&(start_ch, end_ch), &(req_start, req_end)) in
            DEFAULT_IGNORABLE_RANGES.iter().zip(&expected_ranges)
        {
            assert_eq!(u32::from(start_ch), req_start);
            assert_eq!(u32::from(end_ch), req_end);
        }

        let in_expected = |cp: u32| -> bool {
            expected_ranges
                .binary_search_by(|&(s, e)| {
                    if cp < s {
                        std::cmp::Ordering::Greater
                    } else if cp > e {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Equal
                    }
                })
                .is_ok()
        };
        let mut xid_di_count = 0usize;
        for cp in 0..=0x10_FFFFu32 {
            let Some(ch) = char::from_u32(cp) else {
                continue;
            };
            let expected_di = in_expected(cp);
            assert_eq!(
                is_default_ignorable(ch),
                expected_di,
                "Default_Ignorable mismatch at U+{cp:04X}"
            );
            if unicode_ident::is_xid_continue(ch) {
                assert_eq!(
                    is_unicode_ident_char(ch),
                    !expected_di,
                    "XID_Continue acceptance mismatch at U+{cp:04X}"
                );
                if expected_di {
                    xid_di_count += 1;
                }
            }
        }
        assert_eq!(xid_di_count, 269);
    }

    #[test]
    fn unicode_ident_char_boundary_code_points() {
        for accepted in ['a', 'Z', '0', '_', 'é', '\u{0301}', '\u{00B7}', '名'] {
            assert!(
                unicode_ident::is_xid_continue(accepted) && is_unicode_ident_char(accepted),
                "expected U+{:04X} ({accepted:?}) to be accepted",
                u32::from(accepted)
            );
        }
        for non_xid in ['\u{00A0}', '\u{00A9}', '\u{00B2}', '\u{1F600}'] {
            assert!(
                !unicode_ident::is_xid_continue(non_xid) && !is_unicode_ident_char(non_xid),
                "expected U+{:04X} ({non_xid:?}) to be rejected outside XID_Continue",
                u32::from(non_xid)
            );
        }
        for xid_but_ignorable in [
            '\u{034F}',
            '\u{115F}',
            '\u{1160}',
            '\u{17B4}',
            '\u{17B5}',
            '\u{180B}',
            '\u{180D}',
            '\u{180F}',
            '\u{200C}',
            '\u{200D}',
            '\u{3164}',
            '\u{FE00}',
            '\u{FE0F}',
            '\u{FFA0}',
            '\u{E0100}',
            '\u{E01EF}',
        ] {
            assert!(
                unicode_ident::is_xid_continue(xid_but_ignorable),
                "expected U+{:04X} to be in XID_Continue",
                u32::from(xid_but_ignorable)
            );
            assert!(
                !is_unicode_ident_char(xid_but_ignorable),
                "expected U+{:04X} (Default_Ignorable) to be rejected",
                u32::from(xid_but_ignorable)
            );
        }
    }
}
