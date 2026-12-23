//! Constant folding and expression simplification.
//!
//! This pass folds literals (excluding `Int64 / Int64`, whose truncation vs.
//! float semantics differ between Cypher/PostgreSQL/AGE and DuckPGQ, and float
//! modulo, which PostgreSQL SQL/PGQ rejects for `double precision`), boolean
//! identities, literal-only numeric identities (`+ 0`/`0 +` only for known
//! integers because IEEE `-0.0 + 0.0` is `+0.0`), and associative integer
//! reassociation (only for non-folding literal-only integer arithmetic subtrees;
//! identifiers, properties, parameters, and function calls have unknown type),
//! and walks subquery bodies and pattern-comprehension paths. Ordered float
//! comparisons involving NaN or signed zero are left to the engine. It uses
//! [`super::walk::rewrite_expression`] so an unchanged expression keeps its
//! original arena handle instead of allocating a copy.

use crate::ast::{
    AstNode, BinaryOp, LiteralValue, NodeHandle, QueryAstArena, QueryClause, UnaryOp,
};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;
use crate::optimizer::walk::{self, ExpressionRewriter};

/// Registered constant-folding pass.
pub(crate) struct ConstantFoldingRule;

impl RewriteRule for ConstantFoldingRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::ConstantFolding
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
        fold_all_expressions(arena, root, ctx)
    }
}

impl ExpressionRewriter for OptimizerContext<'_> {
    fn rewrite_node(
        &mut self,
        arena: &mut QueryAstArena,
        handle: NodeHandle,
    ) -> Result<NodeHandle> {
        if handle.is_null() {
            return Ok(handle);
        }
        let node = arena.get(handle)?.clone();
        match node {
            AstNode::BinaryExpression { left, op, right } => {
                fold_binary_op(arena, handle, left, op, right, self)
            }
            AstNode::UnaryExpression { op, operand } => {
                fold_unary_op(arena, handle, op, operand, self)
            }
            AstNode::NodePattern { .. }
            | AstNode::EdgePattern { .. }
            | AstNode::PathChain { .. }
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
            | AstNode::UnionStatement { .. } => Ok(handle),
        }
    }

    fn rewrite_pattern(&mut self, arena: &mut QueryAstArena, path: NodeHandle) -> Result<()> {
        fold_subquery(arena, path, self)
    }

    fn rewrite_case(
        &mut self,
        arena: &mut QueryAstArena,
        handle: NodeHandle,
        operand: Option<NodeHandle>,
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        else_branch: Option<NodeHandle>,
    ) -> Result<NodeHandle> {
        // Fold the operand first, then each branch in order. A constant `WHEN true`
        // decides the result, so later branches and the else arm are left untouched:
        // they are unreachable and must not be folded, allocated or reported. A
        // constant false branch is still folded before it is discarded, matching the
        // historical report order.
        let folded_operand = operand
            .map(|operand_h| walk::rewrite_expression(arena, operand_h, self))
            .transpose()?;
        let mut changed = folded_operand != operand;
        let branch_count = when_then_branches.len();
        let mut folded_branches = Vec::with_capacity(branch_count);
        let mut constant_hit = None;

        for (when_h, then_h) in when_then_branches {
            let folded_when = walk::rewrite_expression(arena, when_h, self)?;
            let folded_then = walk::rewrite_expression(arena, then_h, self)?;
            changed |= folded_when != when_h || folded_then != then_h;

            if folded_operand.is_none() {
                let when_node = arena.get(folded_when)?.clone();
                if let AstNode::Literal(LiteralValue::Bool(true)) = when_node {
                    if folded_branches.is_empty() {
                        self.record(|| {
                            "constant_folding: folded CASE constant `WHEN true` branch".to_string()
                        });
                    } else {
                        self.record(|| {
                            "constant_folding: folded CASE constant `WHEN true` branch into ELSE"
                                .to_string()
                        });
                    }
                    constant_hit = Some(folded_then);
                    break;
                } else if let AstNode::Literal(LiteralValue::Bool(false)) = when_node {
                    self.record(|| {
                        "constant_folding: pruned unreachable CASE `WHEN false` branch".to_string()
                    });
                    continue;
                }
            }

            folded_branches.push((folded_when, folded_then));
        }

        if let Some(hit) = constant_hit {
            if folded_branches.is_empty() {
                return Ok(hit);
            }
            return Ok(arena.alloc(AstNode::CaseExpression {
                operand: folded_operand,
                when_then_branches: folded_branches,
                else_branch: Some(hit),
            }));
        }

        let folded_else = else_branch
            .map(|else_h| walk::rewrite_expression(arena, else_h, self))
            .transpose()?;
        changed |= folded_else != else_branch;

        if folded_branches.is_empty() {
            if let Some(else_h) = folded_else {
                self.record(|| "constant_folding: collapsed empty CASE to ELSE branch".to_string());
                return Ok(else_h);
            }
            self.record(|| "constant_folding: collapsed empty CASE to NULL".to_string());
            return Ok(arena.alloc(AstNode::Literal(LiteralValue::Null)));
        }

        if folded_branches.len() == branch_count && !changed {
            Ok(handle)
        } else {
            Ok(arena.alloc(AstNode::CaseExpression {
                operand: folded_operand,
                when_then_branches: folded_branches,
                else_branch: folded_else,
            }))
        }
    }

    fn rewrite_subquery(&mut self, arena: &mut QueryAstArena, subquery: NodeHandle) -> Result<()> {
        fold_subquery(arena, subquery, self)
    }
}

/// Pass 1: traverses the statement and recursively folds constant sub-expressions.
pub(crate) fn fold_all_expressions(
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
                fold_all_expressions(arena, query, ctx)?;
            }
            for (expression, _) in order_by {
                fold_expression(arena, expression, ctx)?;
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            // Preserve the historical visit order (all WITH before all LINEAR,
            // mutations and RETURN last) so `OptimizationReport.changes` stays
            // stable for queries that fold in more than one clause kind.
            for clause in &clauses {
                match clause {
                    QueryClause::LoadCsv(load_h) => {
                        let AstNode::LoadCsvClause { url, .. } = arena.get(*load_h)?.clone() else {
                            continue;
                        };
                        let folded_url = fold_expression(arena, url, ctx)?;
                        let AstNode::LoadCsvClause { url: u, .. } = arena.get_mut(*load_h)? else {
                            continue;
                        };
                        *u = folded_url;
                    }
                    QueryClause::Unwind(unwind_h) => {
                        let AstNode::UnwindClause { expression, .. } =
                            arena.get(*unwind_h)?.clone()
                        else {
                            continue;
                        };
                        let folded_expr = fold_expression(arena, expression, ctx)?;
                        let AstNode::UnwindClause { expression: e, .. } =
                            arena.get_mut(*unwind_h)?
                        else {
                            continue;
                        };
                        *e = folded_expr;
                    }
                    QueryClause::Match(match_h) => {
                        fold_match_clause(arena, *match_h, ctx)?;
                    }
                    QueryClause::With(with_h) => {
                        fold_with_clause(arena, *with_h, ctx)?;
                    }
                    QueryClause::ProcedureCall(call_h) => {
                        fold_procedure_call_clause(arena, *call_h, ctx)?;
                    }
                    QueryClause::CallSubquery(call_h) => {
                        if let AstNode::CallSubquery { subquery, .. } = arena.get(*call_h)?.clone()
                        {
                            fold_all_expressions(arena, subquery, ctx)?;
                        }
                    }
                    QueryClause::Linear(_) | QueryClause::Mutation(_) | QueryClause::Return(_) => {}
                }
            }

            for clause in &clauses {
                let QueryClause::Linear(lin_h) = clause else {
                    continue;
                };
                fold_linear_clause(arena, *lin_h, ctx)?;
            }

            for clause in &clauses {
                match clause {
                    QueryClause::Mutation(mut_h) => {
                        optimize_mutation_clause(arena, *mut_h, ctx)?;
                    }
                    QueryClause::Return(ret_h) => {
                        fold_return_clause(arena, *ret_h, ctx)?;
                    }
                    QueryClause::LoadCsv(_)
                    | QueryClause::Unwind(_)
                    | QueryClause::Match(_)
                    | QueryClause::Linear(_)
                    | QueryClause::With(_)
                    | QueryClause::ProcedureCall(_)
                    | QueryClause::CallSubquery(_) => {}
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

/// Folds the expression of a linear `LET` or `FILTER` clause.
fn fold_linear_clause(
    arena: &mut QueryAstArena,
    lin_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(lin_h)?.clone() {
        AstNode::LetClause { expression, .. } => {
            let folded_expr = fold_expression(arena, expression, ctx)?;
            let AstNode::LetClause { expression: e, .. } = arena.get_mut(lin_h)? else {
                return Ok(());
            };
            *e = folded_expr;
        }
        AstNode::FilterClause { predicate } => {
            let folded_pred = fold_expression(arena, predicate, ctx)?;
            let AstNode::FilterClause { predicate: p } = arena.get_mut(lin_h)? else {
                return Ok(());
            };
            *p = folded_pred;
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
        | AstNode::UnionStatement { .. } => {}
    }
    Ok(())
}

/// Folds the argument expressions of one procedure call clause.
fn fold_procedure_call_clause(
    arena: &mut QueryAstArena,
    call_handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::ProcedureCall { arguments, .. } = arena.get(call_handle)?.clone() else {
        return Ok(());
    };
    let mut folded = Vec::with_capacity(arguments.len());
    for argument in arguments {
        folded.push(fold_expression(arena, argument, ctx)?);
    }
    let AstNode::ProcedureCall { arguments, .. } = arena.get_mut(call_handle)? else {
        return Ok(());
    };
    *arguments = folded;
    Ok(())
}

fn fold_match_clause(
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
        fold_path_predicates(arena, path_h, ctx)?;
    }
    if let Some(where_h) = where_clause {
        let AstNode::WhereClause { root_predicate } = arena.get(where_h)?.clone() else {
            return Ok(());
        };
        let folded_pred = fold_expression(arena, root_predicate, ctx)?;
        let AstNode::WhereClause { root_predicate: rp } = arena.get_mut(where_h)? else {
            return Ok(());
        };
        *rp = folded_pred;
    }
    Ok(())
}

fn fold_with_clause(
    arena: &mut QueryAstArena,
    with_handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::WithClause {
        projections,
        order_by,
        where_clause,
        ..
    } = arena.get(with_handle)?.clone()
    else {
        return Ok(());
    };
    let mut folded_projections = Vec::with_capacity(projections.len());
    for mut item in projections {
        item.expression = fold_expression(arena, item.expression, ctx)?;
        folded_projections.push(item);
    }

    let mut folded_order_by = Vec::with_capacity(order_by.len());
    for (expr_h, asc) in order_by {
        let folded_expr = fold_expression(arena, expr_h, ctx)?;
        folded_order_by.push((folded_expr, asc));
    }

    let AstNode::WithClause {
        projections: proj,
        order_by: ord,
        ..
    } = arena.get_mut(with_handle)?
    else {
        return Ok(());
    };
    *proj = folded_projections;
    *ord = folded_order_by;

    if let Some(where_h) = where_clause {
        let AstNode::WhereClause { root_predicate } = arena.get(where_h)?.clone() else {
            return Ok(());
        };
        let folded_pred = fold_expression(arena, root_predicate, ctx)?;
        let AstNode::WhereClause { root_predicate: rp } = arena.get_mut(where_h)? else {
            return Ok(());
        };
        *rp = folded_pred;
    }
    Ok(())
}

fn fold_return_clause(
    arena: &mut QueryAstArena,
    ret_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::ReturnClause {
        projections,
        order_by,
        ..
    } = arena.get(ret_h)?.clone()
    else {
        return Ok(());
    };
    let mut folded_projections = Vec::with_capacity(projections.len());
    for mut item in projections {
        item.expression = fold_expression(arena, item.expression, ctx)?;
        folded_projections.push(item);
    }

    let mut folded_order_by = Vec::with_capacity(order_by.len());
    for (expr_h, asc) in order_by {
        let folded_expr = fold_expression(arena, expr_h, ctx)?;
        folded_order_by.push((folded_expr, asc));
    }

    let AstNode::ReturnClause {
        projections: proj,
        order_by: ord,
        ..
    } = arena.get_mut(ret_h)?
    else {
        return Ok(());
    };
    *proj = folded_projections;
    *ord = folded_order_by;
    Ok(())
}

fn fold_path_predicates(
    arena: &mut QueryAstArena,
    path_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(path_h)?.clone() {
        AstNode::NodePattern { predicates, .. } => {
            let mut folded_preds = Vec::with_capacity(predicates.len());
            for pred_h in predicates {
                let folded_h = fold_expression(arena, pred_h, ctx)?;
                if folded_h != pred_h && arena.is_pushed_pattern_predicate(path_h, pred_h) {
                    arena.mark_pushed_pattern_predicate(path_h, folded_h);
                }
                folded_preds.push(folded_h);
            }
            let AstNode::NodePattern { predicates: p, .. } = arena.get_mut(path_h)? else {
                return Ok(());
            };
            *p = folded_preds;
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            fold_path_predicates(arena, start_node, ctx)?;
            for edge_h in edges {
                let AstNode::EdgePattern {
                    predicates,
                    target_node,
                    ..
                } = arena.get(edge_h)?.clone()
                else {
                    continue;
                };
                let mut folded_preds = Vec::with_capacity(predicates.len());
                for pred_h in predicates {
                    let folded_h = fold_expression(arena, pred_h, ctx)?;
                    if folded_h != pred_h && arena.is_pushed_pattern_predicate(edge_h, pred_h) {
                        arena.mark_pushed_pattern_predicate(edge_h, folded_h);
                    }
                    folded_preds.push(folded_h);
                }
                let AstNode::EdgePattern { predicates: p, .. } = arena.get_mut(edge_h)? else {
                    continue;
                };
                *p = folded_preds;
                fold_path_predicates(arena, target_node, ctx)?;
            }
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
    Ok(())
}

/// Recursively evaluates and folds constant sub-expressions into literal nodes.
pub(crate) fn fold_expression(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<NodeHandle> {
    walk::rewrite_expression(arena, handle, ctx)
}

fn fold_binary_op(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    left: NodeHandle,
    op: BinaryOp,
    right: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<NodeHandle> {
    let left_node = arena.get(left)?.clone();
    let right_node = arena.get(right)?.clone();

    // 1. Both are literals -> direct evaluation
    if let (AstNode::Literal(l_val), AstNode::Literal(r_val)) = (&left_node, &right_node)
        && let Some(folded) = eval_binary_literals(l_val, op, r_val)
    {
        ctx.record(|| {
            format!("constant_folding: folded `{op:?}` literal expression -> `{folded:?}`")
        });
        return Ok(arena.alloc(AstNode::Literal(folded)));
    }

    // 2. Boolean identity and short-circuit laws
    match op {
        BinaryOp::And => {
            if let AstNode::Literal(LiteralValue::Bool(false)) = left_node {
                ctx.record(|| {
                    "boolean_simplification: short-circuited `false AND ...` -> `false`".to_string()
                });
                return Ok(left); // false AND expr -> false
            }
            if let AstNode::Literal(LiteralValue::Bool(false)) = right_node {
                ctx.record(|| {
                    "boolean_simplification: short-circuited `... AND false` -> `false`".to_string()
                });
                return Ok(right); // expr AND false -> false
            }
            if let AstNode::Literal(LiteralValue::Bool(true)) = left_node {
                ctx.record(|| {
                    "boolean_simplification: dropped redundant `true AND ...`".to_string()
                });
                return Ok(right); // true AND expr -> expr
            }
            if let AstNode::Literal(LiteralValue::Bool(true)) = right_node {
                ctx.record(|| {
                    "boolean_simplification: dropped redundant `... AND true`".to_string()
                });
                return Ok(left); // expr AND true -> expr
            }
        }
        BinaryOp::Or => {
            if let AstNode::Literal(LiteralValue::Bool(true)) = left_node {
                ctx.record(|| {
                    "boolean_simplification: short-circuited `true OR ...` -> `true`".to_string()
                });
                return Ok(left); // true OR expr -> true
            }
            if let AstNode::Literal(LiteralValue::Bool(true)) = right_node {
                ctx.record(|| {
                    "boolean_simplification: short-circuited `... OR true` -> `true`".to_string()
                });
                return Ok(right); // expr OR true -> true
            }
            if let AstNode::Literal(LiteralValue::Bool(false)) = left_node {
                ctx.record(|| {
                    "boolean_simplification: dropped redundant `false OR ...`".to_string()
                });
                return Ok(right); // false OR expr -> expr
            }
            if let AstNode::Literal(LiteralValue::Bool(false)) = right_node {
                ctx.record(|| {
                    "boolean_simplification: dropped redundant `... OR false`".to_string()
                });
                return Ok(left); // expr OR false -> expr
            }
        }
        // 3. Arithmetic identities
        // `+ 0`, `- 0` and `* 1` are only identities on numeric operands (for example,
        // Cypher `string + 0` concatenates `'0'` and `string * 1` fails at runtime);
        // `/ 1` also changes `int` to `float` on DuckPGQ, so only fold when the
        // operand is already known to be a float. `+ 0`/`0 +` additionally only fold
        // for known integer operands: IEEE-754 `-0.0 + 0.0` normalizes to `+0.0`,
        // so returning the float operand would drop the sign change.
        BinaryOp::Add => {
            if let AstNode::Literal(LiteralValue::Int64(0)) = right_node
                && known_numeric_kind(arena, left)? == Some(NumericKind::Int)
            {
                ctx.record(|| "constant_folding: simplified `expr + 0` -> `expr`".to_string());
                return Ok(left); // x + 0 -> x
            }
            if let AstNode::Literal(LiteralValue::Int64(0)) = left_node
                && known_numeric_kind(arena, right)? == Some(NumericKind::Int)
            {
                ctx.record(|| "constant_folding: simplified `0 + expr` -> `expr`".to_string());
                return Ok(right); // 0 + x -> x
            }
        }
        BinaryOp::Sub => {
            if let AstNode::Literal(LiteralValue::Int64(0)) = right_node
                && known_numeric_kind(arena, left)?.is_some()
            {
                ctx.record(|| "constant_folding: simplified `expr - 0` -> `expr`".to_string());
                return Ok(left); // x - 0 -> x
            }
        }
        BinaryOp::Mul => {
            if let AstNode::Literal(LiteralValue::Int64(1)) = right_node
                && known_numeric_kind(arena, left)?.is_some()
            {
                ctx.record(|| "constant_folding: simplified `expr * 1` -> `expr`".to_string());
                return Ok(left); // x * 1 -> x
            }
            if let AstNode::Literal(LiteralValue::Int64(1)) = left_node
                && known_numeric_kind(arena, right)?.is_some()
            {
                ctx.record(|| "constant_folding: simplified `1 * expr` -> `expr`".to_string());
                return Ok(right); // 1 * x -> x
            }
            // Note: Do NOT fold `x * 0 -> 0` when `x` is non-literal, because in SQL and Cypher
            // Three-Valued Logic (3VL), `NULL * 0` yields `NULL`, not `0`. Folding it would
            // incorrectly include nodes/rows with NULL values in WHERE filters.
        }
        BinaryOp::Div => {
            if let AstNode::Literal(LiteralValue::Int64(1)) = right_node
                && known_numeric_kind(arena, left)? == Some(NumericKind::Float)
            {
                ctx.record(|| "constant_folding: simplified `expr / 1` -> `expr`".to_string());
                return Ok(left); // x / 1 -> x
            }
        }
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Lte
        | BinaryOp::Gt
        | BinaryOp::Gte
        | BinaryOp::In
        | BinaryOp::NotIn
        | BinaryOp::Contains
        | BinaryOp::StartsWith
        | BinaryOp::EndsWith
        | BinaryOp::RegexMatch
        | BinaryOp::Xor
        | BinaryOp::Concat
        | BinaryOp::Mod => {}
    }

    // 4. Associative reassociation for nested integer expressions.
    // Only reassociate when `is_known_non_literal_int` holds (currently non-folding
    // literal-only integer arithmetic subtrees such as overflow-guarded additions;
    // identifiers, properties, parameters, and function calls return `false`):
    // string `+` is non-associative with ints, float addition/multiplication is
    // non-associative due to rounding, and overflowed literal inner nodes must keep
    // their runtime evaluation order.
    if let AstNode::Literal(LiteralValue::Int64(r_const)) = right_node {
        match op {
            BinaryOp::Add => {
                if let AstNode::BinaryExpression {
                    left: inner_l,
                    op: BinaryOp::Add,
                    right: inner_r,
                } = left_node
                {
                    let inner_r_node = arena.get(inner_r)?.clone();
                    if let AstNode::Literal(LiteralValue::Int64(inner_c)) = inner_r_node
                        && is_known_non_literal_int(arena, inner_l)?
                        && let Some(sum) = inner_c.checked_add(r_const)
                    {
                        ctx.record(|| {
                            format!(
                                "constant_folding: reassociated `(... + {inner_c}) + {r_const}` -> `... + {sum}`"
                            )
                        });
                        let new_lit = arena.alloc(AstNode::Literal(LiteralValue::Int64(sum)));
                        return Ok(arena.alloc(AstNode::BinaryExpression {
                            left: inner_l,
                            op: BinaryOp::Add,
                            right: new_lit,
                        }));
                    }
                    let inner_l_node = arena.get(inner_l)?.clone();
                    if let AstNode::Literal(LiteralValue::Int64(inner_c)) = inner_l_node
                        && is_known_non_literal_int(arena, inner_r)?
                        && let Some(sum) = inner_c.checked_add(r_const)
                    {
                        ctx.record(|| {
                            format!(
                                "constant_folding: reassociated `({inner_c} + ...) + {r_const}` -> `... + {sum}`"
                            )
                        });
                        let new_lit = arena.alloc(AstNode::Literal(LiteralValue::Int64(sum)));
                        return Ok(arena.alloc(AstNode::BinaryExpression {
                            left: inner_r,
                            op: BinaryOp::Add,
                            right: new_lit,
                        }));
                    }
                }
            }
            BinaryOp::Sub => {
                if let AstNode::BinaryExpression {
                    left: inner_l,
                    op: BinaryOp::Sub,
                    right: inner_r,
                } = left_node
                {
                    let inner_r_node = arena.get(inner_r)?.clone();
                    if let AstNode::Literal(LiteralValue::Int64(inner_c)) = inner_r_node
                        && is_known_non_literal_int(arena, inner_l)?
                        && let Some(sum) = inner_c.checked_add(r_const)
                    {
                        ctx.record(|| {
                            format!(
                                "constant_folding: reassociated `(... - {inner_c}) - {r_const}` -> `... - {sum}`"
                            )
                        });
                        let new_lit = arena.alloc(AstNode::Literal(LiteralValue::Int64(sum)));
                        return Ok(arena.alloc(AstNode::BinaryExpression {
                            left: inner_l,
                            op: BinaryOp::Sub,
                            right: new_lit,
                        }));
                    }
                }
            }
            BinaryOp::Mul => {
                if let AstNode::BinaryExpression {
                    left: inner_l,
                    op: BinaryOp::Mul,
                    right: inner_r,
                } = left_node
                {
                    let inner_r_node = arena.get(inner_r)?.clone();
                    if let AstNode::Literal(LiteralValue::Int64(inner_c)) = inner_r_node
                        && is_known_non_literal_int(arena, inner_l)?
                        && let Some(prod) = inner_c.checked_mul(r_const)
                    {
                        ctx.record(|| {
                            format!(
                                "constant_folding: reassociated `(... * {inner_c}) * {r_const}` -> `... * {prod}`"
                            )
                        });
                        let new_lit = arena.alloc(AstNode::Literal(LiteralValue::Int64(prod)));
                        return Ok(arena.alloc(AstNode::BinaryExpression {
                            left: inner_l,
                            op: BinaryOp::Mul,
                            right: new_lit,
                        }));
                    }
                }
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte
            | BinaryOp::In
            | BinaryOp::NotIn
            | BinaryOp::Contains
            | BinaryOp::StartsWith
            | BinaryOp::EndsWith
            | BinaryOp::RegexMatch
            | BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Xor
            | BinaryOp::Concat
            | BinaryOp::Div
            | BinaryOp::Mod => {}
        }
    }

    Ok(handle)
}

/// Known numeric type of an AST expression when dialect-independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumericKind {
    Int,
    Float,
}

/// Returns `true` when `handle` is a non-literal expression whose type is
/// guaranteed to be integer across all dialects.
///
/// Currently [`known_numeric_kind`] inspects only literal-only arithmetic and
/// unary-negation subtrees (identifiers, properties, parameters, and function
/// calls return `None`), and top-level literals are excluded so an overflowed
/// inner literal expression (for example `(i64::MAX + 10) + (-20)`) is not
/// reassociated past its overflow. In practice this means reassociation fires
/// only on non-folding literal-only integer subtrees.
fn is_known_non_literal_int(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    if handle.is_null() || matches!(arena.get(handle)?, AstNode::Literal(_)) {
        return Ok(false);
    }
    Ok(known_numeric_kind(arena, handle)? == Some(NumericKind::Int))
}

/// Returns `Some(NumericKind)` only when the expression is guaranteed to evaluate
/// to a numeric value of that kind across all dialects.
///
/// Because the optimizer has no schema/type environment, this inspects only
/// numeric literals, unary `-`, and arithmetic binary nodes; identifiers,
/// property accesses, parameters, and function calls always return `None`.
fn known_numeric_kind(arena: &QueryAstArena, handle: NodeHandle) -> Result<Option<NumericKind>> {
    if handle.is_null() {
        return Ok(None);
    }
    match arena.get(handle)? {
        AstNode::Literal(LiteralValue::Int64(_)) => Ok(Some(NumericKind::Int)),
        AstNode::Literal(LiteralValue::Float64(_)) => Ok(Some(NumericKind::Float)),
        AstNode::UnaryExpression {
            op: UnaryOp::Neg,
            operand,
        } => known_numeric_kind(arena, *operand),
        AstNode::BinaryExpression { left, op, right } => {
            let (Some(l_kind), Some(r_kind)) = (
                known_numeric_kind(arena, *left)?,
                known_numeric_kind(arena, *right)?,
            ) else {
                return Ok(None);
            };
            match op {
                BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Mod => {
                    if l_kind == NumericKind::Float || r_kind == NumericKind::Float {
                        Ok(Some(NumericKind::Float))
                    } else {
                        Ok(Some(NumericKind::Int))
                    }
                }
                BinaryOp::Div => {
                    // `Int / Int` yields integer on Cypher/PostgreSQL/AGE and float on
                    // DuckPGQ, so only divisions with a float operand have one kind.
                    if l_kind == NumericKind::Float || r_kind == NumericKind::Float {
                        Ok(Some(NumericKind::Float))
                    } else {
                        Ok(None)
                    }
                }
                BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte
                | BinaryOp::In
                | BinaryOp::NotIn
                | BinaryOp::Contains
                | BinaryOp::StartsWith
                | BinaryOp::EndsWith
                | BinaryOp::RegexMatch
                | BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Xor
                | BinaryOp::Concat => Ok(None),
            }
        }
        AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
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
        | AstNode::UnionStatement { .. } => Ok(None),
    }
}

/// Returns `true` for IEEE negative zero (`-0.0`), whose ordered comparison
/// against positive zero differs on engines that order floats as total orders.
fn is_negative_zero(value: f64) -> bool {
    value == 0.0 && value.is_sign_negative()
}

fn eval_binary_literals(
    left: &LiteralValue,
    op: BinaryOp,
    right: &LiteralValue,
) -> Option<LiteralValue> {
    match (left, op, right) {
        // --- Integer Arithmetic ---
        (LiteralValue::Int64(a), BinaryOp::Add, LiteralValue::Int64(b)) => {
            a.checked_add(*b).map(LiteralValue::Int64)
        }
        (LiteralValue::Int64(a), BinaryOp::Sub, LiteralValue::Int64(b)) => {
            a.checked_sub(*b).map(LiteralValue::Int64)
        }
        (LiteralValue::Int64(a), BinaryOp::Mul, LiteralValue::Int64(b)) => {
            a.checked_mul(*b).map(LiteralValue::Int64)
        }
        // Do not fold Int64 / Int64: Cypher, PostgreSQL and Apache AGE perform
        // integer division whereas DuckPGQ performs floating-point division.
        (LiteralValue::Int64(_), BinaryOp::Div, LiteralValue::Int64(_)) => None,
        (LiteralValue::Int64(a), BinaryOp::Mod, LiteralValue::Int64(b)) => {
            if *b != 0 {
                a.checked_rem(*b).map(LiteralValue::Int64)
            } else {
                None // Do not modulo by zero!
            }
        }

        // --- Integer Relational ---
        (LiteralValue::Int64(a), BinaryOp::Eq, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a == b))
        }
        (LiteralValue::Int64(a), BinaryOp::Neq, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a != b))
        }
        (LiteralValue::Int64(a), BinaryOp::Lt, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a < b))
        }
        (LiteralValue::Int64(a), BinaryOp::Lte, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a <= b))
        }
        (LiteralValue::Int64(a), BinaryOp::Gt, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a > b))
        }
        (LiteralValue::Int64(a), BinaryOp::Gte, LiteralValue::Int64(b)) => {
            Some(LiteralValue::Bool(a >= b))
        }

        // --- Float Arithmetic ---
        (LiteralValue::Float64(a), BinaryOp::Add, LiteralValue::Float64(b)) => {
            let res = a + b;
            if res.is_finite() {
                Some(LiteralValue::Float64(res))
            } else {
                None
            }
        }
        (LiteralValue::Float64(a), BinaryOp::Sub, LiteralValue::Float64(b)) => {
            let res = a - b;
            if res.is_finite() {
                Some(LiteralValue::Float64(res))
            } else {
                None
            }
        }
        (LiteralValue::Float64(a), BinaryOp::Mul, LiteralValue::Float64(b)) => {
            let res = a * b;
            if res.is_finite() {
                Some(LiteralValue::Float64(res))
            } else {
                None
            }
        }
        (LiteralValue::Float64(a), BinaryOp::Div, LiteralValue::Float64(b)) => {
            if *b != 0.0 {
                let res = a / b;
                if res.is_finite() {
                    Some(LiteralValue::Float64(res))
                } else {
                    None
                }
            } else {
                None
            }
        }
        // Do not fold Float64 % Float64 (or mixed int/float promotion to it):
        // PostgreSQL SQL/PGQ rejects `%` for `double precision`, so leaving the
        // expression to run keeps PostgreSQL's runtime error and other engines'
        // float remainder behavior consistent at every optimization level.

        // --- Float Relational ---
        // Do not fold comparisons involving NaN: PostgreSQL, DuckDB and Apache AGE
        // order NaN as greatest and evaluate `NaN = NaN` as true, unlike IEEE-754.
        // Ordered comparisons are also left to the engine when either operand is
        // negative zero: Neo4j orders `-0.0 < 0.0` (and `0.0 > -0.0`) even though
        // equality treats them as equal, while IEEE-754 returns false for both.
        (LiteralValue::Float64(a), BinaryOp::Eq, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() =>
        {
            Some(LiteralValue::Bool(a == b))
        }
        (LiteralValue::Float64(a), BinaryOp::Neq, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() =>
        {
            Some(LiteralValue::Bool(a != b))
        }
        (LiteralValue::Float64(a), BinaryOp::Lt, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() && !is_negative_zero(*a) && !is_negative_zero(*b) =>
        {
            Some(LiteralValue::Bool(a < b))
        }
        (LiteralValue::Float64(a), BinaryOp::Lte, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() && !is_negative_zero(*a) && !is_negative_zero(*b) =>
        {
            Some(LiteralValue::Bool(a <= b))
        }
        (LiteralValue::Float64(a), BinaryOp::Gt, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() && !is_negative_zero(*a) && !is_negative_zero(*b) =>
        {
            Some(LiteralValue::Bool(a > b))
        }
        (LiteralValue::Float64(a), BinaryOp::Gte, LiteralValue::Float64(b))
            if !a.is_nan() && !b.is_nan() && !is_negative_zero(*a) && !is_negative_zero(*b) =>
        {
            Some(LiteralValue::Bool(a >= b))
        }

        // --- Mixed Integer & Float Promotion ---
        // Only fold when the integer survives the f64 round-trip exactly;
        // otherwise the engine sees the unrounded operands and can answer
        // differently from the promoted comparison.
        (LiteralValue::Int64(a), op, LiteralValue::Float64(b))
            if a.unsigned_abs() <= 1u64 << 53 =>
        {
            eval_binary_literals(
                &LiteralValue::Float64(*a as f64),
                op,
                &LiteralValue::Float64(*b),
            )
        }
        (LiteralValue::Float64(a), op, LiteralValue::Int64(b))
            if b.unsigned_abs() <= 1u64 << 53 =>
        {
            eval_binary_literals(
                &LiteralValue::Float64(*a),
                op,
                &LiteralValue::Float64(*b as f64),
            )
        }

        // --- Boolean Operations ---
        (LiteralValue::Bool(a), BinaryOp::And, LiteralValue::Bool(b)) => {
            Some(LiteralValue::Bool(*a && *b))
        }
        (LiteralValue::Bool(a), BinaryOp::Or, LiteralValue::Bool(b)) => {
            Some(LiteralValue::Bool(*a || *b))
        }
        (LiteralValue::Bool(a), BinaryOp::Xor, LiteralValue::Bool(b)) => {
            Some(LiteralValue::Bool(*a ^ *b))
        }
        (LiteralValue::Bool(a), BinaryOp::Eq, LiteralValue::Bool(b)) => {
            Some(LiteralValue::Bool(a == b))
        }
        (LiteralValue::Bool(a), BinaryOp::Neq, LiteralValue::Bool(b)) => {
            Some(LiteralValue::Bool(a != b))
        }

        // --- String Operations ---
        (LiteralValue::String(a), BinaryOp::Add | BinaryOp::Concat, LiteralValue::String(b)) => {
            Some(LiteralValue::String(format!("{a}{b}")))
        }
        (LiteralValue::String(a), BinaryOp::Eq, LiteralValue::String(b)) => {
            Some(LiteralValue::Bool(a == b))
        }
        (LiteralValue::String(a), BinaryOp::Neq, LiteralValue::String(b)) => {
            Some(LiteralValue::Bool(a != b))
        }
        (LiteralValue::String(a), BinaryOp::Contains, LiteralValue::String(b)) => {
            Some(LiteralValue::Bool(a.contains(b.as_str())))
        }
        (LiteralValue::String(a), BinaryOp::StartsWith, LiteralValue::String(b)) => {
            Some(LiteralValue::Bool(a.starts_with(b.as_str())))
        }
        (LiteralValue::String(a), BinaryOp::EndsWith, LiteralValue::String(b)) => {
            Some(LiteralValue::Bool(a.ends_with(b.as_str())))
        }

        _ => None,
    }
}

fn fold_unary_op(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    op: UnaryOp,
    operand: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<NodeHandle> {
    let operand_node = arena.get(operand)?.clone();
    match op {
        UnaryOp::Not => {
            if let AstNode::Literal(LiteralValue::Bool(b)) = operand_node {
                ctx.record(|| format!("constant_folding: folded `NOT {b}` -> `{}`", !b));
                return Ok(arena.alloc(AstNode::Literal(LiteralValue::Bool(!b))));
            }
            // Double negation: NOT(NOT(x)) -> x
            if let AstNode::UnaryExpression {
                op: UnaryOp::Not,
                operand: inner,
            } = operand_node
            {
                ctx.record(|| {
                    "boolean_simplification: eliminated double negation `NOT(NOT(expr))`"
                        .to_string()
                });
                return Ok(inner);
            }
        }
        UnaryOp::Neg => {
            if let AstNode::Literal(LiteralValue::Int64(i)) = operand_node {
                if let Some(neg_i) = i.checked_neg() {
                    ctx.record(|| format!("constant_folding: folded `-{i}` -> `{neg_i}`"));
                    return Ok(arena.alloc(AstNode::Literal(LiteralValue::Int64(neg_i))));
                }
            } else if let AstNode::Literal(LiteralValue::Float64(f)) = operand_node {
                let neg_f = -f;
                if neg_f.is_finite() {
                    ctx.record(|| format!("constant_folding: folded `-{f}` -> `{neg_f}`"));
                    return Ok(arena.alloc(AstNode::Literal(LiteralValue::Float64(neg_f))));
                }
            }
            // Double negation: -(-x) -> x
            if let AstNode::UnaryExpression {
                op: UnaryOp::Neg,
                operand: inner,
            } = operand_node
            {
                ctx.record(|| {
                    "constant_folding: eliminated double negation `-(-expr)`".to_string()
                });
                return Ok(inner);
            }
        }
        UnaryOp::IsNull => {
            if let AstNode::Literal(LiteralValue::Null) = operand_node {
                ctx.record(|| "constant_folding: folded `NULL IS NULL` -> `true`".to_string());
                return Ok(arena.alloc(AstNode::Literal(LiteralValue::Bool(true))));
            }
        }
        UnaryOp::IsNotNull => {
            if let AstNode::Literal(LiteralValue::Null) = operand_node {
                ctx.record(|| "constant_folding: folded `NULL IS NOT NULL` -> `false`".to_string());
                return Ok(arena.alloc(AstNode::Literal(LiteralValue::Bool(false))));
            }
        }
    }
    Ok(handle)
}

fn fold_subquery(
    arena: &mut QueryAstArena,
    subquery_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(subquery_h)?.clone() {
        AstNode::QueryStatement { .. } | AstNode::UnionStatement { .. } => {
            fold_all_expressions(arena, subquery_h, ctx)?;
        }
        AstNode::MatchClause { .. } => {
            fold_match_clause(arena, subquery_h, ctx)?;
        }
        AstNode::PathChain { .. } | AstNode::NodePattern { .. } => {
            fold_path_predicates(arena, subquery_h, ctx)?;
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

/// Folds the assigned value of one `SET` item.
fn fold_set_item_value(
    arena: &mut QueryAstArena,
    item_h: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::SetItem { value, .. } = arena.get(item_h)?.clone() else {
        return Ok(());
    };
    let folded_val = fold_expression(arena, value, ctx)?;
    let AstNode::SetItem { value: v, .. } = arena.get_mut(item_h)? else {
        return Ok(());
    };
    *v = folded_val;
    Ok(())
}

fn optimize_mutation_clause(
    arena: &mut QueryAstArena,
    mut_handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut_node = arena.get(mut_handle)?.clone();
    match mut_node {
        AstNode::SetClause { items } => {
            for item_h in items {
                fold_set_item_value(arena, item_h, ctx)?;
            }
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            fold_path_predicates(arena, path, ctx)?;
            for item_h in on_create_set {
                fold_set_item_value(arena, item_h, ctx)?;
            }
            for item_h in on_match_set {
                fold_set_item_value(arena, item_h, ctx)?;
            }
        }
        AstNode::CreateClause { paths } => {
            for p_h in paths {
                fold_path_predicates(arena, p_h, ctx)?;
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
    Ok(())
}
