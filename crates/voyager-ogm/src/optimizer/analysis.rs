//! Shared safety analysis used by every optimizer pass.
//!
//! Scope and purity questions are answered here so predicate pushdown, constant
//! folding and dead-variable pruning cannot drift apart:
//! - [`is_constant_expression`] decides whether a value can be hoisted.
//! - [`collect_used_variables`] walks statements, clauses, patterns, expressions and
//!   subquery bodies and records every variable name a query reads, while
//!   [`collect_retained_pattern_bindings`] marks pattern variables that dead-variable
//!   pruning must keep per path because they are in scope or repeat in their clause scope.
//!
//! The expression walk here matches every [`AstNode`] variant explicitly, so a new
//! variant is a compile error until variable analysis decides what it reads.

use std::collections::{HashMap, HashSet};

use crate::ast::{AstNode, NodeHandle, QueryAstArena, QueryClause};
use crate::error::Result;

/// Returns true if the expression is structurally constant and deterministic:
/// literals, parameters, and function or operator nodes whose arguments are all
/// structurally constant, with no graph variable references and no non-deterministic
/// function call.
///
/// Zero-argument clock and random calls such as `rand()` or `timestamp()` are never
/// constant. A deterministic call with constant arguments, such as
/// `date('2020-01-01')`, still is.
pub(crate) fn is_constant_expression(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    let node = arena.get(handle)?;
    match node {
        AstNode::Literal(_) | AstNode::Parameter(_) => Ok(true),
        AstNode::FunctionCall { name, arguments } => {
            if is_nondeterministic_function(name, arguments.len()) {
                return Ok(false);
            }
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
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                if !is_constant_expression(arena, *value)? {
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
        | AstNode::MapProjection { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::CollectSubquery { .. }
        | AstNode::CallSubquery { .. }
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

/// Returns whether a function call is non-deterministic and must never be treated
/// as a hoistable constant.
///
/// Names are matched case-insensitively on the full name and on the last namespace
/// segment. Random, sequence and clock functions are rejected for every argument
/// count, while the temporal constructors are rejected only for a zero-argument call:
/// `date('2020-01-01')` is deterministic, `date()` reads the wall clock. Every name in
/// both sets is matched by its last segment, so namespaced spellings such as
/// `datetime.realtime()`, `pg_catalog.now()` and `system.rand()` are rejected too.
pub(crate) fn is_nondeterministic_function(name: &str, argument_count: usize) -> bool {
    let lower = name.to_ascii_lowercase();
    let namespace_suffix = lower.rsplit('.').next().unwrap_or(lower.as_str());
    if matches!(
        namespace_suffix,
        "realtime"
            | "statement"
            | "transaction"
            | "rand"
            | "random"
            | "randomuuid"
            | "uuid"
            | "uuidv4"
            | "uuidv7"
            | "gen_random_uuid"
            | "uuid_generate_v1"
            | "uuid_generate_v4"
            | "timestamp"
            | "clock_timestamp"
            | "statement_timestamp"
            | "transaction_timestamp"
            | "timeofday"
            | "today"
            | "nextval"
            | "current_date"
            | "current_time"
            | "current_localtime"
            | "current_localtimestamp"
            | "current_timestamp"
            | "now"
            | "counter"
    ) {
        return true;
    }
    argument_count == 0
        && matches!(
            namespace_suffix,
            "date"
                | "time"
                | "localtime"
                | "local_time"
                | "datetime"
                | "localdatetime"
                | "local_datetime"
                | "zoned_time"
                | "zoned_datetime"
        )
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
/// every such name must count as used. At the top-level statement, pattern bindings
/// are left out of `used_vars` so dead-variable pruning can decide per path from
/// [`collect_retained_pattern_bindings`] whether an alias is a fresh single binding.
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
            // Variables in scope at each clause. A wildcard projects every one of
            // them, so pruning must treat them all as used even when no later
            // expression reads them.
            let mut scope_names: HashSet<String> = HashSet::new();
            for clause in clauses {
                match clause {
                    QueryClause::LoadCsv(load_h) => {
                        let AstNode::LoadCsvClause { url, alias, .. } = arena.get(*load_h)? else {
                            continue;
                        };
                        collect_expr_vars(arena, *url, used_vars)?;
                        used_vars.insert(alias.clone());
                        scope_names.insert(alias.clone());
                    }
                    QueryClause::Unwind(unwind_h) => {
                        let AstNode::UnwindClause { expression, alias } = arena.get(*unwind_h)?
                        else {
                            continue;
                        };
                        collect_expr_vars(arena, *expression, used_vars)?;
                        used_vars.insert(alias.clone());
                        scope_names.insert(alias.clone());
                    }
                    QueryClause::Linear(lin_h) => match arena.get(*lin_h)? {
                        AstNode::LetClause {
                            variable,
                            expression,
                        } => {
                            used_vars.insert(variable.clone());
                            scope_names.insert(variable.clone());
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
                        let has_wildcard = projections.iter().any(|proj| proj.is_wildcard);
                        if has_wildcard {
                            used_vars.extend(scope_names.iter().cloned());
                        }
                        let mut projected = if has_wildcard {
                            scope_names.clone()
                        } else {
                            HashSet::new()
                        };
                        for proj in projections {
                            if proj.is_wildcard {
                                continue;
                            }
                            collect_expr_vars(arena, proj.expression, used_vars)?;
                            if let Some(name) = crate::scope::projection_output_name(arena, proj) {
                                projected.insert(name);
                            }
                        }
                        for (order_expr, _) in order_by {
                            collect_expr_vars(arena, *order_expr, used_vars)?;
                        }
                        if let Some(wh) = where_clause {
                            collect_expr_vars(arena, *wh, used_vars)?;
                        }
                        scope_names = projected;
                    }
                    QueryClause::Match(match_h) => {
                        collect_match_clause_vars(
                            arena,
                            *match_h,
                            used_vars,
                            include_pattern_bindings,
                        )?;
                        let AstNode::MatchClause { paths, .. } = arena.get(*match_h)? else {
                            continue;
                        };
                        for &path in paths {
                            let bound_names = crate::scope::collect_bound_path_names(arena, path)?;
                            scope_names.extend(bound_names);
                        }
                    }
                    QueryClause::Mutation(mut_h) => {
                        collect_mutation_vars(arena, *mut_h, used_vars)?;
                        match arena.get(*mut_h)? {
                            AstNode::CreateClause { paths } => {
                                for &path in paths {
                                    scope_names.extend(crate::scope::collect_bound_path_names(
                                        arena, path,
                                    )?);
                                }
                            }
                            AstNode::MergeClause { path, .. } => {
                                scope_names
                                    .extend(crate::scope::collect_bound_path_names(arena, *path)?);
                            }
                            _ => {}
                        }
                    }
                    QueryClause::ProcedureCall(call_h) => {
                        let AstNode::ProcedureCall {
                            arguments,
                            yield_items,
                            ..
                        } = arena.get(*call_h)?
                        else {
                            continue;
                        };
                        for &argument in arguments {
                            collect_expr_vars(arena, argument, used_vars)?;
                        }
                        for name in crate::emitters::yield_item_output_names(yield_items) {
                            used_vars.insert(name.clone());
                            scope_names.insert(name);
                        }
                    }
                    QueryClause::CallSubquery(call_h) => {
                        let AstNode::CallSubquery {
                            subquery,
                            import_variables,
                            ..
                        } = arena.get(*call_h)?
                        else {
                            continue;
                        };
                        for name in import_variables {
                            used_vars.insert(name.clone());
                        }
                        collect_statement_vars(
                            arena,
                            *subquery,
                            used_vars,
                            include_pattern_bindings,
                        )?;
                        let return_clause = match arena.get(*subquery)? {
                            AstNode::QueryStatement { .. } => {
                                arena.get(*subquery)?.query_return_clause()
                            }
                            AstNode::UnionStatement { queries, .. } => queries
                                .first()
                                .and_then(|&branch| arena.get(branch).ok())
                                .and_then(|node| node.query_return_clause()),
                            _ => None,
                        };
                        if let Some(return_clause) = return_clause
                            && let AstNode::ReturnClause { projections, .. } =
                                arena.get(return_clause)?
                        {
                            for projection in projections {
                                if let Some(name) =
                                    crate::scope::projection_output_name(arena, projection)
                                {
                                    scope_names.insert(name);
                                }
                            }
                        }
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
                        if projections.iter().any(|proj| proj.is_wildcard) {
                            used_vars.extend(scope_names.iter().cloned());
                        }
                        for proj in projections {
                            if proj.is_wildcard {
                                continue;
                            }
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

/// Returns, for each top-level `MATCH` path handle, the pattern variable names
/// that dead-variable pruning must retain because they are already bound in scope
/// (`WITH`, `CALL`, `UNWIND`, `LET`, `LOAD CSV`, or an earlier clause) or occur
/// more than once in `MATCH` patterns within the same clause scope.
///
/// Occurrence counts reset at each `WITH`, so a repeated name before `WITH` does
/// not retain a fresh single-occurrence alias of the same name after it.
pub(crate) fn collect_retained_pattern_bindings(
    arena: &QueryAstArena,
    root: NodeHandle,
) -> Result<HashMap<NodeHandle, HashSet<String>>> {
    let mut retained = HashMap::new();
    match arena.get(root)? {
        AstNode::UnionStatement { queries, .. } => {
            for &query in queries {
                collect_query_retained_pattern_bindings(arena, query, &mut retained)?;
            }
        }
        AstNode::QueryStatement { .. } => {
            collect_query_retained_pattern_bindings(arena, root, &mut retained)?;
        }
        _ => {}
    }
    Ok(retained)
}

fn flush_pattern_scope(
    occurrences: &mut Vec<(NodeHandle, String)>,
    retained: &mut HashMap<NodeHandle, HashSet<String>>,
) {
    let mut counts: HashMap<String, usize> = HashMap::new();
    for (_, name) in occurrences.iter() {
        *counts.entry(name.clone()).or_insert(0) += 1;
    }
    for (path, name) in occurrences.drain(..) {
        if counts.get(&name).is_some_and(|&count| count > 1) {
            retained.entry(path).or_default().insert(name);
        }
    }
}

fn collect_query_retained_pattern_bindings(
    arena: &QueryAstArena,
    root: NodeHandle,
    retained: &mut HashMap<NodeHandle, HashSet<String>>,
) -> Result<()> {
    let AstNode::QueryStatement { clauses, .. } = arena.get(root)? else {
        return Ok(());
    };
    let mut scope_names: HashSet<String> = HashSet::new();
    let mut occurrences: Vec<(NodeHandle, String)> = Vec::new();
    for clause in clauses {
        match clause {
            QueryClause::LoadCsv(load_h) => {
                if let AstNode::LoadCsvClause { alias, .. } = arena.get(*load_h)? {
                    scope_names.insert(alias.clone());
                }
            }
            QueryClause::Unwind(unwind_h) => {
                if let AstNode::UnwindClause { alias, .. } = arena.get(*unwind_h)? {
                    scope_names.insert(alias.clone());
                }
            }
            QueryClause::Linear(lin_h) => {
                if let AstNode::LetClause { variable, .. } = arena.get(*lin_h)? {
                    scope_names.insert(variable.clone());
                }
            }
            QueryClause::With(with_h) => {
                if let AstNode::WithClause { projections, .. } = arena.get(*with_h)? {
                    let has_wildcard = projections.iter().any(|proj| proj.is_wildcard);
                    let mut projected = if has_wildcard {
                        scope_names.clone()
                    } else {
                        HashSet::new()
                    };
                    for proj in projections {
                        if proj.is_wildcard {
                            continue;
                        }
                        if let Some(name) = crate::scope::projection_output_name(arena, proj) {
                            projected.insert(name);
                        }
                    }
                    scope_names = projected;
                }
                flush_pattern_scope(&mut occurrences, retained);
            }
            QueryClause::Match(match_h) => {
                let AstNode::MatchClause { paths, .. } = arena.get(*match_h)? else {
                    continue;
                };
                for &path in paths {
                    let bound_names = crate::scope::collect_bound_path_names(arena, path)?;
                    for name in &bound_names {
                        if scope_names.contains(name) {
                            retained.entry(path).or_default().insert(name.clone());
                        }
                        occurrences.push((path, name.clone()));
                    }
                    scope_names.extend(bound_names);
                }
            }
            QueryClause::Mutation(mut_h) => match arena.get(*mut_h)? {
                AstNode::CreateClause { paths } => {
                    for &path in paths {
                        scope_names.extend(crate::scope::collect_bound_path_names(arena, path)?);
                    }
                }
                AstNode::MergeClause { path, .. } => {
                    scope_names.extend(crate::scope::collect_bound_path_names(arena, *path)?);
                }
                _ => {}
            },
            QueryClause::ProcedureCall(call_h) => {
                let AstNode::ProcedureCall { yield_items, .. } = arena.get(*call_h)? else {
                    continue;
                };
                scope_names.extend(crate::emitters::yield_item_output_names(yield_items));
            }
            QueryClause::CallSubquery(call_h) => {
                let AstNode::CallSubquery { subquery, .. } = arena.get(*call_h)? else {
                    continue;
                };
                let return_clause = match arena.get(*subquery)? {
                    AstNode::QueryStatement { .. } => arena.get(*subquery)?.query_return_clause(),
                    AstNode::UnionStatement { queries, .. } => queries
                        .first()
                        .and_then(|&branch| arena.get(branch).ok())
                        .and_then(|node| node.query_return_clause()),
                    _ => None,
                };
                if let Some(return_clause) = return_clause
                    && let AstNode::ReturnClause { projections, .. } = arena.get(return_clause)?
                {
                    for projection in projections {
                        if let Some(name) = crate::scope::projection_output_name(arena, projection)
                        {
                            scope_names.insert(name);
                        }
                    }
                }
            }
            QueryClause::Return(_) => {}
        }
    }
    flush_pattern_scope(&mut occurrences, retained);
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
        AstNode::CollectSubquery { subquery } => {
            collect_expr_vars(arena, *subquery, used_vars)?;
        }
        AstNode::CallSubquery {
            subquery,
            import_variables,
            ..
        } => {
            used_vars.extend(import_variables.iter().cloned());
            collect_expr_vars(arena, *subquery, used_vars)?;
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                collect_expr_vars(arena, item, used_vars)?;
            }
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                collect_expr_vars(arena, *value, used_vars)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            collect_expr_vars(arena, *target, used_vars)?;
            for element in elements {
                if let crate::ast::MapProjectionElement::Entry { expression, .. } = element {
                    collect_expr_vars(arena, *expression, used_vars)?;
                }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::LiteralValue;

    fn function_call(
        arena: &mut QueryAstArena,
        name: &str,
        arguments: Vec<NodeHandle>,
    ) -> NodeHandle {
        arena.alloc(AstNode::FunctionCall {
            name: name.to_string(),
            arguments,
        })
    }

    #[test]
    fn clock_and_random_calls_are_never_constant() {
        let names = [
            "rand",
            "RAND",
            "random",
            "randomUUID",
            "uuid",
            "gen_random_uuid",
            "uuid_generate_v1",
            "uuid_generate_v4",
            "timestamp",
            "clock_timestamp",
            "timeofday",
            "current_date",
            "current_time",
            "current_timestamp",
            "now",
            "date",
            "Date",
            "time",
            "localtime",
            "local_time",
            "datetime",
            "localdatetime",
            "local_datetime",
            "zoned_time",
            "zoned_datetime",
        ];
        for name in names {
            assert!(
                is_nondeterministic_function(name, 0),
                "{name}() must be non-deterministic"
            );
            let mut arena = QueryAstArena::new();
            let call = function_call(&mut arena, name, Vec::new());
            assert!(
                !is_constant_expression(&arena, call).unwrap(),
                "{name}() must not be treated as a constant"
            );
        }
    }

    #[test]
    fn namespaced_clock_calls_are_never_constant() {
        for namespace in ["datetime", "date", "time", "localtime", "localdatetime"] {
            for suffix in ["realtime", "statement", "transaction"] {
                let name = format!("{namespace}.{suffix}");
                assert!(
                    is_nondeterministic_function(&name, 0),
                    "{name}() must be non-deterministic"
                );
                let upper = name.to_ascii_uppercase();
                assert!(
                    is_nondeterministic_function(&upper, 0),
                    "{upper}() must be non-deterministic"
                );
            }
        }
    }

    #[test]
    fn namespaced_random_and_clock_calls_use_the_last_segment() {
        for name in [
            "pg_catalog.now",
            "pg_catalog.random",
            "pg_catalog.clock_timestamp",
            "pg_catalog.nextval",
            "system.rand",
            "system.counter",
            "PG_CATALOG.NOW",
        ] {
            assert!(
                is_nondeterministic_function(name, 0),
                "{name}() must be non-deterministic"
            );
        }
        assert!(is_nondeterministic_function("pg_catalog.date", 0));
        assert!(!is_nondeterministic_function("pg_catalog.date", 1));
    }

    #[test]
    fn sql_and_duckdb_clock_and_sequence_calls_are_never_constant() {
        for name in [
            "today",
            "nextval",
            "statement_timestamp",
            "transaction_timestamp",
            "current_localtime",
            "current_localtimestamp",
            "uuidv4",
            "uuidv7",
            "gen_random_uuid",
        ] {
            assert!(
                is_nondeterministic_function(name, 0),
                "{name}() must be non-deterministic"
            );
        }
        assert!(
            is_nondeterministic_function("nextval", 1),
            "nextval(sequence) advances the sequence"
        );
        assert!(
            is_nondeterministic_function("counter", 2),
            "Memgraph counter() changes per evaluation"
        );
    }

    #[test]
    fn deterministic_temporal_call_with_argument_stays_constant() {
        assert!(!is_nondeterministic_function("date", 1));
        let mut arena = QueryAstArena::new();
        let argument = arena.alloc(AstNode::Literal(LiteralValue::String(
            "2020-01-01".to_string(),
        )));
        let call = function_call(&mut arena, "date", vec![argument]);
        assert!(is_constant_expression(&arena, call).unwrap());
    }

    #[test]
    fn random_call_stays_non_deterministic_with_arguments() {
        let mut arena = QueryAstArena::new();
        let argument = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
        let call = function_call(&mut arena, "rand", vec![argument]);
        assert!(!is_constant_expression(&arena, call).unwrap());
    }
}
