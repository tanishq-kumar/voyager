//! Predicate pushdown and conjunction simplification.
//!
//! Single-node equality filters are hoisted from a `WHERE` clause into inline node
//! property patterns (`(p:Person {city: $__v0})`) so an engine can use an index seek
//! before traversing the path.
//!
//! Scope rule: the predicate may move only within the `MATCH` clause that directly
//! owns the `WHERE`, never into an earlier clause or across an `OPTIONAL MATCH`.
//! If the target node variable was bound by an earlier clause, or an earlier clause
//! kind cannot be reasoned about, the rewrite is refused fail-closed.

use std::collections::HashSet;

use crate::ast::{AstNode, BinaryOp, LiteralValue, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::analysis;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;

/// Registered predicate-pushdown pass.
pub(crate) struct PredicatePushdownRule;

impl RewriteRule for PredicatePushdownRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::PredicatePushdown
    }

    fn min_level(&self) -> OptimizationLevel {
        OptimizationLevel::Standard
    }

    fn apply(
        &self,
        arena: &mut QueryAstArena,
        root: NodeHandle,
        ctx: &mut OptimizerContext<'_>,
    ) -> Result<()> {
        optimize_statement(arena, root, ctx)
    }
}

/// Pass 2: pushes single-node equality predicates and simplifies conjunctions.
pub(crate) fn optimize_statement(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(root)?.clone() {
        AstNode::UnionStatement { queries, .. } => {
            for query in queries {
                optimize_statement(arena, query, ctx)?;
            }
            Ok(())
        }
        AstNode::QueryStatement { clauses, .. } => optimize_clauses(arena, &clauses, ctx),
        AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
        | AstNode::BinaryExpression { .. }
        | AstNode::UnaryExpression { .. }
        | AstNode::FunctionCall { .. }
        | AstNode::CaseExpression { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::CollectSubquery { .. }
        | AstNode::CallSubquery { .. }
        | AstNode::ListLiteral(_)
        | AstNode::MapLiteral(_)
        | AstNode::MapProjection { .. }
        | AstNode::PropertyAccess { .. }
        | AstNode::LabelPredicate { .. }
        | AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::UnwindClause { .. }
        | AstNode::WhereClause { .. }
        | AstNode::MatchClause { .. }
        | AstNode::ReturnClause { .. }
        | AstNode::ProcedureCall { .. }
        | AstNode::CreateClause { .. }
        | AstNode::MergeClause { .. }
        | AstNode::SetClause { .. }
        | AstNode::SetItem { .. }
        | AstNode::SetLabels { .. }
        | AstNode::DeleteClause { .. }
        | AstNode::RemoveClause { .. }
        | AstNode::LoadCsvClause { .. }
        | AstNode::WithClause { .. }
        | AstNode::LetClause { .. }
        | AstNode::FilterClause { .. } => Ok(()),
    }
}

fn optimize_clauses(
    arena: &mut QueryAstArena,
    clauses: &[QueryClause],
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut earlier_bindings: HashSet<String> = HashSet::new();
    let mut earlier_unknown = false;
    for clause in clauses {
        if let QueryClause::Match(match_handle) = clause {
            optimize_match_clause(
                arena,
                *match_handle,
                &earlier_bindings,
                earlier_unknown,
                ctx,
            )?;
        }
        observe_clause_bindings(arena, clause, &mut earlier_bindings, &mut earlier_unknown)?;
    }
    Ok(())
}

fn observe_clause_bindings(
    arena: &QueryAstArena,
    clause: &QueryClause,
    earlier_bindings: &mut HashSet<String>,
    earlier_unknown: &mut bool,
) -> Result<()> {
    if *earlier_unknown {
        return Ok(());
    }
    if matches!(clause, QueryClause::CallSubquery(_)) {
        *earlier_unknown = true;
        return Ok(());
    }
    let handle = clause.handle();
    match arena.get(handle)? {
        AstNode::MatchClause { paths, .. } => {
            if !matches!(clause, QueryClause::Match(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            for path in paths {
                earlier_bindings.extend(crate::scope::collect_bound_path_names(arena, *path)?);
            }
        }
        AstNode::LetClause { variable, .. } => {
            if !matches!(clause, QueryClause::Linear(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            earlier_bindings.insert(variable.clone());
        }
        AstNode::FilterClause { .. } => {
            if !matches!(clause, QueryClause::Linear(_)) {
                *earlier_unknown = true;
            }
        }
        AstNode::WithClause { projections, .. } => {
            if !matches!(clause, QueryClause::With(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            for item in projections {
                if item.is_wildcard {
                    continue;
                }
                match crate::scope::projection_output_name(arena, item) {
                    Some(name) => {
                        earlier_bindings.insert(name);
                    }
                    None => {
                        *earlier_unknown = true;
                        return Ok(());
                    }
                }
            }
        }
        AstNode::UnwindClause { alias, .. } => {
            if !matches!(clause, QueryClause::Unwind(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            earlier_bindings.insert(alias.clone());
        }
        AstNode::LoadCsvClause { alias, .. } => {
            if !matches!(clause, QueryClause::LoadCsv(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            earlier_bindings.insert(alias.clone());
        }
        AstNode::CreateClause { paths } => {
            if !matches!(clause, QueryClause::Mutation(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            for path in paths {
                earlier_bindings.extend(crate::scope::collect_bound_path_names(arena, *path)?);
            }
        }
        AstNode::MergeClause { path, .. } => {
            if !matches!(clause, QueryClause::Mutation(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            earlier_bindings.extend(crate::scope::collect_bound_path_names(arena, *path)?);
        }
        AstNode::SetClause { .. } | AstNode::DeleteClause { .. } | AstNode::RemoveClause { .. } => {
            if !matches!(clause, QueryClause::Mutation(_)) {
                *earlier_unknown = true;
            }
        }
        AstNode::ProcedureCall { yield_items, .. } => {
            if !matches!(clause, QueryClause::ProcedureCall(_)) {
                *earlier_unknown = true;
                return Ok(());
            }
            earlier_bindings.extend(crate::emitters::yield_item_output_names(yield_items));
        }
        AstNode::ReturnClause { .. } => {
            if !matches!(clause, QueryClause::Return(_)) {
                *earlier_unknown = true;
            }
        }
        AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
        | AstNode::BinaryExpression { .. }
        | AstNode::UnaryExpression { .. }
        | AstNode::FunctionCall { .. }
        | AstNode::CaseExpression { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::CollectSubquery { .. }
        | AstNode::CallSubquery { .. }
        | AstNode::ListLiteral(_)
        | AstNode::MapLiteral(_)
        | AstNode::MapProjection { .. }
        | AstNode::PropertyAccess { .. }
        | AstNode::LabelPredicate { .. }
        | AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::WhereClause { .. }
        | AstNode::SetItem { .. }
        | AstNode::SetLabels { .. }
        | AstNode::QueryStatement { .. }
        | AstNode::UnionStatement { .. } => {
            *earlier_unknown = true;
        }
    }
    Ok(())
}

fn optimize_match_clause(
    arena: &mut QueryAstArena,
    match_handle: NodeHandle,
    earlier_bindings: &HashSet<String>,
    earlier_unknown: bool,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let (paths, where_clause) = {
        let match_node = arena.get(match_handle)?;
        if let AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } = match_node
        {
            (paths.clone(), *where_clause)
        } else {
            return Ok(());
        }
    };

    if let Some(where_handle) = where_clause {
        let mut conjuncts = Vec::new();
        collect_conjuncts(arena, where_handle, &mut conjuncts)?;

        let mut remaining_conjuncts = Vec::new();

        for &conjunct_handle in &conjuncts {
            if let Some(target_var) = extract_single_node_equality_var(arena, conjunct_handle)? {
                let mut hoisted = false;
                if !earlier_unknown && !earlier_bindings.contains(&target_var) {
                    for &path_handle in &paths {
                        if hoist_predicate_to_path(
                            arena,
                            path_handle,
                            &target_var,
                            conjunct_handle,
                        )? {
                            hoisted = true;
                            break;
                        }
                    }
                }

                if !hoisted {
                    remaining_conjuncts.push(conjunct_handle);
                } else if ctx.collect_changes {
                    let prop = extract_predicate_property_name(arena, conjunct_handle)?
                        .unwrap_or_else(|| "property".to_string());
                    ctx.record(|| {
                        format!(
                            "predicate_pushdown: hoisted `{target_var}.{prop}` equality into inline node pattern"
                        )
                    });
                }
            } else {
                remaining_conjuncts.push(conjunct_handle);
            }
        }

        if remaining_conjuncts.is_empty() && !conjuncts.is_empty() {
            ctx.record(|| {
                "boolean_simplification: eliminated empty WHERE clause after predicate pushdown"
                    .to_string()
            });
        }

        // Rebuild the where clause with remaining conjuncts
        let new_where = build_conjunction_tree(arena, &remaining_conjuncts);
        let match_node_mut = arena.get_mut(match_handle)?;
        if let AstNode::MatchClause {
            where_clause: wh, ..
        } = match_node_mut
        {
            *wh = new_where;
        }
    }

    Ok(())
}

/// Recursively flattens binary `AND` conjunctions into a flat slice of handles.
pub(crate) fn collect_conjuncts(
    arena: &QueryAstArena,
    handle: NodeHandle,
    conjuncts: &mut Vec<NodeHandle>,
) -> Result<()> {
    let node = arena.get(handle)?;
    if let AstNode::BinaryExpression {
        left,
        op: BinaryOp::And,
        right,
    } = node
    {
        collect_conjuncts(arena, *left, conjuncts)?;
        collect_conjuncts(arena, *right, conjuncts)?;
    } else if let AstNode::WhereClause { root_predicate } = node {
        collect_conjuncts(arena, *root_predicate, conjuncts)?;
    } else {
        // Check for trivial TRUE constant which can be skipped
        if let AstNode::Literal(LiteralValue::Bool(true)) = node {
            return Ok(());
        }
        conjuncts.push(handle);
    }
    Ok(())
}

/// Checks if an expression is a single-node property equality (`p.prop = val` or `val = p.prop`).
/// Returns `Some(var_name)` if it can be safely hoisted to node `var_name`.
fn extract_single_node_equality_var(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Option<String>> {
    let node = arena.get(handle)?;
    if let AstNode::BinaryExpression {
        left,
        op: BinaryOp::Eq,
        right,
    } = node
    {
        let left_node = arena.get(*left)?;
        let right_node = arena.get(*right)?;

        // Case A: Left is `PropertyAccess`, right is constant/literal/parameter expression
        if let AstNode::PropertyAccess { target, .. } = left_node
            && !matches!(right_node, AstNode::Literal(LiteralValue::Null))
            && analysis::is_constant_expression(arena, *right)?
        {
            return resolve_variable_name(arena, *target);
        }

        // Case B: Right is `PropertyAccess`, left is constant/literal/parameter expression
        if let AstNode::PropertyAccess { target, .. } = right_node
            && !matches!(left_node, AstNode::Literal(LiteralValue::Null))
            && analysis::is_constant_expression(arena, *left)?
        {
            return resolve_variable_name(arena, *target);
        }
    }
    Ok(None)
}

fn resolve_variable_name(arena: &QueryAstArena, handle: NodeHandle) -> Result<Option<String>> {
    let node = arena.get(handle)?;
    if let AstNode::Identifier(ident) = node {
        return Ok(Some(ident.clone()));
    }
    if let AstNode::NodePattern { variable, .. } = node {
        return Ok(variable.clone());
    }
    Ok(None)
}

/// Returns the `(variable, property)` pair of a property access on a plain
/// non-wildcard identifier with a non-empty property name.
pub(crate) fn property_access_identifier(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Option<(String, String)>> {
    let AstNode::PropertyAccess { target, property } = arena.get(handle)? else {
        return Ok(None);
    };
    if property.is_empty() || property == "*" {
        return Ok(None);
    }
    match arena.get(*target)? {
        AstNode::Identifier(name) if !name.is_empty() && name != "*" => {
            Ok(Some((name.clone(), property.clone())))
        }
        _ => Ok(None),
    }
}

/// Returns whether `handle` is an inline non-null scalar literal accepted by the
/// edge and subquery pushdown rules.
pub(crate) fn is_inline_scalar_literal(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    Ok(matches!(
        arena.get(handle)?,
        AstNode::Literal(LiteralValue::Int64(_))
            | AstNode::Literal(LiteralValue::String(_))
            | AstNode::Literal(LiteralValue::Bool(_))
    ) || matches!(
        arena.get(handle)?,
        AstNode::Literal(LiteralValue::Float64(value)) if value.is_finite()
    ))
}

/// Hoists a predicate into a node pattern with the given variable name in a path.
pub(crate) fn hoist_predicate_to_path(
    arena: &mut QueryAstArena,
    path_handle: NodeHandle,
    target_var: &str,
    pred_handle: NodeHandle,
) -> Result<bool> {
    let (is_match, is_chain, start_h, edge_handles) = {
        let path_node = arena.get(path_handle)?;
        if let AstNode::NodePattern { variable, .. } = path_node {
            (
                variable.as_deref() == Some(target_var),
                false,
                NodeHandle::NULL,
                Vec::new(),
            )
        } else if let AstNode::PathChain {
            start_node, edges, ..
        } = path_node
        {
            (false, true, *start_node, edges.clone())
        } else {
            (false, false, NodeHandle::NULL, Vec::new())
        }
    };

    if is_match {
        let new_prop = extract_predicate_property_name(arena, pred_handle)?;
        let existing_preds = match arena.get(path_handle)? {
            AstNode::NodePattern { predicates, .. } => predicates.clone(),
            AstNode::EdgePattern { .. }
            | AstNode::PathChain { .. }
            | AstNode::BinaryExpression { .. }
            | AstNode::UnaryExpression { .. }
            | AstNode::FunctionCall { .. }
            | AstNode::CaseExpression { .. }
            | AstNode::ListComprehension { .. }
            | AstNode::PatternComprehension { .. }
            | AstNode::ExistsSubquery { .. }
            | AstNode::CountSubquery { .. }
            | AstNode::CollectSubquery { .. }
            | AstNode::CallSubquery { .. }
            | AstNode::ListLiteral(_)
            | AstNode::MapLiteral(_)
            | AstNode::MapProjection { .. }
            | AstNode::PropertyAccess { .. }
            | AstNode::LabelPredicate { .. }
            | AstNode::Literal(_)
            | AstNode::Identifier(_)
            | AstNode::Parameter(_)
            | AstNode::UnwindClause { .. }
            | AstNode::WhereClause { .. }
            | AstNode::MatchClause { .. }
            | AstNode::ReturnClause { .. }
            | AstNode::ProcedureCall { .. }
            | AstNode::CreateClause { .. }
            | AstNode::MergeClause { .. }
            | AstNode::SetClause { .. }
            | AstNode::SetItem { .. }
            | AstNode::SetLabels { .. }
            | AstNode::DeleteClause { .. }
            | AstNode::RemoveClause { .. }
            | AstNode::LoadCsvClause { .. }
            | AstNode::WithClause { .. }
            | AstNode::LetClause { .. }
            | AstNode::FilterClause { .. }
            | AstNode::QueryStatement { .. }
            | AstNode::UnionStatement { .. } => Vec::new(),
        };
        if let Some(prop_name) = new_prop {
            for existing_h in existing_preds {
                if extract_predicate_property_name(arena, existing_h)?.as_deref()
                    == Some(prop_name.as_str())
                {
                    // Avoid emitting duplicate map keys `{prop: $__v0, prop: $__v1}` in Cypher/ISO GQL.
                    return Ok(false);
                }
            }
        }
        let pushed = {
            let node_mut = arena.get_mut(path_handle)?;
            if let AstNode::NodePattern { predicates, .. } = node_mut {
                predicates.push(pred_handle);
                true
            } else {
                false
            }
        };
        if pushed {
            arena.mark_pushed_pattern_predicate(path_handle, pred_handle);
            return Ok(true);
        }
    }

    if is_chain {
        if hoist_predicate_to_path(arena, start_h, target_var, pred_handle)? {
            return Ok(true);
        }

        for edge_h in edge_handles {
            let target_h = {
                let edge_node = arena.get(edge_h)?;
                if let AstNode::EdgePattern { target_node, .. } = edge_node {
                    *target_node
                } else {
                    NodeHandle::NULL
                }
            };

            if !target_h.is_null()
                && hoist_predicate_to_path(arena, target_h, target_var, pred_handle)?
            {
                return Ok(true);
            }
        }
    }

    Ok(false)
}

pub(crate) fn extract_predicate_property_name(
    arena: &QueryAstArena,
    pred_handle: NodeHandle,
) -> Result<Option<String>> {
    if let AstNode::BinaryExpression {
        left,
        op: BinaryOp::Eq,
        right,
    } = arena.get(pred_handle)?
    {
        if let AstNode::PropertyAccess { property, .. } = arena.get(*left)? {
            return Ok(Some(property.clone()));
        }
        if let AstNode::PropertyAccess { property, .. } = arena.get(*right)? {
            return Ok(Some(property.clone()));
        }
    }
    Ok(None)
}

/// Reconstructs a binary `AND` expression tree wrapped in a `WhereClause` from a slice of conjunct handles.
pub(crate) fn build_conjunction_tree(
    arena: &mut QueryAstArena,
    conjuncts: &[NodeHandle],
) -> Option<NodeHandle> {
    if conjuncts.is_empty() {
        return None;
    }

    let mut current = conjuncts[0];
    for &next in &conjuncts[1..] {
        current = arena.alloc(AstNode::BinaryExpression {
            left: current,
            op: BinaryOp::And,
            right: next,
        });
    }
    Some(arena.alloc(AstNode::WhereClause {
        root_predicate: current,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ExecutionMode, LiteralValue};

    #[test]
    fn predicate_pass_does_not_optimise_mutation_clauses() {
        let mut arena = QueryAstArena::new();
        let target = arena.alloc(AstNode::Identifier("p".to_string()));
        let one = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
        let two = arena.alloc(AstNode::Literal(LiteralValue::Int64(2)));
        let sum = arena.alloc(AstNode::BinaryExpression {
            left: one,
            op: BinaryOp::Add,
            right: two,
        });
        let item = arena.alloc(AstNode::SetItem {
            target,
            value: sum,
            is_merge: false,
        });
        let set = arena.alloc(AstNode::SetClause { items: vec![item] });
        let root = arena.alloc(AstNode::QueryStatement {
            execution_mode: ExecutionMode::Normal,
            clauses: vec![QueryClause::Mutation(set)],
        });

        let mut changes = Vec::new();
        let disabled = std::collections::HashSet::new();
        let mut ctx = OptimizerContext::new(true, &disabled, &mut changes);
        optimize_statement(&mut arena, root, &mut ctx).unwrap();

        assert!(
            changes.is_empty(),
            "predicate pushdown must not fold mutations a second time: {changes:?}"
        );
        assert!(
            matches!(
                arena.get(sum).unwrap(),
                AstNode::BinaryExpression {
                    op: BinaryOp::Add,
                    ..
                }
            ),
            "the SET value must still be the original binary expression"
        );
        assert!(
            matches!(
                arena.get(item).unwrap(),
                AstNode::SetItem { value, .. } if *value == sum
            ),
            "the SET item must still reference the original value handle"
        );
    }
}
