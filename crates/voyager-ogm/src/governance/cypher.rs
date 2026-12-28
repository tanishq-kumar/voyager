//! Cypher and GQL statement clause, procedure, and `SET` scanning helpers.

use super::safety_net::{ascii_ident_subwords, is_destructive_clause_word};
use super::{BoundParamSafety, ParamSafetyLookup};
use voyager_lex::{Token, TokenKind};

/// Procedure-name prefixes known to write to the graph or schema.
pub(crate) const MUTATING_PROCEDURE_PREFIXES: &[&str] = &[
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
pub(crate) const DESTRUCTIVE_PROCEDURE_PREFIXES: &[&str] = &[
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

pub(crate) const MUTATING_PROCEDURE_VERBS: &[&str] = &[
    "write", "mutate", "create", "update", "insert", "delete", "detach", "drop", "remove", "purge",
    "merge", "set",
];

pub(crate) const DESTRUCTIVE_PROCEDURE_VERBS: &[&str] =
    &["delete", "detach", "drop", "remove", "purge"];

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
    MUTATING_PROCEDURE_VERBS
        .iter()
        .any(|verb| last.starts_with(verb))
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
        || DESTRUCTIVE_PROCEDURE_VERBS
            .iter()
            .any(|verb| last.starts_with(verb))
}

/// Statement-leading keywords that are known to start a read-only query.
pub(crate) const READ_STATEMENT_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "SELECT", "VALUES", "SHOW", "TABLE", "USE",
    "LET", "FILTER", "FOR", "INSERT",
];

/// Exact procedure names that are known to read data or schema without writing it.
pub(crate) const READ_ONLY_PROCEDURES: &[&str] = &[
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

/// FalkorDB-specific read-only procedure names, allowed only on FalkorDB targets.
pub(crate) const FALKOR_READ_ONLY_PROCEDURES: &[&str] = &[
    "db.meta.stats",
    "algo.BFS",
    "algo.SPpaths",
    "algo.SSPaths",
    "algo.WCC",
    "algo.betweenness",
    "algo.pageRank",
];

/// Procedure-name prefixes whose calls are known not to write graph data or schema.
pub(crate) const READ_ONLY_PROCEDURE_PREFIXES: &[&str] = &[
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

/// Which read-only procedure allowlist applies to a target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcedureReadAllowlist {
    /// SQL targets and Apache AGE `cypher()` bodies: no procedure name is
    /// known read-only (DuckDB keeps its own read-statement allowlist).
    None,
    /// Cypher engine targets (Neo4j, Memgraph, Relate, ISO GQL, Bolt-ambiguous).
    Cypher,
    /// FalkorDB, allowing the shared Cypher list plus FalkorDB algorithm and
    /// metadata procedures.
    CypherFalkor,
}

impl ProcedureReadAllowlist {
    pub(crate) const fn for_cypher_target(allow_falkor: bool) -> Self {
        if allow_falkor {
            Self::CypherFalkor
        } else {
            Self::Cypher
        }
    }

    const fn allows_cypher(self) -> bool {
        !matches!(self, Self::None)
    }

    const fn allows_falkor(self) -> bool {
        matches!(self, Self::CypherFalkor)
    }
}

pub(crate) fn procedure_is_known_read(procedure: &str, allowlist: ProcedureReadAllowlist) -> bool {
    if !allowlist.allows_cypher() {
        return false;
    }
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
        || (allowlist.allows_falkor()
            && FALKOR_READ_ONLY_PROCEDURES
                .iter()
                .any(|name| full.eq_ignore_ascii_case(name)))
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

pub(crate) fn unquote_backtick_ident(raw: &str) -> Option<String> {
    let inner = raw.strip_prefix('`')?.strip_suffix('`')?;
    if inner.contains("``") {
        Some(inner.replace("``", "`"))
    } else {
        Some(inner.to_string())
    }
}

pub(crate) fn parse_statement_procedure(
    tokens: &[Token],
    mut index: usize,
    src: &str,
) -> (String, usize) {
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

pub(crate) const SET_CLAUSE_TERMINATORS: &[&str] = &[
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

fn is_set_clause_terminator(word: &str) -> bool {
    SET_CLAUSE_TERMINATORS
        .iter()
        .any(|kw| word.eq_ignore_ascii_case(kw))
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

pub(crate) fn named_param_safety(
    tok: Token,
    src: &str,
    params: Option<&dyn ParamSafetyLookup>,
) -> BoundParamSafety {
    let Some(lookup) = params else {
        return BoundParamSafety::NullableOrUnknown;
    };
    let Some(raw) = tok.text(src).strip_prefix('$') else {
        return BoundParamSafety::NullableOrUnknown;
    };
    let name = if raw.starts_with('`') {
        let Some(unquoted) = unquote_backtick_ident(raw) else {
            return BoundParamSafety::NullableOrUnknown;
        };
        unquoted
    } else {
        raw.to_string()
    };
    if name.is_empty() {
        return BoundParamSafety::NullableOrUnknown;
    }
    lookup.lookup(&name)
}

fn is_non_null_literal(
    tokens: &[Token],
    src: &str,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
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
        if tok.kind == TokenKind::NamedParam {
            return matches!(
                named_param_safety(tok, src, params),
                BoundParamSafety::NonNullScalarOrList | BoundParamSafety::NonNullMap
            );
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
            .all(|part| is_non_null_literal(part, src, params));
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
                is_non_null_literal(&entry[colon + 1..], src, params)
            });
    }
    false
}

fn set_map_merge_is_destructive(
    rhs: &[Token],
    src: &str,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
    if rhs.len() == 1 && rhs[0].kind == TokenKind::NamedParam {
        return !matches!(
            named_param_safety(rhs[0], src, params),
            BoundParamSafety::NonNullMap
        );
    }
    let value = strip_outer_parens(rhs);
    if value.first().map(|t| t.kind) != Some(TokenKind::LBrace)
        || value.last().map(|t| t.kind) != Some(TokenKind::RBrace)
    {
        return true;
    }
    !is_non_null_literal(value, src, params)
}

fn set_item_is_destructive(
    item: &[Token],
    src: &str,
    allow_entity_replace: bool,
    params: Option<&dyn ParamSafetyLookup>,
) -> bool {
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
        return set_map_merge_is_destructive(rhs, src, params);
    }
    if has_property_target {
        return !is_non_null_literal(rhs, src, params);
    }
    allow_entity_replace
}

pub(crate) fn scan_set_clause_destructive_with_params(
    tokens: &[Token],
    start: usize,
    src: &str,
    allow_entity_replace: bool,
    params: Option<&dyn ParamSafetyLookup>,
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
                        params,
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
                        params,
                    ) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                brace -= 1;
                index += 1;
            }
            TokenKind::Semicolon if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(
                    &tokens[item_start..index],
                    src,
                    allow_entity_replace,
                    params,
                ) {
                    destructive = true;
                }
                return (destructive, index);
            }
            TokenKind::Comma if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(
                    &tokens[item_start..index],
                    src,
                    allow_entity_replace,
                    params,
                ) {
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
                    && !set_terminator_is_part_of_item(tokens, index, item_start) =>
            {
                if set_item_is_destructive(
                    &tokens[item_start..index],
                    src,
                    allow_entity_replace,
                    params,
                ) {
                    destructive = true;
                }
                return (destructive, index);
            }
            _ => {
                index += 1;
            }
        }
    }

    if set_item_is_destructive(&tokens[item_start..], src, allow_entity_replace, params) {
        destructive = true;
    }
    (destructive, tokens.len())
}

fn set_word_is_assignment_target(tokens: &[Token], index: usize) -> bool {
    matches!(
        tokens.get(index).map(|t| t.kind),
        Some(TokenKind::Dot | TokenKind::Eq | TokenKind::PlusEq | TokenKind::Colon)
    )
}

/// Returns `true` when a keyword that normally terminates `SET` is part of the
/// current assignment instead: a property/label name after `.` or `:`, an
/// assignment target before `.`, `=`, `+=` or `:`, or the first token of a
/// right-hand side whose `=`/`+=` has no value tokens yet.
fn set_terminator_is_part_of_item(tokens: &[Token], index: usize, item_start: usize) -> bool {
    if matches!(
        index
            .checked_sub(1)
            .and_then(|prev| tokens.get(prev))
            .map(|t| t.kind),
        Some(TokenKind::Dot | TokenKind::Colon)
    ) {
        return true;
    }
    if set_word_is_assignment_target(tokens, index + 1) {
        return true;
    }
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut assignment_at: Option<usize> = None;
    for (offset, tok) in tokens[item_start..index].iter().enumerate() {
        match tok.kind {
            TokenKind::LParen => paren += 1,
            TokenKind::RParen => paren = paren.saturating_sub(1),
            TokenKind::LBracket => bracket += 1,
            TokenKind::RBracket => bracket = bracket.saturating_sub(1),
            TokenKind::LBrace => brace += 1,
            TokenKind::RBrace => brace = brace.saturating_sub(1),
            TokenKind::Eq | TokenKind::PlusEq if paren == 0 && bracket == 0 && brace == 0 => {
                assignment_at = Some(item_start + offset);
                break;
            }
            _ => {}
        }
    }
    assignment_at.is_some_and(|at| at + 1 == index)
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

/// Role of a `CALL` token, decided by what follows it and whether it is a
/// property or alias name after `.` or `AS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StatementCallRole {
    /// The token names a variable, property, label, alias or function.
    Identifier,
    /// A `CALL { ... }` or `CALL (vars) { ... }` subquery body.
    Subquery {
        body_start: usize,
        body_end: usize,
        after: usize,
    },
    /// A procedure call and the position after its qualified name.
    Procedure { procedure: String, after: usize },
    /// A call shape that cannot be resolved; callers fail closed.
    Ambiguous,
}

fn call_brace_is_map_projection(tokens: &[Token], brace_index: usize) -> bool {
    let Some(first) = tokens.get(brace_index + 1) else {
        return true;
    };
    match first.kind {
        TokenKind::Dot | TokenKind::RBrace => true,
        TokenKind::Ident | TokenKind::QuotedIdent => tokens
            .get(brace_index + 2)
            .is_some_and(|next| next.kind == TokenKind::Colon),
        _ => false,
    }
}

pub(crate) const CALL_IDENTIFIER_KEYWORDS: &[&str] = &[
    "AND",
    "OR",
    "XOR",
    "NOT",
    "IN",
    "IS",
    "AS",
    "STARTS",
    "ENDS",
    "CONTAINS",
    "ASC",
    "DESC",
    "ASCENDING",
    "DESCENDING",
];

fn call_keyword_is_identifier(word: &str) -> bool {
    CALL_IDENTIFIER_KEYWORDS
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

pub(crate) const CALL_EXPRESSION_WORDS: &[&str] = &[
    "AS", "WITH", "RETURN", "WHERE", "AND", "OR", "XOR", "NOT", "IN", "IS", "UNWIND", "BY", "WHEN",
    "THEN", "ELSE", "CASE", "SET", "SKIP", "LIMIT",
];

pub(crate) const CALL_EXPRESSION_PREFIXES: &[&str] = &[
    "SELECT", "WHERE", "AND", "OR", "NOT", "HAVING", "BY", "CASE", "WHEN", "THEN", "ELSE",
    "RETURN", "WITH", "UNWIND", "YIELD", "ORDER", "LIMIT", "SKIP", "USING", "ON", "DISTINCT",
    "FROM", "IN", "IS", "LIKE", "BETWEEN", "AS",
];

fn call_preceded_by_identifier_context(
    tokens: &[Token],
    call_index: usize,
    src: &str,
    sql_keywords: bool,
) -> bool {
    let Some(prev) = call_index.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    match prev.kind {
        TokenKind::Dot
        | TokenKind::DotDot
        | TokenKind::Colon
        | TokenKind::ColonColon
        | TokenKind::ColonEq
        | TokenKind::Comma
        | TokenKind::LParen
        | TokenKind::LBracket
        | TokenKind::Eq
        | TokenKind::EqTilde
        | TokenKind::Plus
        | TokenKind::PlusEq
        | TokenKind::Minus
        | TokenKind::Star
        | TokenKind::Slash
        | TokenKind::Percent
        | TokenKind::Caret
        | TokenKind::PipePipe
        | TokenKind::Amp
        | TokenKind::AmpAmp
        | TokenKind::Bang
        | TokenKind::BangEq
        | TokenKind::Lt
        | TokenKind::LtEq
        | TokenKind::LtGt
        | TokenKind::Gt
        | TokenKind::GtEq
        | TokenKind::Tilde
        | TokenKind::Question => true,
        TokenKind::Pipe => sql_keywords,
        TokenKind::Ident => CALL_EXPRESSION_WORDS
            .iter()
            .any(|word| prev.text(src).eq_ignore_ascii_case(word)),
        _ => false,
    }
}

fn call_preceded_by_expression_word(tokens: &[Token], call_index: usize, src: &str) -> bool {
    let Some(prev) = call_index.checked_sub(1).and_then(|i| tokens.get(i)) else {
        return false;
    };
    if prev.kind != TokenKind::Ident {
        return false;
    }
    CALL_EXPRESSION_PREFIXES
        .iter()
        .any(|keyword| prev.text(src).eq_ignore_ascii_case(keyword))
}

fn call_token_cannot_start_name(kind: TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::RParen
            | TokenKind::RBracket
            | TokenKind::RBrace
            | TokenKind::Comma
            | TokenKind::Colon
            | TokenKind::ColonColon
            | TokenKind::ColonEq
            | TokenKind::Semicolon
            | TokenKind::Dot
            | TokenKind::DotDot
            | TokenKind::Eq
            | TokenKind::EqTilde
            | TokenKind::Plus
            | TokenKind::PlusEq
            | TokenKind::Minus
            | TokenKind::ArrowRight
            | TokenKind::ArrowLeft
            | TokenKind::Star
            | TokenKind::Slash
            | TokenKind::Percent
            | TokenKind::Caret
            | TokenKind::Pipe
            | TokenKind::PipePipe
            | TokenKind::Amp
            | TokenKind::AmpAmp
            | TokenKind::Bang
            | TokenKind::BangEq
            | TokenKind::Lt
            | TokenKind::LtEq
            | TokenKind::LtGt
            | TokenKind::Gt
            | TokenKind::GtEq
            | TokenKind::Tilde
            | TokenKind::Question
            | TokenKind::At
            | TokenKind::Dollar
    )
}

/// Classifies the token at `call_index` as an identifier, a subquery, a
/// procedure call, or an ambiguous shape that must fail closed.
pub(crate) fn statement_call_role(
    tokens: &[Token],
    call_index: usize,
    src: &str,
    sql_keywords: bool,
) -> StatementCallRole {
    let Some(call_tok) = tokens.get(call_index) else {
        return StatementCallRole::Identifier;
    };
    if call_tok.kind != TokenKind::Ident || !call_tok.text(src).eq_ignore_ascii_case("CALL") {
        return StatementCallRole::Identifier;
    }
    if call_preceded_by_identifier_context(tokens, call_index, src, sql_keywords) {
        return StatementCallRole::Identifier;
    }
    let next_index = call_index + 1;
    let Some(next) = tokens.get(next_index) else {
        return StatementCallRole::Identifier;
    };
    match next.kind {
        TokenKind::LBrace => {
            match skip_balanced_token_delimiters(
                tokens,
                next_index,
                TokenKind::LBrace,
                TokenKind::RBrace,
            ) {
                Some(_) if call_brace_is_map_projection(tokens, next_index) => {
                    StatementCallRole::Identifier
                }
                Some(after) => StatementCallRole::Subquery {
                    body_start: next_index + 1,
                    body_end: after - 1,
                    after,
                },
                None => StatementCallRole::Ambiguous,
            }
        }
        TokenKind::LParen => {
            let Some(after_paren) = skip_balanced_token_delimiters(
                tokens,
                next_index,
                TokenKind::LParen,
                TokenKind::RParen,
            ) else {
                return StatementCallRole::Ambiguous;
            };
            if tokens.get(after_paren).map(|t| t.kind) == Some(TokenKind::LBrace) {
                match skip_balanced_token_delimiters(
                    tokens,
                    after_paren,
                    TokenKind::LBrace,
                    TokenKind::RBrace,
                ) {
                    Some(after) => StatementCallRole::Subquery {
                        body_start: after_paren + 1,
                        body_end: after - 1,
                        after,
                    },
                    None => StatementCallRole::Ambiguous,
                }
            } else {
                StatementCallRole::Identifier
            }
        }
        TokenKind::Ident | TokenKind::QuotedIdent => {
            let next_after = tokens.get(next_index + 1).map(|t| t.kind);
            let followed_by_call = matches!(next_after, Some(TokenKind::Dot | TokenKind::LParen));
            if next.kind == TokenKind::Ident
                && call_keyword_is_identifier(next.text(src))
                && (sql_keywords || !followed_by_call)
            {
                return StatementCallRole::Identifier;
            }
            if followed_by_call {
                let (procedure, after) = parse_statement_procedure(tokens, next_index, src);
                if procedure.is_empty() {
                    return StatementCallRole::Ambiguous;
                }
                return StatementCallRole::Procedure { procedure, after };
            }
            if next.kind == TokenKind::Ident
                && call_preceded_by_expression_word(tokens, call_index, src)
            {
                return StatementCallRole::Identifier;
            }
            StatementCallRole::Ambiguous
        }
        kind if call_token_cannot_start_name(kind) => StatementCallRole::Identifier,
        _ => StatementCallRole::Ambiguous,
    }
}

/// Returns the first procedure name (or `CALL` for an ambiguous call or a
/// subquery body whose leading token is not a known read) that is not a known
/// read-only procedure.
pub(crate) fn first_unrecognized_call(
    tokens: &[Token],
    src: &str,
    allowlist: ProcedureReadAllowlist,
    sql_keywords: bool,
) -> Option<String> {
    let mut index = 0usize;
    while index < tokens.len() {
        let tok = tokens[index];
        let call_index = index;
        index += 1;
        if tok.kind != TokenKind::Ident || !tok.text(src).eq_ignore_ascii_case("CALL") {
            continue;
        }
        match statement_call_role(tokens, call_index, src, sql_keywords) {
            StatementCallRole::Identifier => {}
            StatementCallRole::Ambiguous => return Some("CALL".to_string()),
            StatementCallRole::Subquery {
                body_start,
                body_end,
                ..
            } => {
                let body = &tokens[body_start..body_end];
                if !leading_tokens_are_known_read(body, src, allowlist)
                    && (sql_keywords || !subquery_starts_with_write_clause(body, src))
                {
                    return Some("CALL".to_string());
                }
            }
            StatementCallRole::Procedure { procedure, .. } => {
                if !procedure_is_known_read(&procedure, allowlist) {
                    return Some(procedure);
                }
            }
        }
    }
    None
}

pub(crate) const SUBQUERY_WRITE_CLAUSES: &[&str] = &[
    "CREATE", "MERGE", "SET", "REMOVE", "DELETE", "DETACH", "FOREACH", "LOAD", "UPDATE", "UPSERT",
    "INSERT", "DROP", "ALTER",
];

fn subquery_starts_with_write_clause(tokens: &[Token], src: &str) -> bool {
    let Some(tok) = tokens.first() else {
        return false;
    };
    if tok.kind != TokenKind::Ident {
        return false;
    }
    let word = tok.text(src);
    SUBQUERY_WRITE_CLAUSES
        .iter()
        .any(|keyword| word.eq_ignore_ascii_case(keyword))
}

pub(crate) fn statement_calls_are_known_reads(
    tokens: &[Token],
    src: &str,
    allowlist: ProcedureReadAllowlist,
    sql_keywords: bool,
) -> bool {
    first_unrecognized_call(tokens, src, allowlist, sql_keywords).is_none()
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

pub(crate) fn leading_tokens_are_known_read(
    tokens: &[Token],
    src: &str,
    allowlist: ProcedureReadAllowlist,
) -> bool {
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
                    match statement_call_role(tokens, index - 1, src, false) {
                        StatementCallRole::Subquery {
                            body_start,
                            body_end,
                            after,
                        } => {
                            if !leading_tokens_are_known_read(
                                &tokens[body_start..body_end],
                                src,
                                allowlist,
                            ) {
                                return false;
                            }
                            index = after;
                            continue;
                        }
                        StatementCallRole::Procedure { procedure, after } => {
                            if !procedure_is_known_read(&procedure, allowlist) {
                                return false;
                            }
                            index = after;
                            continue;
                        }
                        StatementCallRole::Identifier | StatementCallRole::Ambiguous => {
                            return false;
                        }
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
