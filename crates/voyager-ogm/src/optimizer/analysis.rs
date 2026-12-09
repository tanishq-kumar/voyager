//! Shared safety analysis used by every optimizer pass.
//!
//! Scope and purity questions are answered here so predicate pushdown, constant
//! folding and dead-variable pruning cannot drift apart:
//! - [`is_pushdown_barrier`] classifies every [`QueryClause`] as a predicate barrier
//!   or a pass-through clause.
//! - [`is_constant_expression`] decides whether a value can be hoisted.
//! - [`collect_used_variables`] walks statements, clauses, patterns, expressions and
//!   subquery bodies and records every variable name a query reads.
//!
//! The expression walk here matches every [`AstNode`] variant explicitly, so a new
//! variant is a compile error until variable analysis decides what it reads.

use std::collections::HashSet;

use crate::ast::{AstNode, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

/// Returns whether a clause stops predicates from moving across it.
///
/// `MATCH` and the linear `LET`/`FILTER` statements are transparent; `WITH`,
/// mutations, `UNWIND`, `LOAD CSV` and (once added) procedure or subquery calls
/// start a new scope or evaluate rows, so earlier predicates cannot move past them.
pub(crate) fn is_pushdown_barrier(clause: &QueryClause) -> bool {
    match clause {
        QueryClause::Match(_) | QueryClause::Linear(_) | QueryClause::Return(_) => false,
        QueryClause::With(_)
        | QueryClause::Mutation(_)
        | QueryClause::Unwind(_)
        | QueryClause::LoadCsv(_) => true,
    }
}

/// Returns true if the expression is structurally constant: literals, parameters,
/// and function or operator nodes whose arguments are all structurally constant,
/// with no graph variable references.
///
/// This is a shape check only. It does not reject non-deterministic functions such
/// as `rand()` or `timestamp()`; the purity check is a separate rule that is not
/// part of this pass yet.
pub(crate) fn is_constant_expression(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    let node = arena.get(handle)?;
    match node {
        AstNode::Literal(_) | AstNode::Parameter(_) => Ok(true),
        AstNode::FunctionCall { arguments, .. } => {
            for &arg in arguments {
                if !is_constant_expression(arena, arg)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        AstNode::UnaryExpression { operand, .. } => is_constant_expression(arena, *operand),
        AstNode::ListLiteral(items) => {
            for &item in items {
                if !is_constant_expression(arena, item)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
        | AstNode::BinaryExpression { .. }
        | AstNode::CaseExpression { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::PropertyAccess { .. }
        | AstNode::LabelPredicate { .. }
        | AstNode::Identifier(_)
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

/// Collects every variable name read anywhere under `root`.
pub(crate) fn collect_used_variables(
    arena: &QueryAstArena,
    root: NodeHandle,
    used_vars: &mut HashSet<String>,
) -> Result<()> {
    collect_statement_vars(arena, root, used_vars, false)
}

/// Collects variables below a statement root.
///
/// `include_pattern_bindings` is true for subquery bodies and pattern-comprehension
/// paths: a pattern there may bind or reference a name from the enclosing query, and
/// every such name must count as used. The top-level statement keeps the historical
/// behaviour of not treating its own pattern aliases as references so dead-variable
/// pruning can still remove unreferenced `_` aliases.
fn collect_statement_vars(
    arena: &QueryAstArena,
    root: NodeHandle,
    used_vars: &mut HashSet<String>,
    include_pattern_bindings: bool,
) -> Result<()> {
    match arena.get(root)? {
        AstNode::UnionStatement {
            queries, order_by, ..
        } => {
            for &query in queries {
                collect_statement_vars(arena, query, used_vars, include_pattern_bindings)?;
            }
            for (expression, _) in order_by {
                collect_expr_vars(arena, *expression, used_vars)?;
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                match clause {
                    QueryClause::LoadCsv(load_h) => {
                        let AstNode::LoadCsvClause { url, alias, .. } = arena.get(*load_h)? else {
                            continue;
                        };
                        collect_expr_vars(arena, *url, used_vars)?;
                        used_vars.insert(alias.clone());
                    }
                    QueryClause::Unwind(unwind_h) => {
                        let AstNode::UnwindClause { expression, alias } = arena.get(*unwind_h)?
                        else {
                            continue;
                        };
                        collect_expr_vars(arena, *expression, used_vars)?;
                        used_vars.insert(alias.clone());
                    }
                    QueryClause::Linear(lin_h) => match arena.get(*lin_h)? {
                        AstNode::LetClause {
                            variable,
                            expression,
                        } => {
                            used_vars.insert(variable.clone());
                            collect_expr_vars(arena, *expression, used_vars)?;
                        }
                        AstNode::FilterClause { predicate } => {
                            collect_expr_vars(arena, *predicate, used_vars)?;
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
                        | AstNode::ListLiteral(_)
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
                    },
                    QueryClause::With(with_h) => {
                        let AstNode::WithClause {
                            projections,
                            order_by,
                            where_clause,
                            ..
                        } = arena.get(*with_h)?
                        else {
                            continue;
                        };
                        for proj in projections {
                            collect_expr_vars(arena, proj.expression, used_vars)?;
                        }
                        for (order_expr, _) in order_by {
                            collect_expr_vars(arena, *order_expr, used_vars)?;
                        }
                        if let Some(wh) = where_clause {
                            collect_expr_vars(arena, *wh, used_vars)?;
                        }
                    }
                    QueryClause::Match(match_h) => {
                        collect_match_clause_vars(
                            arena,
                            *match_h,
                            used_vars,
                            include_pattern_bindings,
                        )?;
                    }
                    QueryClause::Mutation(mut_h) => {
                        collect_mutation_vars(arena, *mut_h, used_vars)?;
                    }
                    QueryClause::Return(ret_h) => {
                        let AstNode::ReturnClause {
                            projections,
                            order_by,
                            ..
                        } = arena.get(*ret_h)?
                        else {
                            continue;
                        };
                        for proj in projections {
                            collect_expr_vars(arena, proj.expression, used_vars)?;
                        }
                        for (order_expr, _) in order_by {
                            collect_expr_vars(arena, *order_expr, used_vars)?;
                        }
                    }
                }
            }
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for &argument in arguments {
                collect_expr_vars(arena, argument, used_vars)?;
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
        | AstNode::ListLiteral(_)
        | AstNode::PropertyAccess { .. }
        | AstNode::LabelPredicate { .. }
        | AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::UnwindClause { .. }
        | AstNode::WhereClause { .. }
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
        | AstNode::LetClause { .. }
        | AstNode::FilterClause { .. } => {}
    }
    Ok(())
}

/// Collects the variables read by one `MATCH` / `OPTIONAL MATCH` clause.
fn collect_match_clause_vars(
    arena: &QueryAstArena,
    match_handle: NodeHandle,
    used_vars: &mut HashSet<String>,
    include_bindings: bool,
) -> Result<()> {
    let AstNode::MatchClause {
        paths,
        where_clause,
        ..
    } = arena.get(match_handle)?
    else {
        return Ok(());
    };
    if let Some(wh) = where_clause {
        collect_expr_vars(arena, *wh, used_vars)?;
    }
    for &path_h in paths {
        collect_path_vars(arena, path_h, used_vars, include_bindings)?;
    }
    Ok(())
}

/// Collects the variables read by one mutation clause.
fn collect_mutation_vars(
    arena: &QueryAstArena,
    mut_handle: NodeHandle,
    used_vars: &mut HashSet<String>,
) -> Result<()> {
    match arena.get(mut_handle)? {
        AstNode::CreateClause { paths } => {
            for &path_h in paths {
                collect_path_vars(arena, path_h, used_vars, true)?;
            }
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            collect_path_vars(arena, *path, used_vars, true)?;
            for &item in on_create_set {
                collect_set_item_vars(arena, item, used_vars)?;
            }
            for &item in on_match_set {
                collect_set_item_vars(arena, item, used_vars)?;
            }
        }
        AstNode::SetClause { items } => {
            for &item in items {
                collect_set_item_vars(arena, item, used_vars)?;
            }
        }
        AstNode::DeleteClause { targets, .. } => {
            for &target in targets {
                collect_expr_vars(arena, target, used_vars)?;
            }
        }
        AstNode::RemoveClause { items } => {
            for &item in items {
                collect_expr_vars(arena, item, used_vars)?;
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
        | AstNode::ListLiteral(_)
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
        | AstNode::LoadCsvClause { .. }
        | AstNode::WithClause { .. }
        | AstNode::LetClause { .. }
        | AstNode::FilterClause { .. }
        | AstNode::QueryStatement { .. }
        | AstNode::UnionStatement { .. } => {}
    }
    Ok(())
}

/// Marks every variable a single `SET` item depends on as used.
///
/// `SetItem` reads its assignment target and value; `SetLabels` reads only the
/// bound node variable it relabels, so a variable referenced solely by
/// `SET n:Label` must survive dead-variable pruning.
fn collect_set_item_vars(
    arena: &QueryAstArena,
    handle: NodeHandle,
    used_vars: &mut HashSet<String>,
) -> Result<()> {
    match arena.get(handle)? {
        AstNode::SetItem { target, value, .. } => {
            collect_expr_vars(arena, *target, used_vars)?;
            collect_expr_vars(arena, *value, used_vars)?;
        }
        AstNode::SetLabels { variable, .. } => {
            used_vars.insert(variable.clone());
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
        | AstNode::ListLiteral(_)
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

/// Collects every variable name read by an expression.
///
/// This is the single exhaustive expression walk. Statement, pattern and
/// comprehension bodies are handled here too, which is what makes `EXISTS { }`,
/// `COUNT { }` and pattern-comprehension paths count their correlated variables.
pub(crate) fn collect_expr_vars(
    arena: &QueryAstArena,
    handle: NodeHandle,
    used_vars: &mut HashSet<String>,
) -> Result<()> {
    let node = arena.get(handle)?;
    match node {
        AstNode::Identifier(ident) => {
            used_vars.insert(ident.clone());
        }
        AstNode::PropertyAccess { target, .. } => {
            collect_expr_vars(arena, *target, used_vars)?;
        }
        AstNode::BinaryExpression { left, right, .. } => {
            collect_expr_vars(arena, *left, used_vars)?;
            collect_expr_vars(arena, *right, used_vars)?;
        }
        AstNode::UnaryExpression { operand, .. } => {
            collect_expr_vars(arena, *operand, used_vars)?;
        }
        AstNode::FunctionCall { arguments, .. } => {
            for &arg in arguments {
                collect_expr_vars(arena, arg, used_vars)?;
            }
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(op) = operand {
                collect_expr_vars(arena, *op, used_vars)?;
            }
            for (when_expr, then_expr) in when_then_branches {
                collect_expr_vars(arena, *when_expr, used_vars)?;
                collect_expr_vars(arena, *then_expr, used_vars)?;
            }
            if let Some(else_expr) = else_branch {
                collect_expr_vars(arena, *else_expr, used_vars)?;
            }
        }
        AstNode::ListComprehension {
            list_expression,
            where_filter,
            map_expression,
            ..
        } => {
            collect_expr_vars(arena, *list_expression, used_vars)?;
            if let Some(wh) = where_filter {
                collect_expr_vars(arena, *wh, used_vars)?;
            }
            if let Some(map) = map_expression {
                collect_expr_vars(arena, *map, used_vars)?;
            }
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            // The path binds its own pattern variables and may reference variables
            // from the enclosing query, so every name in it counts as used. A builder
            // path is a nested statement; the expression walk handles that too.
            collect_expr_vars(arena, *path, used_vars)?;
            if let Some(wh) = where_filter {
                collect_expr_vars(arena, *wh, used_vars)?;
            }
            collect_expr_vars(arena, *projection, used_vars)?;
        }
        AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
            // A subquery body can be a statement, a match clause or a path, not
            // only an expression; recurse through the same exhaustive walk.
            collect_expr_vars(arena, *subquery, used_vars)?;
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                collect_expr_vars(arena, item, used_vars)?;
            }
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for &argument in arguments {
                collect_expr_vars(arena, argument, used_vars)?;
            }
        }
        AstNode::WhereClause { root_predicate } => {
            collect_expr_vars(arena, *root_predicate, used_vars)?;
        }
        AstNode::LabelPredicate { variable, .. } => {
            used_vars.insert(variable.clone());
        }
        AstNode::NodePattern { .. } | AstNode::EdgePattern { .. } | AstNode::PathChain { .. } => {
            collect_path_vars(arena, handle, used_vars, true)?;
        }
        AstNode::MatchClause { .. } => {
            collect_match_clause_vars(arena, handle, used_vars, true)?;
        }
        AstNode::QueryStatement { .. } | AstNode::UnionStatement { .. } => {
            collect_statement_vars(arena, handle, used_vars, true)?;
        }
        AstNode::Literal(_)
        | AstNode::Parameter(_)
        | AstNode::UnwindClause { .. }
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
    }
    Ok(())
}

/// Collects the variables referenced by a node pattern, edge pattern or path chain.
///
/// `include_binding_vars` also records the aliases the pattern binds, which is what
/// `CREATE`/`MERGE` patterns and correlated subquery paths need.
fn collect_path_vars(
    arena: &QueryAstArena,
    handle: NodeHandle,
    used_vars: &mut HashSet<String>,
    include_binding_vars: bool,
) -> Result<()> {
    match arena.get(handle)? {
        AstNode::NodePattern {
            variable,
            predicates,
            ..
        } => {
            if include_binding_vars && let Some(var) = variable {
                used_vars.insert(var.clone());
            }
            for &pred_h in predicates {
                collect_expr_vars(arena, pred_h, used_vars)?;
            }
        }
        AstNode::EdgePattern {
            variable,
            predicates,
            target_node,
            ..
        } => {
            if include_binding_vars && let Some(var) = variable {
                used_vars.insert(var.clone());
            }
            for &pred_h in predicates {
                collect_expr_vars(arena, pred_h, used_vars)?;
            }
            if !target_node.is_null() {
                collect_path_vars(arena, *target_node, used_vars, include_binding_vars)?;
            }
        }
        AstNode::PathChain {
            path_variable,
            start_node,
            edges,
            ..
        } => {
            if include_binding_vars && let Some(pv) = path_variable {
                used_vars.insert(pv.clone());
            }
            if !start_node.is_null() {
                collect_path_vars(arena, *start_node, used_vars, include_binding_vars)?;
            }
            for &edge_h in edges {
                collect_path_vars(arena, edge_h, used_vars, include_binding_vars)?;
            }
        }
        AstNode::BinaryExpression { .. }
        | AstNode::UnaryExpression { .. }
        | AstNode::FunctionCall { .. }
        | AstNode::CaseExpression { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::ListLiteral(_)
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
