//! SQL clause scanning, CTE inspection, AGE `cypher()` body routing, and shared token classification.

use super::ParamSafetyLookup;
use super::cypher::{
    StatementCallRole, parse_statement_detach_procedure, procedure_is_destructive,
    procedure_is_mutating, scan_set_clause_destructive_with_params, statement_call_role,
};
use super::legacy::StatementMutationInfo;
use super::safety_net::{
    ascii_ident_subwords, base_statement_word_subwords, has_suspicious_dollar_adjacency,
    is_valid_named_param, is_valid_unquoted_ident, token_has_lexical_anomaly,
};
use voyager_lex::pg_params::{AgeBodyScanOptions, age_cypher_body_spans as lex_age_cypher_spans};
use voyager_lex::{DialectConfig, Span, Token, TokenKind};

pub(crate) fn sql_data_modifying_cte_clause(tokens: &[Token], src: &str) -> Option<&'static str> {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("AS") {
            continue;
        }
        let mut open = index;
        if let Some(next) = tokens.get(open).filter(|t| t.kind == TokenKind::Ident) {
            let word = next.text(src);
            if word.eq_ignore_ascii_case("MATERIALIZED") {
                open += 1;
            } else if word.eq_ignore_ascii_case("NOT")
                && tokens.get(open + 1).is_some_and(|t| {
                    t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("MATERIALIZED")
                })
            {
                open += 2;
            }
        }
        if tokens.get(open).map(|t| t.kind) != Some(TokenKind::LParen) {
            continue;
        }
        if let Some(body_tok) = tokens.get(open + 1).filter(|t| t.kind == TokenKind::Ident) {
            let body = body_tok.text(src);
            if body.eq_ignore_ascii_case("UPDATE") {
                return Some("UPDATE");
            }
            if body.eq_ignore_ascii_case("DELETE") {
                return Some("DELETE");
            }
            if body.eq_ignore_ascii_case("MERGE") {
                return Some("MERGE");
            }
        }
    }
    None
}

pub(crate) fn sql_insert_on_conflict_do_update(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    let mut saw_on_conflict = false;
    let mut saw_do = false;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident {
            continue;
        }
        let word = tok.text(src);
        if word.eq_ignore_ascii_case("ON")
            && tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("CONFLICT")
            })
        {
            saw_on_conflict = true;
            index += 1;
            continue;
        }
        if saw_on_conflict && word.eq_ignore_ascii_case("DO") {
            saw_do = true;
        } else if saw_do && word.eq_ignore_ascii_case("UPDATE") {
            return true;
        }
    }
    false
}

/// Returns the token [`Span`]s of every dollar-quoted part of a bare AGE
/// `cypher(<graph>, $$...$$ ...)` query argument.
pub(crate) fn age_cypher_body_spans(tokens: &[Token], src: &str) -> Vec<Span> {
    lex_age_cypher_spans(tokens, src, AgeBodyScanOptions::new())
        .into_iter()
        .map(|entry| entry.span)
        .collect()
}

struct MutationScanState<'a> {
    allow_entity_replace: bool,
    sql_keywords: bool,
    recognized: bool,
    mutation_clause: Option<&'static str>,
    destructive_clause: Option<&'static str>,
    params: Option<&'a dyn ParamSafetyLookup>,
}

pub(crate) const SQL_EXPRESSION_PREFIXES: &[&str] = &[
    "SELECT", "WHERE", "AND", "OR", "NOT", "HAVING", "BY", "CASE", "WHEN", "THEN", "ELSE",
    "DISTINCT", "AS", "RETURN", "WITH", "UNWIND", "YIELD", "UNION", "ALL", "LIMIT", "SKIP",
    "ORDER", "FROM", "USING", "IN", "IS", "LIKE", "BETWEEN",
];

pub(crate) const SQL_MUTATION_KEYWORDS: &[&str] = &[
    "CALL", "DETACH", "DELETE", "SET", "CREATE", "MERGE", "INSERT", "UPDATE", "UPSERT", "ALTER",
    "REMOVE", "DROP", "TRUNCATE",
];

pub(crate) const SQL_RECOGNIZED_CLAUSE_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "LET", "FILTER", "FOR", "LOAD", "SELECT",
    "VALUES", "YIELD", "FOREACH", "USING", "WHERE", "ORDER", "SKIP", "LIMIT", "AS", "DISTINCT",
    "UNION", "CASE", "WHEN", "THEN", "ELSE", "END", "SHOW", "EXPLAIN", "PROFILE", "CYPHER",
    "TABLE", "USE",
];

fn previous_word_is_expression_prefix(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(prev) = index.checked_sub(2).and_then(|i| tokens.get(i)) else {
        return false;
    };
    if prev.kind != TokenKind::Ident {
        return false;
    }
    let word = prev.text(src);
    SQL_EXPRESSION_PREFIXES
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw))
}

fn set_word_starts_clause(tokens: &[Token], index: usize, src: &str) -> bool {
    // `index` points at the token after SET; the previous token is at index-2.
    let Some(prev) = index.checked_sub(2).and_then(|i| tokens.get(i)) else {
        return true;
    };
    match prev.kind {
        TokenKind::Semicolon | TokenKind::RParen => true,
        TokenKind::Ident => !previous_word_is_expression_prefix(tokens, index, src),
        _ => false,
    }
}

impl MutationScanState<'_> {
    fn apply_word(
        &mut self,
        word: &str,
        tokens: &[Token],
        mut index: usize,
        src: &str,
        mark_recognized: bool,
    ) -> usize {
        if word.eq_ignore_ascii_case("CALL") {
            if mark_recognized {
                self.recognized = true;
            }
            if let Some((procedure, next)) = parse_statement_detach_procedure(tokens, index, src) {
                if procedure_is_mutating(None, &procedure) && self.mutation_clause.is_none() {
                    self.mutation_clause = Some("CALL");
                }
                if procedure_is_destructive(None, &procedure) && self.destructive_clause.is_none() {
                    self.destructive_clause = Some("CALL");
                }
                if procedure.contains('.') && self.mutation_clause.is_none() {
                    self.mutation_clause = Some("DETACH DELETE");
                }
                return next;
            }
            match statement_call_role(tokens, index - 1, src, self.sql_keywords) {
                StatementCallRole::Procedure { procedure, after } => {
                    if procedure_is_mutating(None, &procedure) && self.mutation_clause.is_none() {
                        self.mutation_clause = Some("CALL");
                    }
                    if procedure_is_destructive(None, &procedure)
                        && self.destructive_clause.is_none()
                    {
                        self.destructive_clause = Some("CALL");
                    }
                    return after;
                }
                StatementCallRole::Subquery { .. }
                | StatementCallRole::Identifier
                | StatementCallRole::Ambiguous => return index,
            }
        } else if word.eq_ignore_ascii_case("DETACH") {
            if mark_recognized {
                self.recognized = true;
            }
            if tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::Ident && t.text(src).eq_ignore_ascii_case("DELETE")
            }) {
                index += 1;
                if self.mutation_clause.is_none() {
                    self.mutation_clause = Some("DETACH DELETE");
                }
                if self.destructive_clause.is_none() {
                    self.destructive_clause = Some("DETACH DELETE");
                }
            } else if self.mutation_clause.is_none() {
                self.mutation_clause = Some("DETACH DELETE");
            }
        } else if word.eq_ignore_ascii_case("SET") {
            let skip_as_identifier = if self.allow_entity_replace {
                previous_word_is_expression_prefix(tokens, index, src)
            } else {
                !set_word_starts_clause(tokens, index, src)
            };
            if skip_as_identifier {
                return index;
            }
            if mark_recognized {
                self.recognized = true;
            }
            if self.mutation_clause.is_none() {
                self.mutation_clause = Some("SET");
            }
            let (is_destructive, after_set) = scan_set_clause_destructive_with_params(
                tokens,
                index,
                src,
                self.allow_entity_replace,
                self.params,
            );
            if is_destructive && self.destructive_clause.is_none() {
                self.destructive_clause = Some("SET");
            }
            index = after_set;
        } else if word.eq_ignore_ascii_case("CREATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("CREATE");
        } else if word.eq_ignore_ascii_case("MERGE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("MERGE");
        } else if word.eq_ignore_ascii_case("INSERT") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("INSERT");
        } else if word.eq_ignore_ascii_case("UPDATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("UPDATE");
        } else if word.eq_ignore_ascii_case("UPSERT") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("UPSERT");
        } else if word.eq_ignore_ascii_case("ALTER") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("ALTER");
        } else if word.eq_ignore_ascii_case("DELETE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("DELETE");
            self.destructive_clause.get_or_insert("DELETE");
        } else if word.eq_ignore_ascii_case("REMOVE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("REMOVE");
            self.destructive_clause.get_or_insert("REMOVE");
        } else if word.eq_ignore_ascii_case("DROP") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("DROP");
            self.destructive_clause.get_or_insert("DROP");
        } else if word.eq_ignore_ascii_case("TRUNCATE") {
            if mark_recognized {
                self.recognized = true;
            }
            self.mutation_clause.get_or_insert("TRUNCATE");
            self.destructive_clause.get_or_insert("TRUNCATE");
        } else if mark_recognized
            && SQL_RECOGNIZED_CLAUSE_KEYWORDS
                .iter()
                .any(|kw| word.eq_ignore_ascii_case(kw))
        {
            self.recognized = true;
        }
        index
    }

    fn apply_anomalous_subwords<'a>(&mut self, subwords: impl Iterator<Item = &'a str>) {
        let mut prev_detach = false;
        for sub in subwords {
            if sub.eq_ignore_ascii_case("DETACH") {
                self.mutation_clause.get_or_insert("DETACH DELETE");
                prev_detach = true;
                continue;
            }
            if sub.eq_ignore_ascii_case("DELETE") {
                if prev_detach {
                    self.mutation_clause.get_or_insert("DETACH DELETE");
                    self.destructive_clause.get_or_insert("DETACH DELETE");
                } else {
                    self.mutation_clause.get_or_insert("DELETE");
                    self.destructive_clause.get_or_insert("DELETE");
                }
            } else if sub.eq_ignore_ascii_case("SET") {
                self.mutation_clause.get_or_insert("SET");
                self.destructive_clause.get_or_insert("SET");
            } else if sub.eq_ignore_ascii_case("CREATE") {
                self.mutation_clause.get_or_insert("CREATE");
            } else if sub.eq_ignore_ascii_case("MERGE") {
                self.mutation_clause.get_or_insert("MERGE");
            } else if sub.eq_ignore_ascii_case("INSERT") {
                self.mutation_clause.get_or_insert("INSERT");
            } else if sub.eq_ignore_ascii_case("UPDATE") {
                self.mutation_clause.get_or_insert("UPDATE");
            } else if sub.eq_ignore_ascii_case("UPSERT") {
                self.mutation_clause.get_or_insert("UPSERT");
            } else if sub.eq_ignore_ascii_case("ALTER") {
                self.mutation_clause.get_or_insert("ALTER");
            } else if sub.eq_ignore_ascii_case("REMOVE") {
                self.mutation_clause.get_or_insert("REMOVE");
                self.destructive_clause.get_or_insert("REMOVE");
            } else if sub.eq_ignore_ascii_case("DROP") {
                self.mutation_clause.get_or_insert("DROP");
                self.destructive_clause.get_or_insert("DROP");
            } else if sub.eq_ignore_ascii_case("TRUNCATE") {
                self.mutation_clause.get_or_insert("TRUNCATE");
                self.destructive_clause.get_or_insert("TRUNCATE");
            }
            prev_detach = false;
        }
    }

    fn apply_non_ascii_token_subwords(&mut self, tok: Token, src: &str, dialect: DialectConfig) {
        match tok.kind {
            TokenKind::Ident => {
                let word = tok.text(src);
                if word.is_ascii() {
                    return;
                }
                if !is_valid_unquoted_ident(word, dialect.dollar_in_ident_cont) {
                    self.apply_anomalous_subwords(ascii_ident_subwords(word));
                } else if word.chars().any(|ch| !ch.is_alphanumeric()) {
                    self.apply_anomalous_subwords(base_statement_word_subwords(word));
                }
            }
            TokenKind::NamedParam => {
                let text = tok.text(src);
                if text.is_ascii() || text.starts_with("$`") {
                    return;
                }
                if !is_valid_named_param(text) {
                    let rest = text.strip_prefix('$').unwrap_or(text);
                    self.apply_anomalous_subwords(ascii_ident_subwords(rest));
                } else {
                    let rest = text.strip_prefix('$').unwrap_or(text);
                    if rest.chars().any(|ch| !ch.is_alphanumeric()) {
                        self.apply_anomalous_subwords(base_statement_word_subwords(text));
                    }
                }
            }
            _ => {}
        }
    }
}

pub(crate) fn classify_tokens_mutations(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    allow_entity_replace: bool,
    ignored_anomaly_spans: &[Span],
) -> (StatementMutationInfo, bool) {
    classify_tokens_mutations_with_params(
        tokens,
        src,
        dialect,
        allow_entity_replace,
        ignored_anomaly_spans,
        None,
    )
}

pub(crate) fn classify_tokens_mutations_with_params(
    tokens: &[Token],
    src: &str,
    dialect: DialectConfig,
    allow_entity_replace: bool,
    ignored_anomaly_spans: &[Span],
    params: Option<&dyn ParamSafetyLookup>,
) -> (StatementMutationInfo, bool) {
    let mut index = 0usize;
    let saw_lexical_anomaly =
        has_suspicious_dollar_adjacency(tokens, dialect, ignored_anomaly_spans)
            || tokens
                .iter()
                .any(|&tok| token_has_lexical_anomaly(tok, src, dialect, ignored_anomaly_spans));
    let mut state = MutationScanState {
        allow_entity_replace,
        sql_keywords: dialect.dollar_quotes,
        recognized: false,
        mutation_clause: None,
        destructive_clause: None,
        params,
    };

    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if ignored_anomaly_spans.iter().any(|span| {
            span.start <= tok.span.start
                && tok.span.end <= span.end
                && src
                    .get(span.start as usize..span.end as usize)
                    .is_some_and(|text| text.starts_with('`') || text.starts_with("$`"))
        }) {
            continue;
        }
        let prev_index = index;
        if tok.kind == TokenKind::Ident && tok.text(src).is_ascii() {
            index = state.apply_word(tok.text(src), tokens, index, src, true);
        } else {
            state.apply_non_ascii_token_subwords(tok, src, dialect);
        }
        if index > prev_index {
            for &skipped in &tokens[prev_index..index] {
                state.apply_non_ascii_token_subwords(skipped, src, dialect);
            }
        }
    }

    if !allow_entity_replace && state.destructive_clause.is_none() {
        if let Some(clause) = sql_data_modifying_cte_clause(tokens, src) {
            state.destructive_clause = Some(clause);
        } else if sql_insert_on_conflict_do_update(tokens, src) {
            state.destructive_clause = Some("UPDATE");
        }
    }

    let info = StatementMutationInfo {
        contains_mutation: state.mutation_clause.is_some(),
        contains_destructive_mutation: state.destructive_clause.is_some(),
        mutation_clause: state.mutation_clause,
        destructive_clause: state.destructive_clause,
        recognized: state.recognized && !saw_lexical_anomaly,
    };
    (info, saw_lexical_anomaly)
}

#[cfg(test)]
mod tests {
    use super::*;
    use voyager_lex::Lexer;

    #[test]
    fn governance_age_scanner_pins_bare_cypher_concat_and_ignores_quoted() {
        let bare = "SELECT * FROM cypher('g', $$ RETURN 1 $$ || $$ RETURN 2 $$) AS (v agtype)";
        let bare_toks: Vec<_> = Lexer::new(bare, DialectConfig::SQL_POSTGRES)
            .non_trivia()
            .collect();
        assert_eq!(age_cypher_body_spans(&bare_toks, bare).len(), 2);

        let quoted = "SELECT * FROM \"cypher\"('g', $$ DROP TABLE t $$) AS (v agtype)";
        let quoted_toks: Vec<_> = Lexer::new(quoted, DialectConfig::SQL_POSTGRES)
            .non_trivia()
            .collect();
        assert!(age_cypher_body_spans(&quoted_toks, quoted).is_empty());
    }
}
