//! Predicate pushdown through pure pass-through `WITH` clauses.
//!
//! INVARIANT: The rule fires only if, for every input graph, rule ON and rule
//! OFF evaluate exactly the same expressions on exactly the same rows, except
//! that the pushed conjunction is evaluated inside the target `MATCH` instead of
//! after the `WITH`.
//!
//! The rule only rewrites a `WITH` when all of these hold:
//! - the `WITH` specifies no `DISTINCT`, aggregation, `ORDER BY`, `SKIP` or
//!   `LIMIT`;
//! - every projection is a bare variable re-projected under its own name (so
//!   `WITH p, q WHERE ...` and `WITH p AS p WHERE ...` qualify), or the `WITH`
//!   is exactly `WITH *` with no other items; any computed item, expression
//!   alias, rename or map projection makes the `WITH` ineligible so no
//!   projection expression is ever evaluated on a different row set;
//! - the `WITH` is immediately preceded by a non-optional `MATCH`, with no
//!   `OPTIONAL MATCH` anywhere earlier in the same query part and no `LET`,
//!   `FILTER`, mutation, `UNWIND`, `LOAD CSV`, procedure call, subquery, another
//!   `WITH` or `RETURN` barrier in between;
//! - the target `MATCH` has no remaining `WHERE` clause of its own at the time
//!   this rule runs (after [`super::predicate_pushdown`]); the rule never merges
//!   a conjunct into an existing target `WHERE`. Inline property maps on the
//!   target pattern are allowed, including ones that the preceding
//!   [`super::predicate_pushdown`] pass hoisted from a source-level `WHERE`; a
//!   `WHERE` that remains on the target `MATCH` after that pass blocks the
//!   rewrite;
//! - every conjunct of the `WITH` `WHERE` is a positive typed atom combined
//!   only with `AND` (no `OR`, `XOR` or `NOT`), and pushdown is all-or-nothing
//!   so if any conjunct is ineligible nothing moves. The allowed atoms are
//!   `v.prop OP c` or `c OP v.prop` for `=`, `<>`, `<`, `<=`, `>`, `>=`;
//!   `v.prop IN [c1, c2, ...]` with a literal list whose items are scalar
//!   literals; and `v:Label` (a node label predicate only: a relationship
//!   variable never gets a label atom, though relationship property
//!   comparisons remain allowed);
//! - for property atoms `v` is a node or relationship variable bound by a
//!   pattern element of the target `MATCH` itself, and for `v:Label` `v` is a
//!   node variable bound by a pattern element of the target `MATCH` itself (not
//!   imported from an earlier `MATCH`, `UNWIND` or `WITH`, not returned by a
//!   `CALL { ... }` / `CALL (..) { ... }` subquery, not yielded by a procedure
//!   call, not a path variable, and not a variable-length relationship
//!   variable); `c` must be an inline
//!   scalar literal (`int`, `float`, `string` or `bool`); named `$param`
//!   parameters are never pushed;
//! - string operators (`STARTS WITH`, `ENDS WITH`, `CONTAINS`) are not pushed:
//!   the live type matrix showed Apache AGE raises when the stored property is
//!   a list, and the stored type is not known at compile time. Arithmetic,
//!   string concatenation, regex matching, function calls, casts, list
//!   indexing/slicing, `CASE`, subqueries, comprehensions, map projections,
//!   `NOT IN` and null-sensitive forms (`IS NULL`, `IS NOT NULL`, `NOT`) also
//!   stay on the `WITH`.
//! - any `CALL { ... }` / `CALL (..) { ... }` subquery (including a body rooted
//!   at a `UNION` or `UNION ALL`, in either legacy or Cypher 25 syntax) or any
//!   procedure `CALL` (with or without `YIELD`) before the target `MATCH` in the same query part
//!   makes the rule refuse the rewrite, because the rule does not derive the
//!   names those clauses can bind.
//!
//! The pass runs after [`super::predicate_pushdown`] and before
//! [`super::dead_var_pruning`]. It runs only at the top level and inside
//! `UNION` branches; it does not enter `CALL { ... }` subquery bodies or
//! `EXISTS`/`COUNT`/`COLLECT` expression subqueries. It never modifies an
//! ineligible `WITH` or a query whose predicate is not eligible, and it stops
//! at another `WITH` instead of chaining through multiple projections in one
//! run.

use std::collections::HashSet;

use crate::ast::{
    AstNode, BinaryOp, LiteralValue, NodeHandle, ProjectionItem, QueryAstArena, QueryClause,
};
use crate::error::Result;

use crate::optimizer::OptimizationLevel;
use crate::optimizer::OptimizerRule;
use crate::optimizer::context::OptimizerContext;
use crate::optimizer::rules::RewriteRule;
use crate::optimizer::rules::predicate_pushdown;

/// Registered pass-through `WITH` predicate-pushdown pass.
pub(crate) struct WithPredicatePushdownRule;

impl RewriteRule for WithPredicatePushdownRule {
    fn id(&self) -> OptimizerRule {
        OptimizerRule::WithPredicatePushdown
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
    let root_node = arena.get(root)?.clone();
    if let AstNode::UnionStatement { queries, .. } = root_node {
        for query in queries {
            optimize_statement(arena, query, ctx)?;
        }
        return Ok(());
    }
    let clauses = match arena.get(root)? {
        AstNode::QueryStatement { clauses, .. } => clauses.clone(),
        _ => return Ok(()),
    };

    for with_index in 0..clauses.len() {
        let QueryClause::With(with_handle) = clauses[with_index] else {
            continue;
        };
        push_from_with(arena, &clauses, with_index, with_handle, ctx)?;
    }
    Ok(())
}

fn push_from_with(
    arena: &mut QueryAstArena,
    clauses: &[QueryClause],
    with_index: usize,
    with_handle: NodeHandle,
    ctx: &mut OptimizerContext<'_>,
) -> Result<()> {
    let (distinct, projections, order_by, skip, limit, where_clause) =
        match arena.get(with_handle)? {
            AstNode::WithClause {
                distinct,
                projections,
                order_by,
                skip,
                limit,
                where_clause,
            } => (
                *distinct,
                projections.clone(),
                order_by.clone(),
                skip.clone(),
                limit.clone(),
                *where_clause,
            ),
            _ => return Ok(()),
        };
    let Some(with_where) = where_clause else {
        return Ok(());
    };
    if distinct
        || !order_by.is_empty()
        || skip.is_some()
        || limit.is_some()
        || !projections_are_pure_pass_through(arena, &projections)?
    {
        return Ok(());
    }

    let Some(target_index) = find_target_match(arena, clauses, with_index)? else {
        return Ok(());
    };
    let target_handle = match clauses[target_index] {
        QueryClause::Match(handle) => handle,
        _ => return Ok(()),
    };
    let target_has_where = match arena.get(target_handle)? {
        AstNode::MatchClause { where_clause, .. } => where_clause.is_some(),
        _ => return Ok(()),
    };
    if target_has_where {
        return Ok(());
    }

    let Some(scope_before_with) = scope_through(arena, clauses, with_index.checked_sub(1))? else {
        return Ok(());
    };
    let mut unchanged_vars: HashSet<String> = HashSet::new();
    if projections.iter().any(|item| item.is_wildcard) {
        unchanged_vars.extend(scope_before_with);
    } else {
        for projection in &projections {
            if let Some(variable) = projection_bare_variable(arena, projection)? {
                unchanged_vars.insert(variable);
            }
        }
    }
    let Some(before_target_scope) = scope_through(arena, clauses, target_index.checked_sub(1))?
    else {
        return Ok(());
    };
    let mut target_entities = collect_target_entity_bindings(arena, target_handle)?;
    target_entities
        .nodes
        .retain(|name| !before_target_scope.contains(name));
    target_entities
        .relationships
        .retain(|name| !before_target_scope.contains(name));
    let Some(target_scope) = scope_through(arena, clauses, Some(target_index))? else {
        return Ok(());
    };

    let mut conjuncts = Vec::new();
    predicate_pushdown::collect_conjuncts(arena, with_where, &mut conjuncts)?;
    if conjuncts.is_empty() {
        return Ok(());
    }

    // All-or-nothing: if any conjunct is ineligible, nothing moves.
    let mut pushed = Vec::new();
    for &conjunct in &conjuncts {
        let Some(atom) = predicate_is_pushable(arena, conjunct)? else {
            return Ok(());
        };
        let bound_by_target = if atom.node_label_only {
            target_entities.nodes.contains(&atom.variable)
        } else {
            target_entities.contains_entity(&atom.variable)
        };
        if !bound_by_target
            || !unchanged_vars.contains(&atom.variable)
            || !target_scope.contains(&atom.variable)
        {
            return Ok(());
        }
        pushed.push((conjunct, atom.variable));
    }

    let conjunct_handles: Vec<NodeHandle> = pushed.iter().map(|(handle, _)| *handle).collect();
    let new_target_where = predicate_pushdown::build_conjunction_tree(arena, &conjunct_handles);
    match arena.get_mut(target_handle)? {
        AstNode::MatchClause { where_clause, .. } => *where_clause = new_target_where,
        _ => return Ok(()),
    }

    match arena.get_mut(with_handle)? {
        AstNode::WithClause { where_clause, .. } => *where_clause = None,
        _ => return Ok(()),
    }

    for (_, variable) in pushed {
        ctx.record(|| {
            format!(
                "with_predicate_pushdown: moved predicate referencing `{variable}` from WITH into preceding MATCH"
            )
        });
    }
    Ok(())
}

/// Finds the nearest preceding non-optional `MATCH` that a `WITH` predicate may
/// move into, or `None` when the push would be unsound.
///
/// Soundness of clauses between the target `MATCH` and the `WITH`: the clause
/// immediately before the `WITH` must be a non-optional `MATCH`, so every other
/// clause kind that could sit between a `MATCH` and the `WITH` is classified as
/// a barrier explicitly:
/// - `Match`: a non-optional `MATCH` becomes the target (the nearest one wins).
///   An `OPTIONAL MATCH` anywhere in the same query part before the `WITH`
///   rejects the push, not only when the target itself is optional: null-padded
///   rows from an earlier `OPTIONAL MATCH` are filtered differently after the
///   `WITH` than when the predicate is attached to a later `MATCH` (and some
///   engines reject a `MATCH` after an `OPTIONAL MATCH` outright).
/// - `Linear` (`LET` / `FILTER`): forbidden between the target and the `WITH`.
///   A `LET` expression can raise runtime errors on rows that the `WITH`
///   predicate would have removed, and a `FILTER` changes the row set, so
///   crossing it can change errors and cardinality.
/// - `With`: another `WITH` is a barrier because its projections can rename,
///   aggregate or drop variables; the rule does not chain through projections.
/// - `Unwind`: changes row cardinality, so filtering before or after it differs.
/// - `LoadCsv`: introduces external rows and its own error surface; not crossed.
/// - `Mutation` (`CREATE`/`MERGE`/`SET`/`DELETE`/`REMOVE`): changes graph state
///   and row cardinality or identity; never crossed.
/// - `ProcedureCall`: yields new variables and may have side effects; never
///   crossed.
/// - `CallSubquery`: imports variables into a nested query scope; never crossed.
/// - `Return`: ends the query part; nothing is moved into it.
///
/// Both clause matches are exhaustive with no wildcard arm, so a new clause kind
/// fails to compile until it is classified here instead of silently becoming a
/// barrier.
fn find_target_match(
    arena: &QueryAstArena,
    clauses: &[QueryClause],
    with_index: usize,
) -> Result<Option<usize>> {
    let Some(previous_index) = with_index.checked_sub(1) else {
        return Ok(None);
    };
    let Some(&previous_clause) = clauses.get(previous_index) else {
        return Ok(None);
    };
    let target_index = match previous_clause {
        QueryClause::Match(match_handle) => {
            let optional = match arena.get(match_handle)? {
                AstNode::MatchClause { optional, .. } => *optional,
                _ => return Ok(None),
            };
            if optional {
                return Ok(None);
            }
            previous_index
        }
        QueryClause::Linear(_)
        | QueryClause::LoadCsv(_)
        | QueryClause::Unwind(_)
        | QueryClause::With(_)
        | QueryClause::Mutation(_)
        | QueryClause::ProcedureCall(_)
        | QueryClause::CallSubquery(_)
        | QueryClause::Return(_) => return Ok(None),
    };
    // Reject any OPTIONAL MATCH in the same query part before the WITH, back to
    // the previous WITH, subquery or RETURN boundary (or query start).
    for index in (0..with_index).rev() {
        match clauses[index] {
            QueryClause::Match(match_handle) => {
                let optional = match arena.get(match_handle)? {
                    AstNode::MatchClause { optional, .. } => *optional,
                    _ => return Ok(None),
                };
                if optional {
                    return Ok(None);
                }
            }
            QueryClause::With(_) | QueryClause::CallSubquery(_) | QueryClause::Return(_) => break,
            QueryClause::Linear(_)
            | QueryClause::LoadCsv(_)
            | QueryClause::Unwind(_)
            | QueryClause::Mutation(_)
            | QueryClause::ProcedureCall(_) => {}
        }
    }
    Ok(Some(target_index))
}

/// Node and relationship variables bound by pattern elements of the target
/// `MATCH` itself, tracked separately so a label predicate is only accepted for
/// a node binding.
struct TargetEntityBindings {
    nodes: HashSet<String>,
    relationships: HashSet<String>,
}

impl TargetEntityBindings {
    fn contains_entity(&self, variable: &str) -> bool {
        self.nodes.contains(variable) || self.relationships.contains(variable)
    }
}

/// Collects the node and relationship variables bound by pattern elements of the
/// target `MATCH` itself, separated by entity kind.
///
/// Path variables and variable-length relationship variables (which bind lists)
/// are excluded, so property access only ever targets a single node or
/// relationship bound by this `MATCH`, and label predicates only target a single
/// node bound by this `MATCH`.
fn collect_target_entity_bindings(
    arena: &QueryAstArena,
    match_handle: NodeHandle,
) -> Result<TargetEntityBindings> {
    fn walk(
        arena: &QueryAstArena,
        handle: NodeHandle,
        path_variables: &mut HashSet<String>,
        nodes: &mut HashSet<String>,
        relationships: &mut HashSet<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > 64 {
            return Ok(());
        }
        match arena.get(handle)? {
            AstNode::NodePattern {
                variable: Some(variable),
                ..
            } => {
                if variable != "*" {
                    nodes.insert(variable.clone());
                }
            }
            AstNode::NodePattern { variable: None, .. } => {}
            AstNode::EdgePattern {
                variable,
                min_hops,
                max_hops,
                target_node,
                ..
            } => {
                if min_hops.is_none()
                    && max_hops.is_none()
                    && let Some(variable) = variable
                    && variable != "*"
                {
                    relationships.insert(variable.clone());
                }
                walk(
                    arena,
                    *target_node,
                    path_variables,
                    nodes,
                    relationships,
                    depth + 1,
                )?;
            }
            AstNode::PathChain {
                path_variable,
                start_node,
                edges,
                ..
            } => {
                if let Some(variable) = path_variable {
                    path_variables.insert(variable.clone());
                }
                walk(
                    arena,
                    *start_node,
                    path_variables,
                    nodes,
                    relationships,
                    depth + 1,
                )?;
                for &edge in edges {
                    walk(arena, edge, path_variables, nodes, relationships, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    let paths = match arena.get(match_handle)? {
        AstNode::MatchClause { paths, .. } => paths.clone(),
        _ => {
            return Ok(TargetEntityBindings {
                nodes: HashSet::new(),
                relationships: HashSet::new(),
            });
        }
    };
    let mut path_variables = HashSet::new();
    let mut nodes = HashSet::new();
    let mut relationships = HashSet::new();
    for path in paths {
        walk(
            arena,
            path,
            &mut path_variables,
            &mut nodes,
            &mut relationships,
            0,
        )?;
    }
    for path_variable in path_variables {
        nodes.remove(&path_variable);
        relationships.remove(&path_variable);
    }
    Ok(TargetEntityBindings {
        nodes,
        relationships,
    })
}

/// Returns the variable names in scope after the clause at `end_index`, or
/// `None` when the scope cannot be determined with certainty.
///
/// The match over every [`QueryClause`] kind is exhaustive with no wildcard
/// arm, so a new clause kind fails to compile until it is classified here.
/// Any clause that can bind names the rule does not derive deterministically
/// returns `None` and makes the caller refuse the rewrite (fail closed):
/// `CALL { ... }` / `CALL (..) { ... }` subqueries (including bodies rooted at
/// a `UNION`, whose return names are not derived from a single `RETURN`) and
/// procedure `CALL`s (with or without `YIELD`). An unrecognized projection output name or
/// malformed clause node also returns `None` instead of silently dropping a
/// name from the scope.
fn scope_through(
    arena: &QueryAstArena,
    clauses: &[QueryClause],
    end_index: Option<usize>,
) -> Result<Option<HashSet<String>>> {
    let Some(end_index) = end_index else {
        return Ok(Some(HashSet::new()));
    };
    let mut scope = HashSet::new();
    for clause in clauses.iter().take(end_index + 1) {
        match clause {
            QueryClause::Match(match_handle) => {
                let AstNode::MatchClause { paths, .. } = arena.get(*match_handle)? else {
                    return Ok(None);
                };
                for &path in paths {
                    scope.extend(crate::scope::collect_bound_path_names(arena, path)?);
                }
            }
            QueryClause::Linear(linear_handle) => {
                let node = arena.get(*linear_handle)?;
                if let AstNode::LetClause { variable, .. } = node {
                    scope.insert(variable.clone());
                } else if !matches!(node, AstNode::FilterClause { .. }) {
                    return Ok(None);
                }
            }
            QueryClause::Unwind(unwind_handle) => {
                let AstNode::UnwindClause { alias, .. } = arena.get(*unwind_handle)? else {
                    return Ok(None);
                };
                scope.insert(alias.clone());
            }
            QueryClause::LoadCsv(load_handle) => {
                let AstNode::LoadCsvClause { alias, .. } = arena.get(*load_handle)? else {
                    return Ok(None);
                };
                scope.insert(alias.clone());
            }
            QueryClause::With(with_handle) => {
                let AstNode::WithClause { projections, .. } = arena.get(*with_handle)? else {
                    return Ok(None);
                };
                let mut projected = HashSet::new();
                if projections.iter().any(|item| item.is_wildcard) {
                    projected.extend(scope);
                }
                for projection in projections {
                    if projection.is_wildcard {
                        continue;
                    }
                    let Some(name) = crate::scope::projection_output_name(arena, projection) else {
                        return Ok(None);
                    };
                    projected.insert(name);
                }
                scope = projected;
            }
            QueryClause::Mutation(mutation_handle) => match arena.get(*mutation_handle)? {
                AstNode::CreateClause { paths } => {
                    for &path in paths {
                        scope.extend(crate::scope::collect_bound_path_names(arena, path)?);
                    }
                }
                AstNode::MergeClause { path, .. } => {
                    scope.extend(crate::scope::collect_bound_path_names(arena, *path)?);
                }
                AstNode::SetClause { .. }
                | AstNode::DeleteClause { .. }
                | AstNode::RemoveClause { .. } => {}
                _other => return Ok(None),
            },
            // The rule cannot derive all output names of a procedure call or a
            // CALL subquery with certainty (YIELD aliases, UNION-rooted return
            // branches), so any such clause before the target refuses the
            // rewrite rather than treating a later same-named binding as new.
            QueryClause::ProcedureCall(_) | QueryClause::CallSubquery(_) => return Ok(None),
            // A RETURN ends the query part; there is no sound scope beyond it.
            QueryClause::Return(_) => return Ok(None),
        }
    }
    Ok(Some(scope))
}

/// Returns whether every projection is a bare variable re-projected under its
/// own name, or the clause is exactly `WITH *` with no other items.
fn projections_are_pure_pass_through(
    arena: &QueryAstArena,
    projections: &[ProjectionItem],
) -> Result<bool> {
    if projections.is_empty() {
        return Ok(false);
    }
    if projections.iter().any(|item| item.is_wildcard) {
        return Ok(projections.len() == 1 && projections[0].is_wildcard);
    }
    for projection in projections {
        if projection_bare_variable(arena, projection)?.is_none() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns the variable name when a projection re-projects one bare variable
/// under its own name (including the empty-property spelling of a bare
/// variable and an explicit `AS` alias equal to that name).
fn projection_bare_variable(
    arena: &QueryAstArena,
    projection: &ProjectionItem,
) -> Result<Option<String>> {
    if projection.is_wildcard || projection.aggregation.is_some() {
        return Ok(None);
    }
    let variable = match arena.get(projection.expression)? {
        AstNode::Identifier(name) if name != "*" => name.clone(),
        AstNode::PropertyAccess { target, property } if property.is_empty() => {
            match arena.get(*target)? {
                AstNode::Identifier(name) if name != "*" => name.clone(),
                _ => return Ok(None),
            }
        }
        _ => return Ok(None),
    };
    match &projection.alias {
        None => Ok(Some(variable)),
        Some(alias) if alias == &variable => Ok(Some(variable)),
        Some(_) => Ok(None),
    }
}

/// A pushable atom and the binding requirement of its variable.
struct PushableAtom {
    variable: String,
    /// `v:Label` atoms must target a node binding; property comparisons and
    /// `IN` lists may target a node or relationship binding.
    node_label_only: bool,
}

/// Checks that a conjunct is one of the positive typed atoms and returns the
/// variable it references.
///
/// Allowed atoms are `v.prop OP c` / `c OP v.prop` for `=`, `<>`, `<`, `<=`,
/// `>`, `>=`, `v.prop IN [c1, c2, ...]` with a literal scalar list, and
/// `v:Label` (node variables only). `c` must be an inline scalar literal
/// (`int`, `float`, `string` or `bool`); named parameters are never pushed.
/// String operators, bare variables/parameters/literals, boolean operators
/// other than conjunction flattening, arithmetic, functions, `CASE`, subqueries,
/// comprehensions, map projections and null-sensitive forms are rejected.
fn predicate_is_pushable(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Option<PushableAtom>> {
    match arena.get(handle)? {
        AstNode::LabelPredicate { variable, labels } => {
            if variable.is_empty() || variable == "*" || labels.is_empty() {
                return Ok(None);
            }
            Ok(Some(PushableAtom {
                variable: variable.clone(),
                node_label_only: true,
            }))
        }
        AstNode::BinaryExpression { left, op, right } => match op {
            BinaryOp::In => {
                let Some(variable) = property_access_variable(arena, *left)? else {
                    return Ok(None);
                };
                if !in_rhs_is_scalar_literal_list(arena, *right)? {
                    return Ok(None);
                }
                Ok(Some(PushableAtom {
                    variable,
                    node_label_only: false,
                }))
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte => comparison_atom_variable(arena, *left, *right),
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Xor
            | BinaryOp::Contains
            | BinaryOp::StartsWith
            | BinaryOp::EndsWith
            | BinaryOp::NotIn
            | BinaryOp::RegexMatch
            | BinaryOp::Add
            | BinaryOp::Concat
            | BinaryOp::Sub
            | BinaryOp::Mul
            | BinaryOp::Div
            | BinaryOp::Mod => Ok(None),
        },
        AstNode::Literal(_)
        | AstNode::Parameter(_)
        | AstNode::Identifier(_)
        | AstNode::PropertyAccess { .. }
        | AstNode::UnaryExpression { .. }
        | AstNode::FunctionCall { .. }
        | AstNode::CaseExpression { .. }
        | AstNode::ListLiteral(_)
        | AstNode::MapLiteral(_)
        | AstNode::MapProjection { .. }
        | AstNode::ListComprehension { .. }
        | AstNode::PatternComprehension { .. }
        | AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::CollectSubquery { .. }
        | AstNode::CallSubquery { .. }
        | AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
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

fn comparison_atom_variable(
    arena: &QueryAstArena,
    left: NodeHandle,
    right: NodeHandle,
) -> Result<Option<PushableAtom>> {
    if let Some(variable) = property_access_variable(arena, left)? {
        if scalar_literal(arena, right)? {
            return Ok(Some(PushableAtom {
                variable,
                node_label_only: false,
            }));
        }
        return Ok(None);
    }
    if let Some(variable) = property_access_variable(arena, right)? {
        if scalar_literal(arena, left)? {
            return Ok(Some(PushableAtom {
                variable,
                node_label_only: false,
            }));
        }
    }
    Ok(None)
}

/// Returns the variable name of a non-empty property access whose target is a
/// plain identifier, or `None` for any other expression.
fn property_access_variable(arena: &QueryAstArena, handle: NodeHandle) -> Result<Option<String>> {
    let AstNode::PropertyAccess { target, property } = arena.get(handle)? else {
        return Ok(None);
    };
    if property.is_empty() {
        return Ok(None);
    }
    match arena.get(*target)? {
        AstNode::Identifier(name) if !name.is_empty() && name != "*" => Ok(Some(name.clone())),
        _ => Ok(None),
    }
}

/// Returns whether the handle is an inline scalar literal (`int`, `float`,
/// `string` or `bool`). Named parameters are rejected.
fn scalar_literal(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    match arena.get(handle)? {
        AstNode::Literal(LiteralValue::Int64(_))
        | AstNode::Literal(LiteralValue::Float64(_))
        | AstNode::Literal(LiteralValue::String(_))
        | AstNode::Literal(LiteralValue::Bool(_)) => Ok(true),
        _ => Ok(false),
    }
}

fn scalar_literal_value(value: &LiteralValue) -> bool {
    matches!(
        value,
        LiteralValue::Int64(_)
            | LiteralValue::Float64(_)
            | LiteralValue::String(_)
            | LiteralValue::Bool(_)
    )
}

/// Returns whether the right side of `IN` is a literal list whose items are all
/// scalar literals.
fn in_rhs_is_scalar_literal_list(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    match arena.get(handle)? {
        AstNode::Literal(LiteralValue::List(items)) => Ok(items.iter().all(scalar_literal_value)),
        AstNode::ListLiteral(items) => {
            for &item in items {
                if !scalar_literal(arena, item)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::{ExecutionMode, MapProjectionElement, UnaryOp};

    fn pushable(arena: &QueryAstArena, handle: NodeHandle) -> bool {
        predicate_is_pushable(arena, handle).unwrap().is_some()
    }

    fn var(arena: &mut QueryAstArena, name: &str) -> NodeHandle {
        arena.alloc(AstNode::Identifier(name.to_string()))
    }

    fn lit(arena: &mut QueryAstArena, value: LiteralValue) -> NodeHandle {
        arena.alloc(AstNode::Literal(value))
    }

    fn prop(arena: &mut QueryAstArena, name: &str, property: &str) -> NodeHandle {
        let target = var(arena, name);
        arena.alloc(AstNode::PropertyAccess {
            target,
            property: property.to_string(),
        })
    }

    fn binary(
        arena: &mut QueryAstArena,
        left: NodeHandle,
        op: BinaryOp,
        right: NodeHandle,
    ) -> NodeHandle {
        arena.alloc(AstNode::BinaryExpression { left, op, right })
    }

    fn binary_pushable(
        arena: &mut QueryAstArena,
        left: NodeHandle,
        op: BinaryOp,
        right: NodeHandle,
    ) -> bool {
        let handle = binary(arena, left, op, right);
        pushable(arena, handle)
    }

    #[test]
    fn predicate_grammar_accepts_typed_atoms() {
        let mut arena = QueryAstArena::new();
        let age = prop(&mut arena, "p", "age");
        let int = lit(&mut arena, LiteralValue::Int64(30));
        let float = lit(&mut arena, LiteralValue::Float64(30.5));
        let string = lit(&mut arena, LiteralValue::String("Bob".to_string()));
        let boolean = lit(&mut arena, LiteralValue::Bool(true));
        for op in [
            BinaryOp::Eq,
            BinaryOp::Neq,
            BinaryOp::Lt,
            BinaryOp::Lte,
            BinaryOp::Gt,
            BinaryOp::Gte,
        ] {
            for scalar in [int, float, string, boolean] {
                assert!(binary_pushable(&mut arena, age, op, scalar));
                assert!(binary_pushable(&mut arena, scalar, op, age));
            }
        }
        let label = arena.alloc(AstNode::LabelPredicate {
            variable: "p".to_string(),
            labels: vec!["Person".to_string()],
        });
        assert!(pushable(&arena, label));
        let list = lit(
            &mut arena,
            LiteralValue::List(vec![
                LiteralValue::String("Bob".to_string()),
                LiteralValue::Int64(30),
            ]),
        );
        assert!(binary_pushable(&mut arena, age, BinaryOp::In, list));
        let list_literal = arena.alloc(AstNode::ListLiteral(vec![string, boolean]));
        assert!(binary_pushable(&mut arena, age, BinaryOp::In, list_literal));
        let empty_list = lit(&mut arena, LiteralValue::List(Vec::new()));
        assert!(binary_pushable(&mut arena, age, BinaryOp::In, empty_list));
    }

    #[test]
    fn predicate_grammar_rejects_bare_values_and_boolean_operators() {
        let mut arena = QueryAstArena::new();
        let p = var(&mut arena, "p");
        let age = prop(&mut arena, "p", "age");
        let thirty = lit(&mut arena, LiteralValue::Int64(30));
        let param = arena.alloc(AstNode::Parameter("minimum".to_string()));
        let label = arena.alloc(AstNode::LabelPredicate {
            variable: "p".to_string(),
            labels: vec!["Person".to_string()],
        });
        let comparison = binary(&mut arena, age, BinaryOp::Gt, thirty);
        let other = binary(&mut arena, age, BinaryOp::Lt, thirty);
        for handle in [p, age, thirty, param] {
            assert!(!pushable(&arena, handle));
        }
        for op in [BinaryOp::Or, BinaryOp::Xor, BinaryOp::And] {
            assert!(!binary_pushable(&mut arena, comparison, op, label));
            assert!(!binary_pushable(&mut arena, comparison, op, other));
        }
        let not = arena.alloc(AstNode::UnaryExpression {
            op: UnaryOp::Not,
            operand: comparison,
        });
        assert!(!pushable(&arena, not));
    }

    #[test]
    fn predicate_grammar_rejects_string_operators_and_non_scalar_constants() {
        for op in [BinaryOp::StartsWith, BinaryOp::EndsWith, BinaryOp::Contains] {
            let mut arena = QueryAstArena::new();
            let name = prop(&mut arena, "p", "name");
            let value = lit(&mut arena, LiteralValue::String("Bob".to_string()));
            assert!(!binary_pushable(&mut arena, name, op, value));
            assert!(!binary_pushable(&mut arena, value, op, name));
        }
        let mut arena = QueryAstArena::new();
        let age = prop(&mut arena, "p", "age");
        let param = arena.alloc(AstNode::Parameter("minimum".to_string()));
        assert!(!binary_pushable(&mut arena, age, BinaryOp::Gt, param));
        assert!(!binary_pushable(&mut arena, param, BinaryOp::Gt, age));
        for value in [
            LiteralValue::Null,
            LiteralValue::ParameterRef("x".to_string()),
            LiteralValue::Date("2020-01-01".to_string()),
            LiteralValue::List(vec![LiteralValue::Int64(1)]),
            LiteralValue::Map(vec![("a".to_string(), LiteralValue::Int64(1))]),
        ] {
            let constant = lit(&mut arena, value);
            assert!(!binary_pushable(&mut arena, age, BinaryOp::Eq, constant));
        }
        let other = prop(&mut arena, "p", "other");
        assert!(!binary_pushable(&mut arena, age, BinaryOp::Eq, other));
    }

    #[test]
    fn predicate_allowlist_rejects_arithmetic_and_concatenation() {
        for op in [
            BinaryOp::Add,
            BinaryOp::Concat,
            BinaryOp::Sub,
            BinaryOp::Mul,
            BinaryOp::Div,
            BinaryOp::Mod,
            BinaryOp::RegexMatch,
            BinaryOp::NotIn,
        ] {
            let mut arena = QueryAstArena::new();
            let age = prop(&mut arena, "p", "age");
            let one = lit(&mut arena, LiteralValue::Int64(1));
            let expr = binary(&mut arena, age, op, one);
            assert!(!pushable(&arena, expr), "{op:?} must not move");
        }
    }

    #[test]
    fn predicate_allowlist_rejects_functions_casts_case_and_unary() {
        let mut arena = QueryAstArena::new();
        let age = prop(&mut arena, "p", "age");
        let one = lit(&mut arena, LiteralValue::Int64(1));
        let function = arena.alloc(AstNode::FunctionCall {
            name: "toLower".to_string(),
            arguments: vec![age],
        });
        let p = var(&mut arena, "p");
        let id_call = arena.alloc(AstNode::FunctionCall {
            name: "id".to_string(),
            arguments: vec![p],
        });
        let bad_function = binary(&mut arena, function, BinaryOp::Eq, one);
        assert!(!pushable(&arena, bad_function));
        assert!(!pushable(&arena, id_call));
        for name in ["toInteger", "toString", "abs", "size", "head", "type"] {
            let call = arena.alloc(AstNode::FunctionCall {
                name: name.to_string(),
                arguments: vec![age],
            });
            assert!(!pushable(&arena, call), "{name}() must not move");
        }
        let when = binary(&mut arena, age, BinaryOp::Gt, one);
        let then = lit(&mut arena, LiteralValue::Bool(true));
        let otherwise = lit(&mut arena, LiteralValue::Bool(false));
        let case = arena.alloc(AstNode::CaseExpression {
            operand: None,
            when_then_branches: vec![(when, then)],
            else_branch: Some(otherwise),
        });
        assert!(!pushable(&arena, case));
        for op in [
            UnaryOp::Not,
            UnaryOp::Neg,
            UnaryOp::IsNull,
            UnaryOp::IsNotNull,
        ] {
            let unary = arena.alloc(AstNode::UnaryExpression { op, operand: age });
            assert!(!pushable(&arena, unary), "{op:?} must not move");
        }
    }

    #[test]
    fn predicate_allowlist_rejects_containers_comprehensions_subqueries_and_map_projection() {
        let mut arena = QueryAstArena::new();
        let p = var(&mut arena, "p");
        let age = prop(&mut arena, "p", "age");
        let one = lit(&mut arena, LiteralValue::Int64(1));
        let list_literal = arena.alloc(AstNode::ListLiteral(vec![age, one]));
        let map_literal = arena.alloc(AstNode::MapLiteral(vec![("age".to_string(), age)]));
        let map_projection = arena.alloc(AstNode::MapProjection {
            target: p,
            elements: vec![MapProjectionElement::Property("age".to_string())],
        });
        let where_filter = binary(&mut arena, age, BinaryOp::Gt, one);
        let list_comprehension = arena.alloc(AstNode::ListComprehension {
            variable: "x".to_string(),
            list_expression: list_literal,
            where_filter: Some(where_filter),
            map_expression: Some(age),
        });
        let pattern_comprehension = arena.alloc(AstNode::PatternComprehension {
            path: p,
            where_filter: None,
            projection: age,
        });
        let exists = arena.alloc(AstNode::ExistsSubquery { subquery: p });
        let count = arena.alloc(AstNode::CountSubquery { subquery: p });
        let collect = arena.alloc(AstNode::CollectSubquery { subquery: p });
        for handle in [
            list_literal,
            map_literal,
            map_projection,
            list_comprehension,
            pattern_comprehension,
            exists,
            count,
            collect,
        ] {
            assert!(!pushable(&arena, handle));
        }
    }

    #[test]
    fn in_rhs_rejects_variables_expressions_and_non_list_literals() {
        let mut arena = QueryAstArena::new();
        let name = prop(&mut arena, "p", "name");
        let other = var(&mut arena, "q");
        let param = arena.alloc(AstNode::Parameter("names".to_string()));
        let scalar_literal = lit(&mut arena, LiteralValue::Int64(1));
        let null_literal = lit(&mut arena, LiteralValue::Null);
        let variable_list = arena.alloc(AstNode::ListLiteral(vec![other]));
        let parameter_list = arena.alloc(AstNode::ListLiteral(vec![param]));
        let null_list = arena.alloc(AstNode::ListLiteral(vec![null_literal]));
        let property_list = arena.alloc(AstNode::ListLiteral(vec![name]));
        let nested_list = lit(
            &mut arena,
            LiteralValue::List(vec![LiteralValue::List(vec![LiteralValue::Int64(1)])]),
        );
        let parameter_ref_list = lit(
            &mut arena,
            LiteralValue::List(vec![LiteralValue::ParameterRef("names".to_string())]),
        );
        for rhs in [
            other,
            param,
            scalar_literal,
            null_literal,
            variable_list,
            parameter_list,
            null_list,
            property_list,
            nested_list,
            parameter_ref_list,
        ] {
            let expr = binary(&mut arena, name, BinaryOp::In, rhs);
            assert!(!pushable(&arena, expr));
        }
    }

    #[test]
    fn rule_keeps_mutation_only_statements_untouched() {
        let mut arena = QueryAstArena::new();
        let target = arena.alloc(AstNode::Identifier("p".to_string()));
        let one = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
        let item = arena.alloc(AstNode::SetItem {
            target,
            value: one,
            is_merge: false,
        });
        let set = arena.alloc(AstNode::SetClause { items: vec![item] });
        let root = arena.alloc(AstNode::QueryStatement {
            execution_mode: ExecutionMode::Normal,
            clauses: vec![QueryClause::Mutation(set)],
        });
        let mut changes = Vec::new();
        let disabled = HashSet::new();
        let mut ctx = OptimizerContext::new(true, &disabled, &mut changes);
        WithPredicatePushdownRule
            .apply(&mut arena, root, &mut ctx)
            .unwrap();
        assert!(changes.is_empty(), "{changes:?}");
    }
}
