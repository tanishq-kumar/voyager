//! Cypher and GQL statement clause, procedure, and `SET` scanning helpers.

use super::safety_net::{ascii_ident_subwords, is_destructive_clause_word};
use voyager_lex::{Token, TokenKind};

/// Procedure-name prefixes known to write to the graph or schema.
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

/// Statement-leading keywords that are known to start a read-only query.
pub(crate) const READ_STATEMENT_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "SELECT", "VALUES", "SHOW", "EXPLAIN",
    "TABLE", "USE", "LET", "FILTER", "FOR", "INSERT",
];

/// Exact procedure names that are known to read data or schema without writing it.
const READ_ONLY_PROCEDURES: &[&str] = &[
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
    "mg.functions",
    "mg.procedures",
    "schema.node_type_properties",
    "schema.rel_type_properties",
    "vector_search.search",
];

/// Procedure-name prefixes whose calls are known not to write graph data or schema.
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

pub(crate) fn procedure_is_known_read(procedure: &str) -> bool {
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

fn unquote_backtick_ident(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('`')?.strip_suffix('`')?;
    if inner.contains("``") {
        Some(inner.replace("``", "`"))
    } else {
        Some(inner.to_string())
    }
}

/// Clause keywords that can never name a procedure after `CALL`.
const PROCEDURE_CLAUSE_KEYWORDS: &[&str] = &[
    "ALTER", "AS", "CALL", "CREATE", "DELETE", "DETACH", "DROP", "FINISH", "FOREACH", "INSERT",
    "LIMIT", "LOAD", "MATCH", "MERGE", "OPTIONAL", "ORDER", "REMOVE", "RETURN", "SET", "SHOW",
    "SKIP", "TRUNCATE", "UNION", "UNWIND", "UPDATE", "UPSERT", "USE", "WHERE", "WITH", "YIELD",
];

pub(crate) fn is_procedure_clause_keyword(word: &str) -> bool {
    PROCEDURE_CLAUSE_KEYWORDS.contains(&word.to_ascii_uppercase().as_str())
}

pub(crate) fn parse_statement_procedure(
    tokens: &[Token],
    mut index: usize,
    src: &str,
) -> (String, usize) {
    let clause_index = index;
    let mut name = String::new();
    while let Some(tok) = tokens.get(index) {
        let segment = match tok.kind {
            TokenKind::Ident => tok.text(src).to_string(),
            TokenKind::QuotedIdent => {
                let Some(unquoted) = unquote_backtick_ident(tok.text(src)) else {
                    break;
                };
                if unquoted.is_empty() {
                    break;
                }
                unquoted
            }
            _ => break,
        };
        if name.is_empty() && tok.kind == TokenKind::Ident && is_procedure_clause_keyword(&segment)
        {
            return (String::new(), clause_index);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&segment);
        index += 1;
        if tokens.get(index).is_some_and(|t| t.kind == TokenKind::Dot) {
            index += 1;
        } else {
            break;
        }
    }
    (name, index)
}

fn is_set_clause_terminator(word: &str) -> bool {
    const TERMINATORS: &[&str] = &[
        "MATCH",
        "OPTIONAL",
        "WHERE",
        "WITH",
        "RETURN",
        "UNWIND",
        "CREATE",
        "MERGE",
        "ON",
        "SET",
        "DELETE",
        "DETACH",
        "REMOVE",
        "CALL",
        "FOREACH",
        "UNION",
        "YIELD",
        "ORDER",
        "SKIP",
        "LIMIT",
        "LOAD",
        "FINISH",
        "USE",
        "LET",
        "FILTER",
        "FOR",
        "FROM",
        "INTO",
        "VALUES",
        "RETURNING",
    ];
    TERMINATORS.iter().any(|kw| word.eq_ignore_ascii_case(kw))
}

fn ident_is_dollar_continuation(tokens: &[Token], index: usize) -> bool {
    let Some(tok) = tokens.get(index).filter(|t| t.kind == TokenKind::Ident) else {
        return false;
    };
    let glued = |other: &Token| {
        matches!(
            other.kind,
            TokenKind::Dollar | TokenKind::NamedParam | TokenKind::PositionalParam
        )
    };
    index
        .checked_sub(1)
        .and_then(|prev| tokens.get(prev))
        .is_some_and(|prev| glued(prev) && prev.span.end == tok.span.start)
        || tokens
            .get(index + 1)
            .is_some_and(|next| glued(next) && tok.span.end == next.span.start)
}

fn strip_outer_parens(mut tokens: &[Token]) -> &[Token] {
    loop {
        if tokens.len() < 2
            || tokens[0].kind != TokenKind::LParen
            || tokens[tokens.len() - 1].kind != TokenKind::RParen
        {
            return tokens;
        }
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (offset, tok) in tokens.iter().enumerate() {
            match tok.kind {
                TokenKind::LParen => depth += 1,
                TokenKind::RParen => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && offset + 1 < tokens.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps_all {
            return tokens;
        }
        tokens = &tokens[1..tokens.len() - 1];
    }
}

fn split_top_level_tokens(tokens: &[Token], separator: TokenKind) -> Vec<&[Token]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for (index, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            kind if kind == separator && paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&tokens[start..index]);
                start = index + 1;
            }
            _ => {}
        }
    }
    parts.push(&tokens[start..]);
    parts
}

fn find_top_level_colon(tokens: &[Token]) -> Option<usize> {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    for (index, tok) in tokens.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Colon if paren == 0 && bracket == 0 && brace == 0 => return Some(index),
            _ => {}
        }
    }
    None
}

pub(crate) fn is_string_literal_kind(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::StringLit
            | TokenKind::EscapeStringLit
            | TokenKind::UnicodeStringLit
            | TokenKind::BitStringLit
            | TokenKind::HexStringLit
            | TokenKind::NationalStringLit
            | TokenKind::DollarStringLit { .. }
    )
}

fn is_non_null_literal(tokens: &[Token], src: &str) -> bool {
    if tokens.is_empty() {
        return false;
    }
    if tokens.len() == 1 {
        let tok = tokens[0];
        if is_string_literal_kind(tok.kind)
            || matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit)
        {
            return true;
        }
        if tok.kind == TokenKind::Ident {
            let word = tok.text(src);
            return word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE");
        }
        return false;
    }
    if tokens.len() == 2
        && matches!(tokens[0].kind, TokenKind::Plus | TokenKind::Minus)
        && matches!(tokens[1].kind, TokenKind::IntLit | TokenKind::FloatLit)
    {
        return true;
    }
    if tokens[0].kind == TokenKind::LBracket && tokens[tokens.len() - 1].kind == TokenKind::RBracket
    {
        let inner = &tokens[1..tokens.len() - 1];
        if inner.is_empty() {
            return true;
        }
        return split_top_level_tokens(inner, TokenKind::Comma)
            .into_iter()
            .all(|part| is_non_null_literal(part, src));
    }
    if tokens[0].kind == TokenKind::LBrace && tokens[tokens.len() - 1].kind == TokenKind::RBrace {
        let inner = &tokens[1..tokens.len() - 1];
        if inner.is_empty() {
            return true;
        }
        return split_top_level_tokens(inner, TokenKind::Comma)
            .into_iter()
            .all(|entry| {
                let Some(colon) = find_top_level_colon(entry) else {
                    return false;
                };
                is_non_null_literal(&entry[colon + 1..], src)
            });
    }
    false
}

fn set_map_merge_is_destructive(rhs: &[Token], src: &str) -> bool {
    let value = strip_outer_parens(rhs);
    if value.first().map(|t| t.kind) != Some(TokenKind::LBrace)
        || value.last().map(|t| t.kind) != Some(TokenKind::RBrace)
    {
        return true;
    }
    !is_non_null_literal(value, src)
}

fn set_item_is_destructive(item: &[Token], src: &str, allow_entity_replace: bool) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut eq_pos: Option<usize> = None;
    let mut is_plus_eq = false;

    for (i, tok) in item.iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::PlusEq if paren == 0 && bracket == 0 && brace == 0 => {
                is_plus_eq = true;
                eq_pos = Some(i);
                break;
            }
            TokenKind::Colon if paren == 0 && bracket == 0 && brace == 0 => {
                return false;
            }
            TokenKind::Eq if paren == 0 && bracket == 0 && brace == 0 => {
                eq_pos = Some(i);
                break;
            }
            _ => {}
        }
    }

    let Some(eq) = eq_pos else {
        return false;
    };
    let lhs = &item[..eq];
    let rhs = &item[eq + 1..];
    let has_property_target = lhs
        .iter()
        .any(|tok| matches!(tok.kind, TokenKind::Dot | TokenKind::LBracket));
    if is_plus_eq {
        if has_property_target {
            return true;
        }
        return set_map_merge_is_destructive(rhs, src);
    }
    if has_property_target {
        return !is_non_null_literal(rhs, src);
    }
    allow_entity_replace
}

pub(crate) fn scan_set_clause_destructive(
    tokens: &[Token],
    start: usize,
    src: &str,
    allow_entity_replace: bool,
) -> (bool, usize) {
    let mut index = start;
    let mut item_start = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut destructive = false;

    while index < tokens.len() {
        match tokens[index].kind {
            TokenKind::LParen => {
                paren += 1;
                index += 1;
            }
            TokenKind::RParen => {
                if paren == 0 {
                    if set_item_is_destructive(
                        &tokens[item_start..index],
                        src,
                        allow_entity_replace,
                    ) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                paren -= 1;
                index += 1;
            }
            TokenKind::LBracket => {
                bracket += 1;
                index += 1;
            }
            TokenKind::RBracket => {
                bracket = bracket.saturating_sub(1);
                index += 1;
            }
            TokenKind::LBrace => {
                brace += 1;
                index += 1;
            }
            TokenKind::RBrace => {
                if brace == 0 {
                    if set_item_is_destructive(
                        &tokens[item_start..index],
                        src,
                        allow_entity_replace,
                    ) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                brace -= 1;
                index += 1;
            }
            TokenKind::Semicolon if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                return (destructive, index);
            }
            TokenKind::Comma if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                index += 1;
                item_start = index;
            }
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && is_set_clause_terminator(tokens[index].text(src))
                    && ident_is_dollar_continuation(tokens, index) =>
            {
                if ascii_ident_subwords(tokens[index].text(src)).any(is_destructive_clause_word) {
                    destructive = true;
                }
                index += 1;
            }
            TokenKind::Ident
                if paren == 0
                    && bracket == 0
                    && brace == 0
                    && is_set_clause_terminator(tokens[index].text(src))
                    && !(tokens[index].text(src).eq_ignore_ascii_case("CALL")
                        && set_word_is_assignment_target(tokens, index + 1)) =>
            {
                if set_item_is_destructive(&tokens[item_start..index], src, allow_entity_replace) {
                    destructive = true;
                }
                return (destructive, index);
            }
            _ => {
                index += 1;
            }
        }
    }

    if set_item_is_destructive(&tokens[item_start..], src, allow_entity_replace) {
        destructive = true;
    }
    (destructive, tokens.len())
}

fn set_word_is_assignment_target(tokens: &[Token], index: usize) -> bool {
    matches!(
        tokens.get(index).map(|t| t.kind),
        Some(TokenKind::Dot | TokenKind::Eq | TokenKind::PlusEq)
    )
}

pub(crate) fn skip_balanced_token_delimiters(
    tokens: &[Token],
    open_index: usize,
    open: TokenKind,
    close: TokenKind,
) -> Option<usize> {
    if tokens.get(open_index).map(|t| t.kind) != Some(open) {
        return None;
    }
    let mut depth = 1usize;
    let mut index = open_index + 1;
    while index < tokens.len() {
        let kind = tokens[index].kind;
        if kind == open {
            depth += 1;
        } else if kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

pub(crate) fn statement_calls_are_known_reads(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
            continue;
        }
        if let Some(next) = tokens.get(index) {
            if next.kind == TokenKind::LBrace {
                continue;
            }
            if next.kind == TokenKind::LParen
                && let Some(after_paren) = skip_balanced_token_delimiters(
                    tokens,
                    index,
                    TokenKind::LParen,
                    TokenKind::RParen,
                )
                && tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace)
            {
                index = after_paren + 1;
                continue;
            }
        }
        let (procedure, after) = parse_statement_procedure(tokens, index, src);
        if procedure.is_empty() {
            if tokens.get(index).is_some_and(|t| {
                t.kind == TokenKind::QuotedIdent
                    && tokens.get(index + 1).is_some_and(|n| {
                        n.kind == TokenKind::LParen
                            || (n.kind == TokenKind::Ident
                                && n.text(src).eq_ignore_ascii_case("YIELD"))
                    })
            }) {
                return false;
            }
            continue;
        }
        if !statement_procedure_call_follows(tokens, after, src) {
            continue;
        }
        if !procedure_is_known_read(&procedure) {
            return false;
        }
        index = after;
    }
    true
}

fn statement_procedure_call_follows(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return true;
    };
    matches!(tok.kind, TokenKind::LParen | TokenKind::Semicolon)
        || (tok.kind == TokenKind::Ident && tok.text(src).eq_ignore_ascii_case("YIELD"))
}

pub(crate) fn parse_statement_detach_procedure(
    tokens: &[Token],
    index: usize,
    src: &str,
) -> Option<(String, usize)> {
    let tok = tokens.get(index)?;
    if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("DETACH") {
        return None;
    }
    if tokens.get(index + 1).map(|t| t.kind) == Some(TokenKind::Dot) {
        let (rest, end) = parse_statement_procedure(tokens, index + 2, src);
        if !rest.is_empty() {
            return Some((format!("DETACH.{rest}"), end));
        }
    }
    Some(("DETACH".to_string(), index + 1))
}

pub(crate) fn statement_call_starts_clause(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return false;
    };
    if tok.kind == TokenKind::LBrace {
        return true;
    }
    if tok.kind == TokenKind::LParen {
        let Some(after_paren) =
            skip_balanced_token_delimiters(tokens, index, TokenKind::LParen, TokenKind::RParen)
        else {
            return false;
        };
        return tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace);
    }
    let (procedure, after) = parse_statement_procedure(tokens, index, src);
    if procedure.is_empty() {
        return false;
    }
    statement_standalone_call_ends(tokens, after, src)
}

fn statement_standalone_call_ends(tokens: &[Token], mut index: usize, src: &str) -> bool {
    while let Some(tok) = tokens.get(index) {
        if tok.kind == TokenKind::QuotedIdent
            || tok.kind == TokenKind::Dollar
            || is_string_literal_kind(tok.kind)
        {
            index += 1;
            continue;
        }
        break;
    }
    let Some(tok) = tokens.get(index) else {
        return true;
    };
    if matches!(tok.kind, TokenKind::LParen | TokenKind::Semicolon) {
        return true;
    }
    tok.kind == TokenKind::Ident
        && (tok.text(src).eq_ignore_ascii_case("YIELD")
            || is_procedure_clause_keyword(tok.text(src)))
}

fn is_cypher_version_token(tokens: &[Token], index: usize, src: &str) -> bool {
    let Some(tok) = tokens.get(index) else {
        return false;
    };
    if !matches!(tok.kind, TokenKind::IntLit | TokenKind::FloatLit) {
        return false;
    }
    let text = tok.text(src);
    if !text.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !text.bytes().any(|b| b.is_ascii_digit())
    {
        return false;
    }
    if let Some(next) = tokens.get(index + 1)
        && next.span.start == tok.span.end
        && next.kind != TokenKind::Semicolon
    {
        return false;
    }
    true
}

pub(crate) fn leading_tokens_are_known_read(tokens: &[Token], src: &str) -> bool {
    let mut index = 0usize;
    let mut expecting_leading = true;
    let mut consumed_prefix = false;
    let mut saw_statement = false;

    while index < tokens.len() {
        let tok = tokens[index];
        if tok.kind == TokenKind::Semicolon {
            if consumed_prefix {
                return false;
            }
            expecting_leading = true;
            index += 1;
            continue;
        }
        if tok.kind == TokenKind::Ident {
            let word = tok.text(src);
            index += 1;
            if expecting_leading {
                if word.eq_ignore_ascii_case("CYPHER") {
                    if !is_cypher_version_token(tokens, index, src) {
                        return false;
                    }
                    index += 1;
                    consumed_prefix = true;
                    continue;
                }
                if word.eq_ignore_ascii_case("PROFILE") {
                    consumed_prefix = true;
                    continue;
                }
                consumed_prefix = false;
                expecting_leading = false;
                saw_statement = true;

                if word.eq_ignore_ascii_case("CALL") {
                    if let Some(next) = tokens.get(index) {
                        if next.kind == TokenKind::LBrace {
                            let Some(after_brace) = skip_balanced_token_delimiters(
                                tokens,
                                index,
                                TokenKind::LBrace,
                                TokenKind::RBrace,
                            ) else {
                                return false;
                            };
                            if !leading_tokens_are_known_read(
                                &tokens[index + 1..after_brace - 1],
                                src,
                            ) {
                                return false;
                            }
                            index = after_brace;
                            continue;
                        }
                        if next.kind == TokenKind::LParen {
                            let Some(after_paren) = skip_balanced_token_delimiters(
                                tokens,
                                index,
                                TokenKind::LParen,
                                TokenKind::RParen,
                            ) else {
                                return false;
                            };
                            if tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace) {
                                let Some(after_brace) = skip_balanced_token_delimiters(
                                    tokens,
                                    after_paren,
                                    TokenKind::LBrace,
                                    TokenKind::RBrace,
                                ) else {
                                    return false;
                                };
                                if !leading_tokens_are_known_read(
                                    &tokens[after_paren + 1..after_brace - 1],
                                    src,
                                ) {
                                    return false;
                                }
                                index = after_brace;
                                continue;
                            }
                            return false;
                        }
                    }
                    let (procedure, next) = parse_statement_procedure(tokens, index, src);
                    index = next;
                    if !procedure_is_known_read(&procedure) {
                        return false;
                    }
                } else if !READ_STATEMENT_KEYWORDS
                    .iter()
                    .any(|kw| word.eq_ignore_ascii_case(kw))
                {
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
