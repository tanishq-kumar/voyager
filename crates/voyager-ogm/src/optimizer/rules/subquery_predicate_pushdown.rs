//! Predicate pushdown inside `EXISTS { ... }` and `COUNT { ... }` bodies.
//!
//! INVARIANT: for every input graph and parameter map, on every supported
//! dialect, rule ON and rule OFF return the same rows/outcome. The rule only
//! moves a conjunctive single-node property equality from an eligible subquery
//! body's own `MATCH ... WHERE` into an inline node pattern inside that same
//! body, using only variables local to the body; it never moves a predicate out
//! of a subquery or across clauses.
//!
//! Positive grammar (all conditions required; everything else is refused):
//! - a top-level expression position reaches `ExistsSubquery` or `CountSubquery`
//!   (never `CALL { ... }` or `COLLECT { ... }` bodies or pattern-comprehension
//!   internals);
//! - the body root is a `QueryStatement` containing only non-optional `MATCH`
//!   clauses and `RETURN` clauses (matches before a return) or a single
//!   non-optional `MatchClause`; a `UnionStatement`, `OPTIONAL MATCH`, `WITH`,
//!   `UNWIND`, `LOAD CSV`, `LET`, `FILTER`, mutation, procedure call or `CALL`
//!   subquery refuses the whole body;
//! - every name the body binds or mentions is fresh for the whole statement:
//!   it must not be bound, projected, aliased or mentioned anywhere else in the
//!   statement (any earlier or later clause, any other subquery, any `UNION`
//!   branch). The rule collects all names in the statement once with an
//!   exhaustive walk, then refuses any body that shares a name; it does not
//!   reason about `WITH` projection scope;
//! - a flattened `AND` conjunct of the body `MATCH` `WHERE` is
//!   `BinaryExpression { op: Eq }` with one side a `PropertyAccess` on a plain
//!   identifier with a non-empty property name and the other side an inline
//!   non-null scalar literal (`Int64`, finite `Float64`, `String` or `Bool`);
//! - the target variable is bound by a `NodePattern` in the current or a
//!   preceding non-optional body `MATCH`, and the target node pattern does not
//!   already carry a predicate for that property.
//!
//! Named parameters, null, non-finite floats, lists, maps, temporal/point
//! values, unary/foldable expressions, functions, arithmetic, comparisons other
//! than `=`, outer-variable references and optional/union bodies are refused.

use std::collections::HashMap;

use crate::ast::{AstNode, BinaryOp, MapProjectionElement, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;
use crate::optimizer::rules::predicate_pushdown::{
    build_conjunction_tree, collect_conjuncts, hoist_predicate_to_path, is_inline_scalar_literal,
    property_access_identifier,
};

/// Registered `EXISTS`/`COUNT` subquery predicate pushdown pass.
pub(crate) struct SubqueryPredicatePushdownRule;

impl RewriteRule for SubqueryPredicatePushdownRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::SubqueryPredicatePushdown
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

/// Upper bound for name-collection recursion, matching the scope walker budget.
const MAX_NAME_DEPTH: usize = 256;

type NameCounts = HashMap<String, usize>;

fn record_name(counts: &mut NameCounts, name: &str) {
    let root = name.split_once('.').map_or(name, |(root, _)| root);
    if root.is_empty() || root == "*" {
        return;
    }
    *counts.entry(root.to_string()).or_insert(0) += 1;
}

fn collect_projection_names(
    arena: &QueryAstArena,
    projections: &[crate::ast::ProjectionItem],
    counts: &mut NameCounts,
    depth: usize,
) -> Result<()> {
    for item in projections {
        if !item.is_wildcard {
            collect_names(arena, item.expression, counts, depth + 1)?;
        }
        if let Some(alias) = &item.alias {
            record_name(counts, alias);
        } else if let Some(name) = crate::scope::projection_output_name(arena, item) {
            record_name(counts, &name);
        }
    }
    Ok(())
}

/// Collects every variable name the statement binds, projects, aliases or
/// mentions anywhere, including nested subqueries and every `UNION` branch.
fn collect_names(
    arena: &QueryAstArena,
    handle: NodeHandle,
    counts: &mut NameCounts,
    depth: usize,
) -> Result<()> {
    if handle.is_null() || depth > MAX_NAME_DEPTH {
        return Ok(());
    }
    match arena.get(handle)?.clone() {
        AstNode::NodePattern {
            variable,
            predicates,
            ..
        } => {
            if let Some(variable) = variable {
                record_name(counts, &variable);
            }
            for predicate in predicates {
                collect_names(arena, predicate, counts, depth + 1)?;
            }
        }
        AstNode::EdgePattern {
            variable,
            predicates,
            target_node,
            ..
        } => {
            if let Some(variable) = variable {
                record_name(counts, &variable);
            }
            for predicate in predicates {
                collect_names(arena, predicate, counts, depth + 1)?;
            }
            collect_names(arena, target_node, counts, depth + 1)?;
        }
        AstNode::PathChain {
            path_variable,
            start_node,
            edges,
            ..
        } => {
            if let Some(path_variable) = path_variable {
                record_name(counts, &path_variable);
            }
            collect_names(arena, start_node, counts, depth + 1)?;
            for edge in edges {
                collect_names(arena, edge, counts, depth + 1)?;
            }
        }
        AstNode::BinaryExpression { left, right, .. } => {
            collect_names(arena, left, counts, depth + 1)?;
            collect_names(arena, right, counts, depth + 1)?;
        }
        AstNode::UnaryExpression { operand, .. } => {
            collect_names(arena, operand, counts, depth + 1)?;
        }
        AstNode::FunctionCall { arguments, .. } => {
            for argument in arguments {
                collect_names(arena, argument, counts, depth + 1)?;
            }
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(operand) = operand {
                collect_names(arena, operand, counts, depth + 1)?;
            }
            for (when_handle, then_handle) in when_then_branches {
                collect_names(arena, when_handle, counts, depth + 1)?;
                collect_names(arena, then_handle, counts, depth + 1)?;
            }
            if let Some(else_branch) = else_branch {
                collect_names(arena, else_branch, counts, depth + 1)?;
            }
        }
        AstNode::ListComprehension {
            variable,
            list_expression,
            where_filter,
            map_expression,
        } => {
            record_name(counts, &variable);
            collect_names(arena, list_expression, counts, depth + 1)?;
            if let Some(where_filter) = where_filter {
                collect_names(arena, where_filter, counts, depth + 1)?;
            }
            if let Some(map_expression) = map_expression {
                collect_names(arena, map_expression, counts, depth + 1)?;
            }
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            collect_names(arena, path, counts, depth + 1)?;
            if let Some(where_filter) = where_filter {
                collect_names(arena, where_filter, counts, depth + 1)?;
            }
            collect_names(arena, projection, counts, depth + 1)?;
        }
        AstNode::ExistsSubquery { subquery }
        | AstNode::CountSubquery { subquery }
        | AstNode::CollectSubquery { subquery } => {
            collect_names(arena, subquery, counts, depth + 1)?;
        }
        AstNode::CallSubquery {
            subquery,
            import_variables,
            ..
        } => {
            for name in import_variables {
                record_name(counts, &name);
            }
            collect_names(arena, subquery, counts, depth + 1)?;
        }
        AstNode::ListLiteral(items) => {
            for item in items {
                collect_names(arena, item, counts, depth + 1)?;
            }
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                collect_names(arena, value, counts, depth + 1)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            collect_names(arena, target, counts, depth + 1)?;
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element {
                    collect_names(arena, expression, counts, depth + 1)?;
                }
            }
        }
        AstNode::PropertyAccess { target, .. } => {
            collect_names(arena, target, counts, depth + 1)?;
        }
        AstNode::LabelPredicate { variable, .. } => record_name(counts, &variable),
        AstNode::Literal(_) | AstNode::Parameter(_) => {}
        AstNode::Identifier(name) => record_name(counts, &name),
        AstNode::UnwindClause { expression, alias } => {
            collect_names(arena, expression, counts, depth + 1)?;
            record_name(counts, &alias);
        }
        AstNode::WhereClause { root_predicate } => {
            collect_names(arena, root_predicate, counts, depth + 1)?;
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for path in paths {
                collect_names(arena, path, counts, depth + 1)?;
            }
            if let Some(where_clause) = where_clause {
                collect_names(arena, where_clause, counts, depth + 1)?;
            }
        }
        AstNode::ReturnClause {
            projections,
            order_by,
            ..
        } => {
            collect_projection_names(arena, &projections, counts, depth + 1)?;
            for (expression, _) in order_by {
                collect_names(arena, expression, counts, depth + 1)?;
            }
        }
        AstNode::ProcedureCall {
            arguments,
            yield_items,
            ..
        } => {
            for argument in arguments {
                collect_names(arena, argument, counts, depth + 1)?;
            }
            for name in crate::emitters::yield_item_output_names(&yield_items) {
                record_name(counts, &name);
            }
        }
        AstNode::CreateClause { paths } => {
            for path in paths {
                collect_names(arena, path, counts, depth + 1)?;
            }
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            collect_names(arena, path, counts, depth + 1)?;
            for item in on_create_set.iter().chain(on_match_set.iter()) {
                collect_names(arena, *item, counts, depth + 1)?;
            }
        }
        AstNode::SetClause { items } => {
            for item in items {
                collect_names(arena, item, counts, depth + 1)?;
            }
        }
        AstNode::SetItem { target, value, .. } => {
            collect_names(arena, target, counts, depth + 1)?;
            collect_names(arena, value, counts, depth + 1)?;
        }
        AstNode::SetLabels { variable, .. } => record_name(counts, &variable),
        AstNode::DeleteClause { targets, .. } => {
            for target in targets {
                collect_names(arena, target, counts, depth + 1)?;
            }
        }
        AstNode::RemoveClause { items } => {
            for item in items {
                collect_names(arena, item, counts, depth + 1)?;
            }
        }
        AstNode::LoadCsvClause { url, alias, .. } => {
            collect_names(arena, url, counts, depth + 1)?;
            record_name(counts, &alias);
        }
        AstNode::WithClause {
            projections,
            order_by,
            where_clause,
            ..
        } => {
            collect_projection_names(arena, &projections, counts, depth + 1)?;
            for (expression, _) in order_by {
                collect_names(arena, expression, counts, depth + 1)?;
            }
            if let Some(where_clause) = where_clause {
                collect_names(arena, where_clause, counts, depth + 1)?;
            }
        }
        AstNode::LetClause {
            variable,
            expression,
        } => {
            record_name(counts, &variable);
            collect_names(arena, expression, counts, depth + 1)?;
        }
        AstNode::FilterClause { predicate } => {
            collect_names(arena, predicate, counts, depth + 1)?;
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                collect_names(arena, clause.handle(), counts, depth + 1)?;
            }
        }
        AstNode::UnionStatement {
            queries, order_by, ..
        } => {
            for query in queries {
                collect_names(arena, query, counts, depth + 1)?;
            }
            for (expression, _) in order_by {
                collect_names(arena, expression, counts, depth + 1)?;
            }
        }
    }
    Ok(())
}

fn body_names_are_fresh(
    arena: &QueryAstArena,
    body_handle: NodeHandle,
    statement_names: &NameCounts,
) -> Result<bool> {
    let mut body_names = NameCounts::new();
    collect_names(arena, body_handle, &mut body_names, 0)?;
    Ok(body_names
        .iter()
        .all(|(name, count)| statement_names.get(name) == Some(count)))
}

fn optimize_statement(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut statement_names = NameCounts::new();
    collect_names(arena, root, &mut statement_names, 0)?;
    visit_statement(arena, root, &statement_names, ctx)
}

fn visit_statement(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    statement_names: &NameCounts,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(root)?.clone() {
        AstNode::UnionStatement { queries, .. } => {
            for query in queries {
                visit_statement(arena, query, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::QueryStatement { clauses, .. } => {
            visit_clauses(arena, &clauses, statement_names, ctx)
        }
        AstNode::MatchClause { .. } => visit_match_expressions(arena, root, statement_names, ctx),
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

fn visit_clauses(
    arena: &mut QueryAstArena,
    clauses: &[QueryClause],
    statement_names: &NameCounts,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let mut blocked_after_call = false;
    for clause in clauses {
        if blocked_after_call {
            continue;
        }
        match clause {
            QueryClause::Match(match_handle) => {
                visit_match_expressions(arena, *match_handle, statement_names, ctx)?;
            }
            QueryClause::Linear(linear_handle) => match arena.get(*linear_handle)?.clone() {
                AstNode::LetClause { expression, .. } => {
                    visit_expression(arena, expression, statement_names, ctx)?;
                }
                AstNode::FilterClause { predicate } => {
                    visit_expression(arena, predicate, statement_names, ctx)?;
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
            },
            QueryClause::Unwind(unwind_handle) => {
                if let AstNode::UnwindClause { expression, .. } = arena.get(*unwind_handle)?.clone()
                {
                    visit_expression(arena, expression, statement_names, ctx)?;
                }
            }
            QueryClause::LoadCsv(load_handle) => {
                if let AstNode::LoadCsvClause { url, .. } = arena.get(*load_handle)?.clone() {
                    visit_expression(arena, url, statement_names, ctx)?;
                }
            }
            QueryClause::With(with_handle) => {
                let AstNode::WithClause {
                    projections,
                    order_by,
                    where_clause,
                    ..
                } = arena.get(*with_handle)?.clone()
                else {
                    continue;
                };
                for item in &projections {
                    if !item.is_wildcard {
                        visit_expression(arena, item.expression, statement_names, ctx)?;
                    }
                }
                for (expression, _) in &order_by {
                    visit_expression(arena, *expression, statement_names, ctx)?;
                }
                if let Some(where_handle) = where_clause
                    && let AstNode::WhereClause { root_predicate } =
                        arena.get(where_handle)?.clone()
                {
                    visit_expression(arena, root_predicate, statement_names, ctx)?;
                }
            }
            QueryClause::Return(return_handle) => {
                if let AstNode::ReturnClause {
                    projections,
                    order_by,
                    ..
                } = arena.get(*return_handle)?.clone()
                {
                    for item in &projections {
                        if !item.is_wildcard {
                            visit_expression(arena, item.expression, statement_names, ctx)?;
                        }
                    }
                    for (expression, _) in &order_by {
                        visit_expression(arena, *expression, statement_names, ctx)?;
                    }
                }
            }
            QueryClause::Mutation(_) => {}
            QueryClause::ProcedureCall(call_handle) => {
                if let AstNode::ProcedureCall { arguments, .. } = arena.get(*call_handle)?.clone() {
                    for argument in arguments {
                        visit_expression(arena, argument, statement_names, ctx)?;
                    }
                }
            }
            QueryClause::CallSubquery(_) => {
                // The CALL body is never entered, and later clauses in this
                // statement stay unchanged under the traversal barrier.
                blocked_after_call = true;
            }
        }
    }
    Ok(())
}

fn visit_match_expressions(
    arena: &mut QueryAstArena,
    match_handle: NodeHandle,
    statement_names: &NameCounts,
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
    for path in paths {
        visit_pattern_expressions(arena, path, statement_names, ctx)?;
    }
    if let Some(where_handle) = where_clause
        && let AstNode::WhereClause { root_predicate } = arena.get(where_handle)?.clone()
    {
        visit_expression(arena, root_predicate, statement_names, ctx)?;
    }
    Ok(())
}

fn visit_pattern_expressions(
    arena: &mut QueryAstArena,
    path_handle: NodeHandle,
    statement_names: &NameCounts,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    if path_handle.is_null() {
        return Ok(());
    }
    match arena.get(path_handle)?.clone() {
        AstNode::NodePattern { predicates, .. } => {
            for predicate in predicates {
                visit_expression(arena, predicate, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::EdgePattern {
            predicates,
            target_node,
            ..
        } => {
            for predicate in predicates {
                visit_expression(arena, predicate, statement_names, ctx)?;
            }
            if !target_node.is_null() {
                visit_pattern_expressions(arena, target_node, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            if !start_node.is_null() {
                visit_pattern_expressions(arena, start_node, statement_names, ctx)?;
            }
            for edge in edges {
                visit_pattern_expressions(arena, edge, statement_names, ctx)?;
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

fn visit_expression(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    statement_names: &NameCounts,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    if handle.is_null() {
        return Ok(());
    }
    match arena.get(handle)?.clone() {
        AstNode::BinaryExpression { left, right, .. } => {
            visit_expression(arena, left, statement_names, ctx)?;
            visit_expression(arena, right, statement_names, ctx)
        }
        AstNode::UnaryExpression { operand, .. } => {
            visit_expression(arena, operand, statement_names, ctx)
        }
        AstNode::FunctionCall { arguments, .. } => {
            for argument in arguments {
                visit_expression(arena, argument, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(operand) = operand {
                visit_expression(arena, operand, statement_names, ctx)?;
            }
            for (when_handle, then_handle) in when_then_branches {
                visit_expression(arena, when_handle, statement_names, ctx)?;
                visit_expression(arena, then_handle, statement_names, ctx)?;
            }
            if let Some(else_handle) = else_branch {
                visit_expression(arena, else_handle, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::PropertyAccess { target, .. } => {
            visit_expression(arena, target, statement_names, ctx)
        }
        AstNode::ListLiteral(items) => {
            for item in items {
                visit_expression(arena, item, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                visit_expression(arena, value, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::MapProjection { target, elements } => {
            visit_expression(arena, target, statement_names, ctx)?;
            for element in elements {
                match element {
                    MapProjectionElement::Entry { expression, .. } => {
                        visit_expression(arena, expression, statement_names, ctx)?;
                    }
                    MapProjectionElement::Property(_) | MapProjectionElement::AllProperties => {}
                }
            }
            Ok(())
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for argument in arguments {
                visit_expression(arena, argument, statement_names, ctx)?;
            }
            Ok(())
        }
        AstNode::ExistsSubquery { subquery } => {
            optimize_subquery_body(arena, subquery, "EXISTS", statement_names, ctx)
        }
        AstNode::CountSubquery { subquery } => {
            optimize_subquery_body(arena, subquery, "COUNT", statement_names, ctx)
        }
        AstNode::CollectSubquery { .. }
        | AstNode::CallSubquery { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::LabelPredicate { .. }
        | AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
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
        | AstNode::FilterClause { .. }
        | AstNode::QueryStatement { .. }
        | AstNode::UnionStatement { .. } => Ok(()),
    }
}

fn match_is_optional(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    if let AstNode::MatchClause { optional, .. } = arena.get(handle)? {
        Ok(*optional)
    } else {
        Ok(true)
    }
}

fn optimize_subquery_body(
    arena: &mut QueryAstArena,
    body_handle: NodeHandle,
    kind: &str,
    statement_names: &NameCounts,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    match arena.get(body_handle)?.clone() {
        AstNode::UnionStatement { .. } => Ok(()),
        AstNode::QueryStatement { clauses, .. } => {
            let mut matches = Vec::new();
            let mut seen_return = false;
            for clause in &clauses {
                match clause {
                    QueryClause::Match(match_handle) => {
                        if seen_return || match_is_optional(arena, *match_handle)? {
                            return Ok(());
                        }
                        matches.push(*match_handle);
                    }
                    QueryClause::Return(_) => {
                        seen_return = true;
                    }
                    QueryClause::LoadCsv(_)
                    | QueryClause::Unwind(_)
                    | QueryClause::Linear(_)
                    | QueryClause::With(_)
                    | QueryClause::Mutation(_)
                    | QueryClause::ProcedureCall(_)
                    | QueryClause::CallSubquery(_) => return Ok(()),
                }
            }
            if !body_names_are_fresh(arena, body_handle, statement_names)? {
                return Ok(());
            }
            let mut candidates = Vec::new();
            for match_handle in matches {
                candidates.push(match_handle);
                optimize_body_match(arena, match_handle, &candidates, kind, ctx)?;
            }
            visit_clauses(arena, &clauses, statement_names, ctx)
        }
        AstNode::MatchClause { optional, .. } => {
            if optional {
                return Ok(());
            }
            if !body_names_are_fresh(arena, body_handle, statement_names)? {
                return Ok(());
            }
            optimize_body_match(arena, body_handle, &[body_handle], kind, ctx)?;
            visit_match_expressions(arena, body_handle, statement_names, ctx)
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

fn optimize_body_match(
    arena: &mut QueryAstArena,
    match_handle: NodeHandle,
    candidate_matches: &[NodeHandle],
    kind: &str,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let AstNode::MatchClause {
        paths,
        where_clause,
        optional,
    } = arena.get(match_handle)?.clone()
    else {
        return Ok(());
    };
    if optional {
        return Ok(());
    }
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
            extract_node_property_equality(arena, conjunct_handle)?
        {
            let mut hoisted = false;
            for &path_handle in &paths {
                if hoist_predicate_to_path(arena, path_handle, &target_var, conjunct_handle)? {
                    hoisted = true;
                    break;
                }
            }
            if !hoisted {
                for &prev_match_h in candidate_matches.iter().rev().skip(1) {
                    if match_is_optional(arena, prev_match_h)? {
                        continue;
                    }
                    let AstNode::MatchClause {
                        paths: prev_paths, ..
                    } = arena.get(prev_match_h)?.clone()
                    else {
                        continue;
                    };
                    for &prev_path in &prev_paths {
                        if hoist_predicate_to_path(arena, prev_path, &target_var, conjunct_handle)?
                        {
                            hoisted = true;
                            break;
                        }
                    }
                    if hoisted {
                        break;
                    }
                }
            }
            if hoisted {
                hoisted_count += 1;
                ctx.record(|| {
                    format!(
                        "subquery_predicate_pushdown: hoisted `{target_var}.{property}` equality into inline node pattern inside {kind} subquery"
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
    let new_where = build_conjunction_tree(arena, &remaining_conjuncts);
    if let AstNode::MatchClause { where_clause, .. } = arena.get_mut(match_handle)? {
        *where_clause = new_where;
    }
    Ok(())
}

fn extract_node_property_equality(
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
