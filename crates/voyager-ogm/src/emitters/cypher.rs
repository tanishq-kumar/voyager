//! openCypher & Cypher 25 Dialect Emitter.

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LiteralValue, NodeHandle,
    PaginationValue, ProjectionItem, QueryAstArena, UnaryOp,
};
use crate::error::{Error, Result};
use crate::visitor::{AstVisitor, ColumnMeta, CompiledQuery};
use std::collections::HashMap;

/// Returns `true` when `name` is a GQL function alias that only Cypher 25 defines
/// and that the `cypher` emitter cannot lower to an openCypher equivalent.
///
/// `lower`, `char_length`, `character_length` and `upper` are not listed: they keep
/// their openCypher rewrites on `cypher`, and the first two keep their GQL spelling
/// on `cypher_25` because Neo4j 2026.04 accepts them. The listed aliases are rejected
/// on `cypher` with [`Error::UnsupportedFeature`]; on `cypher_25` the four temporal
/// spellings are rewritten to the openCypher names and the rest are emitted as
/// written.
fn is_cypher_25_only_function_alias(name: &str) -> bool {
    matches!(
        name,
        "ceiling"
            | "ln"
            | "local_time"
            | "local_datetime"
            | "zoned_time"
            | "zoned_datetime"
            | "duration_between"
            | "collect_list"
            | "percentile_cont"
            | "percentile_disc"
            | "stdev_samp"
            | "stdev_pop"
    )
}

/// Emits standardized, parameterized openCypher 9 and Cypher 25 query strings.
#[derive(Debug)]
pub struct CypherEmitter {
    param_counter: usize,
    parameters: HashMap<String, LiteralValue>,
    buffer: String,
    ignore_execution_mode: bool,
    node_params: HashMap<NodeHandle, String>,
    age_label_predicates: bool,
    age_aggregates: bool,
    age_where_pushed_predicates: bool,
    falkordb: bool,
    cypher_25: bool,
    dialect_name: &'static str,
}

impl CypherEmitter {
    /// Creates a fresh Cypher emitter instance.
    pub fn new() -> Self {
        Self {
            param_counter: 0,
            parameters: HashMap::new(),
            buffer: String::with_capacity(256),
            ignore_execution_mode: false,
            node_params: HashMap::new(),
            age_label_predicates: false,
            age_aggregates: false,
            age_where_pushed_predicates: false,
            falkordb: false,
            cypher_25: false,
            dialect_name: "cypher",
        }
    }

    /// Emits the Cypher 25 forms of constructs that have a dedicated Cypher 25 spelling.
    ///
    /// Label predicates become `IS LABELED`, and the GQL function aliases Neo4j
    /// 2026.04 accepts (`path_length`, `collect_list`, `duration_between`, `ceiling`,
    /// `ln`, `percentile_cont`, `percentile_disc`, `stdev_samp`, `stdev_pop`, `lower`
    /// and `char_length`) keep their GQL spelling. The temporal aliases Neo4j 2026.04
    /// rejects (`local_datetime`, `local_time`, `zoned_datetime`, `zoned_time`) are
    /// rewritten to `localdatetime`, `localtime`, `datetime` and `time`, and
    /// `cardinality` becomes `size`; `character_length` and `upper` keep their
    /// `size`/`toUpper` rewrites. The output therefore needs Neo4j 2026.04 or later.
    /// Every other construct keeps the openCypher output.
    pub fn for_cypher_25(mut self) -> Self {
        self.cypher_25 = true;
        self.dialect_name = "cypher_25";
        self
    }

    /// Overrides the dialect name used in [`Error::UnsupportedFeature`] messages.
    pub fn with_dialect_name(mut self, name: &'static str) -> Self {
        self.dialect_name = name;
        self
    }

    /// Configures the emitter to ignore execution mode prefixes (used by subqueries and outer wrappers like Apache AGE).
    pub fn without_execution_mode(mut self) -> Self {
        self.ignore_execution_mode = true;
        self
    }

    /// Renders label predicates in the form Apache AGE accepts.
    ///
    /// Apache AGE rejects `i:TextNode` in a `WHERE` clause, but accepts
    /// `label(i) = 'TextNode'` for both nodes and relationships.
    pub fn with_age_label_predicates(mut self) -> Self {
        self.age_label_predicates = true;
        self
    }

    /// Enables Apache AGE aggregate null parity (emits `coalesce(sum(...), 0)` for SUM).
    pub fn with_age_aggregates(mut self) -> Self {
        self.age_aggregates = true;
        self
    }

    /// Emits optimizer-pushed node-pattern predicates as `WHERE` equality conjuncts
    /// on their enclosing `MATCH` clause instead of inline `{prop: val}` maps.
    ///
    /// Apache AGE evaluates pattern property maps as agtype containment (`@>`),
    /// which differs from `=` for list and map values.
    pub fn with_age_where_pushed_predicates(mut self) -> Self {
        self.age_where_pushed_predicates = true;
        self
    }

    /// Restricts emission to the Cypher subset FalkorDB accepts.
    ///
    /// FalkorDB implements openCypher 9 but not the Cypher 5 existential
    /// subquery block (`EXISTS { MATCH ... }`), so those constructs fail at
    /// compile time with a clear [`Error::UnsupportedFeature`] instead of
    /// producing a statement the server rejects.
    pub fn for_falkordb(mut self) -> Self {
        self.falkordb = true;
        self.dialect_name = "falkordb";
        self
    }

    fn emit_pattern_predicate(
        &mut self,
        arena: &QueryAstArena,
        pred_handle: NodeHandle,
    ) -> Result<()> {
        let pred_node = arena.get(pred_handle)?;
        if let AstNode::BinaryExpression {
            left,
            op: BinaryOp::Eq,
            right,
        } = pred_node
        {
            let left_node = arena.get(*left)?;
            let right_node = arena.get(*right)?;
            if let AstNode::PropertyAccess { property, .. } = left_node {
                self.buffer.push_str(property);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *right, false)?;
                return Ok(());
            } else if let AstNode::PropertyAccess { property, .. } = right_node {
                self.buffer.push_str(property);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *left, false)?;
                return Ok(());
            } else if let AstNode::Identifier(ident) = left_node {
                self.buffer.push_str(ident);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *right, false)?;
                return Ok(());
            } else if let AstNode::Identifier(ident) = right_node {
                self.buffer.push_str(ident);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *left, false)?;
                return Ok(());
            }
        }
        self.emit_expression(arena, pred_handle, false)
    }

    fn emit_node_pattern(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::NodePattern {
            variable,
            label_expression,
            predicates,
        } = node
        {
            self.buffer.push('(');
            if let Some(var) = variable {
                self.buffer.push_str(var);
            }
            crate::emitters::emit_cypher_node_labels(&mut self.buffer, label_expression.as_ref());
            let mut emitted_inline = 0usize;
            for &pred_handle in predicates {
                if self.age_where_pushed_predicates
                    && arena.is_pushed_node_predicate(handle, pred_handle)
                {
                    continue;
                }
                if emitted_inline == 0 {
                    self.buffer.push_str(" {");
                } else {
                    self.buffer.push_str(", ");
                }
                self.emit_pattern_predicate(arena, pred_handle)?;
                emitted_inline += 1;
            }
            if emitted_inline > 0 {
                self.buffer.push('}');
            }
            self.buffer.push(')');
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected NodePattern, got {node:?}"
            )))
        }
    }

    fn emit_edge_pattern(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::EdgePattern {
            variable,
            label_expression,
            direction,
            min_hops,
            max_hops,
            predicates,
            target_node,
        } = node
        {
            match direction {
                Direction::Incoming => self.buffer.push_str("<-["),
                Direction::Outgoing | Direction::Undirected => self.buffer.push_str("-["),
            }

            if let Some(var) = variable {
                self.buffer.push_str(var);
            }

            crate::emitters::emit_cypher_edge_labels(&mut self.buffer, label_expression.as_ref());

            if min_hops.is_some() || max_hops.is_some() {
                self.buffer.push('*');
                if let Some(min) = min_hops {
                    self.buffer.push_str(&min.to_string());
                } else if max_hops.is_some() {
                    self.buffer.push('1');
                }
                self.buffer.push_str("..");
                if let Some(max) = max_hops {
                    self.buffer.push_str(&max.to_string());
                }
            }

            if !predicates.is_empty() {
                self.buffer.push_str(" {");
                for (i, &pred_handle) in predicates.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_pattern_predicate(arena, pred_handle)?;
                }
                self.buffer.push('}');
            }

            match direction {
                Direction::Outgoing => self.buffer.push_str("]->"),
                Direction::Incoming | Direction::Undirected => self.buffer.push_str("]-"),
            }

            self.emit_node_pattern(arena, *target_node)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected EdgePattern, got {node:?}"
            )))
        }
    }

    fn emit_path(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::NodePattern { .. } => self.emit_node_pattern(arena, handle),
            AstNode::PathChain {
                path_variable,
                path_mode,
                start_node,
                edges,
            } => {
                if *path_mode != crate::ast::PathMode::None {
                    tracing::warn!(
                        mode = path_mode.as_str(),
                        "Cypher does not support explicit path search modes ({}); omitting mode keyword to maintain syntax compatibility",
                        path_mode.as_str()
                    );
                }
                if let Some(var) = path_variable {
                    self.buffer.push_str(var);
                    self.buffer.push_str(" = ");
                }
                self.emit_node_pattern(arena, *start_node)?;
                for &edge_handle in edges {
                    self.emit_edge_pattern(arena, edge_handle)?;
                }
                Ok(())
            }
            AstNode::MatchClause { paths, .. } if !paths.is_empty() => {
                for (p_idx, &p) in paths.iter().enumerate() {
                    if p_idx > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_path(arena, p)?;
                }
                Ok(())
            }
            AstNode::QueryStatement { matches, .. } if !matches.is_empty() => {
                for (m_idx, &m) in matches.iter().enumerate() {
                    if m_idx > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_path(arena, m)?;
                }
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Expected PathChain or NodePattern, got {other:?}"
            ))),
        }
    }

    fn emit_expression(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        nested: bool,
    ) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::Identifier(id) => {
                self.buffer.push_str(id);
                Ok(())
            }
            AstNode::NodePattern {
                variable: Some(var),
                ..
            } => {
                self.buffer.push_str(var);
                Ok(())
            }
            AstNode::EdgePattern {
                variable: Some(var),
                ..
            } => {
                self.buffer.push_str(var);
                Ok(())
            }
            AstNode::Parameter(param) => {
                self.buffer.push('$');
                self.buffer.push_str(param);
                Ok(())
            }
            AstNode::PropertyAccess { target, property } => {
                self.emit_expression(arena, *target, false)?;
                if !property.is_empty() {
                    self.buffer.push('.');
                    self.buffer.push_str(property);
                }
                Ok(())
            }
            AstNode::LabelPredicate { variable, labels } => {
                if self.cypher_25 {
                    self.buffer.push_str(variable);
                    self.buffer.push_str(" IS LABELED ");
                    for (index, label) in labels.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push('&');
                        }
                        self.buffer.push_str(label);
                    }
                    return Ok(());
                }
                if self.age_label_predicates {
                    let wrap = nested && labels.len() > 1;
                    if wrap {
                        self.buffer.push('(');
                    }
                    for (index, label) in labels.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(" AND ");
                        }
                        self.buffer.push_str("label(");
                        self.buffer.push_str(variable);
                        self.buffer.push_str(") = '");
                        self.buffer.push_str(label);
                        self.buffer.push('\'');
                    }
                    if wrap {
                        self.buffer.push(')');
                    }
                    return Ok(());
                }
                self.buffer.push_str(variable);
                for label in labels {
                    self.buffer.push(':');
                    self.buffer.push_str(label);
                }
                Ok(())
            }
            AstNode::Literal(lit) => {
                if let Some(param_name) = self.node_params.get(&handle) {
                    self.buffer.push('$');
                    self.buffer.push_str(param_name);
                    return Ok(());
                }
                let param_name = format!("p{}", self.param_counter);
                self.param_counter += 1;
                self.buffer.push('$');
                self.buffer.push_str(&param_name);
                self.parameters.insert(param_name.clone(), lit.clone());
                self.node_params.insert(handle, param_name);
                Ok(())
            }
            AstNode::BinaryExpression { left, op, right } => {
                if matches!(op, BinaryOp::NotIn) {
                    if nested {
                        self.buffer.push('(');
                    }
                    self.buffer.push_str("NOT (");
                    self.emit_expression(arena, *left, true)?;
                    self.buffer.push_str(" IN ");
                    self.emit_expression(arena, *right, true)?;
                    self.buffer.push(')');
                    if nested {
                        self.buffer.push(')');
                    }
                    return Ok(());
                }
                if nested {
                    self.buffer.push('(');
                }
                self.emit_expression(arena, *left, true)?;
                match op {
                    BinaryOp::Concat => self.buffer.push_str(" + "),
                    other => {
                        self.buffer.push(' ');
                        self.buffer.push_str(&other.to_string());
                        self.buffer.push(' ');
                    }
                }
                self.emit_expression(arena, *right, true)?;
                if nested {
                    self.buffer.push(')');
                }
                Ok(())
            }
            AstNode::UnaryExpression { op, operand } => match op {
                UnaryOp::Not => {
                    self.buffer.push_str("NOT (");
                    self.emit_expression(arena, *operand, false)?;
                    self.buffer.push(')');
                    Ok(())
                }
                UnaryOp::Neg => {
                    self.buffer.push('-');
                    self.emit_expression(arena, *operand, true)
                }
                UnaryOp::IsNull => {
                    self.emit_expression(arena, *operand, true)?;
                    self.buffer.push_str(" IS NULL");
                    Ok(())
                }
                UnaryOp::IsNotNull => {
                    self.emit_expression(arena, *operand, true)?;
                    self.buffer.push_str(" IS NOT NULL");
                    Ok(())
                }
            },
            AstNode::FunctionCall { name, arguments } => {
                // Cypher has no `power()` function; exponentiation is the infix `^`
                // operator, which openCypher engines (Neo4j, Memgraph, FalkorDB) and
                // Apache AGE all implement.
                if name.eq_ignore_ascii_case("power") && arguments.len() == 2 {
                    self.buffer.push('(');
                    self.emit_expression(arena, arguments[0], true)?;
                    self.buffer.push_str(" ^ ");
                    self.emit_expression(arena, arguments[1], true)?;
                    self.buffer.push(')');
                    return Ok(());
                }
                let lower_name = name.to_ascii_lowercase();
                if !self.cypher_25 && is_cypher_25_only_function_alias(&lower_name) {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.to_string(),
                        feature: format!(
                            "the GQL function alias '{name}(...)' is Cypher 25 syntax; \
                             compile with dialect 'cypher_25'"
                        ),
                    });
                }
                let cypher_func = match lower_name.as_str() {
                    "cardinality" => "size",
                    "char_length" if !self.cypher_25 => "size",
                    "character_length" => "size",
                    "lower" if !self.cypher_25 => "toLower",
                    "upper" => "toUpper",
                    "path_length" if !self.cypher_25 => "length",
                    "local_datetime" if self.cypher_25 => "localdatetime",
                    "local_time" if self.cypher_25 => "localtime",
                    "zoned_datetime" if self.cypher_25 => "datetime",
                    "zoned_time" if self.cypher_25 => "time",
                    "distance" | "point.distance" | "point_distance" => "point.distance",
                    _ => name.as_str(),
                };
                self.buffer.push_str(cypher_func);
                self.buffer.push('(');
                for (i, &arg) in arguments.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, arg, false)?;
                }
                self.buffer.push(')');
                Ok(())
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                self.buffer.push_str("CASE");
                if let Some(op) = operand {
                    self.buffer.push(' ');
                    self.emit_expression(arena, *op, false)?;
                }
                for (when_expr, then_expr) in when_then_branches {
                    self.buffer.push_str(" WHEN ");
                    self.emit_expression(arena, *when_expr, false)?;
                    self.buffer.push_str(" THEN ");
                    self.emit_expression(arena, *then_expr, false)?;
                }
                if let Some(else_expr) = else_branch {
                    self.buffer.push_str(" ELSE ");
                    self.emit_expression(arena, *else_expr, false)?;
                }
                self.buffer.push_str(" END");
                Ok(())
            }
            AstNode::ListComprehension {
                variable,
                list_expression,
                where_filter,
                map_expression,
            } => {
                self.buffer.push('[');
                self.buffer.push_str(variable);
                self.buffer.push_str(" IN ");
                self.emit_expression(arena, *list_expression, false)?;
                if let Some(wh) = where_filter {
                    self.buffer.push_str(" WHERE ");
                    self.emit_expression(arena, *wh, false)?;
                }
                if let Some(map) = map_expression {
                    self.buffer.push_str(" | ");
                    self.emit_expression(arena, *map, false)?;
                }
                self.buffer.push(']');
                Ok(())
            }
            AstNode::PatternComprehension {
                path,
                where_filter,
                projection,
            } => {
                self.buffer.push('[');
                self.emit_path(arena, *path)?;
                if let Some(wh) = where_filter {
                    self.buffer.push_str(" WHERE ");
                    self.emit_expression(arena, *wh, false)?;
                }
                self.buffer.push_str(" | ");
                self.emit_expression(arena, *projection, false)?;
                self.buffer.push(']');
                Ok(())
            }
            AstNode::ExistsSubquery { subquery } => {
                if self.falkordb {
                    return Err(Error::UnsupportedFeature {
                        dialect: "falkordb".to_string(),
                        feature: "EXISTS { MATCH ... } existential subqueries (FalkorDB only \
                                  supports openCypher 9 pattern predicates such as \
                                  `WHERE (a)-[:REL]->(b)`)"
                            .to_string(),
                    });
                }
                self.buffer.push_str("EXISTS { ");
                self.emit_subquery_body(arena, *subquery)?;
                self.buffer.push_str(" }");
                Ok(())
            }
            AstNode::CountSubquery { subquery } => {
                self.buffer.push_str("COUNT { ");
                self.emit_subquery_body(arena, *subquery)?;
                self.buffer.push_str(" }");
                Ok(())
            }
            AstNode::ListLiteral(items) => {
                self.buffer.push('[');
                for (i, &item) in items.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, item, false)?;
                }
                self.buffer.push(']');
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Unsupported expression node: {other:?}"
            ))),
        }
    }

    fn emit_subquery_body(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::NodePattern { .. } | AstNode::PathChain { .. } => {
                self.buffer.push_str("MATCH ");
                self.emit_path(arena, handle)?;
            }
            AstNode::MatchClause {
                optional,
                paths,
                where_clause,
            } => {
                self.emit_match_clause(arena, *optional, paths, *where_clause)?;
            }
            AstNode::QueryStatement { .. } => {
                let mut nested_emitter = CypherEmitter::new().without_execution_mode();
                nested_emitter.age_label_predicates = self.age_label_predicates;
                nested_emitter.age_aggregates = self.age_aggregates;
                nested_emitter.age_where_pushed_predicates = self.age_where_pushed_predicates;
                nested_emitter.falkordb = self.falkordb;
                nested_emitter.cypher_25 = self.cypher_25;
                nested_emitter.dialect_name = self.dialect_name;
                nested_emitter.param_counter = self.param_counter;
                let compiled = nested_emitter.visit_query(arena, handle)?;
                self.buffer.push_str(&compiled.statement);
                self.param_counter = nested_emitter.param_counter;
                self.parameters.extend(compiled.parameters);
            }
            AstNode::WhereClause { .. } => {
                self.emit_where(arena, handle)?;
            }
            _ => {
                self.emit_expression(arena, handle, false)?;
            }
        }
        Ok(())
    }

    fn emit_where(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::WhereClause { root_predicate } = node {
            self.buffer.push_str(" WHERE ");
            self.emit_expression(arena, *root_predicate, false)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected WhereClause, got {node:?}"
            )))
        }
    }

    fn collect_pushed_node_predicates_in_path(
        &self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        visited_nodes: &mut Vec<NodeHandle>,
        out: &mut Vec<NodeHandle>,
    ) -> Result<()> {
        match arena.get(handle)? {
            AstNode::NodePattern { predicates, .. } => {
                if !visited_nodes.contains(&handle) {
                    visited_nodes.push(handle);
                    for &pred_h in predicates {
                        if arena.is_pushed_node_predicate(handle, pred_h) && !out.contains(&pred_h)
                        {
                            out.push(pred_h);
                        }
                    }
                }
            }
            AstNode::PathChain {
                start_node, edges, ..
            } => {
                self.collect_pushed_node_predicates_in_path(
                    arena,
                    *start_node,
                    visited_nodes,
                    out,
                )?;
                for &edge_h in edges {
                    if let AstNode::EdgePattern { target_node, .. } = arena.get(edge_h)? {
                        self.collect_pushed_node_predicates_in_path(
                            arena,
                            *target_node,
                            visited_nodes,
                            out,
                        )?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_match_clause(
        &mut self,
        arena: &QueryAstArena,
        optional: bool,
        paths: &[NodeHandle],
        where_clause: Option<NodeHandle>,
    ) -> Result<()> {
        if optional {
            self.buffer.push_str("OPTIONAL MATCH ");
        } else {
            self.buffer.push_str("MATCH ");
        }

        let mut pushed_preds = Vec::new();
        if self.age_where_pushed_predicates {
            let mut visited_nodes = Vec::new();
            for &path_handle in paths {
                self.collect_pushed_node_predicates_in_path(
                    arena,
                    path_handle,
                    &mut visited_nodes,
                    &mut pushed_preds,
                )?;
            }
        }

        for (p_idx, &path_handle) in paths.iter().enumerate() {
            if p_idx > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_path(arena, path_handle)?;
        }

        if pushed_preds.is_empty() {
            if let Some(wh) = where_clause {
                self.emit_where(arena, wh)?;
            }
            return Ok(());
        }

        let mut conjuncts =
            Vec::with_capacity(usize::from(where_clause.is_some()) + pushed_preds.len());
        if let Some(wh) = where_clause {
            let node = arena.get(wh)?;
            if let AstNode::WhereClause { root_predicate } = node {
                conjuncts.push(*root_predicate);
            } else {
                return Err(Error::AstInvariantViolation(format!(
                    "Expected WhereClause, got {node:?}"
                )));
            }
        }
        conjuncts.extend(pushed_preds);

        self.buffer.push_str(" WHERE ");
        if conjuncts.len() == 1 {
            self.emit_expression(arena, conjuncts[0], false)?;
        } else {
            for (idx, &item) in conjuncts.iter().enumerate() {
                if idx > 0 {
                    self.buffer.push_str(" AND ");
                }
                self.emit_expression(arena, item, true)?;
            }
        }
        Ok(())
    }

    fn emit_projection_item(&mut self, arena: &QueryAstArena, proj: &ProjectionItem) -> Result<()> {
        if let Some(func) = proj.aggregation {
            match func {
                AggregationFunc::Count => self.buffer.push_str("COUNT("),
                AggregationFunc::CountDistinct => self.buffer.push_str("COUNT(DISTINCT "),
                AggregationFunc::Sum => {
                    if self.age_aggregates {
                        self.buffer.push_str("coalesce(sum(");
                    } else {
                        self.buffer.push_str("SUM(");
                    }
                }
                AggregationFunc::Avg => self.buffer.push_str("AVG("),
                AggregationFunc::Min => self.buffer.push_str("MIN("),
                AggregationFunc::Max => self.buffer.push_str("MAX("),
                AggregationFunc::Collect => self.buffer.push_str("COLLECT("),
            }
            self.emit_expression(arena, proj.expression, false)?;
            if self.age_aggregates && func == AggregationFunc::Sum {
                self.buffer.push_str("), 0)");
            } else {
                self.buffer.push(')');
            }
        } else {
            self.emit_expression(arena, proj.expression, false)?;
        }

        if let Some(alias) = &proj.alias {
            self.buffer.push_str(" AS ");
            self.buffer.push_str(alias);
        }
        Ok(())
    }

    fn emit_return(
        &mut self,
        arena: &QueryAstArena,
        projections: &[ProjectionItem],
        distinct: bool,
        order_by: &[(NodeHandle, bool)],
        skip: Option<PaginationValue>,
        limit: Option<PaginationValue>,
    ) -> Result<()> {
        self.buffer.push_str(" RETURN ");
        if distinct {
            self.buffer.push_str("DISTINCT ");
        }

        for (i, proj) in projections.iter().enumerate() {
            if i > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_projection_item(arena, proj)?;
        }

        if !order_by.is_empty() {
            self.buffer.push_str(" ORDER BY ");
            for (i, (order_expr, is_asc)) in order_by.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, *order_expr, false)?;
                if *is_asc {
                    self.buffer.push_str(" ASC");
                } else {
                    self.buffer.push_str(" DESC");
                }
            }
        }

        if let Some(s) = skip {
            self.buffer.push_str(&format!(" SKIP {s}"));
        }

        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
        }

        Ok(())
    }

    fn emit_set_item(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::SetItem {
            target,
            value,
            is_merge,
        } = node
        {
            self.emit_expression(arena, *target, false)?;
            if *is_merge {
                self.buffer.push_str(" += ");
            } else {
                self.buffer.push_str(" = ");
            }
            self.emit_expression(arena, *value, false)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected SetItem, got {node:?}"
            )))
        }
    }

    fn emit_create(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::CreateClause { paths } = node {
            self.buffer.push_str("CREATE ");
            for (i, &p) in paths.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_path(arena, p)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected CreateClause, got {node:?}"
            )))
        }
    }

    fn emit_merge(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } = node
        {
            self.buffer.push_str("MERGE ");
            self.emit_path(arena, *path)?;

            if !on_create_set.is_empty() {
                self.buffer.push_str(" ON CREATE SET ");
                for (i, &item) in on_create_set.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_set_item(arena, item)?;
                }
            }

            if !on_match_set.is_empty() {
                self.buffer.push_str(" ON MATCH SET ");
                for (i, &item) in on_match_set.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_set_item(arena, item)?;
                }
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected MergeClause, got {node:?}"
            )))
        }
    }

    fn emit_set(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::SetClause { items } = node {
            self.buffer.push_str("SET ");
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_set_item(arena, item)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected SetClause, got {node:?}"
            )))
        }
    }

    fn emit_delete(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::DeleteClause { detach, targets } = node {
            if *detach {
                self.buffer.push_str("DETACH DELETE ");
            } else {
                self.buffer.push_str("DELETE ");
            }
            for (i, &t) in targets.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, t, false)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected DeleteClause, got {node:?}"
            )))
        }
    }

    fn emit_remove(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::RemoveClause { items } = node {
            self.buffer.push_str("REMOVE ");
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, item, false)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected RemoveClause, got {node:?}"
            )))
        }
    }

    fn emit_unwind(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::UnwindClause { expression, alias } = node {
            self.buffer.push_str("UNWIND ");
            self.emit_expression(arena, *expression, false)?;
            self.buffer.push_str(" AS ");
            self.buffer.push_str(alias);
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected UnwindClause, got {node:?}"
            )))
        }
    }

    fn emit_load_csv(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::LoadCsvClause {
            url,
            with_headers,
            alias,
        } = node
        {
            self.buffer.push_str("LOAD CSV ");
            if *with_headers {
                self.buffer.push_str("WITH HEADERS ");
            }
            self.buffer.push_str("FROM ");
            self.emit_expression(arena, *url, false)?;
            self.buffer.push_str(" AS ");
            self.buffer.push_str(alias);
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected LoadCsvClause, got {node:?}"
            )))
        }
    }

    fn emit_with(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::WithClause {
            distinct,
            projections,
            order_by,
            skip,
            limit,
            where_clause,
        } = node
        {
            self.buffer.push_str("WITH ");
            if *distinct {
                self.buffer.push_str("DISTINCT ");
            }
            for (i, item) in projections.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_projection_item(arena, item)?;
            }
            if let Some(wh) = where_clause {
                self.emit_where(arena, *wh)?;
            }
            if !order_by.is_empty() {
                self.buffer.push_str(" ORDER BY ");
                for (i, &(expr_handle, is_asc)) in order_by.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, expr_handle, false)?;
                    if is_asc {
                        self.buffer.push_str(" ASC");
                    } else {
                        self.buffer.push_str(" DESC");
                    }
                }
            }
            if let Some(s) = skip {
                self.buffer.push_str(&format!(" SKIP {s}"));
            }
            if let Some(l) = limit {
                self.buffer.push_str(&format!(" LIMIT {l}"));
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected WithClause, got {node:?}"
            )))
        }
    }
}

impl Default for CypherEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl AstVisitor for CypherEmitter {
    fn visit_query(&mut self, arena: &QueryAstArena, root: NodeHandle) -> Result<CompiledQuery> {
        crate::emitters::validate_query_identifiers(arena, root)?;
        self.buffer.clear();
        self.parameters.clear();
        self.node_params.clear();
        self.param_counter = 0;

        let root_node = arena.get(root)?;
        match root_node {
            AstNode::QueryStatement {
                execution_mode,
                load_csv,
                unwinds,
                matches,
                linear_clauses,
                with_clauses,
                mutations,
                return_clause,
            } => {
                if !self.ignore_execution_mode {
                    match execution_mode {
                        ExecutionMode::Normal => {}
                        ExecutionMode::Explain => {
                            self.buffer.push_str("EXPLAIN ");
                        }
                        ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => {
                            self.buffer.push_str("PROFILE ");
                        }
                    }
                }

                let mut has_emitted = false;

                if let Some(load_csv_handle) = load_csv {
                    self.emit_load_csv(arena, *load_csv_handle)?;
                    has_emitted = true;
                }

                for &unwind_handle in unwinds {
                    if has_emitted {
                        self.buffer.push(' ');
                    }
                    has_emitted = true;
                    self.emit_unwind(arena, unwind_handle)?;
                }

                for &match_handle in matches {
                    if has_emitted {
                        self.buffer.push(' ');
                    }
                    has_emitted = true;

                    let match_node = arena.get(match_handle)?;
                    if let AstNode::MatchClause {
                        optional,
                        paths,
                        where_clause,
                    } = match_node
                    {
                        self.emit_match_clause(arena, *optional, paths, *where_clause)?;
                    }
                }

                for &lin_handle in linear_clauses {
                    if has_emitted {
                        self.buffer.push(' ');
                    }
                    has_emitted = true;
                    let lin_node = arena.get(lin_handle)?;
                    match lin_node {
                        AstNode::LetClause {
                            variable,
                            expression,
                        } => {
                            self.buffer.push_str("WITH *, ");
                            self.emit_expression(arena, *expression, false)?;
                            self.buffer.push_str(" AS ");
                            self.buffer.push_str(variable);
                        }
                        AstNode::FilterClause { predicate } => {
                            self.buffer.push_str("WHERE ");
                            self.emit_expression(arena, *predicate, false)?;
                        }
                        _ => {}
                    }
                }

                for &with_handle in with_clauses {
                    if has_emitted {
                        self.buffer.push(' ');
                    }
                    has_emitted = true;
                    self.emit_with(arena, with_handle)?;
                }

                for &mut_handle in mutations {
                    if has_emitted {
                        self.buffer.push(' ');
                    }
                    has_emitted = true;

                    let mut_node = arena.get(mut_handle)?;
                    match mut_node {
                        AstNode::CreateClause { .. } => self.emit_create(arena, mut_handle)?,
                        AstNode::MergeClause { .. } => self.emit_merge(arena, mut_handle)?,
                        AstNode::SetClause { .. } => self.emit_set(arena, mut_handle)?,
                        AstNode::DeleteClause { .. } => self.emit_delete(arena, mut_handle)?,
                        AstNode::RemoveClause { .. } => self.emit_remove(arena, mut_handle)?,
                        other => {
                            return Err(Error::AstInvariantViolation(format!(
                                "Unsupported mutation clause in QueryStatement: {other:?}"
                            )));
                        }
                    }
                }

                let mut columns = Vec::new();
                if let Some(ret_handle) = return_clause {
                    let ret_node = arena.get(*ret_handle)?;
                    if let AstNode::ReturnClause {
                        distinct,
                        projections,
                        order_by,
                        skip,
                        limit,
                    } = ret_node
                    {
                        self.emit_return(
                            arena,
                            projections,
                            *distinct,
                            order_by,
                            skip.clone(),
                            limit.clone(),
                        )?;
                        columns = ColumnMeta::from_projections(arena, projections);
                    }
                }

                let final_mode = if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                };

                Ok(CompiledQuery::with_columns(
                    std::mem::take(&mut self.buffer),
                    std::mem::take(&mut self.parameters),
                    final_mode,
                    columns,
                ))
            }
            AstNode::ProcedureCall {
                execution_mode,
                namespace,
                procedure,
                arguments,
                yield_items,
            } => {
                if !self.ignore_execution_mode {
                    match execution_mode {
                        ExecutionMode::Normal => {}
                        ExecutionMode::Explain => {
                            self.buffer.push_str("EXPLAIN ");
                        }
                        ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => {
                            self.buffer.push_str("PROFILE ");
                        }
                    }
                }

                self.buffer.push_str("CALL ");
                if let Some(ns) = namespace {
                    self.buffer.push_str(ns);
                    self.buffer.push('.');
                }
                self.buffer.push_str(procedure);
                self.buffer.push('(');
                for (i, &arg) in arguments.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, arg, false)?;
                }
                self.buffer.push(')');

                if !yield_items.is_empty() {
                    self.buffer.push_str(" YIELD ");
                    for (i, item) in yield_items.iter().enumerate() {
                        if i > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.buffer.push_str(item);
                    }
                }

                let final_mode = if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                };

                let columns: Vec<ColumnMeta> = yield_items
                    .iter()
                    .map(|item| ColumnMeta::new(item.clone()))
                    .collect();

                Ok(CompiledQuery::with_columns(
                    std::mem::take(&mut self.buffer),
                    std::mem::take(&mut self.parameters),
                    final_mode,
                    columns,
                ))
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Invalid root AST node: {other:?}"
            ))),
        }
    }
}
