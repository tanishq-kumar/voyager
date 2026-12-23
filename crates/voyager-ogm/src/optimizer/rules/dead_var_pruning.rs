//! Dead-variable pruning for `Aggressive` optimization.
//!
//! Only fresh internal `_`-prefixed node and path aliases that appear once in
//! `MATCH` patterns within their clause scope (occurrence counts reset at `WITH`,
//! so a repeated name before `WITH` does not retain a fresh alias after it; a
//! self-loop, pattern join, or reuse across multiple `MATCH` clauses in the same
//! scope still appears more than once), are not already bound in scope (`WITH`,
//! `CALL`, `UNWIND`, `LET`, `LOAD CSV`, or an earlier clause), and are not
//! referenced anywhere else in the statement (including expressions, mutations,
//! `WITH`/`RETURN *`, subquery bodies, and pattern-comprehension paths) are
//! anonymised. Any pattern variable already bound in scope or appearing more
//! than once in `MATCH` patterns in that scope, whatever its name, is treated as
//! referenced.

use std::collections::HashSet;

use crate::ast::{AstNode, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::analysis;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;

/// Registered dead-variable pruning pass.
pub(crate) struct DeadVariablePruningRule;

impl RewriteRule for DeadVariablePruningRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::DeadVariablePruning
    }

    fn min_level(&self) -> OptimizationLevel {
        OptimizationLevel::Aggressive
    }

    fn apply(
        &self,
        arena: &mut QueryAstArena,
        root: NodeHandle,
        ctx: &mut OptimizerContext<'_>,
    ) -> Result<()> {
        prune_dead_variables(arena, root, ctx)
    }
}

/// Pass 3: prunes fresh, unreferenced, single-occurrence internal `_`-prefixed aliases from node and path patterns.
pub(crate) fn prune_dead_variables(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut used_vars = HashSet::new();
    analysis::collect_used_variables(arena, root, &mut used_vars)?;
    let retained_pattern_bindings = analysis::collect_retained_pattern_bindings(arena, root)?;

    match arena.get(root)?.clone() {
        AstNode::UnionStatement { queries, .. } => {
            for query in queries {
                prune_dead_variables(arena, query, ctx)?;
            }
            return Ok(());
        }
        AstNode::QueryStatement { clauses, .. } => {
            let match_handles: Vec<NodeHandle> = clauses
                .iter()
                .filter_map(|clause| match clause {
                    QueryClause::Match(handle) => Some(*handle),
                    QueryClause::LoadCsv(_)
                    | QueryClause::Unwind(_)
                    | QueryClause::Linear(_)
                    | QueryClause::With(_)
                    | QueryClause::Mutation(_)
                    | QueryClause::ProcedureCall(_)
                    | QueryClause::CallSubquery(_)
                    | QueryClause::Return(_) => None,
                })
                .collect();

            for match_h in match_handles {
                let AstNode::MatchClause { paths, .. } = arena.get(match_h)?.clone() else {
                    continue;
                };
                for path_h in paths {
                    let retained = retained_pattern_bindings.get(&path_h);
                    prune_path_variables(arena, path_h, &used_vars, retained, ctx)?;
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
        | AstNode::FilterClause { .. } => {}
    }

    Ok(())
}

fn prune_path_variables(
    arena: &mut QueryAstArena,
    path_handle: NodeHandle,
    used_vars: &HashSet<String>,
    retained: Option<&HashSet<String>>,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let is_used =
        |var: &String| used_vars.contains(var) || retained.is_some_and(|names| names.contains(var));
    let (pruned_name, is_chain, start_h, edge_handles) = match arena.get(path_handle)? {
        AstNode::NodePattern { variable, .. } => {
            let pruned = variable
                .as_ref()
                .filter(|var| var.starts_with('_') && !is_used(var))
                .cloned();
            (pruned, false, NodeHandle::NULL, Vec::new())
        }
        AstNode::PathChain {
            path_variable,
            start_node,
            edges,
            ..
        } => {
            let pruned = path_variable
                .as_ref()
                .filter(|var| var.starts_with('_') && !is_used(var))
                .cloned();
            (pruned, true, *start_node, edges.clone())
        }
        AstNode::EdgePattern { .. }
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
        | AstNode::UnionStatement { .. } => (None, false, NodeHandle::NULL, Vec::new()),
    };

    if let Some(var) = pruned_name {
        match arena.get_mut(path_handle)? {
            AstNode::NodePattern { variable: v, .. } => {
                *v = None;
            }
            AstNode::PathChain {
                path_variable: pv, ..
            } => {
                *pv = None;
            }
            AstNode::EdgePattern { .. }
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
            | AstNode::UnionStatement { .. } => {}
        }
        ctx.record(|| format!("dead_variable_pruning: pruned unreferenced alias `{var}`"));
    }

    if is_chain {
        prune_path_variables(arena, start_h, used_vars, retained, ctx)?;

        for edge_h in edge_handles {
            let AstNode::EdgePattern { target_node, .. } = arena.get(edge_h)? else {
                continue;
            };
            let target_h = *target_node;

            if !target_h.is_null() {
                prune_path_variables(arena, target_h, used_vars, retained, ctx)?;
            }
        }
    }

    Ok(())
}
