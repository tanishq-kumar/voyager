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

/// One unsupported literal shape found by an engine guard.
struct LiteralViolation {
    kind: &'static str,
    detail: &'static str,
}

/// A per-engine literal guard with the dialects it applies to.
struct EngineGuard {
    engine: EngineTarget,
    applies_to: fn(&Dialect) -> bool,
    check_literals: fn(&QueryAstArena, NodeHandle) -> Option<LiteralViolation>,
}

/// Per-engine guard table. Future engine-specific literal gaps are added here.
const ENGINE_GUARDS: &[EngineGuard] = &[EngineGuard {
    engine: EngineTarget::Memgraph,
    applies_to: memgraph_dialect,
    check_literals: memgraph_literal_guard,
}];

fn memgraph_dialect(dialect: &Dialect) -> bool {
    matches!(dialect, Dialect::Cypher)
}

fn memgraph_literal_guard(arena: &QueryAstArena, root: NodeHandle) -> Option<LiteralViolation> {
    fn literal_violation(value: &LiteralValue) -> Option<LiteralViolation> {
        match value {
            LiteralValue::Time(_) => Some(LiteralViolation {
                kind: "zoned time",
                detail: "Memgraph has no time() function; bind an offset-less localtime(...) literal with HH:MM:SS, 3 fractional digits, or 6 fractional digits, or run on Neo4j",
            }),
            LiteralValue::LocalTime(text) if !is_memgraph_supported_local_time(text) => {
                Some(LiteralViolation {
                    kind: "time",
                    detail: "Memgraph's localtime() accepts only HH:MM:SS with no fraction, exactly 3 fractional digits, or exactly 6 fractional digits; bind a supported localtime(...) literal or run on Neo4j",
                })
            }
            LiteralValue::Duration(text) if !is_memgraph_supported_duration(text) => {
                Some(LiteralViolation {
                    kind: "duration",
                    detail: "Memgraph's duration() accepts only an optional day component and ordered hour/minute/second components; a fractional day cannot be combined with a time part and a fraction is allowed only on the last time component; year, month and week components are refused",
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
        match node {
            AstNode::Literal(value) => {
                if let Some(violation) = literal_violation(value) {
                    return Some(violation);
                }
            }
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
            AstNode::LabelPredicate {
                variable: _,
                labels: _,
            } => {}
            AstNode::Identifier(_) | AstNode::Parameter(_) => {}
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
            AstNode::SetLabels {
                variable: _,
                labels: _,
            } => {}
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
    None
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

/// Runs the engine guard table for `engine` on the optimized AST.
pub(crate) fn validate(
    engine: EngineTarget,
    dialect: &Dialect,
    arena: &QueryAstArena,
    root: NodeHandle,
) -> Result<()> {
    for guard in ENGINE_GUARDS {
        if guard.engine != engine || !(guard.applies_to)(dialect) {
            continue;
        }
        if let Some(violation) = (guard.check_literals)(arena, root) {
            let feature = format!(
                "{} literal on {}: {}",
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
    use super::{is_memgraph_supported_duration, is_memgraph_supported_local_time};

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
