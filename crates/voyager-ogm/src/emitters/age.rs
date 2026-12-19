//! Apache AGE (PostgreSQL Embedded Cypher) Emitter.

use crate::ast::{AstNode, ExecutionMode, LabelExpression, NodeHandle, QueryAstArena, QueryClause};
use crate::emitters::cypher::CypherEmitter;
use crate::error::{Error, Result};
use crate::visitor::{AstVisitor, CompiledQuery};

/// Default graph name used by Apache AGE queries when none is explicitly configured.
pub const DEFAULT_AGE_GRAPH: &str = "age_graph";

/// Validates whether a graph name is a safe PostgreSQL / Apache AGE identifier.
pub fn is_valid_age_graph_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 63 {
        return false;
    }
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Emits PostgreSQL Apache AGE wrapped Cypher queries:
/// `SELECT * FROM cypher('graph_name', $$ MATCH ... RETURN ... $$) AS (col1 agtype, col2 agtype)`
///
/// On `MATCH` and `OPTIONAL MATCH`, inline node and relationship property maps are
/// emitted as `WHERE var.key = value` equality conjuncts on that clause because AGE
/// evaluates an inline map as agtype containment (`@>`), which differs from `=` for
/// list and map values. A pattern without a variable gets a fresh variable, and a
/// non-atom value is parenthesised. A quantified (variable-length) edge filters every
/// relationship in the path, so its map becomes one
/// `size([x IN r WHERE x.k = v AND ...]) = size(r)` conjunct for that edge, with a
/// fresh comprehension variable. `CREATE` and `MERGE` keep their inline maps.
///
/// AGE does not enforce relationship uniqueness across comma-separated patterns in one
/// clause, so such queries can return more rows than other engines, independent of
/// these property maps. Constant string arguments to `size()`, `char_length()`,
/// `character_length()`, and empty-search `replace()` are folded at compile time
/// in every clause because Apache AGE counts UTF-8 bytes and treats an empty
/// `replace()` search as a no-op; non-literal arguments keep standard emission.
#[derive(Debug)]
pub struct AgeEmitter {
    graph_name: String,
}

impl AgeEmitter {
    /// Creates a fresh Apache AGE emitter targeting a specific graph name.
    pub fn new(graph_name: impl Into<String>) -> Self {
        Self {
            graph_name: graph_name.into(),
        }
    }

    /// Returns the target graph name.
    pub fn graph_name(&self) -> &str {
        &self.graph_name
    }
}

impl Default for AgeEmitter {
    fn default() -> Self {
        Self::new(DEFAULT_AGE_GRAPH)
    }
}

/// Formats one entry of the `cypher(...) AS (name agtype, ...)` column list.
///
/// The name is double-quoted so PostgreSQL does not fold a mixed-case result
/// column to lower case; embedded quotes are escaped by doubling them.
fn age_column_definition(name: &str) -> String {
    format!("{} agtype", crate::emitters::quote_sql_ident(name))
}

/// Returns the `RETURN` clause of the first branch of a `UNION` tree, whose
/// projection names decide the PostgreSQL `AS (...)` column list.
fn first_union_branch_return(
    arena: &QueryAstArena,
    branch: NodeHandle,
) -> Result<Option<NodeHandle>> {
    match arena.get(branch)? {
        AstNode::QueryStatement { .. } => Ok(arena.get(branch)?.query_return_clause()),
        AstNode::UnionStatement { queries, .. } => match queries.first() {
            Some(&first) => first_union_branch_return(arena, first),
            None => Ok(None),
        },
        _ => Ok(None),
    }
}

/// Renders the whole-union `ORDER BY` / `LIMIT` / `OFFSET` on the outer
/// PostgreSQL `SELECT` that wraps the `cypher()` call.
fn age_union_pagination(
    arena: &QueryAstArena,
    order_by: &[(NodeHandle, bool)],
    skip: &Option<crate::ast::PaginationValue>,
    limit: &Option<crate::ast::PaginationValue>,
) -> Result<String> {
    if matches!(skip, Some(crate::ast::PaginationValue::Parameter(_)))
        || matches!(limit, Some(crate::ast::PaginationValue::Parameter(_)))
    {
        return Err(Error::UnsupportedFeature {
            dialect: "age".to_string(),
            feature: "a parameterised whole-UNION SKIP/LIMIT; the outer PostgreSQL SELECT that wraps the cypher() call cannot bind a Cypher parameter there. Use a literal row count (for example .limit(10)) instead".to_string(),
        });
    }
    let mut sql = String::new();
    if !order_by.is_empty() {
        sql.push_str(" ORDER BY ");
        for (index, &(expression, ascending)) in order_by.iter().enumerate() {
            if index > 0 {
                sql.push_str(", ");
            }
            let name = match arena.get(expression)? {
                AstNode::Identifier(name) => name.as_str(),
                _ => {
                    return Err(Error::UnsupportedFeature {
                        dialect: "age".to_string(),
                        feature:
                            "a whole-UNION ORDER BY expression other than a bare output-column name; name an output column or order each branch before the UNION"
                                .to_string(),
                    });
                }
            };
            sql.push_str(&crate::emitters::quote_sql_ident(name));
            sql.push_str(if ascending { " ASC" } else { " DESC" });
        }
    }
    if let Some(limit) = limit {
        sql.push_str(&format!(" LIMIT {limit}"));
    }
    if let Some(skip) = skip {
        sql.push_str(&format!(" OFFSET {skip}"));
    }
    Ok(sql)
}

/// Returns `true` when Cypher text references a `$name` parameter outside
/// string literals, backtick identifiers, and comments.
///
/// Runtime bulk parameters (`UNWIND $batch AS row`) are not part of the compiled
/// literal parameter map, but AGE still needs the third `cypher()` argument to
/// receive them.
fn contains_cypher_parameter_reference(statement: &str) -> bool {
    let bytes = statement.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        match bytes[i] {
            b'\'' => {
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'\'' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            b'"' => {
                i += 1;
                while i < bytes.len() {
                    match bytes[i] {
                        b'\\' => i += 2,
                        b'"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            b'`' => {
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'`' {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                i += 2;
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i < bytes.len() {
                    if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            b'$' if bytes
                .get(i + 1)
                .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_') =>
            {
                return true;
            }
            _ => i += 1,
        }
    }

    false
}

fn validate_age_ast(arena: &QueryAstArena, root: NodeHandle) -> Result<()> {
    let mut visited = std::collections::HashSet::new();
    validate_age_node(arena, root, &mut visited)
}

fn validate_age_node(
    arena: &QueryAstArena,
    handle: NodeHandle,
    visited: &mut std::collections::HashSet<NodeHandle>,
) -> Result<()> {
    if !visited.insert(handle) {
        return Ok(());
    }
    match arena.get(handle)? {
        AstNode::NodePattern {
            label_expression,
            predicates,
            ..
        } => {
            if let Some(expr) = label_expression {
                if !matches!(expr, LabelExpression::Label(_)) {
                    return Err(Error::UnsupportedFeature {
                        dialect: "age".to_string(),
                        feature: "Node pattern with multiple labels - Apache AGE does not support multiple labels per node pattern".to_string(),
                    });
                }
            }
            for &p in predicates {
                validate_age_node(arena, p, visited)?;
            }
        }
        AstNode::EdgePattern {
            label_expression,
            predicates,
            target_node,
            ..
        } => {
            if let Some(expr) = label_expression {
                if !matches!(expr, LabelExpression::Label(_)) {
                    return Err(Error::UnsupportedFeature {
                        dialect: "age".to_string(),
                        feature: "Relationship pattern with alternative types - Apache AGE does not support relationship type alternation ('|')".to_string(),
                    });
                }
            }
            for &p in predicates {
                validate_age_node(arena, p, visited)?;
            }
            validate_age_node(arena, *target_node, visited)?;
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            validate_age_node(arena, *start_node, visited)?;
            for &e in edges {
                validate_age_node(arena, e, visited)?;
            }
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for &p in paths {
                validate_age_node(arena, p, visited)?;
            }
            if let Some(wh) = where_clause {
                validate_age_node(arena, *wh, visited)?;
            }
        }
        AstNode::WhereClause { root_predicate } => {
            validate_age_node(arena, *root_predicate, visited)?;
        }
        AstNode::BinaryExpression { left, right, .. } => {
            validate_age_node(arena, *left, visited)?;
            validate_age_node(arena, *right, visited)?;
        }
        AstNode::UnaryExpression { operand, .. } => {
            validate_age_node(arena, *operand, visited)?;
        }
        AstNode::FunctionCall { arguments, .. } => {
            for &arg in arguments {
                validate_age_node(arena, arg, visited)?;
            }
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(op) = operand {
                validate_age_node(arena, *op, visited)?;
            }
            for (w, t) in when_then_branches {
                validate_age_node(arena, *w, visited)?;
                validate_age_node(arena, *t, visited)?;
            }
            if let Some(el) = else_branch {
                validate_age_node(arena, *el, visited)?;
            }
        }
        AstNode::ListComprehension {
            list_expression,
            where_filter,
            map_expression,
            ..
        } => {
            validate_age_node(arena, *list_expression, visited)?;
            if let Some(wh) = where_filter {
                validate_age_node(arena, *wh, visited)?;
            }
            if let Some(map) = map_expression {
                validate_age_node(arena, *map, visited)?;
            }
        }
        AstNode::PatternComprehension { .. } => {
            return Err(Error::UnsupportedFeature {
                dialect: "age".to_string(),
                feature: "Pattern comprehension expressions (pattern_comp) - Apache AGE does not support Cypher pattern comprehensions such as [(a)-[:R]->(b) | b.name]"
                    .to_string(),
            });
        }
        AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
            validate_age_node(arena, *subquery, visited)?;
        }
        AstNode::CollectSubquery { .. } => {
            return Err(Error::UnsupportedFeature {
                dialect: "age".to_string(),
                feature: "COLLECT { ... } subquery expressions - Apache AGE does not support Cypher COLLECT subqueries; run the query on Neo4j or Memgraph"
                    .to_string(),
            });
        }
        AstNode::CallSubquery { .. } => {
            return Err(Error::UnsupportedFeature {
                dialect: "age".to_string(),
                feature: "CALL { ... } subquery clauses - Apache AGE does not support Cypher CALL subqueries; run the query on Neo4j, Memgraph or FalkorDB"
                    .to_string(),
            });
        }
        AstNode::ListLiteral(items) => {
            for &item in items {
                validate_age_node(arena, item, visited)?;
            }
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                validate_age_node(arena, *value, visited)?;
            }
        }
        AstNode::MapProjection { target, elements } => {
            validate_age_node(arena, *target, visited)?;
            for element in elements {
                if let crate::ast::MapProjectionElement::Entry { expression, .. } = element {
                    validate_age_node(arena, *expression, visited)?;
                }
            }
        }
        AstNode::LoadCsvClause { .. } => {
            return Err(Error::UnsupportedFeature {
                dialect: "age".to_string(),
                feature: "LOAD CSV clauses (load_csv) - Apache AGE cannot parse `LOAD CSV` inside cypher(); load the file with PostgreSQL and pass the rows as a parameter instead"
                    .to_string(),
            });
        }
        AstNode::PropertyAccess { target, .. } => {
            validate_age_node(arena, *target, visited)?;
        }
        AstNode::UnwindClause { expression, .. } => {
            validate_age_node(arena, *expression, visited)?;
        }
        AstNode::CreateClause { paths } => {
            for &p in paths {
                validate_age_node(arena, p, visited)?;
            }
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            validate_age_node(arena, *path, visited)?;
            for &h in on_create_set {
                validate_age_node(arena, h, visited)?;
            }
            for &h in on_match_set {
                validate_age_node(arena, h, visited)?;
            }
        }
        AstNode::SetClause { items } => {
            for &item in items {
                validate_age_node(arena, item, visited)?;
            }
        }
        AstNode::SetItem { target, value, .. } => {
            validate_age_node(arena, *target, visited)?;
            validate_age_node(arena, *value, visited)?;
        }
        AstNode::SetLabels { labels, .. } => {
            return Err(Error::UnsupportedFeature {
                dialect: "age".to_string(),
                feature: format!(
                    "adding labels ({}) to an existing vertex - Apache AGE vertices support exactly one label",
                    labels.join(", ")
                ),
            });
        }
        AstNode::DeleteClause { targets, .. } => {
            for &t in targets {
                validate_age_node(arena, t, visited)?;
            }
        }
        AstNode::RemoveClause { items } => {
            for &item in items {
                validate_age_node(arena, item, visited)?;
            }
        }
        AstNode::ReturnClause {
            projections,
            order_by,
            ..
        } => {
            if projections.iter().any(|proj| proj.is_wildcard) {
                return Err(Error::UnsupportedFeature {
                    dialect: "age".to_string(),
                    feature: "RETURN * - Apache AGE needs an explicit `AS (column agtype, ...)` list after the cypher() call, so name every returned variable or property instead; WITH * is supported".to_string(),
                });
            }
            for proj in projections {
                validate_age_node(arena, proj.expression, visited)?;
            }
            for (expr, _) in order_by {
                validate_age_node(arena, *expr, visited)?;
            }
        }
        AstNode::WithClause {
            projections,
            where_clause,
            order_by,
            ..
        } => {
            for proj in projections {
                validate_age_node(arena, proj.expression, visited)?;
            }
            if let Some(wh) = where_clause {
                validate_age_node(arena, *wh, visited)?;
            }
            for (expr, _) in order_by {
                validate_age_node(arena, *expr, visited)?;
            }
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for &arg in arguments {
                validate_age_node(arena, arg, visited)?;
            }
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                match clause {
                    QueryClause::LoadCsv(handle)
                    | QueryClause::Unwind(handle)
                    | QueryClause::Match(handle)
                    | QueryClause::Mutation(handle)
                    | QueryClause::With(handle)
                    | QueryClause::Return(handle) => validate_age_node(arena, *handle, visited)?,
                    QueryClause::ProcedureCall(handle) => {
                        validate_age_node(arena, *handle, visited)?
                    }
                    QueryClause::CallSubquery(_) => {
                        return Err(Error::UnsupportedFeature {
                            dialect: "age".to_string(),
                            feature: "CALL { ... } subquery clauses - Apache AGE does not support Cypher CALL subqueries; run the query on Neo4j, Memgraph or FalkorDB"
                                .to_string(),
                        });
                    }
                    QueryClause::Linear(_) => {}
                }
            }
        }
        AstNode::UnionStatement {
            queries, order_by, ..
        } => {
            for &query in queries {
                validate_age_node(arena, query, visited)?;
            }
            for &(expression, _) in order_by {
                validate_age_node(arena, expression, visited)?;
            }
        }
        _ => {}
    }
    Ok(())
}

impl AstVisitor for AgeEmitter {
    fn visit_query(&mut self, arena: &QueryAstArena, root: NodeHandle) -> Result<CompiledQuery> {
        if !is_valid_age_graph_name(&self.graph_name) {
            return Err(crate::error::Error::EmissionError(format!(
                "Invalid Apache AGE graph name '{}'. Graph names must be valid identifiers (alphanumeric and underscores, starting with a letter or underscore, 1 to 63 characters).",
                self.graph_name
            )));
        }
        validate_age_ast(arena, root)?;

        let mut cypher_emitter = CypherEmitter::new()
            .without_execution_mode()
            .without_union_pagination()
            .with_dialect_name("age")
            .with_age_label_predicates()
            .with_age_aggregates()
            .with_age_where_pushed_predicates()
            .with_age_identifier_quoting();
        let cypher_compiled = cypher_emitter.visit_query(arena, root)?;

        let root_node = arena.get(root)?;
        let mut column_defs = Vec::new();
        let mut column_names = Vec::new();
        let mut execution_mode = ExecutionMode::Normal;
        let mut outer_pagination = String::new();

        match root_node {
            AstNode::QueryStatement {
                execution_mode: mode,
                ..
            } => {
                execution_mode = *mode;
                if let Some(ret_handle) = root_node.query_return_clause() {
                    let ret_node = arena.get(ret_handle)?;
                    if let AstNode::ReturnClause { projections, .. } = ret_node {
                        let disambiguated = super::disambiguate_projections(arena, projections)?;
                        for col in disambiguated {
                            column_names.push(col.name.clone());
                            column_defs.push(age_column_definition(&col.name));
                        }
                    }
                }
            }
            AstNode::UnionStatement {
                execution_mode: mode,
                queries,
                order_by,
                skip,
                limit,
                ..
            } => {
                execution_mode = *mode;
                if let Some(&first_branch) = queries.first()
                    && let Some(ret_handle) = first_union_branch_return(arena, first_branch)?
                    && let AstNode::ReturnClause { projections, .. } = arena.get(ret_handle)?
                {
                    let disambiguated = super::disambiguate_projections(arena, projections)?;
                    for col in disambiguated {
                        column_names.push(col.name.clone());
                        column_defs.push(age_column_definition(&col.name));
                    }
                }
                outer_pagination = age_union_pagination(arena, order_by, skip, limit)?;
            }
            AstNode::ProcedureCall {
                execution_mode: mode,
                ..
            } => {
                execution_mode = *mode;
            }
            _ => {}
        }

        let as_clause = if column_defs.is_empty() {
            format!("AS ({})", age_column_definition("result"))
        } else {
            format!("AS ({})", column_defs.join(", "))
        };

        let params_arg = if cypher_compiled.parameters.is_empty()
            && !contains_cypher_parameter_reference(&cypher_compiled.statement)
        {
            String::new()
        } else {
            ", %s".to_string()
        };

        let prefix = match execution_mode {
            ExecutionMode::Normal => "",
            ExecutionMode::Explain => "EXPLAIN ",
            ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => "EXPLAIN ANALYZE ",
        };

        let wrapped_statement = format!(
            "{}SELECT * FROM cypher('{}', $$ {} $${}) {}{}",
            prefix,
            self.graph_name,
            cypher_compiled.statement,
            params_arg,
            as_clause,
            outer_pagination
        );

        // The SQL column-definition list decides the keys PostgreSQL returns, so
        // report those names instead of the Cypher-side projection names.
        let mut columns = cypher_compiled.columns;
        if columns.len() == column_names.len() {
            for (column, name) in columns.iter_mut().zip(column_names) {
                column.name = name.clone();
                if column.alias.is_some() {
                    column.alias = Some(name);
                }
            }
        }

        Ok(CompiledQuery::with_columns(
            wrapped_statement,
            cypher_compiled.parameters,
            execution_mode,
            columns,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::QueryBuilder;
    use crate::visitor::AstVisitor;

    #[test]
    fn detects_runtime_parameters() {
        assert!(contains_cypher_parameter_reference(
            "UNWIND $batch AS row CREATE (n)"
        ));
        assert!(contains_cypher_parameter_reference("RETURN $name"));
        assert!(contains_cypher_parameter_reference("RETURN $_private"));
    }

    #[test]
    fn ignores_parameter_like_text_in_literals_and_comments() {
        assert!(!contains_cypher_parameter_reference("RETURN '$__v0'"));
        assert!(!contains_cypher_parameter_reference(r#"RETURN "$__v0""#));
        assert!(!contains_cypher_parameter_reference("RETURN `$__v0`"));
        assert!(!contains_cypher_parameter_reference("RETURN 1 // $__v0"));
        assert!(!contains_cypher_parameter_reference("RETURN 1 /* $__v0 */"));
        assert!(!contains_cypher_parameter_reference(
            "RETURN 'it\\'s $__v0'"
        ));
    }

    #[test]
    fn age_emitter_unique_column_names_for_multiple_entities() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("a", "", None::<String>)
            .field("r", "", None::<String>)
            .field("b", "", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('test_graph', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN a, r, b $$) AS (\"a\" agtype, \"r\" agtype, \"b\" agtype)"
        );
    }

    #[test]
    fn age_emitter_resolves_name_clashes_deterministically() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .r#return()
            .field("a", "", None::<String>)
            .field("a", "name", None::<String>)
            .field("a", "", None::<String>)
            .field("a", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('test_graph', $$ MATCH (a:Person) RETURN a, a.name, a, a.name $$) AS (\"a\" agtype, \"name\" agtype, \"a_1\" agtype, \"name_1\" agtype)"
        );
    }

    #[test]
    fn age_emitter_rejects_multi_label_node_patterns() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person", "Employee"])
            .r#return()
            .field("p", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "age");
                assert!(feature.contains("Node pattern with multiple labels"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn age_emitter_rejects_alternative_relationship_types() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS", "HATES"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("r", "", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "age");
                assert!(feature.contains("Relationship pattern with alternative types"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn age_emitter_sum_emits_coalesce() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate(
                "n",
                "age",
                crate::ast::AggregationFunc::Sum,
                Some("total_age"),
            );

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN coalesce(sum(n.age), 0) AS total_age $$) AS (\"total_age\" agtype)"
        );
    }

    #[test]
    fn age_emitter_collect_preserves_opencypher_collect() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate(
                "n",
                "city",
                crate::ast::AggregationFunc::Collect,
                Some("cities"),
            );

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN COLLECT(n.city) AS cities $$) AS (\"cities\" agtype)"
        );
    }

    #[test]
    fn age_emitter_grouped_aggregations() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .field("n", "country", Some("country"))
            .select_property_aggregate(
                "n",
                "age",
                crate::ast::AggregationFunc::Sum,
                Some("total_age"),
            )
            .select_property_aggregate(
                "n",
                "city",
                crate::ast::AggregationFunc::Collect,
                Some("cities"),
            );

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN n.country AS country, coalesce(sum(n.age), 0) AS total_age, COLLECT(n.city) AS cities $$) AS (\"country\" agtype, \"total_age\" agtype, \"cities\" agtype)"
        );
    }

    #[test]
    fn age_emitter_empty_input_aggregates() {
        let mut builder = QueryBuilder::new();
        let p0 = builder.literal(false);
        builder
            .match_node(Some("n"), vec!["Person"])
            .where_expr(p0)
            .select_property_aggregate(
                "n",
                "age",
                crate::ast::AggregationFunc::Sum,
                Some("total_age"),
            );

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) WHERE $__v0 RETURN coalesce(sum(n.age), 0) AS total_age $$, %s) AS (\"total_age\" agtype)"
        );
    }

    #[test]
    fn age_emitter_quotes_mixed_case_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("n"), vec!["Person"])
            .r#return()
            .field("n", "name", Some("ColumnName"));

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN n.name AS ColumnName $$) AS (\"ColumnName\" agtype)"
        );
    }

    #[test]
    fn age_emitter_quotes_reserved_word_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("n"), vec!["Person"])
            .r#return()
            .field("n", "name", Some("select"))
            .field("n", "age", Some("order"));

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN n.name AS `select`, n.age AS `order` $$) AS (\"select\" agtype, \"order\" agtype)"
        );
    }

    #[test]
    fn age_columns_match_emitted_sql_aliases() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("n"), vec!["Person"])
            .r#return()
            .field("n", "name", None::<String>)
            .field("n", "age", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert!(
            compiled
                .statement
                .contains("AS (\"name\" agtype, \"age\" agtype)")
        );
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            vec!["name", "age"]
        );
    }

    #[test]
    fn age_columns_match_disambiguated_sql_aliases() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("a", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert!(
            compiled
                .statement
                .contains("AS (\"name\" agtype, \"name_1\" agtype)")
        );
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|column| column.name.as_str())
                .collect::<Vec<_>>(),
            vec!["name", "name_1"]
        );
    }

    #[test]
    fn age_column_definition_escapes_embedded_double_quote() {
        assert_eq!(
            age_column_definition("quoted\"alias"),
            "\"quoted\"\"alias\" agtype"
        );
    }

    #[test]
    fn age_emitter_order_by_alias_keeps_alias_case() {
        let mut builder = QueryBuilder::new();
        let alias = builder.ident("ColumnName");
        builder
            .r#match()
            .node(Some("n"), vec!["Person"])
            .r#return()
            .field("n", "name", Some("ColumnName"))
            .order_by(alias, true);

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN n.name AS ColumnName ORDER BY ColumnName ASC $$) AS (\"ColumnName\" agtype)"
        );
    }

    #[test]
    fn age_emitter_quotes_aggregate_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate(
                "n",
                "age",
                crate::ast::AggregationFunc::Sum,
                Some("TotalAge"),
            );

        let (arena, root) = builder.build();
        let mut emitter = AgeEmitter::new("age_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (n:Person) RETURN coalesce(sum(n.age), 0) AS TotalAge $$) AS (\"TotalAge\" agtype)"
        );
    }

    #[test]
    fn age_emitter_keeps_pushed_predicates_in_where_and_moves_inline_maps() {
        use crate::{CompileOptions, Dialect, LiteralValue, compile};

        // 1. Pushed equality on list/map/scalar stays in WHERE, keeping = semantics.
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Item"])
            .where_eq(
                "p",
                "tags",
                LiteralValue::List(vec![LiteralValue::Int64(1)]),
            )
            .where_gt("p", "count", 2i64)
            .field("p", "name", None::<String>);

        let compiled = compile(
            &builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (p:Item) WHERE (p.`count` > $__v0) AND (p.tags = $__v1) RETURN p.name $$, %s) AS (\"name\" agtype)"
        );

        // 2. OPTIONAL MATCH keeps pushed predicates inside OPTIONAL MATCH ... WHERE.
        let mut opt_builder = QueryBuilder::new();
        opt_builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node(Some("b"), vec!["Item"])
            .where_eq(
                "b",
                "tags",
                LiteralValue::List(vec![LiteralValue::Int64(1)]),
            )
            .r#return()
            .field("a", "name", None::<String>)
            .field("b", "name", Some("item_name"));

        let opt_compiled = compile(
            &opt_builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap();
        assert_eq!(
            opt_compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (a:Person) OPTIONAL MATCH (b:Item) WHERE b.tags = $__v0 RETURN a.name, b.name AS item_name $$, %s) AS (\"name\" agtype, \"item_name\" agtype)"
        );

        // 3. User-written inline property maps move to WHERE alongside a pushed predicate.
        let mut inline_builder = QueryBuilder::new();
        inline_builder
            .r#match()
            .node_with_props(Some("p"), vec!["Item"], vec![("kind", "book")])
            .where_eq(
                "p",
                "tags",
                LiteralValue::List(vec![LiteralValue::Int64(1)]),
            )
            .r#return()
            .field("p", "name", None::<String>);

        let inline_compiled = compile(
            &inline_builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap();
        assert_eq!(
            inline_compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (p:Item) WHERE (p.kind = $__v0) AND (p.tags = $__v1) RETURN p.name $$, %s) AS (\"name\" agtype)"
        );
    }

    #[test]
    fn age_emitter_backtick_quotes_reserved_variables_and_properties() {
        use crate::{CompileOptions, Dialect, compile};
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("match"), vec!["Person"])
            .where_eq("match", "order", "x")
            .field("match", "order", None::<String>);

        let compiled = compile(
            &builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM cypher('age_graph', $$ MATCH (`match`:Person) WHERE `match`.`order` = $__v0 RETURN `match`.`order` $$, %s) AS (\"order\" agtype)"
        );
    }

    #[test]
    fn age_validation_reports_with_error_before_mutation_error() {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);

        let path = builder.subquery(|q| {
            q.node_var("p")
                .to_types(vec!["KNOWS"])
                .node(Some("f"), vec!["Person"]);
        });
        let projected = builder.prop("f", "name");
        let comprehension = builder.pattern_comprehension(path, None, projected);
        builder
            .r#with()
            .custom_expr(comprehension, Some("friend_names"));

        builder.create().node(Some("n"), vec!["Person", "Employee"]);

        let (arena, root) = builder.build();
        let error = AgeEmitter::new("age_graph")
            .visit_query(&arena, root)
            .unwrap_err();

        match error {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "age");
                // Pipeline order validates WITH before the later CREATE, so the
                // WITH pattern-comprehension error wins over the multi-label one.
                assert!(feature.contains("Pattern comprehension"), "{feature}");
                assert!(!feature.contains("multiple labels"), "{feature}");
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn age_emitter_rejects_load_csv() {
        use crate::{CompileOptions, Dialect, compile};
        let mut builder = QueryBuilder::new();
        builder
            .load_csv("file:///tmp/rows.csv", true, "row")
            .r#return()
            .field("row", "name", None::<String>);

        let error = compile(
            &builder,
            Dialect::age("age_graph"),
            &CompileOptions::default(),
        )
        .unwrap_err();
        assert_eq!(error.code().as_str(), "UNSUPPORTED_FEATURE");
        assert!(error.to_string().contains("LOAD CSV"), "{error}");
    }
}
