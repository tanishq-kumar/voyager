//! Per-engine compile-time guards that run on the optimized AST.
//!
//! Some engines share a query dialect but reject a construct the dialect
//! emitter otherwise accepts. When the caller supplies an engine target, these
//! guards refuse such a construct with `UNSUPPORTED_FEATURE` before any
//! statement text is emitted. With no engine target the compilation is
//! unchanged.
//!
//! Memgraph shares the `cypher` dialect but has no `time()` function and only
//! accepts a narrow subset of `duration()` and `localtime()` text. The guards
//! use an allowlist of the exact emitted text shapes that run on Memgraph;
//! anything outside the allowlist is refused before execution.

use crate::ast::{
    AstNode, LiteralValue, MapProjectionElement, NodeHandle, QueryAstArena, QueryClause,
};
use crate::compile::Dialect;
use crate::error::{Error, Result};
use crate::schema_diff::EngineTarget;

/// One unsupported shape found by an engine guard.
struct GuardViolation {
    kind: &'static str,
    detail: String,
}

/// A per-engine guard with the dialects it applies to and the check it runs.
struct EngineGuard {
    engine: EngineTarget,
    applies_to: fn(&Dialect) -> bool,
    check: fn(&QueryAstArena, NodeHandle, Option<&str>) -> Option<GuardViolation>,
}

/// Per-engine guard table. Future engine-specific gaps are added here.
const ENGINE_GUARDS: &[EngineGuard] = &[
    EngineGuard {
        engine: EngineTarget::Memgraph,
        applies_to: memgraph_dialect,
        check: memgraph_literal_guard,
    },
    EngineGuard {
        engine: EngineTarget::FalkorDb,
        applies_to: falkordb_dialect,
        check: falkordb_union_in_call_guard,
    },
    EngineGuard {
        engine: EngineTarget::FalkorDb,
        applies_to: falkordb_dialect,
        check: falkordb_multi_arg_round_guard,
    },
];

fn memgraph_dialect(dialect: &Dialect) -> bool {
    matches!(dialect, Dialect::Cypher)
}

fn falkordb_dialect(dialect: &Dialect) -> bool {
    matches!(
        dialect,
        Dialect::Cypher | Dialect::Cypher25 | Dialect::FalkorDb
    )
}

fn memgraph_literal_guard(
    arena: &QueryAstArena,
    root: NodeHandle,
    _engine_version: Option<&str>,
) -> Option<GuardViolation> {
    fn literal_violation(value: &LiteralValue) -> Option<GuardViolation> {
        match value {
            LiteralValue::Time(_) => Some(GuardViolation {
                kind: "zoned time literal",
                detail: "Memgraph has no time() function; bind an offset-less localtime(...) literal with HH:MM:SS, 3 fractional digits, or 6 fractional digits, or run on Neo4j".to_string(),
            }),
            LiteralValue::LocalTime(text) if !is_memgraph_supported_local_time(text) => {
                Some(GuardViolation {
                    kind: "time literal",
                    detail: "Memgraph's localtime() accepts only HH:MM:SS with no fraction, exactly 3 fractional digits, or exactly 6 fractional digits; bind a supported localtime(...) literal or run on Neo4j".to_string(),
                })
            }
            LiteralValue::Duration(text) if !is_memgraph_supported_duration(text) => {
                Some(GuardViolation {
                    kind: "duration literal",
                    detail: "Memgraph's duration() accepts only an optional day component and ordered hour/minute/second components; a fractional day cannot be combined with a time part and a fraction is allowed only on the last time component; year, month and week components are refused".to_string(),
                })
            }
            _ => None,
        }
    }

    let mut stack: Vec<NodeHandle> = vec![root];
    while let Some(handle) = stack.pop() {
        if handle.is_null() {
            continue;
        }
        let node = arena.get(handle).ok()?;
        if let AstNode::Literal(value) = node
            && let Some(violation) = literal_violation(value)
        {
            return Some(violation);
        }
        let mut children = Vec::new();
        push_children(node, &mut children);
        stack.extend(children);
    }
    None
}

fn push_children(node: &AstNode, stack: &mut Vec<NodeHandle>) {
    match node {
        AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::LabelPredicate {
            variable: _,
            labels: _,
        }
        | AstNode::SetLabels {
            variable: _,
            labels: _,
        } => {}
        AstNode::NodePattern {
            variable: _,
            label_expression: _,
            predicates,
        } => stack.extend(predicates.iter().copied()),
        AstNode::EdgePattern {
            variable: _,
            label_expression: _,
            direction: _,
            min_hops: _,
            max_hops: _,
            predicates,
            target_node,
        } => {
            stack.extend(predicates.iter().copied());
            stack.push(*target_node);
        }
        AstNode::PathChain {
            path_variable: _,
            path_mode: _,
            start_node,
            edges,
        } => {
            stack.extend(edges.iter().copied());
            stack.push(*start_node);
        }
        AstNode::BinaryExpression { left, op: _, right } => {
            stack.push(*right);
            stack.push(*left);
        }
        AstNode::UnaryExpression { op: _, operand } => stack.push(*operand),
        AstNode::FunctionCall { name: _, arguments } => stack.extend(arguments.iter().copied()),
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(branch) = else_branch {
                stack.push(*branch);
            }
            for &(when, then) in when_then_branches.iter().rev() {
                stack.push(then);
                stack.push(when);
            }
            if let Some(operand) = operand {
                stack.push(*operand);
            }
        }
        AstNode::ListComprehension {
            variable: _,
            list_expression,
            where_filter,
            map_expression,
        } => {
            if let Some(map) = map_expression {
                stack.push(*map);
            }
            if let Some(filter) = where_filter {
                stack.push(*filter);
            }
            stack.push(*list_expression);
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            stack.push(*projection);
            if let Some(filter) = where_filter {
                stack.push(*filter);
            }
            stack.push(*path);
        }
        AstNode::ExistsSubquery { subquery }
        | AstNode::CountSubquery { subquery }
        | AstNode::CollectSubquery { subquery } => stack.push(*subquery),
        AstNode::CallSubquery {
            subquery,
            import_variables: _,
            in_transactions: _,
            batch_size: _,
        } => stack.push(*subquery),
        AstNode::ListLiteral(items) => stack.extend(items.iter().copied()),
        AstNode::MapLiteral(entries) => stack.extend(entries.iter().map(|(_, value)| *value)),
        AstNode::MapProjection { target, elements } => {
            for element in elements.iter() {
                if let MapProjectionElement::Entry { key: _, expression } = element {
                    stack.push(*expression);
                }
            }
            stack.push(*target);
        }
        AstNode::PropertyAccess {
            target,
            property: _,
        } => stack.push(*target),
        AstNode::UnwindClause {
            expression,
            alias: _,
        } => stack.push(*expression),
        AstNode::WhereClause { root_predicate } => stack.push(*root_predicate),
        AstNode::MatchClause {
            optional: _,
            paths,
            where_clause,
        } => {
            if let Some(where_clause) = where_clause {
                stack.push(*where_clause);
            }
            stack.extend(paths.iter().copied());
        }
        AstNode::ReturnClause {
            distinct: _,
            projections,
            order_by,
            skip: _,
            limit: _,
        } => {
            stack.extend(order_by.iter().map(|&(expression, _)| expression));
            stack.extend(projections.iter().map(|projection| projection.expression));
        }
        AstNode::ProcedureCall {
            execution_mode: _,
            namespace: _,
            procedure: _,
            arguments,
            yield_items: _,
        } => stack.extend(arguments.iter().copied()),
        AstNode::CreateClause { paths } => stack.extend(paths.iter().copied()),
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            stack.extend(on_match_set.iter().copied());
            stack.extend(on_create_set.iter().copied());
            stack.push(*path);
        }
        AstNode::SetClause { items } => stack.extend(items.iter().copied()),
        AstNode::SetItem {
            target,
            value,
            is_merge: _,
        } => {
            stack.push(*value);
            stack.push(*target);
        }
        AstNode::DeleteClause { detach: _, targets } => stack.extend(targets.iter().copied()),
        AstNode::RemoveClause { items } => stack.extend(items.iter().copied()),
        AstNode::LoadCsvClause {
            url,
            with_headers: _,
            alias: _,
        } => stack.push(*url),
        AstNode::WithClause {
            distinct: _,
            projections,
            order_by,
            skip: _,
            limit: _,
            where_clause,
        } => {
            if let Some(where_clause) = where_clause {
                stack.push(*where_clause);
            }
            stack.extend(order_by.iter().map(|&(expression, _)| expression));
            stack.extend(projections.iter().map(|projection| projection.expression));
        }
        AstNode::LetClause {
            variable: _,
            expression,
        } => stack.push(*expression),
        AstNode::FilterClause { predicate } => stack.push(*predicate),
        AstNode::QueryStatement {
            execution_mode: _,
            clauses,
        } => {
            for clause in clauses.iter().rev() {
                let handle = match clause {
                    QueryClause::LoadCsv(handle)
                    | QueryClause::Unwind(handle)
                    | QueryClause::Match(handle)
                    | QueryClause::Linear(handle)
                    | QueryClause::With(handle)
                    | QueryClause::Mutation(handle)
                    | QueryClause::ProcedureCall(handle)
                    | QueryClause::CallSubquery(handle)
                    | QueryClause::Return(handle) => *handle,
                };
                stack.push(handle);
            }
        }
        AstNode::UnionStatement {
            execution_mode: _,
            queries,
            all: _,
            order_by,
            skip: _,
            limit: _,
        } => {
            stack.extend(order_by.iter().map(|&(expression, _)| expression));
            stack.extend(queries.iter().copied());
        }
    }
}

/// Returns whether a FalkorDB server version string names a release without the
/// embedded-UNION-in-CALL crash.
///
/// The crash is in the C engine's 4.x execution plan, fixed from 4.22.6 onwards
/// on that line. 6.x releases use the Rust engine and are not affected; 5.x and
/// 7.x or later are not recognised fixed releases. An absent, unparseable or
/// unknown release line fails closed and returns `false`.
fn falkordb_union_in_call_supported(engine_version: Option<&str>) -> bool {
    match falkordb_version_state(engine_version) {
        FalkorDbVersionState::Fixed => true,
        FalkorDbVersionState::Affected | FalkorDbVersionState::Unknown => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FalkorDbVersionState {
    Fixed,
    Affected,
    Unknown,
}

fn falkordb_version_state(engine_version: Option<&str>) -> FalkorDbVersionState {
    let Some(raw) = engine_version else {
        return FalkorDbVersionState::Unknown;
    };
    let Some((major, minor, patch)) = parse_falkordb_version(raw) else {
        return FalkorDbVersionState::Unknown;
    };
    if (major, minor, patch) < (4, 22, 6) {
        FalkorDbVersionState::Affected
    } else if major == 4 || major == 6 {
        FalkorDbVersionState::Fixed
    } else {
        FalkorDbVersionState::Unknown
    }
}

/// Parses a FalkorDB version string from either dotted (`4.22.6`) or packed
/// numeric (`42206`) form.
fn parse_falkordb_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    if stripped.chars().all(|ch| ch.is_ascii_digit()) {
        if stripped.len() < 5 {
            return None;
        }
        let packed: u64 = stripped.parse().ok()?;
        let major = packed / 10_000;
        let minor = (packed / 100) % 100;
        let patch = packed % 100;
        return Some((major, minor, patch));
    }
    let parse_component = |part: &str| -> Option<u64> {
        if part.is_empty() || !part.chars().all(|ch| ch.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    };
    let mut parts = stripped.split('.');
    let major = parse_component(parts.next()?)?;
    let minor = parse_component(parts.next()?)?;
    let patch = match parts.next() {
        Some(part) => parse_component(part)?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn falkordb_union_in_call_guard(
    arena: &QueryAstArena,
    root: NodeHandle,
    engine_version: Option<&str>,
) -> Option<GuardViolation> {
    if falkordb_union_in_call_supported(engine_version) {
        return None;
    }
    let mut stack: Vec<(NodeHandle, bool)> = vec![(root, false)];
    let mut found = false;
    while let Some((handle, inside_call)) = stack.pop() {
        if handle.is_null() {
            continue;
        }
        let node = arena.get(handle).ok()?;
        match node {
            AstNode::UnionStatement { .. } if inside_call => {
                found = true;
                break;
            }
            AstNode::CallSubquery { subquery, .. } => stack.push((*subquery, true)),
            _ => {
                let mut children = Vec::new();
                push_children(node, &mut children);
                for child in children {
                    stack.push((child, inside_call));
                }
            }
        }
    }
    if !found {
        return None;
    }
    let detail = match falkordb_version_state(engine_version) {
        FalkorDbVersionState::Affected => match engine_version {
            Some(raw) => format!(
                "FalkorDB C engine releases before 4.22.6 can crash the server on a UNION inside a CALL {{ ... }} subquery; server version {} is affected; upgrade to FalkorDB 4.22.6 or later on the 4.x line, or to a 6.x release (the Rust engine). If you have verified your server is not affected, pass a known fixed version (4.22.6 or later on the 4.x line, or 6.x) via engine_version / --engine-version",
                raw.trim()
            ),
            None => "FalkorDB C engine releases before 4.22.6 can crash the server on a UNION inside a CALL { ... } subquery; upgrade to FalkorDB 4.22.6 or later on the 4.x line, or to a 6.x release (the Rust engine). If you have verified your server is not affected, pass a known fixed version (4.22.6 or later on the 4.x line, or 6.x) via engine_version / --engine-version".to_string(),
        },
        FalkorDbVersionState::Unknown | FalkorDbVersionState::Fixed => match engine_version {
            Some(raw) if !raw.trim().is_empty() => format!(
                "FalkorDB C engine releases before 4.22.6 can crash the server on a UNION inside a CALL {{ ... }} subquery; the server version '{}' is not a recognised fixed release, so the guard fails closed (fixed releases are FalkorDB 4.22.6 or later on the 4.x line and 6.x releases, 6.0.0 <= v < 7.0.0). If you have verified your server is not affected, pass a known fixed version (4.22.6 or later on the 4.x line, or 6.x) via engine_version / --engine-version",
                raw.trim()
            ),
            _ => "FalkorDB C engine releases before 4.22.6 can crash the server on a UNION inside a CALL { ... } subquery; the server version is unknown, so the guard fails closed (fixed releases are FalkorDB 4.22.6 or later on the 4.x line and 6.x releases, 6.0.0 <= v < 7.0.0). If you have verified your server is not affected, pass a known fixed version (4.22.6 or later on the 4.x line, or 6.x) via engine_version / --engine-version".to_string(),
        },
    };
    Some(GuardViolation {
        kind: "UNION inside a CALL { ... } subquery",
        detail,
    })
}

/// Returns whether the exact text the Cypher emitter sends for a `localtime()`
/// literal is accepted by Memgraph.
///
/// Memgraph's `localtime()` accepts `HH:MM:SS`, `HH:MM:SS.fff` (exactly three
/// fractional digits) and `HH:MM:SS.ffffff` (exactly six fractional digits).
/// Every other fractional length fails at runtime.
fn is_memgraph_supported_local_time(value: &str) -> bool {
    let bytes = value.as_bytes();
    match bytes.len() {
        8 => {}
        12 | 15 if bytes.get(8) == Some(&b'.') => {}
        _ => return false,
    }
    if bytes[2] != b':' || bytes[5] != b':' {
        return false;
    }
    let digits = |slice: &[u8]| slice.iter().all(u8::is_ascii_digit);
    if !digits(&bytes[0..2]) || !digits(&bytes[3..5]) || !digits(&bytes[6..8]) {
        return false;
    }
    if bytes.len() > 8 && !digits(&bytes[9..]) {
        return false;
    }
    let two = |i: usize| u32::from(bytes[i] - b'0') * 10 + u32::from(bytes[i + 1] - b'0');
    two(0) <= 23 && two(3) <= 59 && two(6) <= 59
}

/// Returns whether the exact text the Cypher emitter sends for a `duration()`
/// literal is in Memgraph's accepted grammar.
///
/// The emitter already rewrites all-zero spellings to `PT0S` and leading signs
/// into per-component signs. Memgraph accepts an optional day component and
/// ordered hour/minute/second components only. A fractional day cannot be
/// combined with a time part, and a fractional time component may only be the
/// last time component present.
fn is_memgraph_supported_duration(value: &str) -> bool {
    let Some(emitted) = crate::ast::iso_duration_to_per_component(value) else {
        return false;
    };
    let Some((_, parts)) = crate::ast::parse_iso_duration(&emitted) else {
        return false;
    };
    if parts.is_empty() {
        return false;
    }
    let mut last_time_index = None;
    for (index, part) in parts.iter().enumerate() {
        match (part.designator, part.is_time) {
            ('D', false) => {}
            ('H', true) | ('M', true) | ('S', true) => last_time_index = Some(index),
            _ => return false,
        }
    }
    let has_time = last_time_index.is_some();
    for (index, part) in parts.iter().enumerate() {
        if !part.value.contains('.') {
            continue;
        }
        if part.is_time {
            if Some(index) != last_time_index {
                return false;
            }
        } else if has_time {
            return false;
        }
    }
    true
}

/// Refuses multi-argument `round(...)` calls when targeting FalkorDB, whose
/// `round()` function only accepts one argument.
fn falkordb_multi_arg_round_guard(
    arena: &QueryAstArena,
    root: NodeHandle,
    _engine_version: Option<&str>,
) -> Option<GuardViolation> {
    let mut stack: Vec<NodeHandle> = vec![root];
    while let Some(handle) = stack.pop() {
        if handle.is_null() {
            continue;
        }
        let node = arena.get(handle).ok()?;
        if let AstNode::FunctionCall { name, arguments } = node
            && name.eq_ignore_ascii_case("round")
            && arguments.len() > 1
        {
            return Some(GuardViolation {
                kind: "multi-argument round()",
                detail: "FalkorDB's round() only accepts one argument".to_string(),
            });
        }
        let mut children = Vec::new();
        push_children(node, &mut children);
        stack.extend(children);
    }
    None
}

/// Runs the engine guard table for `engine` on the optimized AST.
pub(crate) fn validate(
    engine: EngineTarget,
    engine_version: Option<&str>,
    dialect: &Dialect,
    arena: &QueryAstArena,
    root: NodeHandle,
) -> Result<()> {
    for guard in ENGINE_GUARDS {
        if guard.engine != engine || !(guard.applies_to)(dialect) {
            continue;
        }
        if let Some(violation) = (guard.check)(arena, root, engine_version) {
            let feature = format!(
                "{} on {}: {}",
                violation.kind,
                engine.as_str(),
                violation.detail
            );
            return Err(Error::UnsupportedFeature {
                dialect: engine.as_str().to_string(),
                feature,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        FalkorDbVersionState, falkordb_union_in_call_supported, falkordb_version_state,
        is_memgraph_supported_duration, is_memgraph_supported_local_time, parse_falkordb_version,
    };

    #[test]
    fn falkordb_version_parser_accepts_dotted_and_packed_forms() {
        for (raw, expected) in [
            ("4.22.6", (4, 22, 6)),
            ("v4.24.1", (4, 24, 1)),
            ("6.0.4", (6, 0, 4)),
            ("4.22", (4, 22, 0)),
            ("41600", (4, 16, 0)),
            ("42206", (4, 22, 6)),
            ("60004", (6, 0, 4)),
            (" 4.22.6 ", (4, 22, 6)),
        ] {
            assert_eq!(parse_falkordb_version(raw), Some(expected), "{raw}");
        }
        for raw in [
            "",
            "  ",
            "4",
            "4.22.6.1",
            "4.x.6",
            "4.22.6-rc1",
            "v",
            "4220",
            "not-a-version",
        ] {
            assert_eq!(parse_falkordb_version(raw), None, "{raw}");
        }
    }

    #[test]
    fn falkordb_version_gate_allows_fixed_4x_and_6x_only() {
        for raw in [
            "4.22.6", "4.22.7", "4.24.0", "4.24.1", "v4.22.6", "42206", "6.0.0", "6.0.4", "6.2.1",
            "6.4.0", "6.99.99", "60004",
        ] {
            assert!(falkordb_union_in_call_supported(Some(raw)), "{raw}");
            assert_eq!(
                falkordb_version_state(Some(raw)),
                FalkorDbVersionState::Fixed,
                "{raw}"
            );
        }
        for raw in ["4.14.0", "4.22.5", "4.21.99", "3.9.9"] {
            assert!(!falkordb_union_in_call_supported(Some(raw)), "{raw}");
            assert_eq!(
                falkordb_version_state(Some(raw)),
                FalkorDbVersionState::Affected,
                "{raw}"
            );
        }
        for raw in [
            None,
            Some(""),
            Some("5.0.0"),
            Some("5.5.0"),
            Some("7.0.0"),
            Some("8.10.2"),
            Some("garbage"),
        ] {
            assert!(!falkordb_union_in_call_supported(raw), "{raw:?}");
            assert_eq!(
                falkordb_version_state(raw),
                FalkorDbVersionState::Unknown,
                "{raw:?}"
            );
        }
    }

    #[test]
    fn memgraph_duration_allowlist_matches_live_shapes() {
        for value in [
            "P0D",
            "P1D",
            "P1.5D",
            "P-1D",
            "-P1D",
            "P1.50D",
            "P1000000D",
            "PT0S",
            "PT2H",
            "PT1.5H",
            "PT1H30M",
            "PT1H30.5M",
            "PT1H30M0.5S",
            "P1DT2H3M4.5S",
            "P1DT-0.5H",
            "-P1DT-2H",
            "P0Y",
            "P0M",
            "P0W",
            "P0.0M",
        ] {
            assert!(
                is_memgraph_supported_duration(value),
                "{value} must be allowed"
            );
        }
        for value in [
            "P1Y",
            "P1M",
            "P1W",
            "P0Y2D",
            "P0M3D",
            "P1.5DT2H",
            "P0.5DT1.5H",
            "P0.0DT1H",
            "P-0.0DT1H",
            "P1DT1.5H30M",
            "PT1.5H30M",
            "PT1H0.5M0S",
            "PT1.5M30S",
            "P1D+1H",
            "not-a-duration",
        ] {
            assert!(
                !is_memgraph_supported_duration(value),
                "{value} must be refused"
            );
        }
    }

    #[test]
    fn memgraph_localtime_allowlist_accepts_only_known_shapes() {
        for value in [
            "00:00:00",
            "12:30:00",
            "23:59:59",
            "12:30:00.000",
            "12:30:00.123",
            "12:30:00.123456",
        ] {
            assert!(
                is_memgraph_supported_local_time(value),
                "{value} must be allowed"
            );
        }
        for value in [
            "12:30:00.1",
            "12:30:00.11",
            "12:30:00.1234",
            "12:30:00.12345",
            "12:30:00.1234567",
            "12:30:00.12345678",
            "12:30:00.123456789",
            "12:30:00.",
            "24:00:00",
            "12:30:60",
            "12:30:00Z",
            "12:30:00+01:00",
            "12:30",
        ] {
            assert!(
                !is_memgraph_supported_local_time(value),
                "{value} must be refused"
            );
        }
    }
}
