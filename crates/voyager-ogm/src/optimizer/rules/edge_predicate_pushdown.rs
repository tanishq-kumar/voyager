//! Single-hop edge property equality pushdown.
//!
//! INVARIANT: for every input graph and parameter map, on every supported
//! dialect, rule ON and rule OFF return the same rows/outcome. Scope rule: the
//! predicate may move only into the `MATCH` clause that directly owns the
//! `WHERE` (the `WHERE`'s own `MATCH`), never into an earlier clause. If the
//! target edge variable is bound by an earlier clause, the predicate is refused.
//! Any clause kind before or between that the rule cannot reason about refuses
//! the rewrite (fail closed). The rule changes nothing else.
//!
//! Positive grammar (all conditions required; everything else is refused and
//! leaves the AST, statement and parameters byte-identical):
//! - top-level `QueryStatement` clauses and `UNION` branches;
//! - a flattened `AND` conjunct that is `BinaryExpression { op: Eq }` with one
//!   side a `PropertyAccess` on a plain identifier with a non-empty property
//!   name and the other side an inline non-null scalar literal (`Int64`, finite
//!   `Float64`, `String` or `Bool`);
//! - a single-hop `EdgePattern` (`min_hops.is_none() && max_hops.is_none()`)
//!   with the matching named variable in the same `MATCH` clause as the `WHERE`
//!   and not bound by any earlier clause;
//! - the edge does not already carry a predicate for that property key.
//!
//! Named parameters, null, non-finite floats, lists, maps, temporal/point
//! values, unary/foldable expressions, functions, arithmetic and comparisons
//! other than `=` are refused. A variable-length edge, anonymous edge, path
//! variable or edge bound by an earlier clause is never rewritten.

use std::collections::HashSet;

use crate::ast::{AstNode, BinaryOp, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::predicate_pushdown::{
    collect_conjuncts, extract_predicate_property_name, is_inline_scalar_literal,
    property_access_identifier,
};
use crate::optimizer::rules::{RewriteRule, predicate_pushdown};

/// Registered single-hop edge property equality pushdown pass.
pub(crate) struct EdgePredicatePushdownRule;

impl RewriteRule for EdgePredicatePushdownRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::EdgePredicatePushdown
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

fn optimize_statement(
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
        match clause {
            QueryClause::Match(match_handle) => {
                optimize_match_clause(
                    arena,
                    *match_handle,
                    &earlier_bindings,
                    earlier_unknown,
                    ctx,
                )?;
                if !earlier_unknown {
                    if let AstNode::MatchClause { paths, .. } = arena.get(*match_handle)?.clone() {
                        for path in paths {
                            earlier_bindings
                                .extend(crate::scope::collect_bound_path_names(arena, path)?);
                        }
                    } else {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::Linear(linear_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*linear_handle)?.clone() {
                    AstNode::LetClause { variable, .. } => {
                        earlier_bindings.insert(variable);
                    }
                    AstNode::FilterClause { .. } => {}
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
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::With(with_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*with_handle)?.clone() {
                    AstNode::WithClause { projections, .. } => {
                        for item in &projections {
                            if item.is_wildcard {
                                continue;
                            }
                            match crate::scope::projection_output_name(arena, item) {
                                Some(name) => {
                                    earlier_bindings.insert(name);
                                }
                                None => {
                                    earlier_unknown = true;
                                    break;
                                }
                            }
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
                    | AstNode::UnwindClause { .. }
                    | AstNode::WhereClause { .. }
                    | AstNode::LetClause { .. }
                    | AstNode::FilterClause { .. }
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
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::Unwind(unwind_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*unwind_handle)?.clone() {
                    AstNode::UnwindClause { alias, .. } => {
                        earlier_bindings.insert(alias);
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
                    | AstNode::LetClause { .. }
                    | AstNode::FilterClause { .. }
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
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::LoadCsv(load_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*load_handle)?.clone() {
                    AstNode::LoadCsvClause { alias, .. } => {
                        earlier_bindings.insert(alias);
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
                    | AstNode::UnwindClause { .. }
                    | AstNode::WhereClause { .. }
                    | AstNode::LetClause { .. }
                    | AstNode::FilterClause { .. }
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
                    | AstNode::WithClause { .. }
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::Mutation(mutation_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*mutation_handle)?.clone() {
                    AstNode::CreateClause { paths } => {
                        for path in paths {
                            earlier_bindings
                                .extend(crate::scope::collect_bound_path_names(arena, path)?);
                        }
                    }
                    AstNode::MergeClause { path, .. } => {
                        earlier_bindings
                            .extend(crate::scope::collect_bound_path_names(arena, path)?);
                    }
                    AstNode::SetClause { .. }
                    | AstNode::DeleteClause { .. }
                    | AstNode::RemoveClause { .. } => {}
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
                    | AstNode::LetClause { .. }
                    | AstNode::FilterClause { .. }
                    | AstNode::MatchClause { .. }
                    | AstNode::ReturnClause { .. }
                    | AstNode::ProcedureCall { .. }
                    | AstNode::SetItem { .. }
                    | AstNode::SetLabels { .. }
                    | AstNode::LoadCsvClause { .. }
                    | AstNode::WithClause { .. }
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::ProcedureCall(call_handle) => {
                if earlier_unknown {
                    continue;
                }
                match arena.get(*call_handle)?.clone() {
                    AstNode::ProcedureCall { yield_items, .. } => {
                        earlier_bindings
                            .extend(crate::emitters::yield_item_output_names(&yield_items));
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
                    | AstNode::UnwindClause { .. }
                    | AstNode::WhereClause { .. }
                    | AstNode::LetClause { .. }
                    | AstNode::FilterClause { .. }
                    | AstNode::MatchClause { .. }
                    | AstNode::ReturnClause { .. }
                    | AstNode::CreateClause { .. }
                    | AstNode::MergeClause { .. }
                    | AstNode::SetClause { .. }
                    | AstNode::SetItem { .. }
                    | AstNode::SetLabels { .. }
                    | AstNode::DeleteClause { .. }
                    | AstNode::RemoveClause { .. }
                    | AstNode::LoadCsvClause { .. }
                    | AstNode::WithClause { .. }
                    | AstNode::QueryStatement { .. }
                    | AstNode::UnionStatement { .. } => {
                        earlier_unknown = true;
                    }
                }
            }
            QueryClause::CallSubquery(_) => {
                if earlier_unknown {
                    continue;
                }
                earlier_unknown = true;
            }
            QueryClause::Return(_) => {}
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
    let AstNode::MatchClause {
        paths,
        where_clause,
        ..
    } = arena.get(match_handle)?.clone()
    else {
        return Ok(());
    };
    let Some(where_handle) = where_clause else {
        return Ok(());
    };
    let mut conjuncts = Vec::new();
    collect_conjuncts(arena, where_handle, &mut conjuncts)?;
    if conjuncts.is_empty() {
        return Ok(());
    }
    let mut remaining_conjuncts = Vec::new();
    let mut hoisted_count = 0usize;
    for &conjunct_handle in &conjuncts {
        if let Some((target_var, property)) =
            extract_edge_property_equality(arena, conjunct_handle)?
        {
            let mut hoisted = false;
            if !earlier_unknown && !earlier_bindings.contains(&target_var) {
                for &path_handle in &paths {
                    if hoist_edge_predicate_to_path(
                        arena,
                        path_handle,
                        &target_var,
                        &property,
                        conjunct_handle,
                    )? {
                        hoisted = true;
                        break;
                    }
                }
            }
            if hoisted {
                hoisted_count += 1;
                ctx.record(|| {
                    format!(
                        "edge_predicate_pushdown: hoisted `{target_var}.{property}` equality into inline edge pattern"
                    )
                });
                continue;
            }
        }
        remaining_conjuncts.push(conjunct_handle);
    }
    if hoisted_count == 0 {
        return Ok(());
    }
    let new_where = predicate_pushdown::build_conjunction_tree(arena, &remaining_conjuncts);
    if let AstNode::MatchClause { where_clause, .. } = arena.get_mut(match_handle)? {
        *where_clause = new_where;
    }
    Ok(())
}

fn extract_edge_property_equality(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Option<(String, String)>> {
    let AstNode::BinaryExpression {
        left,
        op: BinaryOp::Eq,
        right,
    } = arena.get(handle)?
    else {
        return Ok(None);
    };
    if let Some((variable, property)) = property_access_identifier(arena, *left)?
        && is_inline_scalar_literal(arena, *right)?
    {
        return Ok(Some((variable, property)));
    }
    if let Some((variable, property)) = property_access_identifier(arena, *right)?
        && is_inline_scalar_literal(arena, *left)?
    {
        return Ok(Some((variable, property)));
    }
    Ok(None)
}

fn hoist_edge_predicate_to_path(
    arena: &mut QueryAstArena,
    path_handle: NodeHandle,
    target_var: &str,
    property: &str,
    pred_handle: NodeHandle,
) -> Result<bool> {
    match arena.get(path_handle)?.clone() {
        AstNode::EdgePattern { .. } => {
            hoist_edge_predicate_into_edge(arena, path_handle, target_var, property, pred_handle)
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            let _ = start_node;
            for edge_handle in edges {
                if hoist_edge_predicate_into_edge(
                    arena,
                    edge_handle,
                    target_var,
                    property,
                    pred_handle,
                )? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::NodePattern { .. }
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
        | AstNode::UnionStatement { .. } => Ok(false),
    }
}

fn hoist_edge_predicate_into_edge(
    arena: &mut QueryAstArena,
    edge_handle: NodeHandle,
    target_var: &str,
    property: &str,
    pred_handle: NodeHandle,
) -> Result<bool> {
    let AstNode::EdgePattern {
        variable,
        min_hops,
        max_hops,
        predicates,
        ..
    } = arena.get(edge_handle)?.clone()
    else {
        return Ok(false);
    };
    if variable.as_deref() != Some(target_var) || min_hops.is_some() || max_hops.is_some() {
        return Ok(false);
    }
    for existing in predicates {
        if extract_predicate_property_name(arena, existing)?.as_deref() == Some(property) {
            return Ok(false);
        }
    }
    if let AstNode::EdgePattern { predicates, .. } = arena.get_mut(edge_handle)? {
        predicates.push(pred_handle);
    } else {
        return Ok(false);
    }
    arena.mark_pushed_pattern_predicate(edge_handle, pred_handle);
    Ok(true)
}
