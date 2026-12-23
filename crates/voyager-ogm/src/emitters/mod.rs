//! Dialect Query Emitters for openCypher, ISO GQL, SQL:2023 PGQ, and Apache AGE.

pub mod age;
pub mod cypher;
pub mod ddl;
pub mod iso_gql;
pub mod sql_pgq;

pub use age::{AgeEmitter, DEFAULT_AGE_GRAPH, is_valid_age_graph_name};
pub use cypher::CypherEmitter;
pub use ddl::{
    DEFAULT_FALKORDB_GRAPH, emit_cypher_drop_node_ddl, emit_cypher_drop_rel_ddl,
    emit_cypher_node_ddl, emit_cypher_rel_ddl, emit_cypher25_drop_graph_type_ddl,
    emit_cypher25_graph_type_ddl, emit_gql_alter_node_ddl, emit_gql_alter_rel_ddl,
    emit_gql_drop_graph_type_ddl, emit_gql_graph_type_ddl, emit_memgraph_drop_node_ddl,
    emit_memgraph_drop_rel_ddl, emit_memgraph_node_ddl, emit_memgraph_rel_ddl,
    emit_node_constraint_ddl, emit_node_constraint_ddl_with_graph, emit_node_drop_constraint_ddl,
    emit_node_drop_constraint_ddl_with_graph, emit_node_drop_index_ddl,
    emit_node_drop_index_ddl_with_graph, emit_node_index_ddl, emit_node_index_ddl_with_graph,
    emit_node_table_ddl, emit_pgq_drop_property_graph_ddl,
    emit_pgq_drop_property_graph_ddl_with_dialect, emit_pgq_property_graph_ddl,
    emit_pgq_property_graph_ddl_with_dialect, emit_pgq_schema_ddl, emit_rel_constraint_ddl,
    emit_rel_constraint_ddl_with_graph, emit_rel_drop_constraint_ddl,
    emit_rel_drop_constraint_ddl_with_graph, emit_rel_drop_index_ddl,
    emit_rel_drop_index_ddl_with_graph, emit_rel_index_ddl, emit_rel_index_ddl_with_graph,
    emit_rel_table_ddl, emit_table_ddl, field_type_to_sql, field_type_to_sql_field,
    pgq_edge_sequence_name, resolve_edge_surrogate_key_name,
};
pub use iso_gql::IsoGqlEmitter;
pub use sql_pgq::{SqlPgqEmitter, SqlPgqFlavor};

/// Canonical query dialect names accepted by query compilation and CLI tools.
pub const SUPPORTED_QUERY_DIALECTS: &[&str] = &[
    "cypher",
    "cypher_25",
    "falkordb",
    "age",
    "iso_gql",
    "sql_pgq",
    "duck_pgq",
];

/// Accepted aliases for [`SUPPORTED_QUERY_DIALECTS`] in query compilation.
pub const SUPPORTED_QUERY_DIALECT_ALIASES: &[&str] = &[
    "opencypher",
    "neo4j",
    "memgraph",
    "falkor",
    "apache_age",
    "postgres_age",
    "gql",
    "pgq",
    "sql",
    "duckpgq",
];

/// Formats the canonical `UNSUPPORTED_DIALECT` error message for query compilation.
pub fn unsupported_query_dialect_message(dialect: &str) -> String {
    format!(
        "Unsupported query dialect: '{dialect}'. Choose from: {} (aliases: {}).",
        SUPPORTED_QUERY_DIALECTS.join(", "),
        SUPPORTED_QUERY_DIALECT_ALIASES.join(", "),
    )
}

use crate::ast::{
    AstNode, LabelExpression, MapProjectionElement, NodeHandle, PaginationValue, ProjectionItem,
    QueryAstArena,
};
use crate::error::{Error, Result};
use std::collections::HashSet;

/// Returns `true` when `projection` is a dialect-adaptive `selectin_relationship`
/// metadata column (`elementId`/`id` or `labels`) that must be omitted on
/// `iso_gql`, `sql_pgq`, and `duck_pgq`.
pub(crate) fn is_selectin_metadata_projection(
    arena: &QueryAstArena,
    projection: &ProjectionItem,
) -> bool {
    projection.aggregation.is_none()
        && !projection.is_wildcard
        && arena
            .selectin_metadata_kind(projection.expression)
            .is_some()
}

/// Collects output aliases of any `selectin_relationship` metadata projections
/// omitted by dialects such as `iso_gql`, `sql_pgq`, and `duck_pgq`.
pub(crate) fn collect_dropped_selectin_aliases(
    arena: &QueryAstArena,
    projections: &[ProjectionItem],
) -> HashSet<String> {
    projections
        .iter()
        .filter(|proj| is_selectin_metadata_projection(arena, proj))
        .filter_map(|proj| {
            proj.alias
                .clone()
                .or_else(|| crate::scope::projection_output_name(arena, proj))
        })
        .collect()
}

/// Collects dropped `selectin_relationship` metadata aliases across all branches
/// of a `UNION` query.
pub(crate) fn collect_union_dropped_selectin_aliases(
    arena: &QueryAstArena,
    queries: &[NodeHandle],
) -> Result<HashSet<String>> {
    fn walk(
        arena: &QueryAstArena,
        queries: &[NodeHandle],
        aliases: &mut HashSet<String>,
    ) -> Result<()> {
        for &branch in queries {
            match arena.get(branch)? {
                AstNode::UnionStatement { queries, .. } => walk(arena, queries, aliases)?,
                AstNode::QueryStatement { .. } => {
                    let Some(ret_handle) = arena.get(branch)?.query_return_clause() else {
                        continue;
                    };
                    if let AstNode::ReturnClause { projections, .. } = arena.get(ret_handle)? {
                        aliases.extend(collect_dropped_selectin_aliases(arena, projections));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    let mut aliases = HashSet::new();
    walk(arena, queries, &mut aliases)?;
    Ok(aliases)
}

/// Collects node, relationship, and path variable names bound in `MATCH` clauses
/// of `root_node`.
pub(crate) fn collect_match_pattern_variables(
    arena: &QueryAstArena,
    root_node: &AstNode,
) -> Result<HashSet<String>> {
    let mut vars = HashSet::new();
    for match_handle in root_node.query_matches() {
        let AstNode::MatchClause { paths, .. } = arena.get(match_handle)? else {
            continue;
        };
        for &path_handle in paths {
            match arena.get(path_handle)? {
                AstNode::NodePattern {
                    variable: Some(var),
                    ..
                } => {
                    vars.insert(var.clone());
                }
                AstNode::PathChain {
                    path_variable,
                    start_node,
                    edges,
                    ..
                } => {
                    if let Some(var) = path_variable {
                        vars.insert(var.clone());
                    }
                    if let AstNode::NodePattern {
                        variable: Some(var),
                        ..
                    } = arena.get(*start_node)?
                    {
                        vars.insert(var.clone());
                    }
                    for &edge_handle in edges {
                        if let AstNode::EdgePattern {
                            variable,
                            target_node,
                            ..
                        } = arena.get(edge_handle)?
                        {
                            if let Some(var) = variable {
                                vars.insert(var.clone());
                            }
                            if let AstNode::NodePattern {
                                variable: Some(var),
                                ..
                            } = arena.get(*target_node)?
                            {
                                vars.insert(var.clone());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    Ok(vars)
}

/// Returns the first alias in `dropped_aliases` referenced by `handle` that is not
/// shadowed by `visible_names` or used as the target of a `PropertyAccess` on a bound
/// graph element variable in `pattern_vars`.
pub(crate) fn find_dropped_selectin_alias_in_expr(
    arena: &QueryAstArena,
    handle: NodeHandle,
    dropped_aliases: &HashSet<String>,
    pattern_vars: &HashSet<String>,
    visible_names: &HashSet<String>,
) -> Result<Option<String>> {
    fn walk(
        arena: &QueryAstArena,
        handle: NodeHandle,
        dropped_aliases: &HashSet<String>,
        pattern_vars: &HashSet<String>,
        visible_names: &HashSet<String>,
        depth: usize,
    ) -> Result<Option<String>> {
        if dropped_aliases.is_empty() || depth > 256 {
            return Ok(None);
        }
        match arena.get(handle)? {
            AstNode::Identifier(name) => {
                let root = name.split('.').next().unwrap_or(name.as_str());
                if name.contains('.') && pattern_vars.contains(root) {
                    return Ok(None);
                }
                if dropped_aliases.contains(root) && !visible_names.contains(root) {
                    return Ok(Some(root.to_string()));
                }
                Ok(None)
            }
            AstNode::PropertyAccess { target, .. } => {
                if let AstNode::Identifier(var) = arena.get(*target)?
                    && pattern_vars.contains(var)
                {
                    return Ok(None);
                }
                walk(
                    arena,
                    *target,
                    dropped_aliases,
                    pattern_vars,
                    visible_names,
                    depth + 1,
                )
            }
            AstNode::BinaryExpression { left, right, .. } => {
                if let Some(found) = walk(
                    arena,
                    *left,
                    dropped_aliases,
                    pattern_vars,
                    visible_names,
                    depth + 1,
                )? {
                    return Ok(Some(found));
                }
                walk(
                    arena,
                    *right,
                    dropped_aliases,
                    pattern_vars,
                    visible_names,
                    depth + 1,
                )
            }
            AstNode::UnaryExpression { operand, .. } => walk(
                arena,
                *operand,
                dropped_aliases,
                pattern_vars,
                visible_names,
                depth + 1,
            ),
            AstNode::FunctionCall { arguments, .. } => {
                for &arg in arguments {
                    if let Some(found) = walk(
                        arena,
                        arg,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )? {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                if let Some(op) = operand
                    && let Some(found) = walk(
                        arena,
                        *op,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )?
                {
                    return Ok(Some(found));
                }
                for &(when_expr, then_expr) in when_then_branches {
                    if let Some(found) = walk(
                        arena,
                        when_expr,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )? {
                        return Ok(Some(found));
                    }
                    if let Some(found) = walk(
                        arena,
                        then_expr,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )? {
                        return Ok(Some(found));
                    }
                }
                if let Some(else_expr) = else_branch {
                    return walk(
                        arena,
                        *else_expr,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    );
                }
                Ok(None)
            }
            AstNode::ListLiteral(items) => {
                for &item in items {
                    if let Some(found) = walk(
                        arena,
                        item,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )? {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
            AstNode::MapLiteral(entries) => {
                for (_, value) in entries {
                    if let Some(found) = walk(
                        arena,
                        *value,
                        dropped_aliases,
                        pattern_vars,
                        visible_names,
                        depth + 1,
                    )? {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
            AstNode::MapProjection { target, elements } => {
                if let Some(found) = walk(
                    arena,
                    *target,
                    dropped_aliases,
                    pattern_vars,
                    visible_names,
                    depth + 1,
                )? {
                    return Ok(Some(found));
                }
                for element in elements {
                    if let MapProjectionElement::Entry { expression, .. } = element
                        && let Some(found) = walk(
                            arena,
                            *expression,
                            dropped_aliases,
                            pattern_vars,
                            visible_names,
                            depth + 1,
                        )?
                    {
                        return Ok(Some(found));
                    }
                }
                Ok(None)
            }
            AstNode::ListComprehension {
                variable,
                list_expression,
                where_filter,
                map_expression,
            } => {
                if let Some(found) = walk(
                    arena,
                    *list_expression,
                    dropped_aliases,
                    pattern_vars,
                    visible_names,
                    depth + 1,
                )? {
                    return Ok(Some(found));
                }
                let mut inner_visible = visible_names.clone();
                inner_visible.insert(variable.clone());
                if let Some(filter) = where_filter
                    && let Some(found) = walk(
                        arena,
                        *filter,
                        dropped_aliases,
                        pattern_vars,
                        &inner_visible,
                        depth + 1,
                    )?
                {
                    return Ok(Some(found));
                }
                if let Some(map_expr) = map_expression {
                    return walk(
                        arena,
                        *map_expr,
                        dropped_aliases,
                        pattern_vars,
                        &inner_visible,
                        depth + 1,
                    );
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    walk(
        arena,
        handle,
        dropped_aliases,
        pattern_vars,
        visible_names,
        0,
    )
}

/// Prefix of the parameter names the compiler generates for inline literals.
///
/// Every emitter binds literal values as `$__v0`, `$__v1`, ... in emission order.
/// User parameter names whose ASCII-lowercased form starts with this prefix are
/// rejected at compile time, so a caller-supplied parameter can never collide
/// with (or overwrite) a compiler-generated one.
pub const GENERATED_PARAM_PREFIX: &str = "__v";

/// Returns the generated parameter name for the literal at position `index`.
///
/// ```
/// assert_eq!(voyager_ogm::emitters::generated_param_name(0), "__v0");
/// assert_eq!(voyager_ogm::emitters::generated_param_name(12), "__v12");
/// ```
pub fn generated_param_name(index: usize) -> String {
    format!("{GENERATED_PARAM_PREFIX}{index}")
}

/// Returns `true` when `name` falls in the reserved generated-parameter namespace.
///
/// The check is ASCII case-insensitive, so `__v0`, `__V0`, and `__v_x` are all reserved.
pub fn is_reserved_param_name(name: &str) -> bool {
    let prefix = GENERATED_PARAM_PREFIX.as_bytes();
    name.len() >= prefix.len() && name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// Returns `true` when `name` is a portable parameter identifier: `[A-Za-z_][A-Za-z0-9_]*`.
///
/// Parameter names are stricter than labels and properties because several
/// placeholder scanners (PostgreSQL, Apache AGE, DuckDB, FalkorDB) only accept ASCII.
fn is_ascii_param_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    match bytes.next() {
        Some(b) if b == b'_' || b.is_ascii_alphabetic() => {}
        _ => return false,
    }
    bytes.all(|b| b == b'_' || b.is_ascii_alphanumeric())
}

/// Validates a user-supplied parameter name (without the leading `$`).
///
/// The name must be an ASCII identifier (`[A-Za-z_][A-Za-z0-9_]*`) and must not
/// start with the reserved [`GENERATED_PARAM_PREFIX`] (ASCII case-insensitive).
pub fn validate_parameter_name(name: &str) -> Result<()> {
    if !is_ascii_param_identifier(name) {
        return Err(Error::InvalidClause(format!(
            "Invalid parameter name {name:?}: parameter names must start with an ASCII letter or '_' and contain only ASCII letters, digits, and '_'"
        )));
    }
    if is_reserved_param_name(name) {
        return Err(Error::InvalidClause(format!(
            "Invalid parameter name {name:?}: names starting with '{GENERATED_PARAM_PREFIX}' (any case) are reserved for compiler-generated literal parameters"
        )));
    }
    Ok(())
}

fn validate_pagination_parameter(value: Option<&PaginationValue>) -> Result<()> {
    if let Some(PaginationValue::Parameter(name)) = value {
        validate_parameter_name(name)?;
    }
    Ok(())
}

/// Rejects a pattern comprehension whose path has no relationship step.
///
/// openCypher only allows a relationship pattern inside `[(...) | ...]`; a lone
/// node pattern such as `[(f:Person) | f.name]` is a syntax error on every engine
/// (Neo4j, Memgraph, FalkorDB, Apache AGE), so it is refused before emission.
pub(crate) fn validate_pattern_comprehension_path(
    arena: &QueryAstArena,
    path: NodeHandle,
) -> Result<()> {
    if pattern_paths_all_have_edges(arena, path)? {
        Ok(())
    } else {
        Err(Error::InvalidClause(
            "Pattern comprehension requires a relationship pattern with at least one edge; a single-node pattern such as [(n:Label) | n.name] is not valid Cypher"
                .to_string(),
        ))
    }
}

fn pattern_paths_all_have_edges(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    match arena.get(handle)? {
        AstNode::NodePattern { .. } => Ok(false),
        AstNode::PathChain { edges, .. } => Ok(!edges.is_empty()),
        AstNode::MatchClause { paths, .. } => {
            if paths.is_empty() {
                return Ok(false);
            }
            for &path in paths {
                if !pattern_paths_all_have_edges(arena, path)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        AstNode::QueryStatement { .. } => {
            let mut matches = arena.get(handle)?.query_matches().peekable();
            if matches.peek().is_none() {
                return Ok(false);
            }
            for clause in matches {
                if !pattern_paths_all_have_edges(arena, clause)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        // Any other shape is rejected by the emitters as an AST invariant violation.
        _ => Ok(true),
    }
}

/// Returns `true` when `value` is a plain identifier.
///
/// A plain identifier starts with a Unicode letter or `_` and continues with
/// Unicode letters, digits, or `_`. Unicode letters are accepted because Cypher
/// and GQL allow them, and rejecting them would break existing valid labels.
pub(crate) fn is_plain_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    match chars.next() {
        Some(c) if c == '_' || c.is_alphabetic() => {}
        _ => return false,
    }
    chars.all(|c| c == '_' || c.is_alphanumeric())
}

/// Returns `true` when `value` is one or more plain identifiers joined by single dots.
///
/// Examples: `toLower`, `date.truncate`, `apoc.coll.sum`.
pub(crate) fn is_dotted_identifier(value: &str) -> bool {
    !value.is_empty() && value.split('.').all(is_plain_identifier)
}

fn invalid_identifier(kind: &str, value: &str) -> Error {
    Error::InvalidClause(format!(
        "Invalid {kind} {value:?}: identifiers must start with a Unicode letter or '_' and contain only Unicode letters, digits, and '_'"
    ))
}

fn invalid_dotted_identifier(kind: &str, value: &str) -> Error {
    Error::InvalidClause(format!(
        "Invalid {kind} {value:?}: expected one or more identifiers joined by single dots (for example 'toLower', 'date.truncate', or 'apoc.coll.sum')"
    ))
}

pub(crate) fn validate_identifier(kind: &str, value: &str) -> Result<()> {
    if is_plain_identifier(value) {
        Ok(())
    } else {
        Err(invalid_identifier(kind, value))
    }
}

/// Validates a map key or map-projection property selector.
///
/// Map keys use exactly the same identifier rule as property names, labels and
/// aliases. Every dialect can then emit a key unquoted (or with the same
/// reserved-word quoting a property name gets) without a key ever carrying
/// statement syntax.
pub fn validate_map_key(kind: &str, value: &str) -> Result<()> {
    validate_identifier(kind, value)
}

/// Rejects duplicate map-literal keys and validates every key.
pub(crate) fn validate_map_literal_structure(entries: &[(String, NodeHandle)]) -> Result<()> {
    let mut seen = HashSet::with_capacity(entries.len());
    for (key, _) in entries {
        validate_map_key("map key", key)?;
        if !seen.insert(key.as_str()) {
            return Err(Error::InvalidClause(format!(
                "Invalid map literal: duplicate key {key:?}; every key in a map literal must be unique"
            )));
        }
    }
    Ok(())
}

/// Rejects an empty map projection, duplicate output keys and duplicate `.*`.
pub(crate) fn validate_map_projection_structure(elements: &[MapProjectionElement]) -> Result<()> {
    if elements.is_empty() {
        return Err(Error::InvalidClause(
            "Invalid map projection: at least one selector or entry is required".to_string(),
        ));
    }
    let mut seen = HashSet::with_capacity(elements.len());
    let mut all_properties = 0usize;
    for element in elements {
        let key = match element {
            MapProjectionElement::Property(property) => {
                validate_map_key("map projection property", property)?;
                property.as_str()
            }
            MapProjectionElement::Entry { key, .. } => {
                validate_map_key("map projection key", key)?;
                key.as_str()
            }
            MapProjectionElement::AllProperties => {
                all_properties += 1;
                if all_properties > 1 {
                    return Err(Error::InvalidClause(
                        "Invalid map projection: the `.*` selector may appear at most once"
                            .to_string(),
                    ));
                }
                continue;
            }
        };
        if !seen.insert(key) {
            return Err(Error::InvalidClause(format!(
                "Invalid map projection: duplicate output key {key:?}; each property and entry key may appear at most once"
            )));
        }
    }
    Ok(())
}

/// Returns `true` when `handle` is a variable reference, the only valid map-projection target.
pub(crate) fn is_map_projection_target(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
    Ok(matches!(arena.get(handle)?, AstNode::Identifier(_)))
}

#[derive(Default)]
struct MapAggregateAnalysis {
    has_aggregate: bool,
    group_key: bool,
}

/// Walks a map value collecting aggregate calls and variable references that sit
/// outside an aggregate argument.
fn is_locally_bound(bound: &[String], name: &str) -> bool {
    bound.iter().any(|candidate| candidate == name)
}

fn analyze_map_value(
    arena: &QueryAstArena,
    handle: NodeHandle,
    inside_aggregate: bool,
    bound: &[String],
    analysis: &mut MapAggregateAnalysis,
    depth: usize,
) -> Result<()> {
    if depth > 256 {
        analysis.group_key = true;
        return Ok(());
    }
    match arena.get(handle)? {
        AstNode::FunctionCall { name, arguments } => {
            let aggregate = crate::scope::is_aggregate_function_name(name);
            if aggregate {
                analysis.has_aggregate = true;
            }
            for &argument in arguments {
                analyze_map_value(
                    arena,
                    argument,
                    inside_aggregate || aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
        }
        AstNode::Identifier(name) => {
            if !inside_aggregate && !is_locally_bound(bound, name) {
                analysis.group_key = true;
            }
        }
        AstNode::LabelPredicate { variable, .. } => {
            if !inside_aggregate && !is_locally_bound(bound, variable) {
                analysis.group_key = true;
            }
        }
        AstNode::PropertyAccess { target, .. } => {
            analyze_map_value(arena, *target, inside_aggregate, bound, analysis, depth + 1)?;
        }
        AstNode::BinaryExpression { left, right, .. } => {
            analyze_map_value(arena, *left, inside_aggregate, bound, analysis, depth + 1)?;
            analyze_map_value(arena, *right, inside_aggregate, bound, analysis, depth + 1)?;
        }
        AstNode::UnaryExpression { operand, .. } => {
            analyze_map_value(
                arena,
                *operand,
                inside_aggregate,
                bound,
                analysis,
                depth + 1,
            )?;
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(operand) = operand {
                analyze_map_value(
                    arena,
                    *operand,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
            for (when_expr, then_expr) in when_then_branches {
                analyze_map_value(
                    arena,
                    *when_expr,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
                analyze_map_value(
                    arena,
                    *then_expr,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
            if let Some(else_branch) = else_branch {
                analyze_map_value(
                    arena,
                    *else_branch,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
        }
        AstNode::ListComprehension {
            variable,
            list_expression,
            where_filter,
            map_expression,
        } => {
            // The iterated list is evaluated in the surrounding scope; the
            // iteration variable is bound only inside WHERE and the projection,
            // so a reference to it there is not an outer grouping key.
            analyze_map_value(
                arena,
                *list_expression,
                inside_aggregate,
                bound,
                analysis,
                depth + 1,
            )?;
            let mut scoped = bound.to_vec();
            if !is_locally_bound(&scoped, variable) {
                scoped.push(variable.clone());
            }
            if let Some(where_filter) = where_filter {
                analyze_map_value(
                    arena,
                    *where_filter,
                    inside_aggregate,
                    &scoped,
                    analysis,
                    depth + 1,
                )?;
            }
            if let Some(map_expression) = map_expression {
                analyze_map_value(
                    arena,
                    *map_expression,
                    inside_aggregate,
                    &scoped,
                    analysis,
                    depth + 1,
                )?;
            }
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            // A pattern-comprehension variable may name an outer binding (the
            // pattern then references it), so the path stays conservative and
            // counts as an outer reference; only the list-comprehension
            // variable is unambiguously local.
            analyze_map_value(arena, *path, inside_aggregate, bound, analysis, depth + 1)?;
            if let Some(where_filter) = where_filter {
                analyze_map_value(
                    arena,
                    *where_filter,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
            analyze_map_value(
                arena,
                *projection,
                inside_aggregate,
                bound,
                analysis,
                depth + 1,
            )?;
        }
        AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
            analyze_map_value(
                arena,
                *subquery,
                inside_aggregate,
                bound,
                analysis,
                depth + 1,
            )?;
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                analyze_map_value(arena, item, inside_aggregate, bound, analysis, depth + 1)?;
            }
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                analyze_map_value(arena, *value, inside_aggregate, bound, analysis, depth + 1)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            analyze_map_value(arena, *target, inside_aggregate, bound, analysis, depth + 1)?;
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element {
                    analyze_map_value(
                        arena,
                        *expression,
                        inside_aggregate,
                        bound,
                        analysis,
                        depth + 1,
                    )?;
                }
            }
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for &argument in arguments {
                analyze_map_value(
                    arena,
                    argument,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
        }
        AstNode::WhereClause { root_predicate } => {
            analyze_map_value(
                arena,
                *root_predicate,
                inside_aggregate,
                bound,
                analysis,
                depth + 1,
            )?;
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for &path in paths {
                analyze_map_value(arena, path, inside_aggregate, bound, analysis, depth + 1)?;
            }
            if let Some(where_clause) = where_clause {
                analyze_map_value(
                    arena,
                    *where_clause,
                    inside_aggregate,
                    bound,
                    analysis,
                    depth + 1,
                )?;
            }
        }
        AstNode::NodePattern { .. }
        | AstNode::EdgePattern { .. }
        | AstNode::PathChain { .. }
        | AstNode::QueryStatement { .. }
        | AstNode::UnionStatement { .. } => {
            if !inside_aggregate {
                analysis.group_key = true;
            }
        }
        AstNode::Literal(_) | AstNode::Parameter(_) => {}
        _ => {}
    }
    Ok(())
}

/// Rejects a map on a dialect whose engine cannot express an implicit grouping key.
///
/// Neo4j (5.26 and 2026.04) and Apache AGE reject a map that mixes an aggregate
/// with a non-aggregated expression, and the SQL/PGQ GROUP BY split does not exist
/// on the Cypher-family dialects. A map whose values are only aggregates,
/// constants and parameters is still allowed.
pub(crate) fn reject_implicit_grouping_in_map(
    arena: &QueryAstArena,
    handle: NodeHandle,
    dialect: &str,
) -> Result<()> {
    let mut analysis = MapAggregateAnalysis::default();
    match arena.get(handle)? {
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                analyze_map_value(arena, *value, false, &[], &mut analysis, 0)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            analyze_map_value(arena, *target, false, &[], &mut analysis, 0)?;
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element {
                    analyze_map_value(arena, *expression, false, &[], &mut analysis, 0)?;
                }
            }
        }
        _ => return Ok(()),
    }
    if analysis.has_aggregate && analysis.group_key {
        return Err(Error::UnsupportedFeature {
            dialect: dialect.to_string(),
            feature: "a map literal or map projection that combines an aggregate with a non-aggregated value (an implicit grouping key) in one map; compute the grouping values in a WITH first, for example `WITH p.name AS name, sum(p.age) AS total RETURN {name: name, total: total}`".to_string(),
        });
    }
    Ok(())
}

fn validate_dotted_identifier(kind: &str, value: &str) -> Result<()> {
    if is_dotted_identifier(value) {
        Ok(())
    } else {
        Err(invalid_dotted_identifier(kind, value))
    }
}

/// Splits a yield entry into its field and optional alias.
///
/// The only accepted spellings are `<identifier>` and
/// `<identifier> AS <identifier>` separated by single ASCII spaces. Tabs,
/// newlines, extra spaces and surrounding whitespace are rejected so the entry
/// is emitted exactly as documented instead of being copied verbatim.
fn parse_yield_item(value: &str) -> Option<(&str, Option<&str>)> {
    let parts: Vec<&str> = value.split(' ').collect();
    match parts.as_slice() {
        [name] if !name.is_empty() => Some((name, None)),
        [field, as_keyword, alias]
            if !field.is_empty() && !alias.is_empty() && as_keyword.eq_ignore_ascii_case("AS") =>
        {
            Some((field, Some(alias)))
        }
        _ => None,
    }
}

fn validate_yield_item(value: &str) -> Result<()> {
    match parse_yield_item(value) {
        Some((name, None)) => validate_identifier("yield item", name),
        Some((field, Some(alias))) => {
            validate_identifier("yield item", field)?;
            validate_identifier("yield alias", alias)
        }
        None => Err(Error::InvalidClause(format!(
            "Invalid yield item {value:?}: expected '<identifier>' or '<identifier> AS <identifier>' separated by single spaces"
        ))),
    }
}

/// Returns the name a `yield_items` entry binds: the alias when the entry is
/// `<identifier> AS <identifier>`, otherwise the procedure output field.
///
/// Returns `None` for an entry that is not a plain or aliased identifier; the
/// emitters reject those before they reach statement text.
pub(crate) fn yield_item_output_name(item: &str) -> Option<&str> {
    parse_yield_item(item).map(|(field, alias)| alias.unwrap_or(field))
}

/// Returns the names a procedure call's `yield_items` bind into scope, in order.
pub(crate) fn yield_item_output_names(yield_items: &[String]) -> Vec<String> {
    yield_items
        .iter()
        .filter_map(|item| yield_item_output_name(item))
        .map(str::to_string)
        .collect()
}

/// Returns `true` when `item` is `<identifier>` or `<identifier> AS <identifier>`.
///
/// The Query Spec consumer uses the same rule as [`validate_yield_item`] so a
/// document is rejected with `INVALID_SPEC` before an emitter sees it.
#[cfg(feature = "serde")]
pub(crate) fn is_yield_item(item: &str) -> bool {
    match parse_yield_item(item) {
        Some((name, None)) => is_plain_identifier(name),
        Some((field, Some(alias))) => is_plain_identifier(field) && is_plain_identifier(alias),
        None => false,
    }
}

fn validate_label_expression(kind: &str, expr: &LabelExpression) -> Result<()> {
    match expr {
        LabelExpression::Label(label) => validate_identifier(kind, label),
        LabelExpression::And(left, right) | LabelExpression::Or(left, right) => {
            validate_label_expression(kind, left)?;
            validate_label_expression(kind, right)
        }
        LabelExpression::Not(inner) => validate_label_expression(kind, inner),
        LabelExpression::Wildcard => Ok(()),
    }
}

/// Validates every identifier reachable from `root` before it is written into query text.
///
/// This is the single pre-emission choke point shared by every dialect emitter, so
/// fluent-API queries and `compile_query_from_spec` queries are both covered.
pub(crate) fn validate_query_identifiers(arena: &QueryAstArena, root: NodeHandle) -> Result<()> {
    let mut visited = HashSet::new();
    validate_node_identifiers(arena, root, &mut visited)
}

fn validate_projection_identifiers(
    arena: &QueryAstArena,
    projection: &crate::ast::ProjectionItem,
    visited: &mut HashSet<NodeHandle>,
) -> Result<()> {
    if let Some(alias) = &projection.alias {
        // A dotted output-column name such as `a.b` is a valid delimited
        // identifier on every engine and is needed for a whole-union ORDER BY
        // that names such a column. Other punctuation and whitespace stay
        // rejected.
        if !is_plain_identifier(alias) && !is_dotted_identifier(alias) {
            return Err(invalid_identifier("alias", alias));
        }
    }
    // The wildcard expression is an `Identifier("*")` sentinel, not a user
    // identifier, so skip the dotted-identifier check for it. Reject an alias
    // or aggregation here as well so an emitter can never silently drop one
    // from an AST that was built without the structural builder checks.
    if projection.is_wildcard {
        if projection.alias.is_some() || projection.aggregation.is_some() {
            return Err(Error::InvalidClause(
                "the wildcard projection '*' cannot have an alias or an aggregation".to_string(),
            ));
        }
        return Ok(());
    }
    validate_node_identifiers(arena, projection.expression, visited)
}

fn validate_optional_handle(
    arena: &QueryAstArena,
    handle: Option<NodeHandle>,
    visited: &mut HashSet<NodeHandle>,
) -> Result<()> {
    if let Some(handle) = handle {
        validate_node_identifiers(arena, handle, visited)?;
    }
    Ok(())
}

fn validate_handle_list(
    arena: &QueryAstArena,
    handles: &[NodeHandle],
    visited: &mut HashSet<NodeHandle>,
) -> Result<()> {
    for &handle in handles {
        validate_node_identifiers(arena, handle, visited)?;
    }
    Ok(())
}

fn validate_node_identifiers(
    arena: &QueryAstArena,
    handle: NodeHandle,
    visited: &mut HashSet<NodeHandle>,
) -> Result<()> {
    if !visited.insert(handle) {
        return Ok(());
    }
    match arena.get(handle)? {
        AstNode::NodePattern {
            variable,
            label_expression,
            predicates,
        } => {
            if let Some(variable) = variable {
                validate_identifier("node variable", variable)?;
            }
            if let Some(expr) = label_expression {
                validate_label_expression("node label", expr)?;
            }
            validate_handle_list(arena, predicates, visited)?;
        }
        AstNode::EdgePattern {
            variable,
            label_expression,
            predicates,
            target_node,
            ..
        } => {
            if let Some(variable) = variable {
                validate_identifier("edge variable", variable)?;
            }
            if let Some(expr) = label_expression {
                validate_label_expression("relationship type", expr)?;
            }
            validate_handle_list(arena, predicates, visited)?;
            validate_node_identifiers(arena, *target_node, visited)?;
        }
        AstNode::PathChain {
            path_variable,
            start_node,
            edges,
            ..
        } => {
            if let Some(variable) = path_variable {
                validate_identifier("path variable", variable)?;
            }
            validate_node_identifiers(arena, *start_node, visited)?;
            validate_handle_list(arena, edges, visited)?;
        }
        AstNode::BinaryExpression { left, right, .. } => {
            validate_node_identifiers(arena, *left, visited)?;
            validate_node_identifiers(arena, *right, visited)?;
        }
        AstNode::UnaryExpression { operand, .. } => {
            validate_node_identifiers(arena, *operand, visited)?;
        }
        AstNode::FunctionCall { name, arguments } => {
            validate_dotted_identifier("function name", name)?;
            validate_handle_list(arena, arguments, visited)?;
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            validate_optional_handle(arena, *operand, visited)?;
            for (when_expr, then_expr) in when_then_branches {
                validate_node_identifiers(arena, *when_expr, visited)?;
                validate_node_identifiers(arena, *then_expr, visited)?;
            }
            validate_optional_handle(arena, *else_branch, visited)?;
        }
        AstNode::ListComprehension {
            variable,
            list_expression,
            where_filter,
            map_expression,
        } => {
            validate_identifier("list comprehension variable", variable)?;
            validate_node_identifiers(arena, *list_expression, visited)?;
            validate_optional_handle(arena, *where_filter, visited)?;
            validate_optional_handle(arena, *map_expression, visited)?;
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            validate_pattern_comprehension_path(arena, *path)?;
            validate_node_identifiers(arena, *path, visited)?;
            validate_optional_handle(arena, *where_filter, visited)?;
            validate_node_identifiers(arena, *projection, visited)?;
        }
        AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
            validate_node_identifiers(arena, *subquery, visited)?;
        }
        AstNode::CollectSubquery { subquery } => {
            validate_node_identifiers(arena, *subquery, visited)?;
        }
        AstNode::CallSubquery {
            subquery,
            import_variables,
            ..
        } => {
            for name in import_variables {
                validate_identifier("CALL subquery import", name)?;
            }
            validate_node_identifiers(arena, *subquery, visited)?;
        }
        AstNode::ListLiteral(items) => {
            validate_handle_list(arena, items, visited)?;
        }
        AstNode::MapLiteral(entries) => {
            validate_map_literal_structure(entries)?;
            for (_, value) in entries {
                validate_node_identifiers(arena, *value, visited)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            if !is_map_projection_target(arena, *target)? {
                return Err(Error::InvalidClause(
                    "Invalid map projection target: a map projection must target a bound variable (a node, a relationship, or a WITH/UNWIND-bound value); select the value with an identifier such as `p` instead of a property, literal or other expression".to_string(),
                ));
            }
            validate_node_identifiers(arena, *target, visited)?;
            validate_map_projection_structure(elements)?;
            for element in elements {
                if let crate::ast::MapProjectionElement::Entry { expression, .. } = element {
                    validate_node_identifiers(arena, *expression, visited)?;
                }
            }
        }
        AstNode::PropertyAccess { target, property } => {
            validate_node_identifiers(arena, *target, visited)?;
            if !property.is_empty() {
                validate_identifier("property name", property)?;
            }
        }
        AstNode::LabelPredicate { variable, labels } => {
            validate_identifier("label predicate variable", variable)?;
            if labels.is_empty() {
                return Err(Error::InvalidClause(
                    "Invalid label predicate: at least one label is required".to_string(),
                ));
            }
            for label in labels {
                validate_identifier("label name", label)?;
            }
        }
        AstNode::Literal(_) => {}
        // `col("n.uuid")` from the fluent API is emitted verbatim as a variable/property path,
        // so identifier expressions accept dotted names while still rejecting injection syntax.
        AstNode::Identifier(identifier) => validate_dotted_identifier("identifier", identifier)?,
        AstNode::Parameter(parameter) => validate_parameter_name(parameter)?,
        AstNode::UnwindClause { expression, alias } => {
            validate_node_identifiers(arena, *expression, visited)?;
            validate_identifier("unwind alias", alias)?;
        }
        AstNode::WhereClause { root_predicate } => {
            validate_node_identifiers(arena, *root_predicate, visited)?;
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            validate_handle_list(arena, paths, visited)?;
            validate_optional_handle(arena, *where_clause, visited)?;
        }
        AstNode::ReturnClause {
            projections,
            order_by,
            skip,
            limit,
            ..
        } => {
            validate_pagination_parameter(skip.as_ref())?;
            validate_pagination_parameter(limit.as_ref())?;
            for projection in projections {
                validate_projection_identifiers(arena, projection, visited)?;
            }
            for (expression, _) in order_by {
                validate_node_identifiers(arena, *expression, visited)?;
            }
        }
        AstNode::ProcedureCall {
            namespace,
            procedure,
            arguments,
            yield_items,
            ..
        } => {
            if let Some(namespace) = namespace {
                validate_dotted_identifier("procedure namespace", namespace)?;
            }
            validate_identifier("procedure name", procedure)?;
            validate_handle_list(arena, arguments, visited)?;
            for item in yield_items {
                validate_yield_item(item)?;
            }
        }
        AstNode::CreateClause { paths } => {
            validate_handle_list(arena, paths, visited)?;
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            validate_node_identifiers(arena, *path, visited)?;
            validate_handle_list(arena, on_create_set, visited)?;
            validate_handle_list(arena, on_match_set, visited)?;
        }
        AstNode::SetClause { items } => {
            validate_handle_list(arena, items, visited)?;
        }
        AstNode::SetItem { target, value, .. } => {
            validate_node_identifiers(arena, *target, visited)?;
            validate_node_identifiers(arena, *value, visited)?;
        }
        AstNode::SetLabels { variable, labels } => {
            validate_identifier("label target variable", variable)?;
            if labels.is_empty() {
                return Err(Error::InvalidClause(
                    "Invalid label addition: at least one label is required".to_string(),
                ));
            }
            for label in labels {
                validate_identifier("label name", label)?;
            }
        }
        AstNode::DeleteClause { targets, .. } => {
            for &target in targets {
                if let AstNode::Identifier(identifier) = arena.get(target)? {
                    validate_identifier("delete target", identifier)?;
                } else {
                    validate_node_identifiers(arena, target, visited)?;
                }
            }
        }
        AstNode::RemoveClause { items } => {
            validate_handle_list(arena, items, visited)?;
        }
        AstNode::LoadCsvClause { url, alias, .. } => {
            validate_node_identifiers(arena, *url, visited)?;
            validate_identifier("load csv alias", alias)?;
        }
        AstNode::WithClause {
            projections,
            order_by,
            where_clause,
            skip,
            limit,
            ..
        } => {
            validate_pagination_parameter(skip.as_ref())?;
            validate_pagination_parameter(limit.as_ref())?;
            for projection in projections {
                validate_projection_identifiers(arena, projection, visited)?;
            }
            for (expression, _) in order_by {
                validate_node_identifiers(arena, *expression, visited)?;
            }
            validate_optional_handle(arena, *where_clause, visited)?;
        }
        AstNode::LetClause {
            variable,
            expression,
        } => {
            validate_identifier("let variable", variable)?;
            validate_node_identifiers(arena, *expression, visited)?;
        }
        AstNode::FilterClause { predicate } => {
            validate_node_identifiers(arena, *predicate, visited)?;
        }
        AstNode::UnionStatement {
            queries,
            order_by,
            skip,
            limit,
            ..
        } => {
            validate_pagination_parameter(skip.as_ref())?;
            validate_pagination_parameter(limit.as_ref())?;
            for &query in queries {
                validate_node_identifiers(arena, query, visited)?;
            }
            for &(expr, _) in order_by {
                validate_node_identifiers(arena, expr, visited)?;
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                validate_node_identifiers(arena, clause.handle(), visited)?;
            }
        }
    }
    Ok(())
}

/// Emits a node label expression for openCypher.
///
/// For simple conjunctions of labels (e.g. `Person & Developer`), emits standard colon-separated
/// labels `:Person:Developer` for universal backwards compatibility.
/// For complex boolean label expressions (e.g. `(Person | Company) & !Inactive`), emits
/// standard Cypher 9 / 25 label expressions.
pub(crate) fn emit_cypher_node_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    if let Some(labels) = expr.to_conjunction_labels() {
        for label in labels {
            buffer.push(':');
            buffer.push_str(&label);
        }
    } else {
        buffer.push(':');
        let wrap_top_or = matches!(expr, LabelExpression::Or(_, _));
        if wrap_top_or {
            buffer.push('(');
        }
        format_cypher_label_expr(buffer, expr);
        if wrap_top_or {
            buffer.push(')');
        }
    }
}

/// Emits an edge label expression for openCypher: `[:TYPE1|TYPE2]`.
pub(crate) fn emit_cypher_edge_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    buffer.push(':');
    if let Some(types) = expr.to_disjunction_labels() {
        for (i, t) in types.iter().enumerate() {
            if i > 0 {
                buffer.push('|');
            }
            buffer.push_str(t);
        }
    } else {
        format_cypher_label_expr(buffer, expr);
    }
}

/// Emits a node label expression for ISO GQL.
///
/// For simple conjunctions of multiple labels, emits `:Label1&Label2`.
/// For complex boolean expressions, emits Cypher 9 / GQL standard syntax.
pub(crate) fn emit_gql_node_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    if let Some(labels) = expr.to_conjunction_labels() {
        buffer.push(':');
        for (i, label) in labels.iter().enumerate() {
            if i > 0 {
                buffer.push('&');
            }
            buffer.push_str(label);
        }
    } else {
        buffer.push(':');
        let wrap_top_or = matches!(expr, LabelExpression::Or(_, _));
        if wrap_top_or {
            buffer.push('(');
        }
        format_cypher_label_expr(buffer, expr);
        if wrap_top_or {
            buffer.push(')');
        }
    }
}

/// Emits an edge label expression for ISO GQL: `[:TYPE1|TYPE2]`.
pub(crate) fn emit_gql_edge_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    buffer.push(':');
    if let Some(types) = expr.to_disjunction_labels() {
        for (i, t) in types.iter().enumerate() {
            if i > 0 {
                buffer.push('|');
            }
            buffer.push_str(t);
        }
    } else {
        format_cypher_label_expr(buffer, expr);
    }
}

/// Writes a SQL identifier double-quoted, escaping embedded quotes.
///
/// SQL:2023 PGQ labels and table names are identifiers. Quoting them keeps the
/// declared case, which is what PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) stores and what `IS "Label"`
/// matches.
pub(crate) fn push_pgq_quoted_ident(buffer: &mut String, ident: &str) {
    buffer.push('"');
    buffer.push_str(&ident.replace('"', "\"\""));
    buffer.push('"');
}

/// Returns a SQL identifier double-quoted, escaping embedded quotes.
///
/// Result column aliases use this so PostgreSQL keeps their case instead of
/// folding unquoted identifiers to lower case.
pub(crate) fn quote_sql_ident(ident: &str) -> String {
    let mut quoted = String::with_capacity(ident.len() + 2);
    push_pgq_quoted_ident(&mut quoted, ident);
    quoted
}

/// Emits a node label expression for SQL:2023 PGQ.
///
/// For simple conjunctions, emits ` IS "Label1" IS "Label2"...`.
/// For complex expressions, emits ` IS <formatted_expr>`.
pub(crate) fn emit_pgq_node_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    if let Some(labels) = expr.to_conjunction_labels() {
        for label in labels {
            buffer.push_str(" IS ");
            push_pgq_quoted_ident(buffer, label.as_str());
        }
    } else {
        buffer.push_str(" IS ");
        format_pgq_label_expr(buffer, expr);
    }
}

/// Emits an edge label expression for SQL:2023 PGQ: `-[r IS "TYPE1" | "TYPE2"]->`.
pub(crate) fn emit_pgq_edge_labels(buffer: &mut String, expr: Option<&LabelExpression>) {
    let Some(expr) = expr else { return };
    buffer.push_str(" IS ");
    if let Some(types) = expr.to_disjunction_labels() {
        for (i, t) in types.iter().enumerate() {
            if i > 0 {
                buffer.push_str(" | ");
            }
            push_pgq_quoted_ident(buffer, t);
        }
    } else {
        format_pgq_label_expr(buffer, expr);
    }
}

fn format_cypher_label_expr(buffer: &mut String, expr: &LabelExpression) {
    match expr {
        LabelExpression::Label(s) => buffer.push_str(s),
        LabelExpression::Wildcard => buffer.push('%'),
        LabelExpression::Not(inner) => {
            buffer.push('!');
            match &**inner {
                LabelExpression::And(_, _) | LabelExpression::Or(_, _) => {
                    buffer.push('(');
                    format_cypher_label_expr(buffer, inner);
                    buffer.push(')');
                }
                _ => format_cypher_label_expr(buffer, inner),
            }
        }
        LabelExpression::And(left, right) => {
            let wrap_left = matches!(&**left, LabelExpression::Or(_, _));
            if wrap_left {
                buffer.push('(');
            }
            format_cypher_label_expr(buffer, left);
            if wrap_left {
                buffer.push(')');
            }

            buffer.push('&');

            let wrap_right = matches!(&**right, LabelExpression::Or(_, _));
            if wrap_right {
                buffer.push('(');
            }
            format_cypher_label_expr(buffer, right);
            if wrap_right {
                buffer.push(')');
            }
        }
        LabelExpression::Or(left, right) => {
            format_cypher_label_expr(buffer, left);
            buffer.push('|');
            format_cypher_label_expr(buffer, right);
        }
    }
}

fn format_pgq_label_expr(buffer: &mut String, expr: &LabelExpression) {
    match expr {
        LabelExpression::Label(s) => push_pgq_quoted_ident(buffer, s),
        LabelExpression::Wildcard => buffer.push('%'),
        LabelExpression::Not(inner) => {
            buffer.push('!');
            match &**inner {
                LabelExpression::And(_, _) | LabelExpression::Or(_, _) => {
                    buffer.push('(');
                    format_pgq_label_expr(buffer, inner);
                    buffer.push(')');
                }
                _ => format_pgq_label_expr(buffer, inner),
            }
        }
        LabelExpression::And(left, right) => {
            let wrap_left = matches!(&**left, LabelExpression::Or(_, _));
            if wrap_left {
                buffer.push('(');
            }
            format_pgq_label_expr(buffer, left);
            if wrap_left {
                buffer.push(')');
            }

            buffer.push_str(" & ");

            let wrap_right = matches!(&**right, LabelExpression::Or(_, _));
            if wrap_right {
                buffer.push('(');
            }
            format_pgq_label_expr(buffer, right);
            if wrap_right {
                buffer.push(')');
            }
        }
        LabelExpression::Or(left, right) => {
            format_pgq_label_expr(buffer, left);
            buffer.push_str(" | ");
            format_pgq_label_expr(buffer, right);
        }
    }
}

/// Describes the disambiguated column name and any required emitted alias.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DisambiguatedColumn {
    /// Final unique column name (e.g. "name", "name_1", "actor").
    pub name: String,
    /// Explicit alias that must be emitted in SQL (`AS <emitted_alias>`),
    /// or `None` if the unaliased expression already has this default name without collision.
    pub emitted_alias: Option<String>,
}

/// Resolves the default base name of an expression handle for column projection.
pub(crate) fn resolve_projection_base_name(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<String> {
    match arena.get(handle)? {
        AstNode::PropertyAccess { target, property } => {
            if property.is_empty() {
                match arena.get(*target)? {
                    AstNode::Identifier(id) => Ok(id.clone()),
                    AstNode::NodePattern {
                        variable: Some(var),
                        ..
                    } => Ok(var.clone()),
                    AstNode::EdgePattern {
                        variable: Some(var),
                        ..
                    } => Ok(var.clone()),
                    _ => Ok("entity".to_string()),
                }
            } else {
                Ok(property.clone())
            }
        }
        AstNode::Identifier(id) => {
            if let Some((_, prop)) = id.rsplit_once('.') {
                if !prop.is_empty() {
                    Ok(prop.to_string())
                } else {
                    Ok(id.clone())
                }
            } else {
                Ok(id.clone())
            }
        }
        AstNode::NodePattern {
            variable: Some(var),
            ..
        } => Ok(var.clone()),
        AstNode::EdgePattern {
            variable: Some(var),
            ..
        } => Ok(var.clone()),
        _ => Ok("col".to_string()),
    }
}

/// Disambiguates output column names for a slice of projections.
///
/// Follows the same deterministic scheme used across Voyager's PostgreSQL targets (AGE and SQL/PGQ):
/// the first occurrence of a column name keeps its natural/user name (e.g. `name`).
/// Subsequent columns with a colliding default name or alias are disambiguated as
/// `{base_name}_{counter}` (e.g. `name_1`, `name_2`).
///
/// If an expression had no explicit alias and did not collide, `emitted_alias` is `None`
/// so emitters avoid unnecessary `AS` clauses for a plain property or identifier whose
/// SQL output name already equals the resolved name. Complex expressions (operators,
/// functions, literals, aggregates, maps, ...) always receive an explicit `AS` alias so
/// PostgreSQL accepts the `COLUMNS` entry and every dialect returns the metadata name.
/// If it collided, `emitted_alias` is `Some(col_name)`. If it had an explicit alias
/// originally, `emitted_alias` is `Some(col_name)` (a colliding explicit alias is itself
/// disambiguated, for example `name_1` -> `name_1_1`).
pub(crate) fn disambiguate_projections(
    arena: &QueryAstArena,
    projections: &[crate::ast::ProjectionItem],
) -> Result<Vec<DisambiguatedColumn>> {
    let mut used_names = HashSet::new();
    let mut result = Vec::with_capacity(projections.len());

    for (idx, proj) in projections.iter().enumerate() {
        let (base_name, had_explicit_alias) = if let Some(alias) = &proj.alias {
            (alias.clone(), true)
        } else {
            let name = resolve_projection_base_name(arena, proj.expression)?;
            let name = if name.is_empty() {
                format!("col_{idx}")
            } else {
                name
            };
            (name, false)
        };

        let is_simple_column = proj.aggregation.is_none()
            && match arena.get(proj.expression)? {
                AstNode::PropertyAccess { property, .. } => !property.is_empty(),
                AstNode::Identifier(_) => true,
                AstNode::NodePattern {
                    variable: Some(_), ..
                }
                | AstNode::EdgePattern {
                    variable: Some(_), ..
                } => true,
                _ => false,
            };

        let mut col_name = base_name.clone();
        let mut counter = 1usize;
        while !used_names.insert(col_name.clone()) {
            col_name = format!("{base_name}_{counter}");
            counter += 1;
        }

        let emitted_alias = if had_explicit_alias || col_name != base_name || !is_simple_column {
            Some(col_name.clone())
        } else {
            None
        };

        result.push(DisambiguatedColumn {
            name: col_name,
            emitted_alias,
        });
    }

    Ok(result)
}

/// The output column name of one union branch projection and whether that
/// projection contains a literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnionOutputName {
    /// Alias when present, otherwise the rendered projection text.
    pub name: String,
    /// True when the projection contains a literal that the emitter binds as a
    /// generated parameter, so the emitted name differs between branches.
    pub contains_literal: bool,
}

/// Returns the output column name a union branch exposes for `projection`.
///
/// The name is the explicit alias when present, otherwise the projection text
/// the Cypher emitters write. `scope` compares these names across branches.
pub(crate) fn union_output_name(
    arena: &QueryAstArena,
    projection: &crate::ast::ProjectionItem,
) -> Result<UnionOutputName> {
    let (name, contains_literal) = cypher::union_output_name(arena, projection)?;
    Ok(UnionOutputName {
        name,
        contains_literal,
    })
}

/// Escapes a union output column name for a Cypher/GQL column list or `ORDER BY`.
pub(crate) fn union_output_identifier(name: &str) -> String {
    ddl::escape_cypher_ident(name)
}

/// Resolves the output columns of a WITH/RETURN projection list.
///
/// A wildcard expands to every name in `scope`, sorted by name to match the
/// column order Cypher engines use for `RETURN *`; any extra projection keeps
/// its own column metadata in projection order. The non-wildcard items are
/// resolved in one pass over the whole list so the `col_{idx}` fallback keeps
/// the absolute projection index, including after a wildcard.
pub(crate) fn projection_columns(
    arena: &QueryAstArena,
    projections: &[crate::ast::ProjectionItem],
    scope: &[String],
) -> Vec<crate::visitor::ColumnMeta> {
    let resolved = crate::visitor::ColumnMeta::from_projections(arena, projections);
    let mut columns = Vec::with_capacity(projections.len());
    for (projection, metadata) in projections.iter().zip(resolved) {
        if projection.is_wildcard {
            let mut names: Vec<&str> = scope.iter().map(String::as_str).collect();
            names.sort_unstable();
            columns.extend(names.into_iter().map(crate::visitor::ColumnMeta::new));
        } else {
            columns.push(metadata);
        }
    }
    columns
}

/// Returns `true` when a projection renders as a bare variable.
///
/// `field(var, "")` builds a property access with an empty property, which the
/// emitters render as the bare variable. Aggregations are always expressions.
pub(crate) fn projection_is_bare_variable(
    arena: &QueryAstArena,
    projection: &crate::ast::ProjectionItem,
) -> bool {
    if projection.aggregation.is_some() {
        return false;
    }
    match arena.get(projection.expression) {
        Ok(AstNode::Identifier(_)) => true,
        Ok(AstNode::PropertyAccess { target, property }) => {
            property.is_empty() && matches!(arena.get(*target), Ok(AstNode::Identifier(_)))
        }
        _ => false,
    }
}

/// Requires an alias on every non-bare-variable branch projection when a
/// dialect lowers whole-union pagination to `NEXT RETURN`.
///
/// `NEXT RETURN` re-reads the branch output columns by name, and the engines
/// reject an unaliased expression in a `RETURN` that is followed by `NEXT`.
/// Only bare variables may stay unaliased.
pub(crate) fn validate_union_next_return_aliases(
    arena: &QueryAstArena,
    queries: &[NodeHandle],
    dialect: &str,
) -> Result<()> {
    fn walk(
        arena: &QueryAstArena,
        queries: &[NodeHandle],
        dialect: &str,
        prefix: &str,
    ) -> Result<()> {
        for (index, &branch) in queries.iter().enumerate() {
            let label = if prefix.is_empty() {
                (index + 1).to_string()
            } else {
                format!("{prefix}.{}", index + 1)
            };
            match arena.get(branch)? {
                AstNode::UnionStatement { queries, .. } => {
                    walk(arena, queries, dialect, &label)?;
                }
                AstNode::QueryStatement { .. } => {
                    let Some(return_clause) = arena.get(branch)?.query_return_clause() else {
                        continue;
                    };
                    let AstNode::ReturnClause { projections, .. } = arena.get(return_clause)?
                    else {
                        continue;
                    };
                    for (projection_index, projection) in projections.iter().enumerate() {
                        if projection.alias.is_some()
                            || projection_is_bare_variable(arena, projection)
                        {
                            continue;
                        }
                        let rendered = union_output_name(arena, projection)?;
                        return Err(Error::InvalidClause(format!(
                            "UNION branch {label} projection {} `{}` needs an alias: {dialect} lowers whole-union ORDER BY/SKIP/LIMIT to NEXT RETURN, which requires every RETURN expression to be aliased. Add `AS <name>`; only a bare variable may be projected without one",
                            projection_index + 1,
                            rendered.name
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
    walk(arena, queries, dialect, "")
}

#[cfg(test)]
mod identifier_validation_tests {
    use super::{
        is_dotted_identifier, is_plain_identifier, validate_identifier, validate_label_expression,
    };
    use crate::ast::LabelExpression;

    #[test]
    fn accepts_plain_identifiers_including_unicode_letters() {
        for value in [
            "Person",
            "_person_0",
            "p0",
            "Ünïcode",
            "日本語",
            "_",
            "a1",
            "λ",
        ] {
            assert!(
                is_plain_identifier(value),
                "expected valid identifier: {value:?}"
            );
        }
    }

    #[test]
    fn rejects_non_identifier_values() {
        for value in [
            "",
            "1abc",
            "a b",
            "a-b",
            "a.b",
            "a$b",
            "a;b",
            "`a`",
            "a()",
            "a{b}",
            "a/b",
            "Person) DETACH DELETE p //",
        ] {
            assert!(
                !is_plain_identifier(value),
                "expected invalid identifier: {value:?}"
            );
        }
    }

    #[test]
    fn accepts_dotted_function_names() {
        for value in [
            "toLower",
            "date.truncate",
            "apoc.coll.sum",
            "db.index.vector.queryNodes",
        ] {
            assert!(
                is_dotted_identifier(value),
                "expected valid function name: {value:?}"
            );
        }
    }

    #[test]
    fn rejects_invalid_function_names() {
        for value in [
            "",
            ".",
            "a.",
            ".a",
            "a..b",
            "toLower(1)) RETURN 1 //",
            "to-lower",
            "to lower",
            "$toLower",
        ] {
            assert!(
                !is_dotted_identifier(value),
                "expected invalid function name: {value:?}"
            );
        }
    }

    #[test]
    fn validates_label_expressions_recursively() {
        let valid = LabelExpression::parse("(Person | Company) & !Inactive").unwrap();
        validate_label_expression("node label", &valid).unwrap();

        let wildcard = LabelExpression::wildcard();
        validate_label_expression("node label", &wildcard).unwrap();

        let invalid = LabelExpression::label("Person) DETACH DELETE p //");
        let error = validate_label_expression("node label", &invalid).unwrap_err();
        assert_eq!(error.code(), crate::error::ErrorCode::InvalidClause);
        assert!(error.to_string().contains("node label"));
        assert!(error.to_string().contains("Person) DETACH DELETE p //"));
    }

    #[test]
    fn identifier_expressions_allow_dotted_variable_property_paths() {
        // The Python `col("n.uuid")` helper is emitted verbatim as a dotted identifier.
        assert!(is_dotted_identifier("n.uuid"));
        assert!(is_dotted_identifier("n.address.city"));
        assert!(!is_dotted_identifier("n.uuid) DETACH DELETE n //"));
    }

    #[test]
    fn reports_the_offending_value_and_kind() {
        let error = validate_identifier("parameter name", "x RETURN 1 //").unwrap_err();
        assert_eq!(error.code(), crate::error::ErrorCode::InvalidClause);
        assert!(error.to_string().contains("parameter name"));
        assert!(error.to_string().contains("x RETURN 1 //"));
    }
}
