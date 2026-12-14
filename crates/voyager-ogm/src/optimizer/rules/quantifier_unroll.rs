//! Anonymous single-hop quantifier unrolling.
//!
//! A relationship pattern written as an anonymous `*1..1` (openCypher) or
//! `{1,1}` (Cypher 25 / ISO GQL) quantifier matches exactly the same
//! relationships as a plain directed or undirected hop, but some engines treat it
//! as a variable-length expansion: PostgreSQL 19 SQL/PGQ rejects every element
//! pattern quantifier, and Apache AGE, Memgraph and Neo4j choose a variable-length
//! expansion operator. Clearing the bounds on those edges lets every emitter
//! produce the plain hop.
//!
//! On Memgraph the plain hop is not always row-identical to the quantifier: a
//! `*1..1` variable-length expansion can return extra rows when the data contains
//! a self-loop or repeated edges, while the unrolled plain hop matches Neo4j. The
//! rule deliberately emits the plain-hop rows, and the CHANGELOG records that
//! Memgraph results can change for those shapes.
//!
//! The rule only rewrites an edge when all of these hold:
//! - the enclosing path has no path variable, because a path variable binds a
//!   path value whose relationship list type depends on the quantifier;
//! - the edge has no variable, because a named quantified edge binds a list of
//!   relationships while a plain edge binds one relationship;
//! - the bounds are exactly `min_hops = Some(1)` and `max_hops = Some(1)`.
//!
//! `0..1`, `1..2`, `2..2`, open ranges and every other bound stay untouched. The
//! edge's own label expression and inline property predicates stay attached, and
//! predicates inside the path are still visited so a nested `EXISTS` or `COUNT`
//! body is unrolled too. The pass runs inside `MATCH` and `OPTIONAL MATCH`, and
//! recursively inside `EXISTS { ... }` / `COUNT { ... }` bodies. It never runs on
//! `CREATE` or `MERGE` patterns and does not traverse a pattern comprehension's
//! path, so a comprehension keeps its quantifier.
//!
//! PostgreSQL 19 SQL/PGQ uses walk semantics while openCypher uses trail
//! semantics, so a chain that can traverse a self-loop or reuse an edge (for
//! example a two-hop reciprocal chain) may return more rows on PostgreSQL 19 even
//! for plain hops. That is not caused by this rule.

use crate::ast::{AstNode, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;
use crate::optimizer::walk::{self, ExpressionRewriter};

/// Registered anonymous `*1..1` unrolling pass.
pub(crate) struct QuantifierUnrollRule;

impl RewriteRule for QuantifierUnrollRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::QuantifierUnrollSingleHop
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
        unroll_statement(arena, root, ctx)
    }
}

/// Walks a statement root and unrolls qualifying edges in every `MATCH` clause.
fn unroll_statement(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let root_node = arena.get(root)?.clone();
    match root_node {
        AstNode::UnionStatement {
            queries, order_by, ..
        } => {
            for query in queries {
                unroll_statement(arena, query, ctx)?;
            }
            for (expression, _) in order_by {
                rewrite_subqueries(arena, expression, ctx)?;
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in &clauses {
                unroll_clause(arena, clause, ctx)?;
            }
        }
        AstNode::MatchClause { .. } => unroll_match_clause(arena, root, ctx)?,
        AstNode::PathChain { .. } | AstNode::NodePattern { .. } | AstNode::EdgePattern { .. } => {
            unroll_pattern(arena, root, ctx, true)?;
        }
        AstNode::BinaryExpression { .. }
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
        | AstNode::LetClause { .. }
        | AstNode::FilterClause { .. } => {}
        AstNode::ProcedureCall { arguments, .. } => {
            for argument in arguments {
                rewrite_subqueries(arena, argument, ctx)?;
            }
        }
    }
    Ok(())
}

/// Walks one pipeline clause without ever unrolling a mutation pattern.
fn unroll_clause(
    arena: &mut QueryAstArena,
    clause: &QueryClause,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let handle = clause.handle();
    match clause {
        QueryClause::Match(_) => unroll_match_clause(arena, handle, ctx),
        QueryClause::Linear(_) => match arena.get(handle)?.clone() {
            AstNode::LetClause { expression, .. } => {
                let rewritten = rewrite_subqueries(arena, expression, ctx)?;
                if rewritten != expression {
                    let AstNode::LetClause { expression, .. } = arena.get_mut(handle)? else {
                        return Ok(());
                    };
                    *expression = rewritten;
                }
                Ok(())
            }
            AstNode::FilterClause { predicate } => {
                let rewritten = rewrite_subqueries(arena, predicate, ctx)?;
                if rewritten != predicate {
                    let AstNode::FilterClause { predicate } = arena.get_mut(handle)? else {
                        return Ok(());
                    };
                    *predicate = rewritten;
                }
                Ok(())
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
            | AstNode::QueryStatement { .. }
            | AstNode::UnionStatement { .. } => Ok(()),
        },
        QueryClause::Unwind(_) => {
            let AstNode::UnwindClause { expression, .. } = arena.get(handle)?.clone() else {
                return Ok(());
            };
            let rewritten = rewrite_subqueries(arena, expression, ctx)?;
            if rewritten != expression {
                let AstNode::UnwindClause { expression, .. } = arena.get_mut(handle)? else {
                    return Ok(());
                };
                *expression = rewritten;
            }
            Ok(())
        }
        QueryClause::LoadCsv(_) => {
            let AstNode::LoadCsvClause { url, .. } = arena.get(handle)?.clone() else {
                return Ok(());
            };
            let rewritten = rewrite_subqueries(arena, url, ctx)?;
            if rewritten != url {
                let AstNode::LoadCsvClause { url, .. } = arena.get_mut(handle)? else {
                    return Ok(());
                };
                *url = rewritten;
            }
            Ok(())
        }
        QueryClause::With(_) => {
            let AstNode::WithClause {
                projections,
                order_by,
                where_clause,
                ..
            } = arena.get(handle)?.clone()
            else {
                return Ok(());
            };
            let mut rewritten_projections = Vec::with_capacity(projections.len());
            let mut changed = false;
            for mut item in projections {
                let rewritten = rewrite_subqueries(arena, item.expression, ctx)?;
                changed |= rewritten != item.expression;
                item.expression = rewritten;
                rewritten_projections.push(item);
            }
            let mut rewritten_order_by = Vec::with_capacity(order_by.len());
            for (expression, ascending) in order_by {
                let rewritten = rewrite_subqueries(arena, expression, ctx)?;
                changed |= rewritten != expression;
                rewritten_order_by.push((rewritten, ascending));
            }
            let rewritten_where = match where_clause {
                Some(where_h) => {
                    let AstNode::WhereClause { root_predicate } = arena.get(where_h)?.clone()
                    else {
                        return Ok(());
                    };
                    let rewritten = rewrite_subqueries(arena, root_predicate, ctx)?;
                    if rewritten != root_predicate {
                        let AstNode::WhereClause { root_predicate } = arena.get_mut(where_h)?
                        else {
                            return Ok(());
                        };
                        *root_predicate = rewritten;
                        changed = true;
                    }
                    Some(where_h)
                }
                None => None,
            };
            if changed {
                let AstNode::WithClause {
                    projections,
                    order_by,
                    where_clause,
                    ..
                } = arena.get_mut(handle)?
                else {
                    return Ok(());
                };
                *projections = rewritten_projections;
                *order_by = rewritten_order_by;
                *where_clause = rewritten_where;
            }
            Ok(())
        }
        QueryClause::Return(_) => {
            let AstNode::ReturnClause {
                projections,
                order_by,
                ..
            } = arena.get(handle)?.clone()
            else {
                return Ok(());
            };
            let mut rewritten_projections = Vec::with_capacity(projections.len());
            let mut changed = false;
            for mut item in projections {
                let rewritten = rewrite_subqueries(arena, item.expression, ctx)?;
                changed |= rewritten != item.expression;
                item.expression = rewritten;
                rewritten_projections.push(item);
            }
            let mut rewritten_order_by = Vec::with_capacity(order_by.len());
            for (expression, ascending) in order_by {
                let rewritten = rewrite_subqueries(arena, expression, ctx)?;
                changed |= rewritten != expression;
                rewritten_order_by.push((rewritten, ascending));
            }
            if changed {
                let AstNode::ReturnClause {
                    projections,
                    order_by,
                    ..
                } = arena.get_mut(handle)?
                else {
                    return Ok(());
                };
                *projections = rewritten_projections;
                *order_by = rewritten_order_by;
            }
            Ok(())
        }
        QueryClause::Mutation(_) => unroll_mutation_clause(arena, handle, ctx),
        // A procedure call has no path to unroll; its argument subqueries are
        // rewritten by the clustering pass above.
        QueryClause::ProcedureCall(_) => Ok(()),
        QueryClause::CallSubquery(_) => Ok(()),
    }
}

/// Unrolls the `MATCH` patterns of one clause and rewrites its `WHERE` subqueries.
fn unroll_match_clause(
    arena: &mut QueryAstArena,
    match_handle: NodeHandle,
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

    for path_h in paths {
        unroll_pattern(arena, path_h, ctx, true)?;
    }

    if let Some(where_h) = where_clause {
        let AstNode::WhereClause { root_predicate } = arena.get(where_h)?.clone() else {
            return Ok(());
        };
        let rewritten = rewrite_subqueries(arena, root_predicate, ctx)?;
        if rewritten != root_predicate {
            let AstNode::WhereClause { root_predicate } = arena.get_mut(where_h)? else {
                return Ok(());
            };
            *root_predicate = rewritten;
        }
    }
    Ok(())
}

/// Rewrites the expressions of one `SET`/`DELETE`/`REMOVE` clause.
///
/// `CREATE` and `MERGE` patterns are deliberately not unrolled: a quantifier is not
/// a valid mutation pattern, and the pass never rewrites a mutation pattern.
fn unroll_mutation_clause(
    arena: &mut QueryAstArena,
    mut_handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(mut_handle)?.clone() {
        AstNode::SetClause { items } => {
            for item_h in items {
                unroll_set_item(arena, item_h, ctx)?;
            }
            Ok(())
        }
        AstNode::MergeClause {
            on_create_set,
            on_match_set,
            ..
        } => {
            for item_h in on_create_set.into_iter().chain(on_match_set) {
                unroll_set_item(arena, item_h, ctx)?;
            }
            Ok(())
        }
        AstNode::DeleteClause { targets, .. } => {
            rewrite_expression_vector(arena, mut_handle, targets, ctx)
        }
        AstNode::RemoveClause { items } => rewrite_expression_vector(arena, mut_handle, items, ctx),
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
        | AstNode::SetItem { .. }
        | AstNode::SetLabels { .. }
        | AstNode::LoadCsvClause { .. }
        | AstNode::WithClause { .. }
        | AstNode::LetClause { .. }
        | AstNode::FilterClause { .. }
        | AstNode::QueryStatement { .. }
        | AstNode::UnionStatement { .. } => Ok(()),
    }
}

/// Rewrites the value and target expressions of one `SET` item.
fn unroll_set_item(
    arena: &mut QueryAstArena,
    item_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::SetItem { target, value, .. } = arena.get(item_h)?.clone() else {
        return Ok(());
    };
    let target = rewrite_subqueries(arena, target, ctx)?;
    let value = rewrite_subqueries(arena, value, ctx)?;
    let AstNode::SetItem {
        target: current_target,
        value: current_value,
        ..
    } = arena.get_mut(item_h)?
    else {
        return Ok(());
    };
    *current_target = target;
    *current_value = value;
    Ok(())
}

/// Rewrites every expression of a mutation target list in place.
fn rewrite_expression_vector(
    arena: &mut QueryAstArena,
    owner: NodeHandle,
    expressions: Vec<NodeHandle>,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut rewritten = Vec::with_capacity(expressions.len());
    let mut changed = false;
    for expression in expressions {
        let new_expression = rewrite_subqueries(arena, expression, ctx)?;
        changed |= new_expression != expression;
        rewritten.push(new_expression);
    }
    if !changed {
        return Ok(());
    }
    match arena.get_mut(owner)? {
        AstNode::DeleteClause { targets, .. } => *targets = rewritten,
        AstNode::RemoveClause { items } => *items = rewritten,
        AstNode::SetClause { items } => *items = rewritten,
        _ => {}
    }
    Ok(())
}

/// Unrolls the anonymous one-hop edges of a node, edge or path pattern.
///
/// `allow_unroll` is false for a path bound to a path variable: the path value
/// type still depends on the quantifier, so no edge in that path is rewritten.
/// Its predicates and target nodes are still visited for nested subqueries.
fn unroll_pattern(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
    allow_unroll: bool,
) -> Result<()> {
    match arena.get(handle)?.clone() {
        AstNode::NodePattern { predicates, .. } => {
            rewrite_pattern_predicates(arena, handle, predicates, ctx)
        }
        AstNode::EdgePattern {
            variable,
            min_hops,
            max_hops,
            label_expression,
            predicates,
            target_node,
            ..
        } => {
            rewrite_pattern_predicates(arena, handle, predicates, ctx)?;
            if !target_node.is_null() {
                unroll_pattern(arena, target_node, ctx, true)?;
            }
            if allow_unroll && variable.is_none() && min_hops == Some(1) && max_hops == Some(1) {
                let AstNode::EdgePattern {
                    min_hops, max_hops, ..
                } = arena.get_mut(handle)?
                else {
                    return Ok(());
                };
                *min_hops = None;
                *max_hops = None;
                ctx.record(|| {
                    let label = label_expression
                        .map(|expression| format!("`{expression}`"))
                        .unwrap_or_else(|| "`(no type)`".to_string());
                    format!(
                        "quantifier_unroll_single_hop: unrolled anonymous 1..1 quantifier on edge {label} to single hop"
                    )
                });
            }
            Ok(())
        }
        AstNode::PathChain {
            path_variable,
            start_node,
            edges,
            ..
        } => {
            let allow_unroll = allow_unroll && path_variable.is_none();
            if !start_node.is_null() {
                unroll_pattern(arena, start_node, ctx, true)?;
            }
            for edge_h in edges {
                unroll_pattern(arena, edge_h, ctx, allow_unroll)?;
            }
            Ok(())
        }
        AstNode::BinaryExpression { .. }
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
        | AstNode::UnionStatement { .. } => Ok(()),
    }
}

/// Rewrites the predicate expressions attached to one node or edge pattern.
fn rewrite_pattern_predicates(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    predicates: Vec<NodeHandle>,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut rewritten = Vec::with_capacity(predicates.len());
    let mut changed = false;
    for predicate in predicates {
        let new_predicate = rewrite_subqueries(arena, predicate, ctx)?;
        changed |= new_predicate != predicate;
        rewritten.push(new_predicate);
    }
    if !changed {
        return Ok(());
    }
    match arena.get_mut(handle)? {
        AstNode::NodePattern { predicates, .. } | AstNode::EdgePattern { predicates, .. } => {
            *predicates = rewritten;
        }
        _ => {}
    }
    Ok(())
}

/// Rewrites `EXISTS`/`COUNT` subqueries anywhere in an expression.
fn rewrite_subqueries(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<NodeHandle> {
    let mut rewriter = SubqueryUnroller { ctx };
    walk::rewrite_expression(arena, handle, &mut rewriter)
}

/// Expression rewriter that unrolls the body of every `EXISTS`/`COUNT` subquery.
struct SubqueryUnroller<'a, 'b> {
    ctx: &'a mut OptimizerContext<'b>,
}

impl ExpressionRewriter for SubqueryUnroller<'_, '_> {
    fn rewrite_node(
        &mut self,
        _arena: &mut QueryAstArena,
        handle: NodeHandle,
    ) -> Result<NodeHandle> {
        Ok(handle)
    }

    fn rewrite_case(
        &mut self,
        arena: &mut QueryAstArena,
        handle: NodeHandle,
        operand: Option<NodeHandle>,
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        else_branch: Option<NodeHandle>,
    ) -> Result<NodeHandle> {
        let rewritten_operand = operand
            .map(|operand_h| walk::rewrite_expression(arena, operand_h, self))
            .transpose()?;
        let mut changed = rewritten_operand != operand;
        let mut rewritten_branches = Vec::with_capacity(when_then_branches.len());
        for (when_h, then_h) in when_then_branches {
            let rewritten_when = walk::rewrite_expression(arena, when_h, self)?;
            let rewritten_then = walk::rewrite_expression(arena, then_h, self)?;
            changed |= rewritten_when != when_h || rewritten_then != then_h;
            rewritten_branches.push((rewritten_when, rewritten_then));
        }
        let rewritten_else = else_branch
            .map(|else_h| walk::rewrite_expression(arena, else_h, self))
            .transpose()?;
        changed |= rewritten_else != else_branch;
        if changed {
            Ok(arena.alloc(AstNode::CaseExpression {
                operand: rewritten_operand,
                when_then_branches: rewritten_branches,
                else_branch: rewritten_else,
            }))
        } else {
            Ok(handle)
        }
    }

    fn rewrite_subquery(&mut self, arena: &mut QueryAstArena, subquery: NodeHandle) -> Result<()> {
        unroll_statement(arena, subquery, self.ctx)
    }
}
