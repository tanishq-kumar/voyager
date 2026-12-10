use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use voyager_ogm::ast::{GovernanceSyntax, classify_statement_governance_for_syntax};

/// Verbatim baseline governance classifier copied from `origin/main` commit
/// `a7e01289e17f426707d79e034d99d3a1057ae711` (`crates/voyager-ogm/src/ast.rs`)
/// for reproducible before-vs-after benchmarking in Criterion.
mod legacy_origin_main {
    /// Procedure-name prefixes known to write to the graph or schema.
    ///
    /// Unknown procedures are deliberately not blocked client-side; wire-level read-only
    /// enforcement remains the backstop for them.
    const MUTATING_PROCEDURE_PREFIXES: &[&str] = &[
        "apoc.create.",
        "apoc.merge.",
        "apoc.refactor.",
        "apoc.periodic.commit",
        "apoc.periodic.countdown",
        "apoc.periodic.iterate",
        "apoc.periodic.repeat",
        "apoc.periodic.submit",
        "apoc.nodes.create",
        "apoc.nodes.delete",
        "apoc.schema.assert",
        "apoc.cypher.doit",
        "apoc.cypher.runwrite",
        "apoc.cypher.runmanywrite",
        "apoc.trigger.add",
        "apoc.trigger.drop",
        "apoc.trigger.install",
        "apoc.trigger.remove",
        "apoc.trigger.start",
        "apoc.trigger.stop",
        "apoc.import.",
        "db.create",
        "db.index.fulltext.create",
        "db.index.fulltext.drop",
        "db.index.vector.create",
        "db.index.vector.drop",
        "db.idx.fulltext.create",
        "db.idx.fulltext.drop",
        "db.idx.vector.create",
        "db.idx.vector.drop",
        "db.constraint.create",
        "db.constraint.drop",
        "db.constraints.create",
        "db.constraints.drop",
    ];

    /// Procedure-name prefixes treated as destructive for protected sessions.
    const DESTRUCTIVE_PROCEDURE_PREFIXES: &[&str] = &[
        "apoc.periodic.commit",
        "apoc.periodic.countdown",
        "apoc.periodic.iterate",
        "apoc.periodic.repeat",
        "apoc.periodic.submit",
        "apoc.cypher.doit",
        "apoc.cypher.runwrite",
        "apoc.cypher.runmanywrite",
        "apoc.refactor.delete",
        "apoc.refactor.merge",
        "apoc.nodes.delete",
    ];

    fn procedure_full_name(namespace: Option<&str>, procedure: &str) -> String {
        match namespace {
            Some(namespace) if !namespace.is_empty() => format!("{namespace}.{procedure}"),
            _ => procedure.to_string(),
        }
    }

    fn procedure_last_segment(full: &str) -> &str {
        full.rsplit('.').next().unwrap_or(full)
    }

    /// Returns `true` when a procedure call is known to mutate graph data or schema.
    pub(crate) fn procedure_is_mutating(namespace: Option<&str>, procedure: &str) -> bool {
        let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
        if MUTATING_PROCEDURE_PREFIXES
            .iter()
            .any(|prefix| full.starts_with(prefix))
        {
            return true;
        }
        if full.ends_with(".write") || full.ends_with(".mutate") {
            return true;
        }
        let last = procedure_last_segment(&full);
        last.starts_with("write")
            || last.starts_with("mutate")
            || last.starts_with("create")
            || last.starts_with("update")
            || last.starts_with("insert")
            || last.starts_with("delete")
            || last.starts_with("detach")
            || last.starts_with("drop")
            || last.starts_with("remove")
            || last.starts_with("purge")
            || last.starts_with("merge")
            || last.starts_with("set")
    }

    /// Returns `true` when a procedure call is known to destroy data or schema.
    pub(crate) fn procedure_is_destructive(namespace: Option<&str>, procedure: &str) -> bool {
        let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
        if DESTRUCTIVE_PROCEDURE_PREFIXES
            .iter()
            .any(|prefix| full.starts_with(prefix))
        {
            return true;
        }
        let last = procedure_last_segment(&full);
        full.contains(".drop")
            || last.starts_with("delete")
            || last.starts_with("detach")
            || last.starts_with("drop")
            || last.starts_with("remove")
            || last.starts_with("purge")
    }

    /// Lexical mutation classification for a raw statement string.
    ///
    /// This is the classifier used for bulk plans, whose statements are plain text
    /// rather than a built AST. It skips string literals, identifiers and comments
    /// before looking for mutating clauses and procedure calls, so text such as a
    /// property value containing `DELETE` does not count.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct StatementMutationInfo {
        /// Whether the statement contains a known mutating clause or procedure.
        pub contains_mutation: bool,
        /// Whether the statement contains a known destructive clause or procedure.
        pub contains_destructive_mutation: bool,
        /// Canonical keyword of the first mutating clause, if any.
        pub mutation_clause: Option<&'static str>,
        /// Canonical keyword of the first destructive clause, if any.
        pub destructive_clause: Option<&'static str>,
        /// Whether at least one known statement or procedure keyword was found.
        ///
        /// `false` means the mutation status could not be determined from the text.
        pub recognized: bool,
    }

    /// Target query syntax rules used when lexing raw statements for governance.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum GovernanceSyntax {
        /// PostgreSQL / Apache AGE outer SQL (`standard_conforming_strings = on`;
        /// `cypher()` dollar-quoted bodies are still classified as Cypher).
        Sql,
        /// Cypher engines (Neo4j, Memgraph, FalkorDB) and AGE `cypher()` bodies.
        Cypher,
        /// Target dialect is unknown: run both SQL and Cypher rules and block if either
        /// detects a destructive mutation or cannot classify the statement.
        Unknown,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum LexDialect {
        Sql,
        Cypher,
    }

    fn is_statement_word_char(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_' || ch == '$'
    }

    fn is_sql_ident_char(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_' || ch == '$'
    }

    fn is_sql_dollar_tag_start(ch: char) -> bool {
        ch.is_alphabetic() || ch == '_'
    }

    fn is_sql_dollar_tag_cont(ch: char) -> bool {
        ch.is_alphanumeric() || ch == '_'
    }

    /// Skips a single- or double-quoted SQL token under `standard_conforming_strings = on`.
    ///
    /// `\` is literal in plain `'...'`, `"..."`, `U&'...'`, and `U&"..."` tokens; only
    /// doubled quotes escape the delimiter. Backslash escapes apply only in `E'...'` / `e'...'`.
    /// Returns `None` if the token is unterminated.
    fn skip_sql_quoted(chars: &[char], index: usize) -> Option<usize> {
        let ch = chars[index];
        if (ch == 'E' || ch == 'e')
            && chars.get(index + 1) == Some(&'\'')
            && (index == 0 || !is_sql_ident_char(chars[index - 1]))
        {
            let mut cursor = index + 2;
            while cursor < chars.len() {
                match chars[cursor] {
                    '\\' => {
                        if cursor + 1 >= chars.len() {
                            return None;
                        }
                        cursor += 2;
                    }
                    '\'' => {
                        if chars.get(cursor + 1) == Some(&'\'') {
                            cursor += 2;
                        } else {
                            return Some(cursor + 1);
                        }
                    }
                    _ => cursor += 1,
                }
            }
            return None;
        }

        let (quote, mut cursor) = if (ch == 'U' || ch == 'u')
            && chars.get(index + 1) == Some(&'&')
            && matches!(chars.get(index + 2), Some('\'' | '"'))
            && (index == 0 || !is_sql_ident_char(chars[index - 1]))
        {
            (chars[index + 2], index + 3)
        } else if ch == '\'' || ch == '"' {
            (ch, index + 1)
        } else {
            return None;
        };

        while cursor < chars.len() {
            if chars[cursor] == quote {
                if chars.get(cursor + 1) == Some(&quote) {
                    cursor += 2;
                } else {
                    return Some(cursor + 1);
                }
            } else {
                cursor += 1;
            }
        }
        None
    }

    fn starts_sql_quoted(chars: &[char], index: usize) -> bool {
        let ch = chars[index];
        if ch == '\'' || ch == '"' {
            return true;
        }
        if (ch == 'E' || ch == 'e')
            && chars.get(index + 1) == Some(&'\'')
            && (index == 0 || !is_sql_ident_char(chars[index - 1]))
        {
            return true;
        }
        (ch == 'U' || ch == 'u')
            && chars.get(index + 1) == Some(&'&')
            && matches!(chars.get(index + 2), Some('\'' | '"'))
            && (index == 0 || !is_sql_ident_char(chars[index - 1]))
    }

    /// Skips a Cypher quoted literal (`'...'` / `"..."` with `\` escapes) or backtick
    /// identifier (`` `...` `` with `` `` `` escapes). Returns `None` if unterminated.
    fn skip_cypher_quoted(chars: &[char], index: usize) -> Option<usize> {
        let quote = chars[index];
        let mut cursor = index + 1;
        if quote == '`' {
            while cursor < chars.len() {
                if chars[cursor] == '`' {
                    if chars.get(cursor + 1) == Some(&'`') {
                        cursor += 2;
                    } else {
                        return Some(cursor + 1);
                    }
                } else {
                    cursor += 1;
                }
            }
            return None;
        }
        if quote != '\'' && quote != '"' {
            return None;
        }
        while cursor < chars.len() {
            match chars[cursor] {
                '\\' => {
                    if cursor + 1 >= chars.len() {
                        return None;
                    }
                    cursor += 2;
                }
                ch if ch == quote => return Some(cursor + 1),
                _ => cursor += 1,
            }
        }
        None
    }

    /// Returns `(body_start, body_end, past_end, terminated)` for a PostgreSQL dollar-quoted
    /// string starting at `index`, or `None` when `$` continues an identifier (such as `x$$`)
    /// or starts a parameter (such as `$1`).
    fn sql_dollar_quote_bounds(
        chars: &[char],
        index: usize,
    ) -> Option<(usize, usize, usize, bool)> {
        if chars.get(index) != Some(&'$') {
            return None;
        }
        if index > 0 && is_sql_ident_char(chars[index - 1]) {
            return None;
        }
        let mut tag_end = index + 1;
        if tag_end >= chars.len() {
            return None;
        }
        if chars[tag_end] != '$' {
            if !is_sql_dollar_tag_start(chars[tag_end]) {
                return None;
            }
            tag_end += 1;
            while tag_end < chars.len() && is_sql_dollar_tag_cont(chars[tag_end]) {
                tag_end += 1;
            }
            if tag_end >= chars.len() || chars[tag_end] != '$' {
                return None;
            }
        }
        let delimiter_len = tag_end - index + 1;
        let body_start = tag_end + 1;
        let mut cursor = body_start;
        while cursor + delimiter_len <= chars.len() {
            if chars[cursor..cursor + delimiter_len] == chars[index..=tag_end] {
                return Some((body_start, cursor, cursor + delimiter_len, true));
            }
            cursor += 1;
        }
        Some((body_start, chars.len(), chars.len(), false))
    }

    fn skip_block_comment(
        chars: &[char],
        index: usize,
        nested_allowed: bool,
    ) -> Option<(usize, bool)> {
        let mut depth = 1usize;
        let mut saw_nested = false;
        let mut cursor = index + 2;
        while cursor < chars.len() {
            if nested_allowed
                && chars[cursor] == '/'
                && cursor + 1 < chars.len()
                && chars[cursor + 1] == '*'
            {
                saw_nested = true;
                depth += 1;
                cursor += 2;
            } else if chars[cursor] == '*' && cursor + 1 < chars.len() && chars[cursor + 1] == '/' {
                depth -= 1;
                cursor += 2;
                if depth == 0 {
                    return Some((cursor, saw_nested));
                }
            } else {
                cursor += 1;
            }
        }
        None
    }

    /// Replaces comments, quoted tokens and (for SQL) dollar-quoted bodies with spaces
    /// according to `dialect`. Returns `None` on unterminated strings, comments, or dollar quotes.
    fn sanitize_statement_for_dialect(statement: &str, dialect: LexDialect) -> Option<String> {
        let chars: Vec<char> = statement.chars().collect();
        let mut out = String::with_capacity(chars.len());
        let mut index = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            match dialect {
                LexDialect::Sql => {
                    if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
                        let start = index;
                        index += 2;
                        while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                            index += 1;
                        }
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                    if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
                        let start = index;
                        let (next, _) = skip_block_comment(&chars, index, true)?;
                        index = next;
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                    if starts_sql_quoted(&chars, index) {
                        let start = index;
                        let next = skip_sql_quoted(&chars, index)?;
                        index = next;
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                    if ch == '$'
                        && let Some((_, _, past_end, terminated)) =
                            sql_dollar_quote_bounds(&chars, index)
                    {
                        if !terminated {
                            return None;
                        }
                        let start = index;
                        index = past_end;
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                }
                LexDialect::Cypher => {
                    if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '/' {
                        let start = index;
                        index += 2;
                        while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                            index += 1;
                        }
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                    if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
                        let start = index;
                        let (next, _) = skip_block_comment(&chars, index, false)?;
                        index = next;
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                    if ch == '\'' || ch == '"' || ch == '`' {
                        let start = index;
                        let next = skip_cypher_quoted(&chars, index)?;
                        index = next;
                        out.extend(chars[start..index].iter().map(|_| ' '));
                        continue;
                    }
                }
            }
            out.push(ch);
            index += 1;
        }
        Some(out)
    }

    fn parse_statement_procedure(chars: &[char], mut index: usize) -> (String, usize) {
        let mut name = String::new();
        loop {
            while index < chars.len() && chars[index].is_whitespace() {
                index += 1;
            }
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            if start == index {
                return (name, index);
            }
            if !name.is_empty() {
                name.push('.');
            }
            name.extend(chars[start..index].iter());
            let mut next = index;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && chars[next] == '.' {
                index = next + 1;
            } else {
                return (name, next);
            }
        }
    }

    fn next_statement_word(chars: &[char], mut index: usize) -> (String, usize) {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        (
            chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase(),
            index,
        )
    }

    fn is_set_clause_terminator(word: &str) -> bool {
        matches!(
            word,
            "MATCH"
                | "OPTIONAL"
                | "WHERE"
                | "WITH"
                | "RETURN"
                | "UNWIND"
                | "CREATE"
                | "MERGE"
                | "ON"
                | "SET"
                | "DELETE"
                | "DETACH"
                | "REMOVE"
                | "CALL"
                | "FOREACH"
                | "UNION"
                | "YIELD"
                | "ORDER"
                | "SKIP"
                | "LIMIT"
                | "LOAD"
                | "FINISH"
                | "USE"
                | "LET"
                | "FILTER"
                | "FOR"
                | "FROM"
                | "INTO"
                | "VALUES"
                | "RETURNING"
        )
    }

    fn trim_chars(chars: &[char]) -> &[char] {
        let mut first = 0usize;
        let mut last = chars.len();
        while first < last && chars[first].is_whitespace() {
            first += 1;
        }
        while last > first && chars[last - 1].is_whitespace() {
            last -= 1;
        }
        &chars[first..last]
    }

    fn strip_outer_parens(rhs: &[char]) -> &[char] {
        let mut value = trim_chars(rhs);
        loop {
            if value.len() < 2 || value[0] != '(' || value[value.len() - 1] != ')' {
                return value;
            }
            // Only unwrap parens that pair with each other across the whole value.
            let mut depth = 0usize;
            let mut wraps_all = true;
            for (offset, ch) in value.iter().enumerate() {
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 && offset + 1 < value.len() {
                            wraps_all = false;
                            break;
                        }
                    }
                    _ => {}
                }
            }
            if !wraps_all {
                return value;
            }
            value = trim_chars(&value[1..value.len() - 1]);
        }
    }

    /// Splits `chars` on `separator` at the top level, ignoring separators nested in
    /// parentheses, brackets, braces, or quoted strings.
    fn split_top_level_chars(chars: &[char], separator: char) -> Vec<&[char]> {
        let mut parts = Vec::new();
        let mut start = 0usize;
        let mut index = 0usize;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            if ch == '\'' || ch == '"' || ch == '`' {
                if let Some(next) = skip_cypher_quoted(chars, index) {
                    index = next;
                    continue;
                }
                break;
            }
            match ch {
                '(' => paren += 1,
                ')' => paren = paren.saturating_sub(1),
                '[' => bracket += 1,
                ']' => bracket = bracket.saturating_sub(1),
                '{' => brace += 1,
                '}' => brace = brace.saturating_sub(1),
                _ if ch == separator && paren == 0 && bracket == 0 && brace == 0 => {
                    parts.push(&chars[start..index]);
                    start = index + 1;
                }
                _ => {}
            }
            index += 1;
        }
        parts.push(&chars[start..]);
        parts
    }

    fn find_top_level_colon(chars: &[char]) -> Option<usize> {
        let mut index = 0usize;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            if ch == '\'' || ch == '"' || ch == '`' {
                if let Some(next) = skip_cypher_quoted(chars, index) {
                    index = next;
                    continue;
                }
                return None;
            }
            match ch {
                '(' => paren += 1,
                ')' => paren = paren.saturating_sub(1),
                '[' => bracket += 1,
                ']' => bracket = bracket.saturating_sub(1),
                '{' => brace += 1,
                '}' => brace = brace.saturating_sub(1),
                ':' if paren == 0 && bracket == 0 && brace == 0 => return Some(index),
                _ => {}
            }
            index += 1;
        }
        None
    }

    fn is_numeric_literal(chars: &[char]) -> bool {
        let mut index = 0usize;
        let mut digits = 0usize;
        while index < chars.len() && chars[index].is_ascii_digit() {
            digits += 1;
            index += 1;
        }
        if index < chars.len() && chars[index] == '.' {
            index += 1;
            while index < chars.len() && chars[index].is_ascii_digit() {
                digits += 1;
                index += 1;
            }
        }
        if digits == 0 {
            return false;
        }
        if index < chars.len() && (chars[index] == 'e' || chars[index] == 'E') {
            index += 1;
            if index < chars.len() && (chars[index] == '+' || chars[index] == '-') {
                index += 1;
            }
            let mut exponent_digits = 0usize;
            while index < chars.len() && chars[index].is_ascii_digit() {
                exponent_digits += 1;
                index += 1;
            }
            if exponent_digits == 0 {
                return false;
            }
        }
        index == chars.len()
    }

    /// Returns `true` when `value` is a literal that cannot evaluate to `NULL`.
    ///
    /// The sanitizer replaces quoted strings with spaces, so an empty token is a
    /// non-null string literal. Parameters, identifiers, function calls, and any
    /// other expression are not literals and may evaluate to `NULL`, so they are
    /// treated as destructive.
    fn is_non_null_literal(value: &[char]) -> bool {
        let value = trim_chars(value);
        if value.is_empty() {
            return true;
        }
        let word: String = value.iter().collect();
        if word.eq_ignore_ascii_case("NULL") {
            return false;
        }
        if word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE") {
            return true;
        }
        match value[0] {
            '[' => {
                if value[value.len() - 1] != ']' {
                    return false;
                }
                let inner = &value[1..value.len() - 1];
                split_top_level_chars(inner, ',')
                    .iter()
                    .all(|part| is_non_null_literal(part))
            }
            '{' => {
                if value[value.len() - 1] != '}' {
                    return false;
                }
                let inner = trim_chars(&value[1..value.len() - 1]);
                if inner.is_empty() {
                    return true;
                }
                split_top_level_chars(inner, ',').iter().all(|entry| {
                    let entry = trim_chars(entry);
                    let Some(colon) = find_top_level_colon(entry) else {
                        return false;
                    };
                    is_non_null_literal(&entry[colon + 1..])
                })
            }
            '-' | '+' => is_numeric_literal(trim_chars(&value[1..])),
            _ => is_numeric_literal(value),
        }
    }

    fn set_map_merge_is_destructive(rhs: &[char]) -> bool {
        let value = strip_outer_parens(rhs);
        if value.first() != Some(&'{') || value.last() != Some(&'}') {
            return true;
        }
        !is_non_null_literal(value)
    }

    fn set_item_is_destructive(item: &[char], allow_entity_replace: bool) -> bool {
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        let mut i = 0usize;
        let mut eq_pos: Option<usize> = None;
        let mut merge_plus_pos: Option<usize> = None;

        while i < item.len() {
            match item[i] {
                '(' => paren += 1,
                ')' => paren = paren.saturating_sub(1),
                '[' => bracket += 1,
                ']' => bracket = bracket.saturating_sub(1),
                '{' => brace += 1,
                '}' => brace = brace.saturating_sub(1),
                '+' if paren == 0
                    && bracket == 0
                    && brace == 0
                    && item.get(i + 1) == Some(&'=') =>
                {
                    merge_plus_pos = Some(i);
                    eq_pos = Some(i + 1);
                    break;
                }
                ':' if paren == 0 && bracket == 0 && brace == 0 => {
                    // `SET n:Label` only adds labels.
                    return false;
                }
                '=' if paren == 0 && bracket == 0 && brace == 0 => {
                    eq_pos = Some(i);
                    break;
                }
                _ => {}
            }
            i += 1;
        }

        let Some(eq) = eq_pos else {
            return false;
        };
        if let Some(plus) = merge_plus_pos {
            let lhs = &item[..plus];
            if lhs.iter().any(|&c| c == '.' || c == '[') {
                // `+=` on a property or element target has no portable merge meaning.
                return true;
            }
            return set_map_merge_is_destructive(&item[eq + 1..]);
        }
        let lhs = &item[..eq];
        let rhs = &item[eq + 1..];
        let has_property_target = lhs.iter().any(|&c| c == '.' || c == '[');
        if has_property_target {
            return !is_non_null_literal(rhs);
        }
        allow_entity_replace
    }

    /// Scans a sanitized `SET` clause starting right after `SET`, returning whether any
    /// assignment item erases properties (`SET x.p = null`) or replaces an entity (`SET n = ...`).
    fn scan_set_clause_destructive(
        chars: &[char],
        start: usize,
        allow_entity_replace: bool,
    ) -> (bool, usize) {
        let mut index = start;
        let mut item_start = start;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        let mut brace = 0usize;
        let mut destructive = false;

        while index < chars.len() {
            let ch = chars[index];
            match ch {
                '(' => {
                    paren += 1;
                    index += 1;
                }
                ')' => {
                    if paren == 0 {
                        if set_item_is_destructive(&chars[item_start..index], allow_entity_replace)
                        {
                            destructive = true;
                        }
                        return (destructive, index);
                    }
                    paren -= 1;
                    index += 1;
                }
                '[' => {
                    bracket += 1;
                    index += 1;
                }
                ']' => {
                    bracket = bracket.saturating_sub(1);
                    index += 1;
                }
                '{' => {
                    brace += 1;
                    index += 1;
                }
                '}' => {
                    if brace == 0 {
                        if set_item_is_destructive(&chars[item_start..index], allow_entity_replace)
                        {
                            destructive = true;
                        }
                        return (destructive, index);
                    }
                    brace -= 1;
                    index += 1;
                }
                ';' if paren == 0 && bracket == 0 && brace == 0 => {
                    if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                ',' if paren == 0 && bracket == 0 && brace == 0 => {
                    if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                        destructive = true;
                    }
                    index += 1;
                    item_start = index;
                }
                _ if paren == 0 && bracket == 0 && brace == 0 && is_statement_word_char(ch) => {
                    let word_start = index;
                    let mut word_end = index;
                    while word_end < chars.len() && is_statement_word_char(chars[word_end]) {
                        word_end += 1;
                    }
                    let word: String = chars[word_start..word_end]
                        .iter()
                        .collect::<String>()
                        .to_ascii_uppercase();
                    if is_set_clause_terminator(&word) {
                        if set_item_is_destructive(
                            &chars[item_start..word_start],
                            allow_entity_replace,
                        ) {
                            destructive = true;
                        }
                        return (destructive, word_start);
                    }
                    index = word_end;
                }
                _ => {
                    index += 1;
                }
            }
        }

        if set_item_is_destructive(&chars[item_start..chars.len()], allow_entity_replace) {
            destructive = true;
        }
        (destructive, chars.len())
    }

    /// Returns the leading clause of the first data-modifying SQL CTE body.
    ///
    /// SQL data-modifying CTEs look like `WITH name AS (UPDATE ...) SELECT ...`; the
    /// leading `WITH` would otherwise hide the mutation from the statement-leading
    /// check. `AS MATERIALIZED (...)` and `AS NOT MATERIALIZED (...)` are accepted.
    fn sql_data_modifying_cte_clause(chars: &[char]) -> Option<&'static str> {
        let mut index = 0usize;
        while index < chars.len() {
            if !is_statement_word_char(chars[index]) {
                index += 1;
                continue;
            }
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase();
            if word != "AS" {
                continue;
            }
            let mut open = index;
            while open < chars.len() && chars[open].is_whitespace() {
                open += 1;
            }
            let (modifier, after_modifier) = next_statement_word(chars, open);
            if modifier == "MATERIALIZED" {
                open = after_modifier;
                while open < chars.len() && chars[open].is_whitespace() {
                    open += 1;
                }
            } else if modifier == "NOT" {
                let (second, after_not) = next_statement_word(chars, after_modifier);
                if second != "MATERIALIZED" {
                    continue;
                }
                open = after_not;
                while open < chars.len() && chars[open].is_whitespace() {
                    open += 1;
                }
            }
            if chars.get(open) != Some(&'(') {
                continue;
            }
            let (body, _) = next_statement_word(chars, open + 1);
            match body.as_str() {
                "UPDATE" => return Some("UPDATE"),
                "DELETE" => return Some("DELETE"),
                "MERGE" => return Some("MERGE"),
                _ => {}
            }
        }
        None
    }

    /// Returns `true` for an `INSERT ... ON CONFLICT ... DO UPDATE` statement.
    fn sql_insert_on_conflict_do_update(chars: &[char]) -> bool {
        let mut index = 0usize;
        let mut saw_on_conflict = false;
        let mut saw_do = false;
        while index < chars.len() {
            if !is_statement_word_char(chars[index]) {
                index += 1;
                continue;
            }
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase();
            if word == "ON" {
                let (next_word, after) = next_statement_word(chars, index);
                if next_word == "CONFLICT" {
                    saw_on_conflict = true;
                    index = after;
                    continue;
                }
            }
            if saw_on_conflict && word == "DO" {
                saw_do = true;
            } else if saw_do && word == "UPDATE" {
                return true;
            }
        }
        false
    }

    fn classify_sanitized_mutations(
        sanitized: &str,
        allow_entity_replace: bool,
    ) -> StatementMutationInfo {
        let chars: Vec<char> = sanitized.chars().collect();
        let mut index = 0usize;
        let mut recognized = false;
        let mut mutation_clause: Option<&'static str> = None;
        let mut destructive_clause: Option<&'static str> = None;

        while index < chars.len() {
            let ch = chars[index];
            if !is_statement_word_char(ch) {
                index += 1;
                continue;
            }
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase();
            match word.as_str() {
                "CALL" => {
                    recognized = true;
                    let (procedure, next) = parse_statement_procedure(&chars, index);
                    index = next;
                    if !procedure.is_empty() {
                        if procedure_is_mutating(None, &procedure) && mutation_clause.is_none() {
                            mutation_clause = Some("CALL");
                        }
                        if procedure_is_destructive(None, &procedure)
                            && destructive_clause.is_none()
                        {
                            destructive_clause = Some("CALL");
                        }
                    }
                }
                "DETACH" => {
                    recognized = true;
                    let (next_word, next) = next_statement_word(&chars, index);
                    if next_word == "DELETE" {
                        index = next;
                        if mutation_clause.is_none() {
                            mutation_clause = Some("DETACH DELETE");
                        }
                        if destructive_clause.is_none() {
                            destructive_clause = Some("DETACH DELETE");
                        }
                    } else if mutation_clause.is_none() {
                        mutation_clause = Some("DETACH DELETE");
                    }
                }
                "SET" => {
                    recognized = true;
                    if mutation_clause.is_none() {
                        mutation_clause = Some("SET");
                    }
                    let (is_destructive, after_set) =
                        scan_set_clause_destructive(&chars, index, allow_entity_replace);
                    if is_destructive && destructive_clause.is_none() {
                        destructive_clause = Some("SET");
                    }
                    index = after_set;
                }
                "CREATE" | "MERGE" | "INSERT" | "UPDATE" | "UPSERT" | "ALTER" => {
                    recognized = true;
                    if mutation_clause.is_none() {
                        mutation_clause = Some(match word.as_str() {
                            "CREATE" => "CREATE",
                            "MERGE" => "MERGE",
                            "INSERT" => "INSERT",
                            "UPDATE" => "UPDATE",
                            "UPSERT" => "UPSERT",
                            _ => "ALTER",
                        });
                    }
                }
                "DELETE" => {
                    recognized = true;
                    if mutation_clause.is_none() {
                        mutation_clause = Some("DELETE");
                    }
                    if destructive_clause.is_none() {
                        destructive_clause = Some("DELETE");
                    }
                }
                "REMOVE" => {
                    recognized = true;
                    if mutation_clause.is_none() {
                        mutation_clause = Some("REMOVE");
                    }
                    if destructive_clause.is_none() {
                        destructive_clause = Some("REMOVE");
                    }
                }
                "DROP" | "TRUNCATE" => {
                    recognized = true;
                    if mutation_clause.is_none() {
                        mutation_clause = Some(if word == "DROP" { "DROP" } else { "TRUNCATE" });
                    }
                    if destructive_clause.is_none() {
                        destructive_clause = Some(if word == "DROP" { "DROP" } else { "TRUNCATE" });
                    }
                }
                "MATCH" | "OPTIONAL" | "UNWIND" | "RETURN" | "WITH" | "LET" | "FILTER" | "FOR"
                | "LOAD" | "SELECT" | "VALUES" | "YIELD" | "FOREACH" | "USING" | "WHERE"
                | "ORDER" | "SKIP" | "LIMIT" | "AS" | "DISTINCT" | "UNION" | "CASE" | "WHEN"
                | "THEN" | "ELSE" | "END" | "SHOW" | "EXPLAIN" | "PROFILE" | "CYPHER" | "TABLE"
                | "USE" => {
                    recognized = true;
                }
                _ => {}
            }
        }

        if !allow_entity_replace && destructive_clause.is_none() {
            if let Some(clause) = sql_data_modifying_cte_clause(&chars) {
                destructive_clause = Some(clause);
            } else if sql_insert_on_conflict_do_update(&chars) {
                destructive_clause = Some("UPDATE");
            }
        }

        StatementMutationInfo {
            contains_mutation: mutation_clause.is_some(),
            contains_destructive_mutation: destructive_clause.is_some(),
            mutation_clause,
            destructive_clause,
            recognized,
        }
    }

    fn has_nested_or_unterminated_block_comment(statement: &str) -> bool {
        let chars: Vec<char> = statement.chars().collect();
        let mut index = 0usize;
        while index < chars.len() {
            let ch = chars[index];
            if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
                index += 2;
                while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                    index += 1;
                }
                continue;
            }
            if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '/' {
                index += 2;
                while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                    index += 1;
                }
                continue;
            }
            if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
                match skip_block_comment(&chars, index, true) {
                    Some((next, saw_nested)) if !saw_nested => {
                        index = next;
                        continue;
                    }
                    _ => return true,
                }
            }
            if ch == '\'' || ch == '"' || ch == '`' {
                let Some(next) =
                    skip_cypher_quoted(&chars, index).or_else(|| skip_sql_quoted(&chars, index))
                else {
                    index += 1;
                    continue;
                };
                index = next;
                continue;
            }
            if ch == '$'
                && let Some((_, _, past_end, terminated)) = sql_dollar_quote_bounds(&chars, index)
            {
                if !terminated {
                    return true;
                }
                index = past_end;
                continue;
            }
            index += 1;
        }
        false
    }

    /// Classifies a raw statement's mutation footprint without executing it.
    ///
    /// Statements with no recognized SQL/Cypher keyword return `recognized: false`;
    /// callers that need a fail-closed policy can reject those. Block comments that
    /// nest or never terminate are also unrecognized, because Cypher ends a block
    /// comment at the first `*/` while PostgreSQL nests comments, so the remaining
    /// text cannot be classified safely for both engines.
    pub fn classify_statement_mutations(statement: &str) -> StatementMutationInfo {
        if has_nested_or_unterminated_block_comment(statement) {
            return unrecognized_statement_info();
        }
        let sql_sanitized = sanitize_statement_for_dialect(statement, LexDialect::Sql);
        let cypher_sanitized = sanitize_statement_for_dialect(statement, LexDialect::Cypher);
        let sql_info = sql_sanitized
            .as_deref()
            .map(|s| classify_sanitized_mutations(s, false))
            .unwrap_or_else(unrecognized_statement_info);
        let cypher_info = cypher_sanitized
            .as_deref()
            .map(|s| classify_sanitized_mutations(s, true))
            .unwrap_or_else(unrecognized_statement_info);

        let contains_destructive_mutation =
            sql_info.contains_destructive_mutation || cypher_info.contains_destructive_mutation;
        let contains_mutation = sql_info.contains_mutation || cypher_info.contains_mutation;
        StatementMutationInfo {
            contains_mutation,
            contains_destructive_mutation,
            mutation_clause: sql_info.mutation_clause.or(cypher_info.mutation_clause),
            destructive_clause: sql_info
                .destructive_clause
                .or(cypher_info.destructive_clause),
            recognized: sql_info.recognized && cypher_info.recognized,
        }
    }

    /// Statement-leading keywords that are known to start a read-only query.
    const READ_STATEMENT_KEYWORDS: &[&str] = &[
        "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "SELECT", "VALUES", "SHOW", "EXPLAIN",
        "TABLE", "USE", "LET", "FILTER", "FOR", "INSERT",
    ];

    /// Exact procedure names that are known to read data or schema without writing it.
    const READ_ONLY_PROCEDURES: &[&str] = &[
        // Neo4j and FalkorDB inspection and search procedures.
        "db.awaitIndex",
        "db.awaitIndexes",
        "db.constraints",
        "db.indexDetails",
        "db.indexes",
        "db.index.fulltext.queryNodes",
        "db.index.fulltext.queryRelationships",
        "db.index.vector.queryNodes",
        "db.index.vector.queryRelationships",
        "db.idx.fulltext.queryNodes",
        "db.idx.vector.queryNodes",
        "db.info",
        "db.labels",
        "db.ping",
        "db.propertyKeys",
        "db.relationshipTypes",
        "db.schema.nodeTypeProperties",
        "db.schema.relTypeProperties",
        "db.schema.visualization",
        "db.stats.retrieve",
        "dbms.cluster.overview",
        "dbms.components",
        "dbms.functions",
        "dbms.listConfig",
        "dbms.listConnections",
        "dbms.listQueries",
        "dbms.listTransactions",
        "dbms.procedures",
        "dbms.routing.getRoutingTable",
        "dbms.showCurrentUser",
        // Memgraph inspection and search procedures.
        "mg.functions",
        "mg.procedures",
        "schema.node_type_properties",
        "schema.rel_type_properties",
        "vector_search.search",
    ];

    /// Procedure-name prefixes whose calls are known not to write graph data or schema.
    ///
    /// Each family must contain only read-only procedures; families with a mutating
    /// member (for example `apoc.index`, which can add and remove index entries) are
    /// deliberately absent.
    const READ_ONLY_PROCEDURE_PREFIXES: &[&str] = &[
        "apoc.meta",
        "apoc.help",
        "apoc.version",
        "apoc.coll",
        "apoc.text",
        "apoc.convert",
        "apoc.date",
        "apoc.map",
        "apoc.number",
        "apoc.path",
        "apoc.algo",
    ];

    fn procedure_is_known_read(procedure: &str) -> bool {
        let full = procedure.to_ascii_lowercase();
        if full.is_empty()
            || procedure_is_mutating(None, &full)
            || procedure_is_destructive(None, &full)
        {
            return false;
        }
        if READ_ONLY_PROCEDURES
            .iter()
            .any(|name| full.eq_ignore_ascii_case(name))
        {
            return true;
        }
        if full.starts_with("text_search.search") {
            return true;
        }
        READ_ONLY_PROCEDURE_PREFIXES.iter().any(|prefix| {
            full == *prefix
                || full
                    .strip_prefix(prefix)
                    .is_some_and(|rest| rest.starts_with('.'))
        })
    }

    fn skip_balanced_delimiters(
        chars: &[char],
        open_index: usize,
        open: char,
        close: char,
    ) -> Option<usize> {
        if chars.get(open_index) != Some(&open) {
            return None;
        }
        let mut depth = 1usize;
        let mut index = open_index + 1;
        while index < chars.len() {
            if chars[index] == open {
                depth += 1;
            } else if chars[index] == close {
                depth -= 1;
                if depth == 0 {
                    return Some(index + 1);
                }
            }
            index += 1;
        }
        None
    }

    /// Returns `true` when every procedure call in `sanitized` is on the read-only allowlist.
    ///
    /// A `CALL` can appear after `UNION`, `WITH`, `MATCH` or any other clause, so every
    /// occurrence is checked. `CALL { ... }` and `CALL (vars) { ... }` are subqueries
    /// rather than procedure calls; their inner clauses and calls are still checked.
    fn statement_calls_are_known_reads(sanitized: &str) -> bool {
        let chars: Vec<char> = sanitized.chars().collect();
        let mut index = 0usize;
        while index < chars.len() {
            if !is_statement_word_char(chars[index]) {
                index += 1;
                continue;
            }
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase();
            if word != "CALL" {
                continue;
            }
            let mut next = index;
            while next < chars.len() && chars[next].is_whitespace() {
                next += 1;
            }
            if next < chars.len() && chars[next] == '{' {
                continue;
            }
            if next < chars.len() && chars[next] == '(' {
                if let Some(after_paren) = skip_balanced_delimiters(&chars, next, '(', ')') {
                    let mut brace = after_paren;
                    while brace < chars.len() && chars[brace].is_whitespace() {
                        brace += 1;
                    }
                    if brace < chars.len() && chars[brace] == '{' {
                        index = brace + 1;
                        continue;
                    }
                }
            }
            let (procedure, after) = parse_statement_procedure(&chars, index);
            if procedure.is_empty() || !statement_procedure_call_follows(&chars, after) {
                continue;
            }
            if !procedure_is_known_read(&procedure) {
                return false;
            }
            index = after;
        }
        true
    }

    /// Returns `true` when the name parsed after `CALL` is followed by a procedure-call
    /// shape (`(`, `YIELD`, a statement end) rather than being an identifier that only
    /// happens to be spelled `call`.
    fn statement_procedure_call_follows(chars: &[char], mut index: usize) -> bool {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() || chars[index] == '(' || chars[index] == ';' {
            return true;
        }
        let (word, _) = next_statement_word(chars, index);
        word == "YIELD"
    }

    /// Skips a comment, quoted token, or dollar-quoted string in SQL outer syntax.
    fn skip_sql_opaque(chars: &[char], index: usize) -> Option<usize> {
        let ch = chars[index];
        if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
            let mut cursor = index + 2;
            while cursor < chars.len() && chars[cursor] != '\n' && chars[cursor] != '\r' {
                cursor += 1;
            }
            return Some(cursor);
        }
        if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
            return skip_block_comment(chars, index, true).map(|(next, _)| next);
        }
        if starts_sql_quoted(chars, index) {
            return skip_sql_quoted(chars, index);
        }
        if ch == '$' {
            return sql_dollar_quote_bounds(chars, index).map(|(_, _, past_end, _)| past_end);
        }
        None
    }

    /// Returns the trimmed span of the second argument, which is where AGE
    /// `cypher(<graph>, <query>)` puts the query.
    fn age_cypher_second_argument_span(chars: &[char], open: usize) -> Option<(usize, usize)> {
        let mut index = open + 1;
        let mut depth = 1usize;
        let mut argument = 0usize;
        let mut argument_start = index;
        while index < chars.len() {
            let ch = chars[index];
            if let Some(next) = skip_sql_opaque(chars, index) {
                index = next;
                continue;
            }
            if ch == '(' {
                depth += 1;
                index += 1;
                continue;
            }
            if ch == ')' {
                depth -= 1;
                if depth == 0 {
                    return second_argument_span(chars, argument, argument_start, index);
                }
                index += 1;
                continue;
            }
            if ch == ',' && depth == 1 {
                if let Some(span) = second_argument_span(chars, argument, argument_start, index) {
                    return Some(span);
                }
                argument += 1;
                argument_start = index + 1;
                index += 1;
                continue;
            }
            index += 1;
        }
        None
    }

    fn second_argument_span(
        chars: &[char],
        argument: usize,
        start: usize,
        end: usize,
    ) -> Option<(usize, usize)> {
        if argument != 1 {
            return None;
        }
        let mut first = start;
        while first < end && chars[first].is_whitespace() {
            first += 1;
        }
        let mut last = end;
        while last > first && chars[last - 1].is_whitespace() {
            last -= 1;
        }
        if first >= last {
            return None;
        }
        Some((first, last))
    }

    /// Returns the body spans of every dollar-quoted part of an AGE
    /// `cypher(<graph>, $$...$$ ...)` query argument.
    ///
    /// Both `cypher(...)` and `ag_catalog.cypher(...)` are recognized. The graph
    /// argument may be a string literal, a parameter or a nested expression. A
    /// query built by concatenating several dollar-quoted parts is classified part
    /// by part rather than only when the whole argument is one literal.
    fn age_cypher_body_spans(chars: &[char], sanitized: &[char]) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut index = 0usize;
        while index < sanitized.len() {
            if !is_statement_word_char(sanitized[index]) {
                index += 1;
                continue;
            }
            let start = index;
            while index < sanitized.len() && is_statement_word_char(sanitized[index]) {
                index += 1;
            }
            let word: String = sanitized[start..index].iter().collect();
            if !word.eq_ignore_ascii_case("cypher") {
                continue;
            }
            let mut open = index;
            while open < sanitized.len() && sanitized[open].is_whitespace() {
                open += 1;
            }
            if open >= sanitized.len() || sanitized[open] != '(' {
                continue;
            }
            let Some((argument_start, argument_end)) = age_cypher_second_argument_span(chars, open)
            else {
                continue;
            };
            let mut cursor = argument_start;
            while cursor < argument_end {
                if chars[cursor] == '$'
                    && let Some((body_start, body_end, past_end, true)) =
                        sql_dollar_quote_bounds(chars, cursor)
                    && body_end <= argument_end
                {
                    spans.push((body_start, body_end));
                    cursor = past_end;
                    continue;
                }
                cursor += 1;
            }
        }
        spans
    }

    fn is_cypher_version_token(chars: &[char], mut index: usize) -> Option<usize> {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        let start = index;
        while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
            index += 1;
        }
        if index == start || !chars[start..index].iter().any(|c| c.is_ascii_digit()) {
            return None;
        }
        if index < chars.len() && !chars[index].is_whitespace() && chars[index] != ';' {
            return None;
        }
        Some(index)
    }

    /// Returns `true` when every top-level statement in `chars` starts with a known
    /// read keyword, a `CALL { ... }` subquery whose inner statement is also a known
    /// read, a `CYPHER <version>` / `PROFILE` prefix followed by a known read, or a
    /// known non-mutating procedure call.
    fn leading_statement_chars_are_known_read(chars: &[char]) -> bool {
        let mut index = 0usize;
        let mut expecting_leading = true;
        let mut consumed_prefix = false;
        let mut saw_statement = false;

        while index < chars.len() {
            let ch = chars[index];
            if ch == ';' {
                if consumed_prefix {
                    return false;
                }
                expecting_leading = true;
                index += 1;
                continue;
            }
            if ch.is_whitespace() {
                index += 1;
                continue;
            }
            if is_statement_word_char(ch) {
                let start = index;
                while index < chars.len() && is_statement_word_char(chars[index]) {
                    index += 1;
                }
                let word: String = chars[start..index]
                    .iter()
                    .collect::<String>()
                    .to_ascii_uppercase();
                if expecting_leading {
                    if word == "CYPHER" {
                        let Some(after_version) = is_cypher_version_token(chars, index) else {
                            return false;
                        };
                        index = after_version;
                        consumed_prefix = true;
                        continue;
                    }
                    if word == "PROFILE" {
                        consumed_prefix = true;
                        continue;
                    }
                    consumed_prefix = false;
                    expecting_leading = false;
                    saw_statement = true;

                    if word == "CALL" {
                        let mut next = index;
                        while next < chars.len() && chars[next].is_whitespace() {
                            next += 1;
                        }
                        if next < chars.len() && chars[next] == '{' {
                            let Some(after_brace) = skip_balanced_delimiters(chars, next, '{', '}')
                            else {
                                return false;
                            };
                            if !leading_statement_chars_are_known_read(
                                &chars[next + 1..after_brace - 1],
                            ) {
                                return false;
                            }
                            index = after_brace;
                            continue;
                        }
                        if next < chars.len() && chars[next] == '(' {
                            let Some(after_paren) = skip_balanced_delimiters(chars, next, '(', ')')
                            else {
                                return false;
                            };
                            let mut brace = after_paren;
                            while brace < chars.len() && chars[brace].is_whitespace() {
                                brace += 1;
                            }
                            if brace < chars.len() && chars[brace] == '{' {
                                let Some(after_brace) =
                                    skip_balanced_delimiters(chars, brace, '{', '}')
                                else {
                                    return false;
                                };
                                if !leading_statement_chars_are_known_read(
                                    &chars[brace + 1..after_brace - 1],
                                ) {
                                    return false;
                                }
                                index = after_brace;
                                continue;
                            }
                            return false;
                        }
                        let (procedure, next) = parse_statement_procedure(chars, index);
                        index = next;
                        if !procedure_is_known_read(&procedure) {
                            return false;
                        }
                    } else if !READ_STATEMENT_KEYWORDS.contains(&word.as_str()) {
                        return false;
                    }
                }
                continue;
            }
            if expecting_leading {
                return false;
            }
            index += 1;
        }

        saw_statement && !consumed_prefix
    }

    fn leading_statement_is_known_read(sanitized: &str) -> bool {
        let chars: Vec<char> = sanitized.chars().collect();
        leading_statement_chars_are_known_read(&chars)
    }

    /// Classifies a raw statement for fail-closed protected-profile governance using
    /// conservative rules for both SQL and Cypher targets.
    pub fn classify_statement_governance(statement: &str) -> StatementMutationInfo {
        classify_statement_governance_for_syntax(statement, GovernanceSyntax::Unknown)
    }

    /// Classifies a raw statement for fail-closed protected-profile governance under
    /// the target engine's lexical rules (`Sql`, `Cypher`, or `Unknown` to require both).
    pub fn classify_statement_governance_for_syntax(
        statement: &str,
        syntax: GovernanceSyntax,
    ) -> StatementMutationInfo {
        match syntax {
            GovernanceSyntax::Sql => {
                classify_statement_governance_for_dialect(statement, LexDialect::Sql, 0)
            }
            GovernanceSyntax::Cypher => {
                classify_statement_governance_for_dialect(statement, LexDialect::Cypher, 0)
            }
            GovernanceSyntax::Unknown => {
                let sql = classify_statement_governance_for_dialect(statement, LexDialect::Sql, 0);
                let cypher =
                    classify_statement_governance_for_dialect(statement, LexDialect::Cypher, 0);
                StatementMutationInfo {
                    contains_mutation: sql.contains_mutation || cypher.contains_mutation,
                    contains_destructive_mutation: sql.contains_destructive_mutation
                        || cypher.contains_destructive_mutation,
                    mutation_clause: sql.mutation_clause.or(cypher.mutation_clause),
                    destructive_clause: sql.destructive_clause.or(cypher.destructive_clause),
                    recognized: sql.recognized && cypher.recognized,
                }
            }
        }
    }

    /// Maximum nesting of AGE `cypher()` bodies classified recursively.
    const MAX_GOVERNANCE_DEPTH: usize = 8;

    fn unrecognized_statement_info() -> StatementMutationInfo {
        StatementMutationInfo {
            contains_mutation: false,
            contains_destructive_mutation: false,
            mutation_clause: None,
            destructive_clause: None,
            recognized: false,
        }
    }

    fn classify_statement_governance_for_dialect(
        statement: &str,
        dialect: LexDialect,
        depth: usize,
    ) -> StatementMutationInfo {
        if depth > MAX_GOVERNANCE_DEPTH {
            return unrecognized_statement_info();
        }
        let Some(sanitized) = sanitize_statement_for_dialect(statement, dialect) else {
            return unrecognized_statement_info();
        };
        let allow_entity_replace = dialect == LexDialect::Cypher;
        let mut mutations = classify_sanitized_mutations(&sanitized, allow_entity_replace);
        let mut recognized = leading_statement_is_known_read(&sanitized)
            && statement_calls_are_known_reads(&sanitized);

        if dialect == LexDialect::Sql {
            let chars: Vec<char> = statement.chars().collect();
            let sanitized_chars: Vec<char> = sanitized.chars().collect();
            let age_bodies = age_cypher_body_spans(&chars, &sanitized_chars);

            let mut index = 0usize;
            while index < chars.len() {
                if chars[index] == '$'
                    && let Some((body_start, body_end, past_end, true)) =
                        sql_dollar_quote_bounds(&chars, index)
                {
                    let body: String = chars[body_start..body_end].iter().collect();
                    if age_bodies
                        .iter()
                        .any(|(start, end)| *start == body_start && *end == body_end)
                    {
                        let body_info = classify_statement_governance_for_dialect(
                            &body,
                            LexDialect::Cypher,
                            depth + 1,
                        );
                        if body_info.contains_destructive_mutation {
                            mutations.contains_destructive_mutation = true;
                            if mutations.destructive_clause.is_none() {
                                mutations.destructive_clause = body_info.destructive_clause;
                            }
                        }
                        if body_info.contains_mutation {
                            mutations.contains_mutation = true;
                            if mutations.mutation_clause.is_none() {
                                mutations.mutation_clause = body_info.mutation_clause;
                            }
                        }
                        if !body_info.recognized {
                            recognized = false;
                        }
                    } else {
                        // Any other dollar-quoted body is opaque, but a destructive
                        // clause inside it must fail closed rather than hide.
                        let body_info = classify_statement_mutations(&body);
                        if body_info.contains_destructive_mutation {
                            mutations.contains_destructive_mutation = true;
                            if mutations.destructive_clause.is_none() {
                                mutations.destructive_clause = body_info.destructive_clause;
                            }
                        }
                    }
                    index = past_end;
                    continue;
                }
                index += 1;
            }
        }

        mutations.recognized = recognized;
        mutations
    }
}

fn benchmark_governance_classification(c: &mut Criterion) {
    let sql_short = "SELECT p.id, p.name FROM person p WHERE p.active = true AND p.age >= 21 ORDER BY p.name LIMIT 25";

    let age_cypher = "SELECT * FROM ag_catalog.cypher('movies_graph', $$         /* fetch co-actors */         MATCH (p:Person {name: 'Keanu Reeves'})-[:ACTED_IN]->(m:Movie)<-[:ACTED_IN]-(co:Person)         WHERE m.released >= 1999 AND co.name <> 'Keanu Reeves'         RETURN co.name AS co_actor, m.title AS title, count(*) AS films         ORDER BY films DESC, co_actor ASC LIMIT 20 $$) AS (co_actor agtype, title agtype, films agtype)";

    let cypher_query = "CYPHER 25 MATCH (a:Person)-[r:KNOWS]->(b:Person)--(c:Company)         WHERE a.`active_flag` = true AND b.name = 'Alice' /* inline note */         CALL db.labels() YIELD label RETURN a.name, c.name, label";

    let sql_cte_dollar = "WITH active_users AS MATERIALIZED (SELECT id, name FROM users WHERE status = 'ok')         SELECT u.id, $tag$hello 'world'$tag$ AS greeting FROM active_users u         WHERE /* outer /* nested */ comment */ u.id > 10";

    let cases = [
        (
            "governance_sql_short",
            sql_short,
            GovernanceSyntax::Sql,
            legacy_origin_main::GovernanceSyntax::Sql,
        ),
        (
            "governance_age_cypher_body",
            age_cypher,
            GovernanceSyntax::Sql,
            legacy_origin_main::GovernanceSyntax::Sql,
        ),
        (
            "governance_cypher",
            cypher_query,
            GovernanceSyntax::Cypher,
            legacy_origin_main::GovernanceSyntax::Cypher,
        ),
        (
            "governance_unknown_sql_cte",
            sql_cte_dollar,
            GovernanceSyntax::Unknown,
            legacy_origin_main::GovernanceSyntax::Unknown,
        ),
        (
            "governance_unknown_cypher",
            cypher_query,
            GovernanceSyntax::Unknown,
            legacy_origin_main::GovernanceSyntax::Unknown,
        ),
    ];

    let _ = black_box(legacy_origin_main::classify_statement_governance(
        sql_cte_dollar,
    ));

    for (name, stmt, syntax, legacy_syntax) in cases {
        let mut group = c.benchmark_group(name);
        group.bench_function("before_origin_main", |b| {
            b.iter(|| {
                black_box(
                    legacy_origin_main::classify_statement_governance_for_syntax(
                        black_box(stmt),
                        legacy_syntax,
                    ),
                )
            });
        });
        group.bench_function("after_voyager_lex", |b| {
            b.iter(|| {
                black_box(classify_statement_governance_for_syntax(
                    black_box(stmt),
                    syntax,
                ))
            });
        });
        group.finish();
    }
}

criterion_group!(benches, benchmark_governance_classification);
criterion_main!(benches);
