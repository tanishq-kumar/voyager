//! AST-level variable scope validation for fluent queries.
//!
//! The Query Spec consumer validates variable scope against the document before
//! it builds an AST (see `spec::import`). The fluent builder compiles an AST
//! directly, so it needs the same rules applied to the finished statement. This
//! module walks the AST in call order, the same order the emitters use, and
//! rejects a variable reference that cannot resolve at that point with
//! [`ErrorCode::InvalidClause`](crate::error::ErrorCode::InvalidClause).
//!
//! The rules mirror the Query Spec walker:
//!
//! - `LOAD CSV` and `UNWIND` aliases are bound from their clause onward.
//! - a match path binds its node, edge and path variables; its `WHERE` sees
//!   those plus everything bound before the match;
//! - a linear `LET` binds its variable from that entry onward and `FILTER` sees
//!   the names bound before it;
//! - a `WITH` keeps only the names it projects, but its own `WHERE`/`ORDER BY`
//!   also see the scope before the `WITH` unless the clause is `DISTINCT` or
//!   contains an aggregation;
//! - a `WITH` with `DISTINCT` or an aggregation, a `WHERE`, and an
//!   `ORDER BY`/`SKIP`/`LIMIT` is emitted as two `WITH` clauses because some
//!   engines reject `WHERE` before ordering; its `ORDER BY` may then only read
//!   names the clause projects;
//! - mutations and `RETURN` see the scope after the last `WITH` (plus names the
//!   earlier mutations created); root `ORDER BY` additionally sees the names
//!   `RETURN` projects. A `WITH` or `RETURN` that is `DISTINCT` or aggregates
//!   exposes only its projected columns, but its `WHERE`/`ORDER BY` may still
//!   repeat a projected expression, exactly or inside a larger expression;
//! - `EXISTS`/`COUNT` subqueries, pattern comprehensions and list
//!   comprehensions bind their own variables locally while still being allowed
//!   to read outer names;
//! - parameters and literals never need a binding.
//!
//! Names that are not plain identifiers (for example an opaque raw fragment a
//! caller smuggled in through a string) are never rejected; the shared
//! identifier validator or the server decides what they mean. Two fluent
//! spells cannot be resolved from the AST and are treated as opaque on
//! purpose: a bare raw projection string such as `return_("name")` (an
//! empty-property field) and a bare identifier passed directly to a function,
//! such as a raw path variable in `fn.nodes(path_var)`. A dotted raw string
//! (`return_("q.name")`) is a property reference and is resolved normally.

use std::collections::HashSet;

use crate::ast::{
    AggregationFunc, AstNode, MapProjectionElement, NodeHandle, ProjectionItem, QueryAstArena,
    QueryClause,
};
use crate::emitters::{UnionOutputName, union_output_name};
use crate::error::{Error, Result};

/// Expression nesting budget mirrored from the Query Spec consumer.
const MAX_SCOPE_DEPTH: usize = 256;

/// Variable names visible at one point of the emitted statement.
#[derive(Clone)]
struct Scope {
    names: HashSet<String>,
    valid_identifiers: bool,
}

impl Scope {
    fn new() -> Self {
        Self {
            names: HashSet::new(),
            valid_identifiers: true,
        }
    }

    fn empty(valid_identifiers: bool) -> Self {
        Self {
            names: HashSet::new(),
            valid_identifiers,
        }
    }

    fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    fn bind(&mut self, name: &str) {
        if name.is_empty() {
            return;
        }
        if !is_plain_identifier(name) {
            if crate::emitters::is_dotted_identifier(name) {
                // A dotted projection alias is a valid delimited identifier and
                // is bound under its exact name; it must not disable scope checks
                // for every later variable reference.
                self.names.insert(name.to_string());
                return;
            }
            // Defer non-identifier names to the shared identifier validator,
            // exactly as the spec consumer does.
            self.valid_identifiers = false;
            return;
        }
        self.names.insert(name.to_string());
    }

    fn include(&mut self, other: &Scope) {
        self.names.extend(other.names.iter().cloned());
    }
}

/// Mirrors the emitter's plain-identifier rule closely enough to defer invalid
/// names to the shared identifier validator.
fn is_plain_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first == '_' || first.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|ch| ch == '_' || ch.is_alphanumeric())
}

/// The expression spelling of an aggregation function in emitted Cypher.
fn aggregation_name(function: AggregationFunc) -> &'static str {
    match function {
        AggregationFunc::Count => "count",
        AggregationFunc::CountDistinct => "count_distinct",
        AggregationFunc::Sum => "sum",
        AggregationFunc::Avg => "avg",
        AggregationFunc::Min => "min",
        AggregationFunc::Max => "max",
        AggregationFunc::Collect => "collect",
        AggregationFunc::CollectDistinct => "collect_distinct",
    }
}

/// True when `name` spells an aggregation function the emitters recognise.
///
/// The fluent `fn.<name>(...)` spelling reaches the AST as a plain function
/// call, so the split and the scope checker have to recognise the aggregation
/// by name. The list covers the typed [`AggregationFunc`] names plus the
/// aggregate functions the Cypher-family emitters pass through (`collect_list`
/// and the statistical/percentile functions).
pub(crate) fn is_aggregate_function_name(name: &str) -> bool {
    [
        "count",
        "count_distinct",
        "countdistinct",
        "sum",
        "avg",
        "min",
        "max",
        "collect",
        "collect_list",
        "stdev",
        "stdev_samp",
        "stdev_pop",
        "stdevp",
        "percentile",
        "percentile_cont",
        "percentile_disc",
        "percentilecont",
        "percentiledisc",
    ]
    .iter()
    .any(|candidate| name.eq_ignore_ascii_case(candidate))
}

/// True when a projection item aggregates.
///
/// The typed spelling carries [`ProjectionItem::aggregation`], while the
/// `fn.count(...)` spelling is an ordinary function-call expression, so both
/// have to count as an aggregation wherever a clause collapses its scope. This
/// is the original top-level rule used to decide which names an ORDER BY can
/// read; the broader [`projection_contains_aggregate`] detector is only used
/// for the aggregate-position guard.
pub(crate) fn projection_is_aggregation(arena: &QueryAstArena, item: &ProjectionItem) -> bool {
    item.aggregation.is_some()
        || matches!(
            arena.get(item.expression),
            Ok(AstNode::FunctionCall { name, .. }) if is_aggregate_function_name(name)
        )
}

/// True when a projection item is or contains an aggregate anywhere.
///
/// Besides aggregate function calls anywhere in the expression, a `COUNT { }`,
/// `EXISTS { }` or `COLLECT { }` subquery projection counts as aggregating for
/// the ORDER BY guard: Apache AGE accepts an aggregate ORDER BY after such a
/// projection while Neo4j and Memgraph reject it, so when engines disagree the
/// guard does not refuse the input.
pub(crate) fn projection_contains_aggregate(
    arena: &QueryAstArena,
    item: &ProjectionItem,
) -> Result<bool> {
    if item.aggregation.is_some() {
        return Ok(true);
    }
    if expression_contains_aggregate(arena, item.expression, 0)? {
        return Ok(true);
    }
    expression_contains_subquery(arena, item.expression, 0)
}

/// True when any projection item in `projections` is or contains an aggregate.
pub(crate) fn projections_contain_aggregate(
    arena: &QueryAstArena,
    projections: &[ProjectionItem],
) -> Result<bool> {
    for item in projections {
        if projection_contains_aggregate(arena, item)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Message for an aggregate nested inside another aggregate's expression.
const NESTED_AGGREGATE_MESSAGE: &str = "nested aggregation: an aggregate function cannot contain another aggregate; compute the inner aggregate in a WITH clause and aggregate its projected alias in a later clause";

/// Message for an aggregate function in a `MATCH`/`OPTIONAL MATCH` `WHERE`.
const AGGREGATE_IN_MATCH_WHERE_MESSAGE: &str = "an aggregate function is not allowed in a MATCH or OPTIONAL MATCH WHERE: engines reject it because the WHERE filters rows before grouping. Compute the aggregate in a WITH and filter on its alias, for example WITH p, count(p) AS c WHERE c = 1 RETURN p.name";

/// True when an aggregate function call appears anywhere in an expression.
///
/// This reuses the nested-aggregate walk with `inside_aggregate` already true,
/// so the first aggregate call it meets reports a match. Subquery bodies are
/// separate statements and are not entered; their own clauses are validated
/// when the enclosing statement is walked.
fn expression_contains_aggregate(
    arena: &QueryAstArena,
    handle: NodeHandle,
    depth: usize,
) -> Result<bool> {
    expression_has_nested_aggregate(arena, handle, true, depth)
}

/// True when a `COUNT { }`, `EXISTS { }` or `COLLECT { }` subquery expression
/// appears anywhere in an expression tree.
fn expression_contains_subquery(
    arena: &QueryAstArena,
    handle: NodeHandle,
    depth: usize,
) -> Result<bool> {
    if depth > MAX_SCOPE_DEPTH {
        return Ok(false);
    }
    match arena.get(handle)? {
        AstNode::ExistsSubquery { .. }
        | AstNode::CountSubquery { .. }
        | AstNode::CollectSubquery { .. } => Ok(true),
        AstNode::FunctionCall { arguments, .. } => {
            for &argument in arguments {
                if expression_contains_subquery(arena, argument, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::PropertyAccess { target, .. } => {
            expression_contains_subquery(arena, *target, depth + 1)
        }
        AstNode::BinaryExpression { left, right, .. } => {
            Ok(expression_contains_subquery(arena, *left, depth + 1)?
                || expression_contains_subquery(arena, *right, depth + 1)?)
        }
        AstNode::UnaryExpression { operand, .. } => {
            expression_contains_subquery(arena, *operand, depth + 1)
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(operand) = operand
                && expression_contains_subquery(arena, *operand, depth + 1)?
            {
                return Ok(true);
            }
            for &(when, then) in when_then_branches {
                if expression_contains_subquery(arena, when, depth + 1)?
                    || expression_contains_subquery(arena, then, depth + 1)?
                {
                    return Ok(true);
                }
            }
            match else_branch {
                Some(else_branch) => expression_contains_subquery(arena, *else_branch, depth + 1),
                None => Ok(false),
            }
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                if expression_contains_subquery(arena, item, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                if expression_contains_subquery(arena, *value, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::MapProjection { target, elements } => {
            if expression_contains_subquery(arena, *target, depth + 1)? {
                return Ok(true);
            }
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element
                    && expression_contains_subquery(arena, *expression, depth + 1)?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::ListComprehension {
            list_expression,
            where_filter,
            map_expression,
            ..
        } => {
            if expression_contains_subquery(arena, *list_expression, depth + 1)? {
                return Ok(true);
            }
            if let Some(where_filter) = where_filter
                && expression_contains_subquery(arena, *where_filter, depth + 1)?
            {
                return Ok(true);
            }
            match map_expression {
                Some(map_expression) => {
                    expression_contains_subquery(arena, *map_expression, depth + 1)
                }
                None => Ok(false),
            }
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            if expression_contains_subquery(arena, *path, depth + 1)? {
                return Ok(true);
            }
            if let Some(where_filter) = where_filter
                && expression_contains_subquery(arena, *where_filter, depth + 1)?
            {
                return Ok(true);
            }
            expression_contains_subquery(arena, *projection, depth + 1)
        }
        AstNode::WhereClause { root_predicate } => {
            expression_contains_subquery(arena, *root_predicate, depth + 1)
        }
        AstNode::NodePattern { predicates, .. } => {
            for &predicate in predicates {
                if expression_contains_subquery(arena, predicate, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::EdgePattern {
            predicates,
            target_node,
            ..
        } => {
            for &predicate in predicates {
                if expression_contains_subquery(arena, predicate, depth + 1)? {
                    return Ok(true);
                }
            }
            expression_contains_subquery(arena, *target_node, depth + 1)
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for &path in paths {
                if expression_contains_subquery(arena, path, depth + 1)? {
                    return Ok(true);
                }
            }
            match where_clause {
                Some(where_clause) => expression_contains_subquery(arena, *where_clause, depth + 1),
                None => Ok(false),
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                if expression_contains_subquery(arena, clause.handle(), depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            if expression_contains_subquery(arena, *start_node, depth + 1)? {
                return Ok(true);
            }
            for &edge in edges {
                if expression_contains_subquery(arena, edge, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// True when an aggregate function call sits inside another aggregate's
/// expression.
///
/// `inside_aggregate` starts true for the typed [`ProjectionItem::aggregation`]
/// spelling, whose outer aggregate is implicit, and flips on when the walk
/// enters an aggregate `FunctionCall` such as `fn.sum(...)`. Two sibling
/// aggregates in an expression over a group (`sum(x) + count(y)`) are fine;
/// an aggregate in an aggregate's argument (`sum(count(x))`) is not.
fn expression_has_nested_aggregate(
    arena: &QueryAstArena,
    handle: NodeHandle,
    inside_aggregate: bool,
    depth: usize,
) -> Result<bool> {
    if depth > MAX_SCOPE_DEPTH {
        return Ok(false);
    }
    match arena.get(handle)? {
        AstNode::FunctionCall { name, arguments } => {
            let is_aggregate = is_aggregate_function_name(name);
            if is_aggregate && inside_aggregate {
                return Ok(true);
            }
            for &argument in arguments {
                if expression_has_nested_aggregate(
                    arena,
                    argument,
                    inside_aggregate || is_aggregate,
                    depth + 1,
                )? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::PropertyAccess { target, .. } => {
            expression_has_nested_aggregate(arena, *target, inside_aggregate, depth + 1)
        }
        AstNode::BinaryExpression { left, right, .. } => {
            Ok(
                expression_has_nested_aggregate(arena, *left, inside_aggregate, depth + 1)?
                    || expression_has_nested_aggregate(arena, *right, inside_aggregate, depth + 1)?,
            )
        }
        AstNode::UnaryExpression { operand, .. } => {
            expression_has_nested_aggregate(arena, *operand, inside_aggregate, depth + 1)
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(operand) = operand
                && expression_has_nested_aggregate(arena, *operand, inside_aggregate, depth + 1)?
            {
                return Ok(true);
            }
            for &(when, then) in when_then_branches {
                if expression_has_nested_aggregate(arena, when, inside_aggregate, depth + 1)?
                    || expression_has_nested_aggregate(arena, then, inside_aggregate, depth + 1)?
                {
                    return Ok(true);
                }
            }
            match else_branch {
                Some(else_branch) => expression_has_nested_aggregate(
                    arena,
                    *else_branch,
                    inside_aggregate,
                    depth + 1,
                ),
                None => Ok(false),
            }
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                if expression_has_nested_aggregate(arena, item, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                if expression_has_nested_aggregate(arena, *value, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::MapProjection { target, elements } => {
            if expression_has_nested_aggregate(arena, *target, inside_aggregate, depth + 1)? {
                return Ok(true);
            }
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element
                    && expression_has_nested_aggregate(
                        arena,
                        *expression,
                        inside_aggregate,
                        depth + 1,
                    )?
                {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::ListComprehension {
            list_expression,
            where_filter,
            map_expression,
            ..
        } => {
            if expression_has_nested_aggregate(
                arena,
                *list_expression,
                inside_aggregate,
                depth + 1,
            )? {
                return Ok(true);
            }
            if let Some(where_filter) = where_filter
                && expression_has_nested_aggregate(
                    arena,
                    *where_filter,
                    inside_aggregate,
                    depth + 1,
                )?
            {
                return Ok(true);
            }
            match map_expression {
                Some(map_expression) => expression_has_nested_aggregate(
                    arena,
                    *map_expression,
                    inside_aggregate,
                    depth + 1,
                ),
                None => Ok(false),
            }
        }
        AstNode::WhereClause { root_predicate } => {
            expression_has_nested_aggregate(arena, *root_predicate, inside_aggregate, depth + 1)
        }
        AstNode::NodePattern { predicates, .. } => {
            for &predicate in predicates {
                if expression_has_nested_aggregate(arena, predicate, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::EdgePattern {
            predicates,
            target_node,
            ..
        } => {
            for &predicate in predicates {
                if expression_has_nested_aggregate(arena, predicate, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            expression_has_nested_aggregate(arena, *target_node, inside_aggregate, depth + 1)
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for &path in paths {
                if expression_has_nested_aggregate(arena, path, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            match where_clause {
                Some(where_clause) => expression_has_nested_aggregate(
                    arena,
                    *where_clause,
                    inside_aggregate,
                    depth + 1,
                ),
                None => Ok(false),
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                if expression_has_nested_aggregate(
                    arena,
                    clause.handle(),
                    inside_aggregate,
                    depth + 1,
                )? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            if expression_has_nested_aggregate(arena, *start_node, inside_aggregate, depth + 1)? {
                return Ok(true);
            }
            for &edge in edges {
                if expression_has_nested_aggregate(arena, edge, inside_aggregate, depth + 1)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            if expression_has_nested_aggregate(arena, *path, inside_aggregate, depth + 1)? {
                return Ok(true);
            }
            if let Some(where_filter) = where_filter
                && expression_has_nested_aggregate(
                    arena,
                    *where_filter,
                    inside_aggregate,
                    depth + 1,
                )?
            {
                return Ok(true);
            }
            expression_has_nested_aggregate(arena, *projection, inside_aggregate, depth + 1)
        }
        _ => Ok(false),
    }
}

/// The root variable of a dotted identifier expression (`a.age` -> `a`).
fn identifier_root(name: &str) -> &str {
    name.split_once('.').map_or(name, |(root, _)| root)
}

/// Where a variable reference sits in the fixed emission order.
#[derive(Clone, Copy)]
enum Clause {
    Unwind,
    Match,
    LinearLet,
    LinearFilter,
    WithProjection { index: usize },
    WithWhere { index: usize, only_projected: bool },
    WithOrderBy { index: usize, only_projected: bool },
    Mutation,
    ProcedureCall,
    Return,
    RootOrderBy { only_projected: bool },
}

fn missing_variable(name: &str, clause: Clause, last_with: Option<usize>) -> Error {
    let reason = match clause {
        Clause::Unwind => {
            "the UNWIND expression can only read names bound by an earlier clause".to_string()
        }
        Clause::Match => {
            "MATCH clauses can only read names bound by an earlier clause; after a WITH, only the names that WITH projects remain in scope"
                .to_string()
        }
        Clause::LinearLet => {
            "a linear LET binds its variable only from that entry onward".to_string()
        }
        Clause::LinearFilter => {
            "linear FILTER statements can only read names bound before them; after a WITH, only the names that WITH projects remain in scope"
                .to_string()
        }
        Clause::ProcedureCall => {
            "a CALL argument can only read names bound by an earlier clause; call the procedure before the clause that binds them, or pass a literal or a parameter"
                .to_string()
        }
        Clause::WithProjection { index } => format!(
            "WITH clause {} can only read names bound by the preceding clauses; add '{name}' to an earlier WITH projection or a MATCH path",
            index + 1
        ),
        Clause::WithWhere {
            index,
            only_projected,
        } => {
            if only_projected {
                format!(
                    "WITH clause {} WHERE cannot read '{name}': a WITH with DISTINCT or an aggregation only exposes the names it projects; add '{name}' to that clause's projections or reference a projected alias",
                    index + 1
                )
            } else {
                format!(
                    "WITH clause {} WHERE sees the names that clause projects and the names in scope before it; add '{name}' to that clause's projections or reference a projected alias",
                    index + 1
                )
            }
        }
        Clause::WithOrderBy {
            index,
            only_projected,
        } => {
            if only_projected {
                format!(
                    "WITH clause {} ORDER BY cannot read '{name}': a WITH with DISTINCT or an aggregation only exposes the names it projects; add '{name}' to that clause's projections",
                    index + 1
                )
            } else {
                format!(
                    "WITH clause {} ORDER BY cannot see '{name}' because the WITH neither projects it nor keeps it from before the WITH; add it to that clause's projections",
                    index + 1
                )
            }
        }
        Clause::Mutation => match last_with {
            Some(index) => format!(
                "the mutation cannot read '{name}': the last WITH clause (with_clauses[{index}]) does not project it; add it to that clause's projections"
            ),
            None => "the mutation cannot read it because it is not bound by any preceding clause"
                .to_string(),
        },
        Clause::Return => match last_with {
            Some(index) => format!(
                "RETURN cannot read '{name}': the last WITH clause (with_clauses[{index}]) does not project it; add it to that clause's projections"
            ),
            None => {
                "RETURN cannot read it because it is not bound by any preceding clause".to_string()
            }
        },
        Clause::RootOrderBy { only_projected } => {
            if only_projected {
                "root ORDER BY cannot read it: a RETURN with DISTINCT or an aggregation only exposes the names it projects; reference a projected name".to_string()
            } else if let Some(index) = last_with {
                format!(
                    "root ORDER BY cannot read '{name}': the last WITH clause (with_clauses[{index}]) does not project it; add it to that clause's projections"
                )
            } else {
                "root ORDER BY cannot read it because it is not bound by any preceding clause"
                    .to_string()
            }
        }
    };
    Error::InvalidClause(format!("variable '{name}' is not in scope here: {reason}"))
}

struct ScopeValidator<'a> {
    arena: &'a QueryAstArena,
    /// Adds the aggregate-position checks used by the Cypher-family and ISO GQL
    /// dialects. The scope rules themselves are dialect-independent and always
    /// run; this second pass only adds the aggregate-in-WHERE and
    /// aggregate-in-ORDER-BY verdicts.
    aggregate_positions: bool,
    /// Omits `selectin_relationship` metadata projections when resolving
    /// output columns (`iso_gql`, `sql_pgq`, `duck_pgq`), keeping scope
    /// validation aligned with those dialects' emitters.
    omit_selectin_metadata: bool,
}

/// Resolves the name a `WITH`/`RETURN` projection introduces for later clauses.
///
/// An alias wins, `field(var, "")` is the bare variable, an unaliased
/// `field(var, prop)` is named `prop`, and an unaliased aggregation introduces
/// no referenceable name. A dotted identifier (`col("a.age")`) resolves to its
/// root variable, the same way a property access does.
pub(crate) fn projection_output_name(
    arena: &QueryAstArena,
    item: &ProjectionItem,
) -> Option<String> {
    if item.is_wildcard {
        return None;
    }
    if let Some(alias) = &item.alias {
        return Some(alias.clone());
    }
    if item.aggregation.is_some() {
        return None;
    }
    match arena.get(item.expression).ok()? {
        AstNode::Identifier(name) => Some(identifier_root(name).to_string()),
        AstNode::PropertyAccess { target, property } => match arena.get(*target).ok()? {
            AstNode::Identifier(variable) if property.is_empty() => Some(variable.clone()),
            AstNode::Identifier(_) => Some(property.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// Output column name of a non-wildcard `WITH`/`RETURN` projection.
///
/// Mirrors how [`crate::visitor::ColumnMeta`] names a projection: an alias
/// wins, a bare variable projection emits the variable, and a property access
/// emits `variable.property`. The AST scope validator and the Query Spec
/// importer both pass their resolved parts through this function so the
/// duplicate-output check names the same column in both paths. Expressions
/// [`crate::visitor::ColumnMeta`] cannot name (functions, literals, arithmetic)
/// and unaliased aggregations expose no comparable name and are not checked.
pub(crate) fn projection_column_name(
    alias: Option<&str>,
    variable: Option<&str>,
    property: Option<&str>,
) -> Option<String> {
    if let Some(alias) = alias {
        return Some(alias.to_string());
    }
    let variable = variable?;
    match property {
        Some(property) if !property.is_empty() => Some(format!("{variable}.{property}")),
        _ => Some(variable.to_string()),
    }
}

/// Resolves the emitted column name of an AST projection item.
fn projection_column_output_name(arena: &QueryAstArena, item: &ProjectionItem) -> Option<String> {
    if item.is_wildcard {
        return None;
    }
    if item.aggregation.is_some() {
        return projection_column_name(item.alias.as_deref(), None, None);
    }
    match arena.get(item.expression).ok()? {
        AstNode::Identifier(name) => {
            projection_column_name(item.alias.as_deref(), Some(name), None)
        }
        AstNode::PropertyAccess { target, property } => match arena.get(*target).ok()? {
            AstNode::Identifier(variable) => {
                projection_column_name(item.alias.as_deref(), Some(variable), Some(property))
            }
            _ => None,
        },
        _ => None,
    }
}

/// Collects the variable names a path-like node binds.
///
/// The walker covers node and edge patterns, path chains, match clauses and
/// complete query statements. Names are returned in emission order without
/// deduplication.
pub(crate) fn collect_bound_path_names(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Vec<String>> {
    fn walk(
        arena: &QueryAstArena,
        handle: NodeHandle,
        names: &mut Vec<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        match arena.get(handle)? {
            AstNode::NodePattern {
                variable: Some(variable),
                ..
            } => names.push(variable.clone()),
            AstNode::NodePattern { variable: None, .. } => {}
            AstNode::EdgePattern {
                variable,
                target_node,
                ..
            } => {
                if let Some(variable) = variable {
                    names.push(variable.clone());
                }
                walk(arena, *target_node, names, depth + 1)?;
            }
            AstNode::PathChain {
                path_variable,
                start_node,
                edges,
                ..
            } => {
                if let Some(path_variable) = path_variable {
                    names.push(path_variable.clone());
                }
                walk(arena, *start_node, names, depth + 1)?;
                for &edge in edges {
                    walk(arena, edge, names, depth + 1)?;
                }
            }
            AstNode::MatchClause { paths, .. } => {
                for &path in paths {
                    walk(arena, path, names, depth + 1)?;
                }
            }
            AstNode::QueryStatement { clauses, .. } => {
                for clause in clauses {
                    if let QueryClause::Match(match_clause) = clause {
                        walk(arena, *match_clause, names, depth + 1)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    let mut names = Vec::new();
    walk(arena, handle, &mut names, 0)?;
    Ok(names)
}

/// Collects every identifier name referenced by an expression subtree.
///
/// Function names and local comprehension variables are not identifiers, so
/// this returns only the names an expression reads from the surrounding scope.
/// Names introduced by a nested subquery are included; callers normally filter
/// the result against the scope they already know.
pub(crate) fn collect_expression_identifiers(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Vec<String>> {
    fn walk(
        arena: &QueryAstArena,
        handle: NodeHandle,
        names: &mut Vec<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        match arena.get(handle)? {
            AstNode::Identifier(name) => names.push(identifier_root(name).to_string()),
            AstNode::LabelPredicate { variable, .. } => names.push(variable.clone()),
            AstNode::PropertyAccess { target, .. } => {
                walk(arena, *target, names, depth + 1)?;
            }
            AstNode::BinaryExpression { left, right, .. } => {
                walk(arena, *left, names, depth + 1)?;
                walk(arena, *right, names, depth + 1)?;
            }
            AstNode::UnaryExpression { operand, .. } => {
                walk(arena, *operand, names, depth + 1)?;
            }
            AstNode::FunctionCall { arguments, .. } => {
                for &argument in arguments {
                    walk(arena, argument, names, depth + 1)?;
                }
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                if let Some(operand) = operand {
                    walk(arena, *operand, names, depth + 1)?;
                }
                for &(when, then) in when_then_branches {
                    walk(arena, when, names, depth + 1)?;
                    walk(arena, then, names, depth + 1)?;
                }
                if let Some(else_branch) = else_branch {
                    walk(arena, *else_branch, names, depth + 1)?;
                }
            }
            AstNode::ListComprehension {
                list_expression,
                where_filter,
                map_expression,
                ..
            } => {
                walk(arena, *list_expression, names, depth + 1)?;
                if let Some(where_filter) = where_filter {
                    walk(arena, *where_filter, names, depth + 1)?;
                }
                if let Some(map_expression) = map_expression {
                    walk(arena, *map_expression, names, depth + 1)?;
                }
            }
            AstNode::PatternComprehension {
                where_filter,
                projection,
                ..
            } => {
                if let Some(where_filter) = where_filter {
                    walk(arena, *where_filter, names, depth + 1)?;
                }
                walk(arena, *projection, names, depth + 1)?;
            }
            AstNode::ListLiteral(items) => {
                for &item in items {
                    walk(arena, item, names, depth + 1)?;
                }
            }
            AstNode::MapLiteral(entries) => {
                for (_, value) in entries {
                    walk(arena, *value, names, depth + 1)?;
                }
            }
            AstNode::MapProjection { target, elements } => {
                walk(arena, *target, names, depth + 1)?;
                for element in elements {
                    if let MapProjectionElement::Entry { expression, .. } = element {
                        walk(arena, *expression, names, depth + 1)?;
                    }
                }
            }
            AstNode::WhereClause { root_predicate } => {
                walk(arena, *root_predicate, names, depth + 1)?;
            }
            AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
                walk(arena, *subquery, names, depth + 1)?;
            }
            AstNode::CollectSubquery { subquery } => {
                walk(arena, *subquery, names, depth + 1)?;
            }
            AstNode::CallSubquery {
                subquery,
                import_variables,
                ..
            } => {
                names.extend(import_variables.iter().cloned());
                walk(arena, *subquery, names, depth + 1)?;
            }
            AstNode::MatchClause {
                paths,
                where_clause,
                ..
            } => {
                for &path in paths {
                    walk(arena, path, names, depth + 1)?;
                }
                if let Some(where_clause) = where_clause {
                    walk(arena, *where_clause, names, depth + 1)?;
                }
            }
            AstNode::QueryStatement { clauses, .. } => {
                walk_statement_clauses(arena, clauses, names, depth + 1)?;
            }
            AstNode::UnionStatement {
                queries, order_by, ..
            } => {
                for &query in queries {
                    walk(arena, query, names, depth + 1)?;
                }
                for &(expression, _) in order_by {
                    walk(arena, expression, names, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn walk_statement_clauses(
        arena: &QueryAstArena,
        clauses: &[QueryClause],
        names: &mut Vec<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        for clause in clauses {
            match clause {
                QueryClause::LoadCsv(handle) | QueryClause::Unwind(handle) => {
                    if let AstNode::LoadCsvClause { url, .. } = arena.get(*handle)? {
                        walk(arena, *url, names, depth + 1)?;
                    } else if let AstNode::UnwindClause { expression, .. } = arena.get(*handle)? {
                        walk(arena, *expression, names, depth + 1)?;
                    }
                }
                QueryClause::Match(handle) => {
                    walk(arena, *handle, names, depth + 1)?;
                }
                QueryClause::Linear(handle) => match arena.get(*handle)? {
                    AstNode::LetClause { expression, .. } => {
                        walk(arena, *expression, names, depth + 1)?;
                    }
                    AstNode::FilterClause { predicate } => {
                        walk(arena, *predicate, names, depth + 1)?;
                    }
                    _ => {}
                },
                QueryClause::With(handle) => {
                    if let AstNode::WithClause {
                        projections,
                        order_by,
                        where_clause,
                        ..
                    } = arena.get(*handle)?
                    {
                        for projection in projections {
                            walk(arena, projection.expression, names, depth + 1)?;
                        }
                        for &(order, _) in order_by {
                            walk(arena, order, names, depth + 1)?;
                        }
                        if let Some(where_clause) = where_clause {
                            walk(arena, *where_clause, names, depth + 1)?;
                        }
                    }
                }
                QueryClause::Mutation(handle) => match arena.get(*handle)? {
                    AstNode::SetClause { items } => {
                        for &item in items {
                            if let AstNode::SetItem { target, value, .. } = arena.get(item)? {
                                walk(arena, *target, names, depth + 1)?;
                                walk(arena, *value, names, depth + 1)?;
                            }
                        }
                    }
                    AstNode::DeleteClause { targets, .. } => {
                        for &target in targets {
                            walk(arena, target, names, depth + 1)?;
                        }
                    }
                    AstNode::RemoveClause { items } => {
                        for &item in items {
                            walk(arena, item, names, depth + 1)?;
                        }
                    }
                    _ => {}
                },
                QueryClause::ProcedureCall(handle) => {
                    if let AstNode::ProcedureCall { arguments, .. } = arena.get(*handle)? {
                        for &argument in arguments {
                            walk(arena, argument, names, depth + 1)?;
                        }
                    }
                }
                QueryClause::CallSubquery(handle) => {
                    walk(arena, *handle, names, depth + 1)?;
                }
                QueryClause::Return(handle) => {
                    if let AstNode::ReturnClause {
                        projections,
                        order_by,
                        ..
                    } = arena.get(*handle)?
                    {
                        for projection in projections {
                            walk(arena, projection.expression, names, depth + 1)?;
                        }
                        for &(order, _) in order_by {
                            walk(arena, order, names, depth + 1)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    let mut names = Vec::new();
    walk(arena, handle, &mut names, 0)?;
    Ok(names)
}

/// Validates every variable reference reachable from `root`.
///
/// The caller must invoke this on the root `QueryStatement`; nested statements
/// receive the enclosing scope while they are walked, so a subquery can read an
/// outer variable without redeclaring it.
pub(crate) fn validate_query_scope(arena: &QueryAstArena, root: NodeHandle) -> Result<()> {
    ScopeValidator {
        arena,
        aggregate_positions: false,
        omit_selectin_metadata: false,
    }
    .validate_statement(root, &Scope::new(), 0)
}

/// Re-validates scope for dialects (`iso_gql`, `sql_pgq`, `duck_pgq`) that omit
/// `selectin_relationship` metadata projections from emitted `RETURN` lists.
pub(crate) fn validate_selectin_dialect_scope(
    arena: &QueryAstArena,
    root: NodeHandle,
) -> Result<()> {
    ScopeValidator {
        arena,
        aggregate_positions: false,
        omit_selectin_metadata: true,
    }
    .validate_statement(root, &Scope::new(), 0)
}

/// Validates the aggregate positions the Cypher-family dialects and ISO GQL
/// reject: an aggregate inside a `MATCH`/`OPTIONAL MATCH` `WHERE`, and an
/// aggregate inside an `ORDER BY` whose preceding projection has no aggregate.
///
/// The scope pass already accepted the AST, so running the same walk again only
/// adds these verdicts; SQL/PGQ and DuckPGQ keep their emitter-specific
/// `UNSUPPORTED_FEATURE` refusal and do not call this function.
pub(crate) fn validate_aggregate_positions(arena: &QueryAstArena, root: NodeHandle) -> Result<()> {
    ScopeValidator {
        arena,
        aggregate_positions: true,
        omit_selectin_metadata: false,
    }
    .validate_statement(root, &Scope::new(), 0)
}

impl ScopeValidator<'_> {
    fn ensure_in_scope(
        &self,
        name: &str,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
    ) -> Result<()> {
        if name.is_empty()
            || !scope.valid_identifiers
            || !is_plain_identifier(name)
            || scope.contains(name)
        {
            return Ok(());
        }
        Err(missing_variable(name, clause, last_with))
    }

    /// The names a projection introduces into the next clause.
    ///
    /// This mirrors the spec consumer: an alias wins, `field(var, "")` is the
    /// bare variable, an unaliased `field(var, prop)` is named `prop`, and an
    /// unaliased aggregation introduces no referenceable name.
    fn projection_output(&self, item: &ProjectionItem) -> Option<String> {
        projection_output_name(self.arena, item)
    }

    fn projection_omitted(&self, item: &ProjectionItem) -> bool {
        self.omit_selectin_metadata
            && crate::emitters::is_selectin_metadata_projection(self.arena, item)
    }

    /// True when `expression` repeats a projection of a `DISTINCT` or
    /// aggregating clause.
    ///
    /// Such a clause collapses the visible names to its projected columns, but
    /// Cypher still accepts `ORDER BY p.name` when `p.name` is itself one of
    /// those columns, and it accepts a larger expression built from a projected
    /// expression (for example `ORDER BY toUpper(p.name)`).
    fn projection_matches_expression(
        &self,
        expression: NodeHandle,
        item: &ProjectionItem,
        depth: usize,
    ) -> bool {
        if depth > MAX_SCOPE_DEPTH {
            return false;
        }
        if let Some(function) = item.aggregation {
            // `COUNT(DISTINCT x)` and `COLLECT(DISTINCT x)` have no
            // function-call expression spelling, so an ORDER BY cannot repeat
            // them as an expression.
            if matches!(
                function,
                AggregationFunc::CountDistinct | AggregationFunc::CollectDistinct
            ) {
                return false;
            }
            let Ok(AstNode::FunctionCall { name, arguments }) = self.arena.get(expression) else {
                return false;
            };
            if !name.eq_ignore_ascii_case(aggregation_name(function)) {
                return false;
            }
            return arguments.len() == 1
                && self.expressions_equivalent(arguments[0], item.expression, depth + 1);
        }
        self.expressions_equivalent(expression, item.expression, depth)
    }

    /// Structural expression equality, ignoring arena handle positions.
    fn expressions_equivalent(&self, left: NodeHandle, right: NodeHandle, depth: usize) -> bool {
        if depth > MAX_SCOPE_DEPTH {
            return false;
        }
        let (Ok(left), Ok(right)) = (self.arena.get(left), self.arena.get(right)) else {
            return false;
        };
        match (left, right) {
            (AstNode::Identifier(a), AstNode::Identifier(b)) => a == b,
            (AstNode::Parameter(a), AstNode::Parameter(b)) => a == b,
            (AstNode::Literal(a), AstNode::Literal(b)) => a == b,
            (
                AstNode::PropertyAccess {
                    target: left_target,
                    property: left_property,
                },
                AstNode::PropertyAccess {
                    target: right_target,
                    property: right_property,
                },
            ) => {
                left_property == right_property
                    && self.expressions_equivalent(*left_target, *right_target, depth + 1)
            }
            (
                AstNode::BinaryExpression {
                    left: left_left,
                    op: left_op,
                    right: left_right,
                },
                AstNode::BinaryExpression {
                    left: right_left,
                    op: right_op,
                    right: right_right,
                },
            ) => {
                left_op == right_op
                    && self.expressions_equivalent(*left_left, *right_left, depth + 1)
                    && self.expressions_equivalent(*left_right, *right_right, depth + 1)
            }
            (
                AstNode::UnaryExpression {
                    op: left_op,
                    operand: left_operand,
                },
                AstNode::UnaryExpression {
                    op: right_op,
                    operand: right_operand,
                },
            ) => {
                left_op == right_op
                    && self.expressions_equivalent(*left_operand, *right_operand, depth + 1)
            }
            (
                AstNode::FunctionCall {
                    name: left_name,
                    arguments: left_arguments,
                },
                AstNode::FunctionCall {
                    name: right_name,
                    arguments: right_arguments,
                },
            ) => {
                left_name == right_name
                    && left_arguments.len() == right_arguments.len()
                    && left_arguments
                        .iter()
                        .zip(right_arguments.iter())
                        .all(|(&l, &r)| self.expressions_equivalent(l, r, depth + 1))
            }
            (AstNode::ListLiteral(left_items), AstNode::ListLiteral(right_items)) => {
                left_items.len() == right_items.len()
                    && left_items
                        .iter()
                        .zip(right_items.iter())
                        .all(|(&l, &r)| self.expressions_equivalent(l, r, depth + 1))
            }
            (AstNode::MapLiteral(left_entries), AstNode::MapLiteral(right_entries)) => {
                left_entries.len() == right_entries.len()
                    && left_entries.iter().zip(right_entries.iter()).all(
                        |((left_key, left_value), (right_key, right_value))| {
                            left_key == right_key
                                && self.expressions_equivalent(*left_value, *right_value, depth + 1)
                        },
                    )
            }
            (
                AstNode::LabelPredicate {
                    variable: left_variable,
                    labels: left_labels,
                },
                AstNode::LabelPredicate {
                    variable: right_variable,
                    labels: right_labels,
                },
            ) => left_variable == right_variable && left_labels == right_labels,
            _ => false,
        }
    }

    /// True when `expression` can be evaluated from the projected columns alone.
    ///
    /// Under `DISTINCT` or an aggregation Neo4j accepts an ORDER BY/WHERE
    /// expression that repeats a projected expression, either exactly or as a
    /// sub-expression of a larger expression (`p.city + 1`,
    /// `toUpper(p.city)`), and also accepts property access on a projected
    /// variable. Everything else must already be a projected name.
    fn expression_is_derivable(
        &self,
        expression: NodeHandle,
        projections: &[ProjectionItem],
        scope: &Scope,
        depth: usize,
    ) -> bool {
        if depth > MAX_SCOPE_DEPTH {
            return true;
        }
        if projections
            .iter()
            .any(|item| self.projection_matches_expression(expression, item, depth))
        {
            return true;
        }
        let Ok(node) = self.arena.get(expression) else {
            return true;
        };
        match node {
            AstNode::Identifier(name) => scope.contains(name),
            // `field(var, "")` renders as the bare variable and is treated as
            // opaque everywhere else, so it is derivable here too.
            AstNode::PropertyAccess { target, property } => {
                property.is_empty()
                    || self.expression_is_derivable(*target, projections, scope, depth + 1)
            }
            AstNode::Literal(_) | AstNode::Parameter(_) => true,
            AstNode::LabelPredicate { variable, .. } => scope.contains(variable),
            AstNode::BinaryExpression { left, right, op: _ } => {
                self.expression_is_derivable(*left, projections, scope, depth + 1)
                    && self.expression_is_derivable(*right, projections, scope, depth + 1)
            }
            AstNode::UnaryExpression { operand, .. } => {
                self.expression_is_derivable(*operand, projections, scope, depth + 1)
            }
            AstNode::FunctionCall { arguments, .. } => arguments.iter().all(|&argument| {
                self.expression_is_derivable(argument, projections, scope, depth + 1)
            }),
            AstNode::ListLiteral(items) => items
                .iter()
                .all(|&item| self.expression_is_derivable(item, projections, scope, depth + 1)),
            AstNode::MapLiteral(entries) => entries.iter().all(|(_, value)| {
                self.expression_is_derivable(*value, projections, scope, depth + 1)
            }),
            AstNode::MapProjection { target, elements } => {
                self.expression_is_derivable(*target, projections, scope, depth + 1)
                    && elements.iter().all(|element| match element {
                        MapProjectionElement::Entry { expression, .. } => {
                            self.expression_is_derivable(*expression, projections, scope, depth + 1)
                        }
                        MapProjectionElement::Property(_) | MapProjectionElement::AllProperties => {
                            true
                        }
                    })
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                operand.is_none_or(|operand| {
                    self.expression_is_derivable(operand, projections, scope, depth + 1)
                }) && when_then_branches.iter().all(|&(when, then)| {
                    self.expression_is_derivable(when, projections, scope, depth + 1)
                        && self.expression_is_derivable(then, projections, scope, depth + 1)
                }) && else_branch.is_none_or(|else_branch| {
                    self.expression_is_derivable(else_branch, projections, scope, depth + 1)
                })
            }
            _ => false,
        }
    }

    fn validate_statement(&self, handle: NodeHandle, parent: &Scope, depth: usize) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        let node = self.arena.get(handle)?;
        if matches!(node, AstNode::UnionStatement { .. }) {
            self.validate_union_statement(handle, parent, depth)?;
            return Ok(());
        }
        let AstNode::QueryStatement { clauses, .. } = node else {
            return self.validate_subquery_node(handle, parent, depth);
        };

        let mut scope = parent.clone();
        let mut last_with: Option<usize> = None;
        let mut with_index = 0usize;
        let mut seen_load_csv = false;
        let mut seen_return = false;

        for (clause_index, clause) in clauses.iter().enumerate() {
            match clause {
                QueryClause::LoadCsv(load_csv) => {
                    if seen_load_csv {
                        return Err(Error::InvalidClause(
                            "only one LOAD CSV clause is supported per query statement; move the second LOAD CSV into a separate query".to_string(),
                        ));
                    }
                    seen_load_csv = true;
                    if let AstNode::LoadCsvClause { alias, .. } = self.arena.get(*load_csv)? {
                        scope.bind(alias);
                    }
                }
                QueryClause::Unwind(unwind) => {
                    if let AstNode::UnwindClause { expression, alias } = self.arena.get(*unwind)? {
                        self.reject_dotted_alias_in_expression(*expression, &scope, true, 0)?;
                        self.validate_expr(*expression, &scope, Clause::Unwind, None, depth + 1)?;
                        scope.bind(alias);
                    }
                }
                QueryClause::Match(match_clause) => {
                    self.validate_match_clause(*match_clause, &mut scope, depth)?;
                }
                QueryClause::Linear(entry) => match self.arena.get(*entry)? {
                    AstNode::LetClause {
                        variable,
                        expression,
                    } => {
                        self.reject_dotted_alias_in_expression(*expression, &scope, true, 0)?;
                        self.validate_expr(
                            *expression,
                            &scope,
                            Clause::LinearLet,
                            None,
                            depth + 1,
                        )?;
                        if scope.contains(variable) {
                            return Err(Error::InvalidClause(format!(
                                "LET cannot re-bind '{variable}': it is already bound in scope, and the openCypher lowering `WITH *, <expression> AS {variable}` duplicates an output column (Neo4j and FalkorDB silently replace the binding and Memgraph rejects it). Choose a new name, for example let_(<new_name>=<expression>)"
                            )));
                        }
                        scope.bind(variable);
                    }
                    AstNode::FilterClause { predicate } => {
                        self.reject_dotted_alias_in_expression(*predicate, &scope, true, 0)?;
                        self.validate_expr(
                            *predicate,
                            &scope,
                            Clause::LinearFilter,
                            None,
                            depth + 1,
                        )?;
                    }
                    _ => {}
                },
                QueryClause::With(with_clause) => {
                    let index = with_index;
                    with_index += 1;
                    let AstNode::WithClause {
                        distinct,
                        projections,
                        order_by,
                        skip,
                        limit,
                        where_clause,
                    } = self.arena.get(*with_clause)?
                    else {
                        continue;
                    };
                    let before = scope.clone();
                    let wildcard_count = projections.iter().filter(|item| item.is_wildcard).count();
                    if wildcard_count > 1 {
                        return Err(Error::InvalidClause(
                            "a WITH clause may contain at most one wildcard projection: write `WITH *, <extra items>` instead of repeating `*`".to_string(),
                        ));
                    }
                    if wildcard_count == 1 && before.names.is_empty() {
                        return Err(Error::InvalidClause(
                            "WITH * requires at least one variable in scope; bind a variable with MATCH, UNWIND, LOAD CSV or an earlier WITH before using `WITH *`".to_string(),
                        ));
                    }
                    let projections_aggregate =
                        projections_contain_aggregate(self.arena, projections)?;
                    let only_projected = *distinct
                        || projections
                            .iter()
                            .any(|item| projection_is_aggregation(self.arena, item));
                    let split_filter = where_clause.is_some()
                        && (!order_by.is_empty() || skip.is_some() || limit.is_some());
                    let mut projected = if wildcard_count == 1 {
                        before.clone()
                    } else {
                        Scope::empty(before.valid_identifiers)
                    };
                    let mut emitted_outputs: Option<HashSet<String>> =
                        (wildcard_count == 1).then(|| before.names.iter().cloned().collect());
                    for (projection_index, item) in projections.iter().enumerate() {
                        self.validate_projection_item(
                            item,
                            &before,
                            Clause::WithProjection { index },
                            last_with,
                            depth,
                        )?;
                        if let Some(name) = projection_column_output_name(self.arena, item)
                            && let Some(seen) = emitted_outputs.as_mut()
                            && !seen.insert(name.clone())
                        {
                            return Err(Error::InvalidClause(format!(
                                "duplicate output column '{name}' in WITH: the wildcard projects every variable in scope, so an extra item cannot introduce '{name}' again (with_clauses[{index}].projections[{projection_index}]); rename the item's alias or remove it"
                            )));
                        }
                        if let Some(name) = self.projection_output(item) {
                            projected.bind(&name);
                        }
                    }
                    if let Some(where_clause) = where_clause {
                        self.reject_nested_aggregate(*where_clause, false)?;
                        let mut where_scope = projected.clone();
                        if !only_projected {
                            where_scope.include(&before);
                        }
                        self.validate_where(
                            *where_clause,
                            &where_scope,
                            Clause::WithWhere {
                                index,
                                only_projected,
                            },
                            last_with,
                            only_projected.then_some(projections.as_slice()),
                            depth,
                        )?;
                    }
                    for &(expression, _) in order_by {
                        self.reject_nested_aggregate(expression, false)?;
                        if self.aggregate_positions
                            && !projections_aggregate
                            && expression_contains_aggregate(self.arena, expression, 0)?
                        {
                            return Err(Error::InvalidClause(format!(
                                "an aggregate function is not allowed in WITH clause {} ORDER BY because that projection has no aggregate: compute the aggregate in the WITH and order by its alias, for example WITH p, count(p) AS c ORDER BY c RETURN p.name",
                                index + 1
                            )));
                        }
                        let mut order_scope = projected.clone();
                        if !only_projected {
                            order_scope.include(&before);
                        }
                        self.reject_dotted_alias_in_expression(expression, &order_scope, true, 0)?;
                        if split_filter
                            && only_projected
                            && !self.expression_is_derivable(expression, &[], &projected, 0)
                        {
                            return Err(Error::InvalidClause(format!(
                                "WITH clause {} ORDER BY cannot use an expression that reads a name this WITH drops: a WITH with DISTINCT or an aggregation, together with WHERE and ORDER BY/SKIP/LIMIT, is emitted as two WITH clauses whose second one only exposes the projected names; reference a projected alias or add the ORDER BY expression to the projections",
                                index + 1
                            )));
                        }
                        if only_projected
                            && self.expression_is_derivable(
                                expression,
                                projections,
                                &order_scope,
                                0,
                            )
                        {
                            continue;
                        }
                        self.validate_expr(
                            expression,
                            &order_scope,
                            Clause::WithOrderBy {
                                index,
                                only_projected,
                            },
                            last_with,
                            depth + 1,
                        )?;
                    }
                    scope = projected;
                    last_with = Some(index);
                }
                QueryClause::Mutation(mutation) => {
                    self.validate_mutation(*mutation, &mut scope, last_with, depth)?;
                }
                QueryClause::ProcedureCall(call) => {
                    let AstNode::ProcedureCall {
                        arguments,
                        yield_items,
                        ..
                    } = self.arena.get(*call)?
                    else {
                        continue;
                    };
                    // A call sees the bindings of every preceding clause, like
                    // `CALL` in Neo4j, Memgraph and FalkorDB, and keeps them in
                    // scope afterwards; the yielded names are added on top.
                    for &argument in arguments {
                        self.reject_dotted_alias_in_expression(argument, &scope, false, 0)?;
                        self.validate_expr(
                            argument,
                            &scope,
                            Clause::ProcedureCall,
                            last_with,
                            depth + 1,
                        )?;
                    }
                    for (yield_index, name) in crate::emitters::yield_item_output_names(yield_items)
                        .into_iter()
                        .enumerate()
                    {
                        if scope.contains(&name) {
                            return Err(Error::InvalidClause(format!(
                                "yield output name `{name}` at CALL clause {} yield item {} is already bound earlier in the query: each YIELD entry must bind a new name; rename it with `<field> AS <alias>`",
                                clause_index + 1,
                                yield_index + 1
                            )));
                        }
                        scope.bind(&name);
                    }
                }
                QueryClause::CallSubquery(call) => {
                    let AstNode::CallSubquery {
                        subquery,
                        import_variables,
                        in_transactions,
                        batch_size,
                    } = self.arena.get(*call)?
                    else {
                        continue;
                    };
                    if *batch_size == Some(0) {
                        return Err(Error::InvalidClause(
                            "IN TRANSACTIONS batch size must be a positive integer".to_string(),
                        ));
                    }
                    if batch_size.is_some() && !*in_transactions {
                        return Err(Error::InvalidClause(
                            "batch_size is only valid for CALL { ... } IN TRANSACTIONS; drop batch_size or set in_transactions=true".to_string(),
                        ));
                    }
                    let mut seen: Vec<&str> = Vec::with_capacity(import_variables.len());
                    for (import_index, name) in import_variables.iter().enumerate() {
                        if !scope.contains(name) {
                            return Err(Error::InvalidClause(format!(
                                "CALL subquery import `{name}` at clause {} import {} is not in scope: an imported variable must be bound by an earlier clause",
                                clause_index + 1,
                                import_index + 1
                            )));
                        }
                        if seen.contains(&name.as_str()) {
                            return Err(Error::InvalidClause(format!(
                                "duplicate CALL subquery import `{name}`: each imported variable may appear only once"
                            )));
                        }
                        seen.push(name);
                    }
                    let inner = self.call_subquery_scope(&scope, import_variables);
                    let outputs = self.validate_call_subquery_body(*subquery, &inner, depth)?;
                    for name in outputs {
                        if scope.contains(&name) {
                            return Err(Error::InvalidClause(format!(
                                "CALL subquery output `{name}` is already bound in the outer scope: rename the subquery's RETURN alias so it does not shadow an outer variable"
                            )));
                        }
                        scope.bind(&name);
                    }
                }
                QueryClause::Return(return_clause) => {
                    if seen_return {
                        return Err(Error::AstInvariantViolation(
                            "QueryStatement contains more than one RETURN clause".to_string(),
                        ));
                    }
                    seen_return = true;
                    let AstNode::ReturnClause {
                        distinct,
                        projections,
                        order_by,
                        ..
                    } = self.arena.get(*return_clause)?
                    else {
                        continue;
                    };
                    let wildcard_count = projections.iter().filter(|item| item.is_wildcard).count();
                    if wildcard_count > 1 {
                        return Err(Error::InvalidClause(
                            "a RETURN clause may contain at most one wildcard projection: write `RETURN *, <extra items>` instead of repeating `*`".to_string(),
                        ));
                    }
                    if wildcard_count == 1 && scope.names.is_empty() {
                        return Err(Error::InvalidClause(
                            "RETURN * requires at least one variable in scope; bind a variable with MATCH, UNWIND, LOAD CSV or an earlier WITH before using `RETURN *`".to_string(),
                        ));
                    }
                    let mut return_names = if wildcard_count == 1 {
                        let mut names: Vec<String> = scope.names.iter().cloned().collect();
                        names.sort();
                        names
                    } else {
                        Vec::new()
                    };
                    let mut emitted_outputs: Option<HashSet<String>> =
                        (wildcard_count == 1).then(|| return_names.iter().cloned().collect());
                    for (projection_index, item) in projections.iter().enumerate() {
                        self.validate_projection_item(
                            item,
                            &scope,
                            Clause::Return,
                            last_with,
                            depth,
                        )?;
                        if self.projection_omitted(item) {
                            continue;
                        }
                        if let Some(name) = projection_column_output_name(self.arena, item)
                            && let Some(seen) = emitted_outputs.as_mut()
                            && !seen.insert(name.clone())
                        {
                            return Err(Error::InvalidClause(format!(
                                "duplicate output column '{name}' in RETURN: the wildcard expands to every variable in scope, so '{name}' would appear twice (projections[{projection_index}]); remove the item or rename its alias"
                            )));
                        }
                        if let Some(name) = self.projection_output(item) {
                            return_names.push(name);
                        }
                    }
                    let projections_aggregate =
                        projections_contain_aggregate(self.arena, projections)?;
                    let only_projected = *distinct
                        || projections
                            .iter()
                            .any(|item| projection_is_aggregation(self.arena, item));
                    let mut order_scope = if only_projected {
                        Scope::empty(scope.valid_identifiers)
                    } else {
                        scope.clone()
                    };
                    for name in return_names {
                        order_scope.bind(&name);
                    }
                    for &(expression, _) in order_by {
                        self.reject_nested_aggregate(expression, false)?;
                        self.reject_dotted_alias_in_expression(expression, &order_scope, true, 0)?;
                        if self.aggregate_positions
                            && !projections_aggregate
                            && expression_contains_aggregate(self.arena, expression, 0)?
                        {
                            return Err(Error::InvalidClause(
                                "an aggregate function is not allowed in the root RETURN ORDER BY because that projection has no aggregate: compute the aggregate in a WITH and order by its alias, for example WITH p, count(p) AS c ORDER BY c RETURN p.name".to_string(),
                            ));
                        }
                        if only_projected
                            && self.expression_is_derivable(
                                expression,
                                projections,
                                &order_scope,
                                0,
                            )
                        {
                            // A RETURN DISTINCT/aggregating clause exposes only the
                            // names it projects, but `ORDER BY p.name` is accepted when
                            // `p.name` itself is a projected column (Neo4j evaluates
                            // the repeated expression, not the pre-RETURN variable),
                            // and so is a larger expression built from it.
                            continue;
                        }
                        self.validate_expr(
                            expression,
                            &order_scope,
                            Clause::RootOrderBy { only_projected },
                            last_with,
                            depth + 1,
                        )?;
                    }
                }
            }
        }

        Ok(())
    }

    /// Validates a `UNION` / `UNION ALL` set combination and returns its output
    /// column names.
    ///
    /// Every branch must be a complete query with a `RETURN`, return the same
    /// number of columns, and use the same column names in the same order as
    /// branch 1. Mixing `UNION` and `UNION ALL` in one chain is rejected because
    /// the Cypher engines do not accept it. The whole-union `ORDER BY` may only
    /// read the union's output column names.
    fn validate_union_statement(
        &self,
        handle: NodeHandle,
        parent: &Scope,
        depth: usize,
    ) -> Result<Vec<String>> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(Vec::new());
        }
        let node = self.arena.get(handle)?;
        let AstNode::UnionStatement {
            queries,
            all,
            order_by,
            ..
        } = node
        else {
            return Err(Error::AstInvariantViolation(
                "expected a UnionStatement node".to_string(),
            ));
        };
        if queries.len() < 2 {
            return Err(Error::InvalidClause(format!(
                "UNION requires at least 2 branches, but only {} branch(es) were provided; add another query with .union() or .union_all()",
                queries.len()
            )));
        }

        let mut expected: Option<Vec<UnionOutputName>> = None;
        let mut branches: Vec<Vec<UnionOutputName>> = Vec::new();
        for (index, &branch) in queries.iter().enumerate() {
            let branch_number = index + 1;
            let branch_columns = match self.arena.get(branch)? {
                AstNode::QueryStatement { .. } => {
                    self.validate_statement(branch, parent, depth + 1)?;
                    self.union_branch_columns(branch, branch_number)?
                }
                AstNode::UnionStatement {
                    all: nested_all, ..
                } => {
                    if *nested_all != *all {
                        return Err(Error::InvalidClause(
                            "UNION and UNION ALL cannot be mixed in one UNION chain; use the same operator for every branch".to_string(),
                        ));
                    }
                    self.validate_union_statement(branch, parent, depth + 1)?
                        .into_iter()
                        .map(|name| UnionOutputName {
                            name,
                            contains_literal: false,
                        })
                        .collect()
                }
                _ => {
                    return Err(Error::InvalidClause(format!(
                        "UNION branch {branch_number} is not a complete query statement; every UNION branch must be a query that ends with a RETURN clause"
                    )));
                }
            };
            branches.push(branch_columns.clone());

            let Some(expected_columns) = &expected else {
                expected = Some(branch_columns);
                continue;
            };
            if branch_columns.len() != expected_columns.len() {
                return Err(Error::InvalidClause(format!(
                    "UNION branch {branch_number} returns {} column(s), expected {} to match branch 1",
                    branch_columns.len(),
                    expected_columns.len()
                )));
            }
            for (column_index, (actual, wanted)) in branch_columns
                .iter()
                .zip(expected_columns.iter())
                .enumerate()
            {
                if actual.name != wanted.name {
                    return Err(Error::InvalidClause(format!(
                        "UNION branch {branch_number} column {} is '{}', expected '{}' to match branch 1; give every branch projection the same alias in the same order",
                        column_index + 1,
                        actual.name,
                        wanted.name
                    )));
                }
            }
        }

        let expected_columns = expected.unwrap_or_default();
        let mut seen_columns = HashSet::new();
        for column in &expected_columns {
            if !seen_columns.insert(column.name.as_str()) {
                return Err(Error::InvalidClause(format!(
                    "UNION branch 1 returns duplicate output column name '{}'; every union output column must have a unique name. Give the projections distinct aliases",
                    column.name
                )));
            }
        }
        for (index, columns) in branches.iter().enumerate() {
            for (column_index, column) in columns.iter().enumerate() {
                if column.contains_literal {
                    return Err(Error::InvalidClause(format!(
                        "UNION branch {} column {} `{}` needs an alias: a literal in a branch projection is compiled to a generated parameter, so the emitted column names differ between branches even when the expressions match. Add `AS <name>`",
                        index + 1,
                        column_index + 1,
                        column.name
                    )));
                }
            }
        }
        for &(expression, _) in order_by {
            self.reject_nested_aggregate(expression, false)?;
            if let AstNode::Identifier(name) = self.arena.get(expression)? {
                if !expected_columns.iter().any(|column| column.name == *name) {
                    return Err(Error::InvalidClause(format!(
                        "UNION ORDER BY cannot read '{name}': it is not one of the union output columns ({}); order by an output column name",
                        expected_columns
                            .iter()
                            .map(|column| column.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
                continue;
            }
            // A hand-built AST can still put a property or other expression in
            // a whole-union ORDER BY. The fluent builder and the spec consumer
            // reject that shape before this point; the emitter keeps its
            // dialect-specific refusal for a hand-built tree.
            for name in collect_expression_identifiers(self.arena, expression)? {
                if !expected_columns.iter().any(|column| column.name == name) {
                    return Err(Error::InvalidClause(format!(
                        "UNION ORDER BY cannot read '{name}': it is not one of the union output columns ({}); order by an output column name",
                        expected_columns
                            .iter()
                            .map(|column| column.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )));
                }
            }
        }
        Ok(expected_columns
            .into_iter()
            .map(|column| column.name)
            .collect())
    }

    /// Returns the output column names of one `UNION` branch.
    fn union_branch_columns(
        &self,
        branch: NodeHandle,
        branch_number: usize,
    ) -> Result<Vec<UnionOutputName>> {
        let Some(return_clause) = self.arena.get(branch)?.query_return_clause() else {
            return Err(Error::InvalidClause(format!(
                "UNION branch {branch_number} does not return any columns; every UNION branch must end with a RETURN clause"
            )));
        };
        let AstNode::ReturnClause { projections, .. } = self.arena.get(return_clause)? else {
            return Err(Error::AstInvariantViolation(
                "RETURN clause entry does not point at a ReturnClause".to_string(),
            ));
        };
        if projections.iter().any(|projection| projection.is_wildcard) {
            return Err(Error::InvalidClause(format!(
                "UNION branch {branch_number} cannot use RETURN *: every branch must name the same output columns in the same order, and `*` depends on the variables each branch happens to bind. Project the variables explicitly, for example RETURN p.name AS name"
            )));
        }
        let columns: Vec<UnionOutputName> = projections
            .iter()
            .filter(|projection| !self.projection_omitted(projection))
            .map(|projection| union_output_name(self.arena, projection))
            .collect::<Result<Vec<_>>>()?;
        if columns.is_empty() && !projections.is_empty() {
            return Err(Error::InvalidClause(format!(
                "UNION branch {branch_number} has no output columns after omitting dialect-adaptive selectin metadata projections"
            )));
        }
        Ok(columns)
    }

    /// Builds the scope a `CALL` subquery body sees: only its explicitly
    /// imported outer variables.
    fn call_subquery_scope(&self, outer: &Scope, import_variables: &[String]) -> Scope {
        let mut inner = Scope::empty(outer.valid_identifiers);
        for name in import_variables {
            inner.bind(name);
        }
        inner
    }

    /// Validates a `CALL` subquery body against its import-only scope and
    /// returns the output names it binds for later clauses.
    fn validate_call_subquery_body(
        &self,
        subquery: NodeHandle,
        inner: &Scope,
        depth: usize,
    ) -> Result<Vec<String>> {
        match self.arena.get(subquery)? {
            AstNode::QueryStatement { .. } => {
                self.validate_statement(subquery, inner, depth + 1)?;
                self.call_subquery_output_names(subquery)
            }
            AstNode::UnionStatement { .. } => {
                self.validate_union_statement(subquery, inner, depth + 1)
            }
            _ => Err(Error::InvalidClause(
                "a CALL subquery body must be a complete query statement ending with RETURN or a mutation; build it with a MATCH/CREATE and a RETURN or write clause".to_string(),
            )),
        }
    }

    /// Returns the names a `CALL` subquery body binds into the outer scope.
    ///
    /// A unit subquery (no RETURN) binds nothing. Every RETURN projection must
    /// be a variable/property projection or carry an alias, because the engines
    /// reject an unaliased expression in `CALL { ... RETURN ... }`.
    fn call_subquery_output_names(&self, subquery: NodeHandle) -> Result<Vec<String>> {
        let Some(return_clause) = self.arena.get(subquery)?.query_return_clause() else {
            // A unit subquery (write-only, no RETURN) binds no new names. That
            // is also the only shape a terminal batched subquery can have.
            return Ok(Vec::new());
        };
        let AstNode::ReturnClause { projections, .. } = self.arena.get(return_clause)? else {
            return Err(Error::AstInvariantViolation(
                "RETURN clause entry does not point at a ReturnClause".to_string(),
            ));
        };
        let mut names = Vec::with_capacity(projections.len());
        for (index, projection) in projections.iter().enumerate() {
            if self.projection_omitted(projection) {
                continue;
            }
            if projection.is_wildcard {
                return Err(Error::InvalidClause(format!(
                    "CALL subquery RETURN * is not supported (projection {index}): name every output column explicitly so the outer scope can bind it"
                )));
            }
            let name = projection_output_name(self.arena, projection).ok_or_else(|| {
                Error::InvalidClause(format!(
                    "CALL subquery RETURN projection {index} needs an alias: the engines require every expression in `CALL {{ ... RETURN ... }}` to be aliased with AS so the outer query can read it"
                ))
            })?;
            names.push(name);
        }
        Ok(names)
    }

    /// Returns the output columns of a `COLLECT` subquery body.
    fn subquery_output_columns(
        &self,
        subquery: NodeHandle,
        scope: &Scope,
        depth: usize,
    ) -> Result<Vec<String>> {
        match self.arena.get(subquery)? {
            AstNode::QueryStatement { .. } => {
                let Some(return_clause) = self.arena.get(subquery)?.query_return_clause() else {
                    return Ok(Vec::new());
                };
                let AstNode::ReturnClause { projections, .. } = self.arena.get(return_clause)?
                else {
                    return Err(Error::AstInvariantViolation(
                        "RETURN clause entry does not point at a ReturnClause".to_string(),
                    ));
                };
                if projections.iter().any(|projection| projection.is_wildcard) {
                    return Err(Error::InvalidClause(
                        "COLLECT subquery cannot use RETURN *: project exactly one column by name"
                            .to_string(),
                    ));
                }
                let visible_count = projections
                    .iter()
                    .filter(|projection| !self.projection_omitted(projection))
                    .count();
                Ok((0..visible_count)
                    .map(|index| format!("column{index}"))
                    .collect())
            }
            AstNode::UnionStatement { .. } => {
                self.validate_union_statement(subquery, scope, depth + 1)
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Returns whether a `COLLECT` subquery body contains a mutation.
    fn subquery_contains_mutation(&self, handle: NodeHandle, depth: usize) -> Result<bool> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(false);
        }
        match self.arena.get(handle)? {
            AstNode::QueryStatement { clauses, .. } => {
                for clause in clauses {
                    match clause {
                        QueryClause::Mutation(_) => return Ok(true),
                        QueryClause::CallSubquery(handle) => {
                            if let AstNode::CallSubquery { subquery, .. } =
                                self.arena.get(*handle)?
                                && self.subquery_contains_mutation(*subquery, depth + 1)?
                            {
                                return Ok(true);
                            }
                        }
                        _ => {}
                    }
                }
                Ok(false)
            }
            AstNode::UnionStatement { queries, .. } => {
                for &query in queries {
                    if self.subquery_contains_mutation(query, depth + 1)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn validate_match_clause(
        &self,
        handle: NodeHandle,
        scope: &mut Scope,
        depth: usize,
    ) -> Result<()> {
        let AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } = self.arena.get(handle)?
        else {
            return Ok(());
        };
        for &path in paths {
            let mut names = Vec::new();
            self.collect_path_names(path, &mut names, depth)?;
            let mut local = scope.clone();
            for name in &names {
                local.bind(name);
            }
            self.validate_path_predicates(path, &local, Clause::Match, None, depth)?;
            for name in &names {
                scope.bind(name);
            }
        }
        if let Some(where_clause) = where_clause {
            if self.aggregate_positions
                && expression_contains_aggregate(self.arena, *where_clause, 0)?
            {
                return Err(Error::InvalidClause(
                    AGGREGATE_IN_MATCH_WHERE_MESSAGE.to_string(),
                ));
            }
            self.validate_where(*where_clause, scope, Clause::Match, None, None, depth)?;
        }
        Ok(())
    }

    fn validate_mutation(
        &self,
        handle: NodeHandle,
        scope: &mut Scope,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        match self.arena.get(handle)? {
            AstNode::CreateClause { paths } => {
                for &path in paths {
                    self.reject_nested_aggregate(path, false)?;
                    let mut names = Vec::new();
                    self.collect_path_names(path, &mut names, depth)?;
                    let mut local = scope.clone();
                    for name in &names {
                        local.bind(name);
                    }
                    self.validate_path_predicates(
                        path,
                        &local,
                        Clause::Mutation,
                        last_with,
                        depth,
                    )?;
                    for name in &names {
                        scope.bind(name);
                    }
                }
            }
            AstNode::MergeClause {
                path,
                on_create_set,
                on_match_set,
            } => {
                self.reject_nested_aggregate(*path, false)?;
                let mut names = Vec::new();
                self.collect_path_names(*path, &mut names, depth)?;
                let mut local = scope.clone();
                for name in &names {
                    local.bind(name);
                }
                self.validate_path_predicates(*path, &local, Clause::Mutation, last_with, depth)?;
                for name in &names {
                    scope.bind(name);
                }
                for &item in on_create_set.iter().chain(on_match_set.iter()) {
                    self.validate_set_item(item, scope, last_with, depth)?;
                }
            }
            AstNode::SetClause { items } => {
                for &item in items {
                    self.validate_set_item(item, scope, last_with, depth)?;
                }
            }
            AstNode::SetLabels { .. } => {
                self.validate_set_item(handle, scope, last_with, depth)?;
            }
            AstNode::DeleteClause { targets, .. } => {
                for &target in targets {
                    self.reject_dotted_alias_in_expression(target, scope, true, 0)?;
                    self.validate_expr(target, scope, Clause::Mutation, last_with, depth + 1)?;
                }
            }
            AstNode::RemoveClause { items } => {
                for &item in items {
                    self.reject_dotted_alias_in_expression(item, scope, true, 0)?;
                    self.validate_expr(item, scope, Clause::Mutation, last_with, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_set_item(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        match self.arena.get(handle)? {
            AstNode::SetItem { target, value, .. } => {
                self.reject_dotted_alias_in_expression(*target, scope, true, 0)?;
                self.validate_expr(*target, scope, Clause::Mutation, last_with, depth + 1)?;
                self.reject_nested_aggregate(*value, false)?;
                self.reject_dotted_alias_in_expression(*value, scope, true, 0)?;
                self.validate_expr(*value, scope, Clause::Mutation, last_with, depth + 1)
            }
            AstNode::SetLabels { variable, .. } => {
                self.ensure_in_scope(variable, scope, Clause::Mutation, last_with)
            }
            _ => Ok(()),
        }
    }

    fn validate_where(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
        projections: Option<&[ProjectionItem]>,
        depth: usize,
    ) -> Result<()> {
        let predicate = if let AstNode::WhereClause { root_predicate } = self.arena.get(handle)? {
            *root_predicate
        } else {
            handle
        };
        self.reject_dotted_alias_in_expression(predicate, scope, true, 0)?;
        if let Some(projections) = projections
            && self.expression_is_derivable(predicate, projections, scope, 0)
        {
            return Ok(());
        }
        self.validate_expr(predicate, scope, clause, last_with, depth + 1)
    }

    /// Rejects an aggregate nested inside another aggregate's expression.
    ///
    /// `inside_aggregate` starts true for a typed projection aggregate, whose
    /// outer aggregate is implicit. Sibling aggregates are not nested; an
    /// aggregate in another aggregate's argument is.
    fn reject_nested_aggregate(&self, handle: NodeHandle, inside_aggregate: bool) -> Result<()> {
        if expression_has_nested_aggregate(self.arena, handle, inside_aggregate, 0)? {
            return Err(Error::InvalidClause(NESTED_AGGREGATE_MESSAGE.to_string()));
        }
        Ok(())
    }

    fn validate_projection_item(
        &self,
        item: &ProjectionItem,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        if item.is_wildcard {
            // The structural wildcard checks (first item, no alias, no
            // aggregation) run in `QueryBuilder` even when scope validation is
            // skipped, and the emitters repeat them before writing any text.
            return Ok(());
        }
        self.reject_nested_aggregate(item.expression, item.aggregation.is_some())?;
        self.reject_dotted_alias_in_expression(item.expression, scope, true, 0)?;
        self.validate_expr(item.expression, scope, clause, last_with, depth + 1)
    }

    fn validate_subquery_node(
        &self,
        handle: NodeHandle,
        parent: &Scope,
        depth: usize,
    ) -> Result<()> {
        match self.arena.get(handle)? {
            AstNode::QueryStatement { .. } => self.validate_statement(handle, parent, depth + 1),
            AstNode::UnionStatement { .. } => {
                self.validate_union_statement(handle, parent, depth + 1)?;
                Ok(())
            }
            AstNode::MatchClause { .. } => {
                let mut scope = parent.clone();
                self.validate_match_clause(handle, &mut scope, depth + 1)
            }
            AstNode::ProcedureCall { arguments, .. } => {
                // A standalone `CALL` root has no preceding clause, so its
                // arguments can only be literals or parameters.
                for &argument in arguments {
                    self.reject_dotted_alias_in_expression(argument, parent, false, 0)?;
                    self.validate_expr(argument, parent, Clause::ProcedureCall, None, depth + 1)?;
                }
                Ok(())
            }
            AstNode::NodePattern { .. }
            | AstNode::EdgePattern { .. }
            | AstNode::PathChain { .. } => {
                let mut names = Vec::new();
                self.collect_path_names(handle, &mut names, depth + 1)?;
                let mut local = parent.clone();
                for name in &names {
                    local.bind(name);
                }
                self.validate_path_predicates(handle, &local, Clause::Match, None, depth + 1)
            }
            _ => Ok(()),
        }
    }

    /// Rejects a bound dotted projection alias used anywhere except as a bare
    /// reference. Emitters cannot quote a dotted alias consistently inside
    /// arithmetic, function-call, list, map or CASE expressions on every
    /// dialect, so those positions are refused at compile time while a bare
    /// identifier reference keeps working.
    ///
    /// `allow_bare_root` is true when the whole expression may be a single
    /// dotted alias (a projection, WHERE predicate, ORDER BY entry or assignment
    /// value) and false for a function or procedure argument, which is always
    /// part of a larger expression.
    fn reject_dotted_alias_in_expression(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        allow_bare_root: bool,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        let node = self.arena.get(handle)?;
        if allow_bare_root && matches!(node, AstNode::Identifier(_)) {
            return Ok(());
        }
        match node {
            AstNode::Identifier(name) => {
                if name.contains('.') && scope.contains(name) {
                    return Err(Error::InvalidClause(format!(
                        "dotted alias '{name}' can only be used as a bare reference, not inside an expression; rename it with a plain alias or compute the expression in an earlier WITH"
                    )));
                }
                Ok(())
            }
            AstNode::PropertyAccess { target, property } => {
                if property.is_empty() {
                    return Ok(());
                }
                self.reject_dotted_alias_in_expression(*target, scope, false, depth + 1)
            }
            AstNode::BinaryExpression { left, right, .. } => {
                self.reject_dotted_alias_in_expression(*left, scope, false, depth + 1)?;
                self.reject_dotted_alias_in_expression(*right, scope, false, depth + 1)
            }
            AstNode::UnaryExpression { operand, .. } => {
                self.reject_dotted_alias_in_expression(*operand, scope, false, depth + 1)
            }
            AstNode::FunctionCall { arguments, .. } => {
                for &argument in arguments {
                    self.reject_dotted_alias_in_expression(argument, scope, false, depth + 1)?;
                }
                Ok(())
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                if let Some(operand) = operand {
                    self.reject_dotted_alias_in_expression(*operand, scope, false, depth + 1)?;
                }
                for &(when, then) in when_then_branches {
                    self.reject_dotted_alias_in_expression(when, scope, false, depth + 1)?;
                    self.reject_dotted_alias_in_expression(then, scope, false, depth + 1)?;
                }
                if let Some(else_branch) = else_branch {
                    self.reject_dotted_alias_in_expression(*else_branch, scope, false, depth + 1)?;
                }
                Ok(())
            }
            AstNode::ListLiteral(items) => {
                for &item in items {
                    self.reject_dotted_alias_in_expression(item, scope, false, depth + 1)?;
                }
                Ok(())
            }
            AstNode::MapLiteral(entries) => {
                for (_, value) in entries {
                    self.reject_dotted_alias_in_expression(*value, scope, false, depth + 1)?;
                }
                Ok(())
            }
            AstNode::MapProjection { target, elements } => {
                self.reject_dotted_alias_in_expression(*target, scope, false, depth + 1)?;
                for element in elements {
                    if let MapProjectionElement::Entry { expression, .. } = element {
                        self.reject_dotted_alias_in_expression(
                            *expression,
                            scope,
                            false,
                            depth + 1,
                        )?;
                    }
                }
                Ok(())
            }
            AstNode::ListComprehension {
                list_expression,
                where_filter,
                map_expression,
                ..
            } => {
                self.reject_dotted_alias_in_expression(*list_expression, scope, false, depth + 1)?;
                if let Some(where_filter) = where_filter {
                    self.reject_dotted_alias_in_expression(*where_filter, scope, false, depth + 1)?;
                }
                if let Some(map_expression) = map_expression {
                    self.reject_dotted_alias_in_expression(
                        *map_expression,
                        scope,
                        false,
                        depth + 1,
                    )?;
                }
                Ok(())
            }
            AstNode::PatternComprehension {
                path,
                where_filter,
                projection,
            } => {
                self.reject_dotted_alias_in_expression(*path, scope, false, depth + 1)?;
                if let Some(where_filter) = where_filter {
                    self.reject_dotted_alias_in_expression(*where_filter, scope, false, depth + 1)?;
                }
                self.reject_dotted_alias_in_expression(*projection, scope, false, depth + 1)
            }
            AstNode::WhereClause { root_predicate } => self.reject_dotted_alias_in_expression(
                *root_predicate,
                scope,
                allow_bare_root,
                depth + 1,
            ),
            AstNode::LabelPredicate { variable, .. } => {
                if variable.contains('.') && scope.contains(variable) {
                    return Err(Error::InvalidClause(format!(
                        "dotted alias '{variable}' can only be used as a bare reference, not inside an expression; rename it with a plain alias or compute the expression in an earlier WITH"
                    )));
                }
                Ok(())
            }
            // Subquery bodies are separate statements validated by their own
            // scope walk, so a dotted alias inside one is checked there.
            AstNode::ExistsSubquery { .. }
            | AstNode::CountSubquery { .. }
            | AstNode::CollectSubquery { .. } => Ok(()),
            _ => Ok(()),
        }
    }

    fn validate_expr(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        match self.arena.get(handle)? {
            AstNode::Identifier(name) => self.ensure_in_scope(name, scope, clause, last_with),
            AstNode::LabelPredicate { variable, .. } => {
                self.ensure_in_scope(variable, scope, clause, last_with)
            }
            AstNode::PropertyAccess { target, property } => {
                // `field(var, "")` renders as the bare variable and is also the
                // shape a raw projection string such as `return_("name")`
                // produces. Such a spelling may refer to something the checker
                // cannot see, so it is left to the identifier validator.
                if property.is_empty() {
                    return Ok(());
                }
                self.validate_expr(*target, scope, clause, last_with, depth + 1)
            }
            AstNode::BinaryExpression { left, right, .. } => {
                self.validate_expr(*left, scope, clause, last_with, depth + 1)?;
                self.validate_expr(*right, scope, clause, last_with, depth + 1)
            }
            AstNode::UnaryExpression { operand, .. } => {
                self.validate_expr(*operand, scope, clause, last_with, depth + 1)
            }
            AstNode::FunctionCall { arguments, .. } => {
                for &argument in arguments {
                    // A bare identifier is the shape `ident("name")` and raw
                    // path-function arguments produce (for example
                    // `fn.nodes(path_var)`); the checker cannot know whether
                    // the caller binds it elsewhere, so never reject it.
                    if matches!(self.arena.get(argument)?, AstNode::Identifier(_)) {
                        continue;
                    }
                    self.validate_expr(argument, scope, clause, last_with, depth + 1)?;
                }
                Ok(())
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                if let Some(operand) = operand {
                    self.validate_expr(*operand, scope, clause, last_with, depth + 1)?;
                }
                for (when, then) in when_then_branches {
                    self.validate_expr(*when, scope, clause, last_with, depth + 1)?;
                    self.validate_expr(*then, scope, clause, last_with, depth + 1)?;
                }
                if let Some(else_branch) = else_branch {
                    self.validate_expr(*else_branch, scope, clause, last_with, depth + 1)?;
                }
                Ok(())
            }
            AstNode::ListComprehension {
                variable,
                list_expression,
                where_filter,
                map_expression,
            } => {
                self.validate_expr(*list_expression, scope, clause, last_with, depth + 1)?;
                let mut local = scope.clone();
                local.bind(variable);
                if let Some(where_filter) = where_filter {
                    self.validate_expr(*where_filter, &local, clause, last_with, depth + 1)?;
                }
                if let Some(map_expression) = map_expression {
                    self.validate_expr(*map_expression, &local, clause, last_with, depth + 1)?;
                }
                Ok(())
            }
            AstNode::PatternComprehension {
                path,
                where_filter,
                projection,
            } => {
                // The path is a pattern, not a subquery: its variables are
                // local to the comprehension and its own predicates were
                // already part of the path. Only the filter and projection
                // need checking here.
                let mut local = scope.clone();
                let mut names = Vec::new();
                self.collect_path_names(*path, &mut names, depth + 1)?;
                for name in &names {
                    local.bind(name);
                }
                if let Some(where_filter) = where_filter {
                    self.validate_expr(*where_filter, &local, clause, last_with, depth + 1)?;
                }
                self.validate_expr(*projection, &local, clause, last_with, depth + 1)
            }
            AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
                self.validate_subquery_node(*subquery, scope, depth + 1)
            }
            AstNode::CollectSubquery { subquery } => {
                if self.subquery_contains_mutation(*subquery, depth + 1)? {
                    return Err(Error::InvalidClause(
                        "COLLECT subqueries cannot contain mutations; a COLLECT subquery is a read-only expression, so move the write out of it or use a CALL subquery instead".to_string(),
                    ));
                }
                self.validate_subquery_node(*subquery, scope, depth + 1)?;
                let columns = self.subquery_output_columns(*subquery, scope, depth + 1)?;
                if columns.len() != 1 {
                    return Err(Error::InvalidClause(format!(
                        "COLLECT subquery must return exactly 1 column, got {}; end the subquery with a single RETURN projection",
                        columns.len()
                    )));
                }
                Ok(())
            }
            AstNode::ListLiteral(items) => {
                for &item in items {
                    self.validate_expr(item, scope, clause, last_with, depth + 1)?;
                }
                Ok(())
            }
            AstNode::MapLiteral(entries) => {
                crate::emitters::validate_map_literal_structure(entries)?;
                for (_, value) in entries {
                    self.validate_expr(*value, scope, clause, last_with, depth + 1)?;
                }
                Ok(())
            }
            AstNode::MapProjection { target, elements } => {
                crate::emitters::validate_map_projection_structure(elements)?;
                if !crate::emitters::is_map_projection_target(self.arena, *target)? {
                    return Err(Error::InvalidClause(
                        "Invalid map projection target: a map projection must target a bound variable (a node, a relationship, or a WITH/UNWIND-bound value); select the value with an identifier such as `p` instead of a property, literal or other expression".to_string(),
                    ));
                }
                self.validate_expr(*target, scope, clause, last_with, depth + 1)?;
                for element in elements {
                    match element {
                        MapProjectionElement::Entry { expression, .. } => {
                            self.validate_expr(*expression, scope, clause, last_with, depth + 1)?;
                        }
                        MapProjectionElement::Property(_) | MapProjectionElement::AllProperties => {
                        }
                    }
                }
                Ok(())
            }
            AstNode::WhereClause { root_predicate } => {
                self.validate_expr(*root_predicate, scope, clause, last_with, depth + 1)
            }
            AstNode::Literal(value) => value.validate().map_err(Error::InvalidClause),
            AstNode::QueryStatement { .. } => self.validate_statement(handle, scope, depth + 1),
            AstNode::UnionStatement { .. } => {
                self.validate_union_statement(handle, scope, depth + 1)?;
                Ok(())
            }
            AstNode::MatchClause { .. } => self.validate_subquery_node(handle, scope, depth + 1),
            // Literals, parameters and structural nodes never need a binding.
            _ => Ok(()),
        }
    }

    /// Collects every variable a path binds, including destination nodes under
    /// edge patterns and nested match/statement paths.
    fn collect_path_names(
        &self,
        handle: NodeHandle,
        names: &mut Vec<String>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        names.extend(collect_bound_path_names(self.arena, handle)?);
        Ok(())
    }

    /// Validates the inline property predicates on a path.
    ///
    /// A property map predicate is `var.prop = value` (or `prop = value` on an
    /// anonymous node, where the left side is the property key, not a
    /// variable), so only the right-hand side is a variable reference.
    fn validate_path_predicates(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        if depth > MAX_SCOPE_DEPTH {
            return Ok(());
        }
        match self.arena.get(handle)? {
            AstNode::NodePattern { predicates, .. } => {
                for &predicate in predicates {
                    self.validate_pattern_predicate(
                        predicate,
                        scope,
                        clause,
                        last_with,
                        depth + 1,
                    )?;
                }
            }
            AstNode::EdgePattern {
                predicates,
                target_node,
                ..
            } => {
                for &predicate in predicates {
                    self.validate_pattern_predicate(
                        predicate,
                        scope,
                        clause,
                        last_with,
                        depth + 1,
                    )?;
                }
                self.validate_path_predicates(*target_node, scope, clause, last_with, depth + 1)?;
            }
            AstNode::PathChain {
                start_node, edges, ..
            } => {
                self.validate_path_predicates(*start_node, scope, clause, last_with, depth + 1)?;
                for &edge in edges {
                    self.validate_path_predicates(edge, scope, clause, last_with, depth + 1)?;
                }
            }
            AstNode::MatchClause { paths, .. } => {
                for &path in paths {
                    self.validate_path_predicates(path, scope, clause, last_with, depth + 1)?;
                }
            }
            AstNode::QueryStatement { clauses, .. } => {
                for clause_entry in clauses {
                    if let QueryClause::Match(match_clause) = clause_entry {
                        self.validate_path_predicates(
                            *match_clause,
                            scope,
                            clause,
                            last_with,
                            depth + 1,
                        )?;
                    }
                }
            }
            AstNode::UnionStatement { queries, .. } => {
                for &query in queries {
                    self.validate_path_predicates(query, scope, clause, last_with, depth + 1)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn validate_pattern_predicate(
        &self,
        handle: NodeHandle,
        scope: &Scope,
        clause: Clause,
        last_with: Option<usize>,
        depth: usize,
    ) -> Result<()> {
        if let AstNode::BinaryExpression { right, .. } = self.arena.get(handle)? {
            self.reject_dotted_alias_in_expression(*right, scope, false, 0)?;
            self.validate_expr(*right, scope, clause, last_with, depth + 1)
        } else {
            self.reject_dotted_alias_in_expression(handle, scope, false, 0)?;
            self.validate_expr(handle, scope, clause, last_with, depth + 1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::QueryBuilder;
    use crate::error::ErrorCode;

    fn built(builder: QueryBuilder) -> Result<(QueryAstArena, NodeHandle)> {
        builder.try_build()
    }

    fn assert_accepted(builder: QueryBuilder) {
        let (arena, root) = built(builder).expect("query should compile");
        assert!(validate_query_scope(&arena, root).is_ok());
    }

    fn assert_rejected(builder: QueryBuilder, variable: &str, clause: &str) {
        let error = match built(builder) {
            Err(error) => error,
            Ok((arena, root)) => {
                validate_query_scope(&arena, root).expect_err("query should be rejected")
            }
        };
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains(&format!("variable '{variable}'")),
            "message should name the variable: {message}"
        );
        assert!(
            message.contains(clause),
            "message should name the clause {clause:?}: {message}"
        );
    }

    fn person_match() -> QueryBuilder {
        let mut builder = QueryBuilder::new();
        builder.r#match().node(Some("p"), vec!["Person"]);
        builder
    }

    fn union_branch(alias: &str) -> QueryBuilder {
        let mut builder = person_match();
        builder.field("p", "name", Some(alias));
        builder
    }

    fn union_error(mut left: QueryBuilder, right: QueryBuilder) -> Error {
        left.union(right);
        match built(left) {
            Err(error) => error,
            Ok((arena, root)) => {
                validate_query_scope(&arena, root).expect_err("union should be rejected")
            }
        }
    }

    #[test]
    fn union_accepts_matching_column_names() {
        let mut builder = union_branch("name");
        builder.union(union_branch("name"));
        let (arena, root) = built(builder).expect("union should build");
        validate_query_scope(&arena, root).expect("matching branches should pass");
    }

    #[test]
    fn union_rejects_a_branch_without_a_return() {
        let error = union_error(person_match(), union_branch("name"));
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION branch 1 does not return any columns"),
            "message should name the branch and the missing RETURN: {message}"
        );
    }

    #[test]
    fn union_rejects_arity_mismatch() {
        let mut right = union_branch("name");
        right.field("p", "age", Some("name"));
        let error = union_error(union_branch("name"), right);
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION branch 2 returns 2 column(s), expected 1"),
            "message should name the branch and arity: {message}"
        );
    }

    #[test]
    fn union_rejects_column_name_mismatch() {
        let error = union_error(union_branch("name"), union_branch("label"));
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION branch 2 column 1 is 'label', expected 'name'"),
            "message should name the branch, column and both names: {message}"
        );
    }

    #[test]
    fn union_rejects_mixed_union_and_union_all() {
        let mut builder = union_branch("name");
        builder.union(union_branch("name"));
        builder.union_all(union_branch("name"));
        let error = built(builder).expect_err("mixed operators should be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION and UNION ALL cannot be mixed"),
            "message should explain the mixed operators: {message}"
        );
    }

    #[test]
    fn union_rejects_fewer_than_two_branches() {
        let (mut arena, branch) = {
            let mut single = person_match();
            single.field("p", "name", None::<String>);
            single.build()
        };
        let root = arena.alloc(AstNode::UnionStatement {
            execution_mode: crate::ast::ExecutionMode::Normal,
            queries: vec![branch],
            all: false,
            order_by: Vec::new(),
            skip: None,
            limit: None,
        });
        let error = validate_query_scope(&arena, root).expect_err("one branch should be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION requires at least 2 branches"),
            "message should explain the branch minimum: {message}"
        );
    }

    #[test]
    fn union_outer_order_by_must_use_an_output_column() {
        let mut builder = union_branch("name");
        builder.union(union_branch("name"));
        let missing = builder.ident("missing");
        builder.order_by(missing, true);
        let error = built(builder).expect_err("unknown order column should be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        let message = error.to_string();
        assert!(
            message.contains("UNION ORDER BY cannot read 'missing'") && message.contains("name"),
            "message should name the unknown column and the output columns: {message}"
        );
    }

    #[test]
    fn union_accepts_outer_order_by_on_an_output_column() {
        let mut builder = union_branch("name");
        builder.union(union_branch("name"));
        let output = builder.ident("name");
        builder.order_by(output, true);
        let (arena, root) = built(builder).expect("union should build");
        validate_query_scope(&arena, root).expect("order by an output column should pass");
    }

    #[test]
    fn with_where_may_read_a_pre_with_name() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.where_gt("p", "age", 1);
        builder.r#return().field("name", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn with_order_by_may_read_a_pre_with_name() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.order_by_property("p", "age", true);
        builder.r#return().field("name", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn with_replaces_scope_with_projected_names() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.r#return().field("p", "name", Some("name"));
        assert_rejected(builder, "p", "RETURN");
    }

    #[test]
    fn return_cannot_read_an_unbound_variable() {
        let mut builder = person_match();
        builder.r#return().field("q", "name", None::<String>);
        assert_rejected(builder, "q", "RETURN");
    }

    #[test]
    fn distinct_with_order_by_sees_only_projected_names() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.distinct(true);
        builder.order_by_property("p", "age", true);
        builder.r#return().field("p", "name", Some("name"));
        assert_rejected(builder, "p", "WITH clause 1 ORDER BY");
    }

    #[test]
    fn aggregate_function_calls_are_aggregations_in_a_with_split() {
        for name in [
            "count",
            "count_distinct",
            "sum",
            "avg",
            "min",
            "max",
            "collect",
            "collect_list",
            "stdev_samp",
            "percentile_disc",
            "COUNT",
        ] {
            let mut builder = person_match();
            builder.r#with();
            let target = builder.ident("p");
            let call = builder.function(name, vec![target]);
            builder.select_expr(call, Some("c"));
            let alias = builder.ident("c");
            let zero = builder.literal(0i64);
            let predicate = builder.binary_expr(alias, crate::ast::BinaryOp::Gt, zero);
            builder.where_expr(predicate);
            builder.order_by_property("p", "age", true);
            builder.r#return().field("c", "", None::<String>);
            let error = match built(builder) {
                Err(error) => error,
                Ok((arena, root)) => {
                    validate_query_scope(&arena, root).expect_err("query should be rejected")
                }
            };
            assert_eq!(error.code(), ErrorCode::InvalidClause);
            let message = error.to_string();
            assert!(
                message.contains("WITH clause 1 ORDER BY"),
                "message should name the WITH ORDER BY clause: {message}"
            );
        }
    }

    #[test]
    fn aggregate_function_calls_are_aggregations_in_a_root_return() {
        for name in ["count", "sum", "avg", "min", "max", "collect"] {
            let mut builder = person_match();
            builder.r#return();
            let target = builder.ident("p");
            let call = builder.function(name, vec![target]);
            builder.select_expr(call, Some("c"));
            builder.order_by_property("p", "age", true);
            assert_rejected(builder, "p", "root ORDER BY");
        }
    }

    #[test]
    fn aggregating_with_where_sees_only_projected_names() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        let target = builder.ident("p");
        builder.select_aggregate(target, crate::ast::AggregationFunc::Count, Some("c"));
        builder.where_gt("p", "age", 1);
        builder.r#return().field("p", "name", Some("name"));
        assert_rejected(builder, "p", "WITH clause 1 WHERE");
    }

    #[test]
    fn bare_variable_with_keeps_the_variable() {
        let mut builder = person_match();
        builder.r#with().field("p", "", None::<String>);
        builder.r#return().field("p", "name", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn match_after_with_accepts_a_projected_name() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.r#match().node(Some("q"), vec!["Person"]);
        builder.r#return().field("name", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn match_after_with_rejects_a_dropped_match_variable() {
        let mut builder = person_match();
        builder.r#match().node(Some("q"), vec!["Person"]);
        builder.r#with().field("p", "name", Some("name"));
        builder.r#match().node(Some("r"), vec!["Person"]);
        builder.where_gt("q", "age", 1);
        builder.r#return().field("name", "", None::<String>);
        assert_rejected(builder, "q", "MATCH");
    }

    #[test]
    fn aggregating_with_exposes_only_projected_names_to_the_next_stage() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        let target = builder.ident("p");
        builder.select_aggregate(target, crate::ast::AggregationFunc::Count, Some("c"));
        builder.r#match().node(Some("q"), vec!["Person"]);
        builder.where_gt("p", "age", 1);
        builder.r#return().field("name", "", None::<String>);
        assert_rejected(builder, "p", "MATCH");
    }

    #[test]
    fn distinct_with_exposes_only_projected_names_to_the_next_stage() {
        let mut builder = person_match();
        builder.r#with().field("p", "name", Some("name"));
        builder.distinct(true);
        builder.r#match().node(Some("q"), vec!["Person"]);
        builder.where_gt("p", "age", 1);
        builder.r#return().field("name", "", None::<String>);
        assert_rejected(builder, "p", "MATCH");
    }

    #[test]
    fn mutation_after_with_rejects_a_dropped_match_variable() {
        let mut builder = person_match();
        builder.r#match().node(Some("q"), vec!["Person"]);
        builder.r#with().field("p", "name", Some("name"));
        builder.set_property("q", "age", 30);
        builder.r#return().field("p", "name", Some("name"));
        assert_rejected(builder, "q", "mutation");
    }

    #[test]
    fn mutation_after_with_accepts_a_projected_name() {
        let mut builder = person_match();
        builder.r#with().field("p", "", None::<String>);
        builder.set_property("p", "age", 30);
        builder.r#return().field("p", "name", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn set_labels_requires_a_bound_target_variable() {
        let mut arena = QueryAstArena::new();
        let set_labels = arena.alloc(AstNode::SetLabels {
            variable: "missing".to_string(),
            labels: vec!["Person".to_string()],
        });
        let root = arena.alloc(AstNode::QueryStatement {
            execution_mode: crate::ast::ExecutionMode::Normal,
            clauses: vec![crate::ast::QueryClause::Mutation(set_labels)],
        });
        let error = validate_query_scope(&arena, root).expect_err("target must be bound");
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        assert!(error.to_string().contains("missing"), "{error}");
    }

    #[test]
    fn set_labels_accepts_a_variable_created_by_create() {
        let mut arena = QueryAstArena::new();
        let node = arena.alloc(AstNode::NodePattern {
            variable: Some("n".to_string()),
            label_expression: None,
            predicates: Vec::new(),
        });
        let create = arena.alloc(AstNode::CreateClause { paths: vec![node] });
        let set_labels = arena.alloc(AstNode::SetLabels {
            variable: "n".to_string(),
            labels: vec!["Person".to_string()],
        });
        let root = arena.alloc(AstNode::QueryStatement {
            execution_mode: crate::ast::ExecutionMode::Normal,
            clauses: vec![
                crate::ast::QueryClause::Mutation(create),
                crate::ast::QueryClause::Mutation(set_labels),
            ],
        });
        assert!(validate_query_scope(&arena, root).is_ok());
    }

    #[test]
    fn variables_created_by_create_are_in_scope_for_return() {
        let mut builder = QueryBuilder::new();
        builder.create().node(Some("n"), vec!["Person"]);
        builder.r#return().field("n", "name", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn root_order_by_sees_return_projections() {
        let mut builder = person_match();
        builder.r#return().field("p", "name", Some("name"));
        let projected = builder.ident("name");
        builder.order_by(projected, true);
        assert_accepted(builder);
    }

    #[test]
    fn distinct_return_order_by_accepts_a_projected_expression() {
        let mut builder = person_match();
        builder.r#return().field("p", "name", Some("name"));
        builder.distinct(true);
        builder.order_by_property("p", "name", true);
        assert_accepted(builder);
    }

    #[test]
    fn distinct_return_order_by_accepts_a_projected_subexpression() {
        let mut builder = person_match();
        builder.r#return().field("p", "city", None::<String>);
        builder.distinct(true);
        let city = builder.prop("p", "city");
        let one = builder.literal(1);
        let expression = builder.binary_expr(city, crate::ast::BinaryOp::Add, one);
        builder.order_by(expression, true);
        assert_accepted(builder);
    }

    #[test]
    fn aggregating_return_order_by_accepts_a_repeated_aggregation() {
        let mut builder = person_match();
        let target = builder.ident("p");
        builder.select_aggregate(target, crate::ast::AggregationFunc::Count, Some("c"));
        let argument = builder.ident("p");
        let repeated = builder.function("count", vec![argument]);
        builder.order_by(repeated, true);
        assert_accepted(builder);
    }

    #[test]
    fn distinct_with_order_by_accepts_a_projected_expression() {
        let mut builder = person_match();
        builder.r#with().field("p", "city", Some("city"));
        builder.distinct(true);
        builder.order_by_property("p", "city", true);
        builder.r#return().field("city", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn distinct_with_where_accepts_a_projected_expression() {
        let mut builder = person_match();
        builder.r#with().field("p", "city", Some("city"));
        builder.distinct(true);
        let city = builder.prop("p", "city");
        let predicate = builder.is_not_null_expr(city);
        builder.where_expr(predicate);
        builder.r#return().field("city", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn distinct_return_order_by_rejects_a_partly_unprojected_subexpression() {
        let mut builder = person_match();
        builder.r#return().field("p", "city", None::<String>);
        builder.distinct(true);
        let city = builder.prop("p", "city");
        let age = builder.prop("p", "age");
        let expression = builder.binary_expr(city, crate::ast::BinaryOp::Add, age);
        builder.order_by(expression, true);
        assert_rejected(builder, "p", "root ORDER BY");
    }

    #[test]
    fn raw_projection_strings_are_not_rejected() {
        let mut builder = person_match();
        builder.r#return().field("name", "", Some("n"));
        assert_accepted(builder);
    }

    #[test]
    fn bare_identifiers_in_function_arguments_are_not_rejected() {
        let mut builder = person_match();
        let path = builder.ident("p_path");
        let call = builder.function("nodes", vec![path]);
        builder.select_expr(call, Some("nodes"));
        builder.r#return();
        assert_accepted(builder);
    }

    #[test]
    fn distinct_return_order_by_sees_only_projected_names() {
        let mut builder = person_match();
        builder.r#return().field("p", "name", Some("name"));
        builder.distinct(true);
        builder.order_by_property("p", "age", true);
        assert_rejected(builder, "p", "root ORDER BY");
    }

    #[test]
    fn linear_filter_cannot_read_a_later_let() {
        let mut builder = person_match();
        let limit = builder.ident("limit");
        let zero = builder.literal(0);
        let predicate = builder.binary_expr(limit, crate::ast::BinaryOp::Gt, zero);
        builder.filter_(predicate);
        let one = builder.literal(1);
        builder.let_("limit", one);
        builder.r#return().field("p", "name", None::<String>);
        assert_rejected(builder, "limit", "linear FILTER");
    }

    #[test]
    fn linear_let_binds_from_its_own_entry_onward() {
        let mut builder = person_match();
        let one = builder.literal(1);
        builder.let_("limit", one);
        let limit = builder.ident("limit");
        let zero = builder.literal(0);
        let predicate = builder.binary_expr(limit, crate::ast::BinaryOp::Gt, zero);
        builder.filter_(predicate);
        builder.r#return().field("p", "name", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn list_comprehension_variable_is_local() {
        let mut builder = person_match();
        let source = builder.ident("p");
        let item = builder.ident("x");
        let list = builder.list_comprehension("x", source, None, Some(item));
        builder.select_expr(list, Some("items"));
        builder.r#return();
        assert_accepted(builder);
    }

    #[test]
    fn pattern_comprehension_variable_does_not_leak() {
        let mut builder = person_match();
        let friend = builder.subquery(|q| {
            q.r#match()
                .node_var("p")
                .to_types(vec!["KNOWS"])
                .node(Some("friend"), vec!["Person"]);
        });
        let projected = builder.ident("friend");
        let comprehension = builder.pattern_comprehension(friend, None, projected);
        builder.select_expr(comprehension, Some("friends"));
        builder.r#return();
        assert_accepted(builder);

        let mut builder = person_match();
        let friend = builder.subquery(|q| {
            q.r#match()
                .node_var("p")
                .to_types(vec!["KNOWS"])
                .node(Some("friend"), vec!["Person"]);
        });
        let projected = builder.ident("friend");
        let comprehension = builder.pattern_comprehension(friend, None, projected);
        builder.select_expr(comprehension, Some("friends"));
        builder.r#return();
        let leaked = builder.ident("friend");
        builder.order_by(leaked, true);
        assert_rejected(builder, "friend", "root ORDER BY");
    }

    #[test]
    fn exists_subquery_can_read_outer_variables() {
        let mut builder = person_match();
        let subquery = builder.subquery(|q| {
            q.r#match().node(Some("q"), vec!["Person"]);
            let left = q.prop("q", "name");
            let right = q.prop("p", "name");
            let predicate = q.binary_expr(left, crate::ast::BinaryOp::Eq, right);
            q.where_expr(predicate);
        });
        let exists = builder.exists_subquery(subquery);
        builder.where_expr(exists);
        builder.r#return().field("p", "name", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn exists_subquery_variables_do_not_leak() {
        let mut builder = person_match();
        let subquery = builder.subquery(|q| {
            q.r#match().node(Some("q"), vec!["Person"]);
            q.r#return().field("q", "name", None::<String>);
        });
        let exists = builder.exists_subquery(subquery);
        builder.where_expr(exists);
        builder.r#return().field("q", "name", None::<String>);
        assert_rejected(builder, "q", "RETURN");
    }

    #[test]
    fn parameters_and_literals_are_always_in_scope() {
        let mut builder = person_match();
        let age = builder.prop("p", "age");
        let minimum = builder.param("min_age");
        let predicate = builder.binary_expr(age, crate::ast::BinaryOp::Gt, minimum);
        builder.where_expr(predicate);
        let one = builder.literal(1);
        builder.select_expr(one, Some("one"));
        builder.r#return();
        assert_accepted(builder);
    }

    #[test]
    fn opaque_identifiers_are_never_rejected() {
        let mut builder = person_match();
        builder.r#return().field("*", "", None::<String>);
        assert_accepted(builder);
    }

    #[test]
    fn duplicate_return_clause_is_an_ast_invariant_violation() {
        let mut builder = person_match();
        builder.r#return().field("p", "name", None::<String>);
        let (mut arena, root) = builder.build();
        let return_handle = arena.get(root).unwrap().query_return_clause().unwrap();
        if let AstNode::QueryStatement { clauses, .. } = arena.get_mut(root).unwrap() {
            clauses.push(QueryClause::Return(return_handle));
        }

        let error = validate_query_scope(&arena, root).unwrap_err();
        assert!(
            matches!(error, Error::AstInvariantViolation(_)),
            "{error:?}"
        );
        assert!(
            error.to_string().contains("more than one RETURN"),
            "{error}"
        );
    }

    #[test]
    fn duplicate_load_csv_clause_is_an_invalid_clause() {
        let mut builder = QueryBuilder::new();
        builder.load_csv("file:///data.csv", true, "row");
        builder.r#return().field("row", "name", None::<String>);
        let (mut arena, root) = builder.build();
        let load_handle = arena.get(root).unwrap().query_load_csv().unwrap();
        if let AstNode::QueryStatement { clauses, .. } = arena.get_mut(root).unwrap() {
            clauses.push(QueryClause::LoadCsv(load_handle));
        }

        let error = validate_query_scope(&arena, root).unwrap_err();
        assert_eq!(error.code(), ErrorCode::InvalidClause);
        assert!(error.to_string().contains("only one LOAD CSV"), "{error}");
    }
}
