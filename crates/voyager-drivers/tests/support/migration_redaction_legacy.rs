// Verbatim copy of the origin/main hand-written redaction helpers, used only as
// the old-vs-new oracle in the probe tests.

fn is_pg_snippet_line(trimmed_start: &str) -> bool {
    let upper = trimmed_start.to_ascii_uppercase();
    if let Some(after) = upper.strip_prefix("LINE ") {
        let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && after[digits.len()..].starts_with(':') {
            return true;
        }
    }
    if upper.starts_with("QUERY:") || upper.starts_with("CONTEXT:") {
        return true;
    }
    let trimmed = trimmed_start.trim();
    !trimmed.is_empty() && trimmed.chars().all(|c| c == '^')
}

fn is_english_contraction(chars: &[char], i: usize) -> bool {
    let len = chars.len();
    i > 0
        && chars[i - 1].is_ascii_alphabetic()
        && !(matches!(chars[i - 1], 'E' | 'e' | 'N' | 'n')
            && (i == 1 || !chars[i - 2].is_ascii_alphanumeric()))
        && i + 1 < len
        && chars[i + 1].is_ascii_alphabetic()
        && {
            let has_closing = chars[i + 1..].contains(&'\'');
            !has_closing || (i + 2 < len && !chars[i + 2].is_ascii_alphanumeric()) || i + 2 == len
        }
}

fn dollar_quote_tag_end(chars: &[char], start: usize) -> Option<usize> {
    if chars.get(start) != Some(&'$') {
        return None;
    }
    let len = chars.len();
    if start + 1 < len && chars[start + 1] == '$' {
        return Some(start + 2);
    }
    let end = (start + 2..len).find(|&i| chars[i] == '$')?;
    let tag: String = chars[start..=end].iter().collect();
    // Delegate tag recognition to the shared PostgreSQL lexer so non-ASCII tags
    // (`$é$`, `$täg$`) are accepted exactly as PostgreSQL accepts them.
    voyager_lex::is_pg_dollar_tag(&tag).then_some(end + 1)
}

const SQL_IDENTIFIER_SHAPE_KEYWORDS: &[&str] = &[
    "relation",
    "column",
    "table",
    "constraint",
    "index",
    "schema",
    "function",
    "type",
    "database",
    "role",
    "graph",
    "label",
];

fn is_allowlisted_sql_identifier_position(chars: &[char], quote_idx: usize) -> bool {
    let mut ws = quote_idx;
    while ws > 0 && chars[ws - 1].is_ascii_whitespace() {
        ws -= 1;
    }
    if ws == quote_idx || ws == 0 {
        return false;
    }
    let mut word_start = ws;
    while word_start > 0
        && (chars[word_start - 1].is_ascii_alphanumeric() || chars[word_start - 1] == '_')
    {
        word_start -= 1;
    }
    if word_start == ws {
        return false;
    }
    let word: String = chars[word_start..ws]
        .iter()
        .collect::<String>()
        .to_ascii_lowercase();
    SQL_IDENTIFIER_SHAPE_KEYWORDS.contains(&word.as_str())
}

fn redact_sql_span(
    chars: &[char],
    active_dollar_tag: &mut Option<Vec<char>>,
    allow_identifier_shapes: bool,
) -> String {
    let len = chars.len();
    let mut out = String::with_capacity(len);
    let mut i = 0;

    if let Some(tag) = active_dollar_tag.clone() {
        let mut j = 0;
        let mut closed = false;
        while j < len {
            if chars[j..].starts_with(&tag) {
                for &t in &tag {
                    out.push(t);
                }
                i = j + tag.len();
                closed = true;
                *active_dollar_tag = None;
                break;
            }
            j += 1;
        }
        if !closed {
            return String::new();
        }
    }

    while i < len {
        let ch = chars[i];
        if ch == '\'' {
            if is_english_contraction(chars, i) {
                out.push(ch);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if chars[j] == '\'' {
                    if j + 1 < len && chars[j + 1] == '\'' {
                        j += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                j += 1;
            }
            out.push_str("'***");
            if closed {
                out.push('\'');
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        if ch == '$'
            && let Some(tag_end) = dollar_quote_tag_end(chars, i)
        {
            let tag: Vec<char> = chars[i..tag_end].to_vec();
            for &t in &tag {
                out.push(t);
            }
            out.push_str("***");
            let mut j = tag_end;
            let mut closed = false;
            while j < len {
                if chars[j..].starts_with(&tag) {
                    for &t in &tag {
                        out.push(t);
                    }
                    i = j + tag.len();
                    closed = true;
                    break;
                }
                j += 1;
            }
            if !closed {
                *active_dollar_tag = Some(tag);
                i = len;
            }
            continue;
        }
        if ch == '"' {
            // Keep SQL "..." tokens only when they appear in an identifier position of a known
            // PostgreSQL message shape (outside Detail:/Hint:); mask every other double-quoted token.
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '"' {
                    if j + 1 < len && chars[j + 1] == '"' {
                        j += 2;
                        continue;
                    }
                    closed = true;
                    break;
                }
                j += 1;
            }
            let inner_end = if closed { j } else { len };
            let inner = &chars[i + 1..inner_end];
            let has_dollar = (0..inner.len()).any(|k| dollar_quote_tag_end(inner, k).is_some());
            let has_single_literal = inner.first() == Some(&'\'')
                || inner
                    .iter()
                    .enumerate()
                    .filter(|(k, c)| **c == '\'' && !is_english_contraction(inner, *k))
                    .count()
                    >= 2;
            let keep_identifier = allow_identifier_shapes
                && is_allowlisted_sql_identifier_position(chars, i)
                && !has_dollar
                && !has_single_literal;
            out.push('"');
            if keep_identifier {
                for &c in inner {
                    out.push(c);
                }
            } else {
                out.push_str("***");
            }
            if closed {
                out.push('"');
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn scan_balanced_paren_end(chars: &[char], open_idx: usize) -> usize {
    let len = chars.len();
    let mut depth = 0usize;
    let mut i = open_idx;
    let mut in_single_quote = false;
    while i < len {
        let ch = chars[i];
        if in_single_quote {
            if ch == '\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if ch == '\'' {
                if i + 1 < len && chars[i + 1] == '\'' {
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            i += 1;
            continue;
        }
        match ch {
            '\'' => in_single_quote = true,
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    len
}

fn redact_pg_detail_or_hint_values(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < len {
        // Mask PostgreSQL `=(value, ...)` tuples while keeping `Key (col1, col2)` field names.
        if chars[i] == '=' {
            let mut ws = i + 1;
            while ws < len && chars[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if ws < len && chars[ws] == '(' {
                out.push('=');
                for &space in &chars[i + 1..ws] {
                    out.push(space);
                }
                out.push_str("(***)");
                i = scan_balanced_paren_end(&chars, ws);
                continue;
            }
        }
        // Mask `Failing row contains (...)` and `existing key (...)` value tuples.
        let rest_lower: String = chars[i..].iter().collect::<String>().to_ascii_lowercase();
        let matched_phrase = if rest_lower.starts_with("failing row contains") {
            Some("failing row contains".len())
        } else if rest_lower.starts_with("existing key") {
            Some("existing key".len())
        } else {
            None
        };
        if let Some(phrase_len) = matched_phrase
            && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        {
            let after_phrase = i + phrase_len;
            let mut ws = after_phrase;
            while ws < len && chars[ws].is_ascii_whitespace() {
                ws += 1;
            }
            if ws < len && chars[ws] == '(' {
                for &c in &chars[i..ws] {
                    out.push(c);
                }
                out.push_str("(***)");
                i = scan_balanced_paren_end(&chars, ws);
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn redact_cypher_literals_on_line(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < len {
        let ch = chars[i];
        // Backtick-quoted Cypher identifiers (`label`, `prop`) and $param_names are kept intact.
        if ch == '`' {
            out.push(ch);
            let mut j = i + 1;
            while j < len {
                out.push(chars[j]);
                if chars[j] == '`' {
                    if j + 1 < len && chars[j + 1] == '`' {
                        out.push(chars[j + 1]);
                        j += 2;
                        continue;
                    }
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }
        if ch == '\'' || ch == '"' {
            if ch == '\'' && is_english_contraction(&chars, i) {
                out.push(ch);
                i += 1;
                continue;
            }
            let mut j = i + 1;
            let mut closed = false;
            while j < len {
                if chars[j] == '\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if chars[j] == ch {
                    closed = true;
                    break;
                }
                j += 1;
            }
            out.push(ch);
            out.push_str("***");
            if closed {
                out.push(ch);
                i = j + 1;
            } else {
                i = len;
            }
            continue;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn looks_like_sql_error(raw: &str) -> bool {
    let upper = raw.to_ascii_uppercase();
    upper.contains("SQLSTATE ")
        || upper.contains("\nDETAIL:")
        || upper.starts_with("DETAIL:")
        || upper.contains("\nHINT:")
        || upper.starts_with("HINT:")
        || upper.contains("\nLINE ")
        || upper.starts_with("LINE ")
        || upper.contains("\nQUERY:")
        || upper.contains("\nCONTEXT:")
        || upper.starts_with("ERROR: RELATION ")
        || upper.starts_with("ERROR: SYNTAX ERROR")
        || raw.contains("$$")
}

/// Redacts statement fragments, PostgreSQL `LINE n:`/`QUERY:`/`CONTEXT:` snippets, `Detail:`/`Hint:`
/// values, and dialect-appropriate string literals while preserving identifiers, parameter names,
/// and error codes/SQLSTATEs.
pub fn redact_statement_fragments_for_dialect(raw: &str, is_sql: bool) -> String {
    let cred_safe = voyager_drivers::redact::redact_connection_credentials(raw);
    let mut kept = Vec::new();
    let mut active_dollar_tag: Option<Vec<char>> = None;
    let mut in_detail_or_hint = false;

    for line in cred_safe.lines() {
        let trimmed = line.trim_start();
        if is_pg_snippet_line(trimmed) {
            in_detail_or_hint = false;
            continue;
        }
        let upper = trimmed.to_ascii_uppercase();
        if upper.starts_with("DETAIL:") || upper.starts_with("HINT:") {
            in_detail_or_hint = true;
        } else if !line.starts_with(' ') && !line.starts_with('\t') {
            in_detail_or_hint = false;
        }

        let redacted = if is_sql {
            let chars: Vec<char> = line.chars().collect();
            let sql_redacted = redact_sql_span(&chars, &mut active_dollar_tag, !in_detail_or_hint);
            if in_detail_or_hint {
                redact_pg_detail_or_hint_values(&sql_redacted)
            } else {
                sql_redacted
            }
        } else {
            redact_cypher_literals_on_line(line)
        };
        let rtrim = redacted.trim();
        if rtrim.is_empty() || rtrim == "\"***\"" || rtrim == "'***'" {
            continue;
        }
        kept.push(redacted);
    }
    if kept.is_empty() {
        "Database statement execution failed (details redacted)".to_string()
    } else {
        kept.join("\n")
    }
}

/// Dialect-auto-detecting wrapper around [`redact_statement_fragments_for_dialect`].
pub fn redact_statement_fragments(raw: &str) -> String {
    redact_statement_fragments_for_dialect(raw, looks_like_sql_error(raw))
}
