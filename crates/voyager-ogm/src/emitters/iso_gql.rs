//! ISO/IEC 39075:2024 Graph Query Language (GQL) Standard Emitter.

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LiteralValue, NodeHandle,
    PaginationValue, PathMode, ProjectionItem, QueryAstArena, QueryClause, UnaryOp,
};
use crate::error::{Error, Result};
use crate::scope::{
    collect_bound_path_names, collect_expression_identifiers, projection_is_aggregation,
    projection_output_name,
};
use crate::visitor::{AstVisitor, CompiledQuery};
use std::collections::{HashMap, HashSet};

/// Detects whether an expression is likely to produce a string value.
///
/// # Heuristic Ceiling
/// GQL strictly requires `||` for string concatenation and forbids `+`. When property expressions
/// whose schema types are unknown at compile time are concatenated with `+` (e.g. `p.firstName + p.lastName`),
/// without schema metadata they default to numeric addition `+`. Literals, known string functions,
/// and explicit `BinaryOp::Concat` (`||`) are recursively detected.
fn is_likely_string_expr(arena: &QueryAstArena, handle: NodeHandle) -> bool {
    let Ok(node) = arena.get(handle) else {
        return false;
    };
    match node {
        AstNode::Literal(LiteralValue::String(_)) => true,
        AstNode::BinaryExpression { left, op, right } => match op {
            BinaryOp::Concat => true,
            BinaryOp::Add => {
                is_likely_string_expr(arena, *left) || is_likely_string_expr(arena, *right)
            }
            _ => false,
        },
        AstNode::FunctionCall { name, .. } => {
            let lower = name.to_ascii_lowercase();
            matches!(
                lower.as_str(),
                "tolower"
                    | "lower"
                    | "toupper"
                    | "upper"
                    | "trim"
                    | "btrim"
                    | "ltrim"
                    | "rtrim"
                    | "split"
                    | "substring"
                    | "replace"
                    | "reverse"
                    | "left"
                    | "right"
                    | "concat"
            )
        }
        _ => false,
    }
}

/// Emits one ISO GQL record field name.
///
/// Every key is emitted as a double-quoted delimited identifier, which keeps a
/// key that is an ISO GQL reserved word valid and cannot break out of the record
/// syntax. Keys already pass the shared identifier rule before emission.
fn push_gql_map_key(buffer: &mut String, key: &str) {
    buffer.push('"');
    buffer.push_str(&key.replace('"', "\"\""));
    buffer.push('"');
}

/// Emits a projection alias, quoting a delimited name such as `a.b` so it
/// cannot be read as a property access. Ordinary identifiers stay unquoted.
fn gql_ident_text(ident: &str) -> String {
    if crate::emitters::is_plain_identifier(ident) {
        ident.to_string()
    } else {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }
}

fn push_gql_ident(buffer: &mut String, ident: &str) {
    buffer.push_str(&gql_ident_text(ident));
}

/// Emits standardized ISO/IEC 39075:2024 GQL statements.
#[derive(Debug, Default)]
pub struct IsoGqlEmitter {
    param_counter: usize,
    parameters: HashMap<String, LiteralValue>,
    buffer: String,
    ignore_execution_mode: bool,
    node_params: HashMap<NodeHandle, String>,
    path_variables: HashSet<String>,
    in_scope: Vec<String>,
    /// Output names of the projection being emitted, so a dotted alias can be
    /// quoted in its own WHERE/ORDER BY before it enters `in_scope`.
    projection_scope: Vec<String>,
    mutation_barrier: bool,
    preserve_state: bool,
}

impl IsoGqlEmitter {
    /// Creates a fresh ISO GQL standard emitter.
    pub fn new() -> Self {
        Self {
            param_counter: 0,
            parameters: HashMap::new(),
            buffer: String::with_capacity(256),
            ignore_execution_mode: false,
            node_params: HashMap::new(),
            path_variables: HashSet::new(),
            in_scope: Vec::new(),
            projection_scope: Vec::new(),
            mutation_barrier: false,
            preserve_state: false,
        }
    }

    /// Keeps the emitter's in-scope list unique and ordered by first binding.
    fn bind_names(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            if !self.in_scope.contains(&name) {
                self.in_scope.push(name);
            }
        }
    }

    /// Replaces the in-scope list with the names a `WITH` projects.
    fn replace_scope(&mut self, names: Vec<String>) {
        let mut unique = Vec::new();
        for name in names {
            if !unique.contains(&name) {
                unique.push(name);
            }
        }
        self.in_scope = unique;
    }

    /// Separates a read clause from a preceding mutation with an explicit `WITH`.
    fn emit_read_barrier(&mut self) {
        if !self.mutation_barrier {
            return;
        }
        self.buffer.push_str(" WITH ");
        if self.in_scope.is_empty() {
            self.buffer.push_str("1 AS __voyager_barrier");
        } else {
            let names: Vec<String> = self
                .in_scope
                .iter()
                .map(|name| gql_ident_text(name))
                .collect();
            self.buffer.push_str(&names.join(", "));
        }
        self.mutation_barrier = false;
    }

    fn bind_match_names(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let names = collect_bound_path_names(arena, handle)?;
        self.bind_names(names);
        Ok(())
    }

    fn bind_mutation_names(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        match arena.get(handle)? {
            AstNode::CreateClause { paths } => {
                let mut names = Vec::new();
                for &path in paths {
                    names.extend(collect_bound_path_names(arena, path)?);
                }
                self.bind_names(names);
            }
            AstNode::MergeClause { path, .. } => {
                let names = collect_bound_path_names(arena, *path)?;
                self.bind_names(names);
            }
            _ => {}
        }
        Ok(())
    }

    /// Configures the emitter to ignore execution mode prefixes (used by subqueries).
    pub fn without_execution_mode(mut self) -> Self {
        self.ignore_execution_mode = true;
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
            crate::emitters::emit_gql_node_labels(&mut self.buffer, label_expression.as_ref());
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
            self.buffer.push(')');
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected NodePattern, got {node:?}"
            )))
        }
    }

    fn emit_quantifier(&mut self, min_hops: Option<u32>, max_hops: Option<u32>) {
        if min_hops.is_some() || max_hops.is_some() {
            self.buffer.push('{');
            if let Some(min) = min_hops {
                self.buffer.push_str(&min.to_string());
            } else {
                self.buffer.push('1');
            }
            self.buffer.push(',');
            if let Some(max) = max_hops {
                self.buffer.push_str(&max.to_string());
            }
            self.buffer.push('}');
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

            crate::emitters::emit_gql_edge_labels(&mut self.buffer, label_expression.as_ref());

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

            self.emit_quantifier(*min_hops, *max_hops);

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
                if let Some(var) = path_variable {
                    self.path_variables.insert(var.clone());
                    self.buffer.push_str(var);
                    self.buffer.push_str(" = ");
                }
                if *path_mode != PathMode::None {
                    self.buffer.push_str(path_mode.as_str());
                    self.buffer.push(' ');
                }
                if edges.is_empty() {
                    self.emit_node_pattern(arena, *start_node)?;
                    return Ok(());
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
            AstNode::QueryStatement { .. } => {
                let mut matches = arena.get(handle)?.query_matches().enumerate().peekable();
                if matches.peek().is_none() {
                    return Err(Error::AstInvariantViolation(format!(
                        "Expected PathChain or NodePattern, got {node:?}"
                    )));
                }
                for (m_idx, m) in matches {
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

    /// Emits an ISO GQL typed literal as a cast over one bound parameter.
    ///
    /// Temporal values travel as ISO-8601 strings. ISO GQL has no spatial
    /// literal, so a Point is rejected instead of emitting a constructor the
    /// dialect does not define.
    fn emit_typed_literal(&mut self, lit: &LiteralValue) -> Result<bool> {
        let (sql_type, value) = match lit {
            LiteralValue::Date(value) => ("DATE", LiteralValue::String(value.clone())),
            LiteralValue::DateTime(value) => {
                let text = if crate::ast::iso_time_offset_seconds(value)
                    .is_some_and(|offset| offset % 60 != 0 || offset.abs() > 18 * 3_600)
                {
                    crate::ast::normalise_iso_datetime_to_utc(value).ok_or_else(|| {
                        Error::InvalidClause(format!(
                            "Invalid date-time literal '{value}': expected ISO-8601 'YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)'"
                        ))
                    })?
                } else {
                    value.clone()
                };
                ("ZONED DATETIME", LiteralValue::String(text))
            }
            LiteralValue::LocalDateTime(value) => {
                ("LOCAL DATETIME", LiteralValue::String(value.clone()))
            }
            LiteralValue::Time(value) => {
                if crate::ast::iso_time_offset_seconds(value)
                    .is_some_and(|offset| offset % 60 != 0 || offset.abs() > 18 * 3_600)
                {
                    return Err(Error::InvalidClause(format!(
                        "Time literal '{value}' uses a UTC offset with a seconds component or beyond +/-18:00; bind a local time or an offset with whole minutes"
                    )));
                }
                ("ZONED TIME", LiteralValue::String(value.clone()))
            }
            LiteralValue::LocalTime(value) => ("LOCAL TIME", LiteralValue::String(value.clone())),
            LiteralValue::Duration(value) => (
                "DURATION",
                LiteralValue::String(
                    crate::ast::iso_duration_to_per_component(value)
                        .unwrap_or_else(|| value.clone()),
                ),
            ),
            LiteralValue::Point2D { .. } | LiteralValue::Point3D { .. } => {
                return Err(Error::UnsupportedFeature {
                    dialect: "iso_gql".to_string(),
                    feature: "Point literal; ISO GQL has no spatial literal".to_string(),
                });
            }
            _ => return Ok(false),
        };
        let param_name = crate::emitters::generated_param_name(self.param_counter);
        self.param_counter += 1;
        self.buffer.push_str("CAST($");
        self.buffer.push_str(&param_name);
        self.buffer.push_str(" AS ");
        self.buffer.push_str(sql_type);
        self.buffer.push(')');
        self.parameters.insert(param_name, value);
        Ok(true)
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
                if id.contains('.')
                    && (self.in_scope.iter().any(|bound| bound == id)
                        || self.projection_scope.iter().any(|bound| bound == id))
                {
                    push_gql_ident(&mut self.buffer, id);
                } else {
                    self.buffer.push_str(id);
                }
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
                let wrap = nested && labels.len() > 1;
                if wrap {
                    self.buffer.push('(');
                }
                self.buffer.push_str(variable);
                self.buffer.push_str(" IS ");
                for (index, label) in labels.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push('&');
                    }
                    self.buffer.push_str(label);
                }
                if wrap {
                    self.buffer.push(')');
                }
                Ok(())
            }
            AstNode::Literal(lit) => {
                if self.emit_typed_literal(lit)? {
                    return Ok(());
                }
                if let LiteralValue::Float64(value) = lit
                    && !value.is_finite()
                {
                    let token = if value.is_nan() {
                        "NaN"
                    } else if value.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    };
                    self.buffer.push_str("CAST('");
                    self.buffer.push_str(token);
                    self.buffer.push_str("' AS DOUBLE PRECISION)");
                    return Ok(());
                }
                if let Some(param_name) = self.node_params.get(&handle) {
                    self.buffer.push('$');
                    self.buffer.push_str(param_name);
                    return Ok(());
                }
                let param_name = crate::emitters::generated_param_name(self.param_counter);
                self.param_counter += 1;
                self.buffer.push('$');
                self.buffer.push_str(&param_name);
                self.parameters.insert(param_name.clone(), lit.clone());
                self.node_params.insert(handle, param_name);
                Ok(())
            }
            AstNode::BinaryExpression { left, op, right } => {
                if matches!(op, BinaryOp::RegexMatch) {
                    return Err(Error::UnsupportedFeature {
                        dialect: "iso_gql".to_string(),
                        feature: "regular expression match operator '=~'".to_string(),
                    });
                }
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
                    BinaryOp::Concat => {
                        self.buffer.push_str(" || ");
                    }
                    BinaryOp::Add => {
                        let is_string_concat = is_likely_string_expr(arena, *left)
                            || is_likely_string_expr(arena, *right);
                        if is_string_concat {
                            self.buffer.push_str(" || ");
                        } else {
                            self.buffer.push_str(" + ");
                        }
                    }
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
                let lower_name = name.to_ascii_lowercase();
                // openCypher's `length` is overloaded: it returns the number of relationships in
                // a path, and in older Cypher it also returned the number of characters in a
                // string. ISO GQL separates those functions, so only a value known to be a path
                // can become `path_length`; every other argument keeps the string meaning that
                // was emitted before path variables were tracked.
                let is_path_length = if lower_name == "length" && arguments.len() == 1 {
                    match arena.get(arguments[0])? {
                        AstNode::Identifier(id) => self.path_variables.contains(id),
                        _ => false,
                    }
                } else {
                    false
                };
                let gql_func = match lower_name.as_str() {
                    "tolower" | "lower" => "lower",
                    "toupper" | "upper" => "upper",
                    "length" if is_path_length => "path_length",
                    "length" | "char_length" | "character_length" => "char_length",
                    "size" | "cardinality" => "cardinality",
                    "path_length" => "path_length",
                    "distance" | "point.distance" | "point_distance" => "point.distance",
                    "elements" => "elements",
                    "coalesce" => "coalesce",
                    "trim" => "trim",
                    "btrim" => "btrim",
                    "ltrim" => "ltrim",
                    "rtrim" => "rtrim",
                    "split" => "split",
                    "substring" => "substring",
                    "replace" => "replace",
                    "reverse" => "reverse",
                    "left" => "left",
                    "right" => "right",
                    "abs" => "abs",
                    "sqrt" => "sqrt",
                    "ceil" | "ceiling" => "ceil",
                    "floor" => "floor",
                    "round" => "round",
                    "exp" => "exp",
                    "ln" | "log" => "ln",
                    "log10" => "log10",
                    "sin" => "sin",
                    "cos" => "cos",
                    "tan" => "tan",
                    "asin" => "asin",
                    "acos" => "acos",
                    "atan" => "atan",
                    _ => name.as_str(),
                };
                self.buffer.push_str(gql_func);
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
            AstNode::CollectSubquery { .. } => Err(Error::UnsupportedFeature {
                dialect: "iso_gql".to_string(),
                feature: "COLLECT { ... } subquery expressions (ISO GQL has no COLLECT subquery form; use the Cypher-family dialects or aggregate with a list aggregation)"
                    .to_string(),
            }),
            AstNode::CallSubquery { .. } => Err(Error::AstInvariantViolation(
                "a CALL subquery clause reached the ISO GQL expression emitter; it is a pipeline clause, not an expression".to_string(),
            )),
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
            AstNode::MapLiteral(entries) => {
                crate::emitters::reject_implicit_grouping_in_map(
                    arena,
                    handle,
                    "iso_gql",
                )?;
                self.buffer.push_str("RECORD {");
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i == 0 {
                        self.buffer.push(' ');
                    } else {
                        self.buffer.push_str(", ");
                    }
                    push_gql_map_key(&mut self.buffer, key);
                    self.buffer.push_str(": ");
                    self.emit_expression(arena, *value, false)?;
                }
                if entries.is_empty() {
                    self.buffer.push('}');
                } else {
                    self.buffer.push_str(" }");
                }
                Ok(())
            }
            AstNode::MapProjection { .. } => Err(Error::UnsupportedFeature {
                dialect: "iso_gql".to_string(),
                feature: "Map projections (`target {.prop, .*, key: expr}`) - ISO GQL has no map-projection syntax; build an explicit RECORD literal instead".to_string(),
            }),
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
                if *optional {
                    self.buffer.push_str("OPTIONAL MATCH ");
                } else {
                    self.buffer.push_str("MATCH ");
                }
                for (p_idx, &path_handle) in paths.iter().enumerate() {
                    if p_idx > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_path(arena, path_handle)?;
                }
                if let Some(wh) = where_clause {
                    self.emit_where(arena, *wh)?;
                }
            }
            AstNode::QueryStatement { .. } | AstNode::UnionStatement { .. } => {
                let mut nested_emitter = IsoGqlEmitter::new().without_execution_mode();
                nested_emitter.param_counter = self.param_counter;
                nested_emitter.parameters = self.parameters.clone();
                nested_emitter.preserve_state = true;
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

    fn emit_projection_item(&mut self, arena: &QueryAstArena, proj: &ProjectionItem) -> Result<()> {
        if proj.is_wildcard {
            self.buffer.push('*');
            return Ok(());
        }
        if let Some(func) = proj.aggregation {
            match func {
                AggregationFunc::Count => self.buffer.push_str("COUNT("),
                AggregationFunc::CountDistinct => self.buffer.push_str("COUNT(DISTINCT "),
                AggregationFunc::Sum => self.buffer.push_str("SUM("),
                AggregationFunc::Avg => self.buffer.push_str("AVG("),
                AggregationFunc::Min => self.buffer.push_str("MIN("),
                AggregationFunc::Max => self.buffer.push_str("MAX("),
                AggregationFunc::Collect => self.buffer.push_str("COLLECT("),
                AggregationFunc::CollectDistinct => self.buffer.push_str("COLLECT(DISTINCT "),
            }
            self.emit_expression(arena, proj.expression, false)?;
            self.buffer.push(')');
        } else {
            self.emit_expression(arena, proj.expression, false)?;
        }

        if let Some(alias) = &proj.alias {
            // `WITH p AS q` keeps a path binding under its new name, so a later `length(q)`
            // is still a path length.
            if proj.aggregation.is_none()
                && let Ok(AstNode::Identifier(id)) = arena.get(proj.expression)
                && self.path_variables.contains(id)
            {
                self.path_variables.insert(alias.clone());
            }
            self.buffer.push_str(" AS ");
            push_gql_ident(&mut self.buffer, alias);
        }
        Ok(())
    }

    fn emit_with(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        in_scope_before: &[String],
    ) -> Result<Vec<String>> {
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
            let path_variables_before = self.path_variables.clone();
            let has_wildcard = projections.iter().any(|item| item.is_wildcard);
            let mut projected_names: Vec<String> = if has_wildcard {
                in_scope_before.to_vec()
            } else {
                Vec::new()
            };
            projected_names.extend(
                projections
                    .iter()
                    .filter_map(|proj| projection_output_name(arena, proj)),
            );
            let previous_projection_scope =
                std::mem::replace(&mut self.projection_scope, projected_names.clone());
            let all_named = projections
                .iter()
                .all(|item| item.is_wildcard || projection_output_name(arena, item).is_some());
            let order_page = !order_by.is_empty() || skip.is_some() || limit.is_some();
            let where_ids = match where_clause {
                Some(where_clause) => collect_expression_identifiers(arena, *where_clause)?,
                None => Vec::new(),
            };
            let order_ids: Vec<String> = order_by
                .iter()
                .map(|&(expression, _)| collect_expression_identifiers(arena, expression))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            let projected_set: HashSet<&str> = projected_names.iter().map(String::as_str).collect();
            let before_set: HashSet<&str> = in_scope_before.iter().map(String::as_str).collect();
            let where_references_projected = where_ids
                .iter()
                .any(|name| projected_set.contains(name.as_str()));
            let where_references_unprojected = where_ids.iter().any(|name| {
                before_set.contains(name.as_str()) && !projected_set.contains(name.as_str())
            });
            let only_projected = *distinct
                || projections
                    .iter()
                    .any(|item| projection_is_aggregation(arena, item));
            let split_filter =
                where_clause.is_some() && all_named && (order_page || where_references_unprojected);

            if split_filter {
                let case_a = !where_references_projected;
                let mut needed = HashSet::new();
                for name in where_ids.iter().chain(order_ids.iter()) {
                    needed.insert(name.as_str());
                }
                let carried: Vec<String> = in_scope_before
                    .iter()
                    .filter(|name| {
                        needed.contains(name.as_str()) && !projected_set.contains(name.as_str())
                    })
                    .cloned()
                    .collect();
                if !case_a && only_projected && !carried.is_empty() {
                    return Err(Error::InvalidClause(
                        "a WITH with DISTINCT or an aggregation cannot carry the non-projected names its WHERE/ORDER BY reads through a split filter; reference the projected aliases instead".to_string(),
                    ));
                }

                if case_a {
                    self.buffer.push_str("WITH ");
                    if has_wildcard {
                        self.buffer.push('*');
                    } else if in_scope_before.is_empty() {
                        self.buffer.push_str("1 AS __voyager_barrier");
                    } else {
                        let names: Vec<String> = in_scope_before
                            .iter()
                            .map(|name| gql_ident_text(name))
                            .collect();
                        self.buffer.push_str(&names.join(", "));
                    }
                    if let Some(where_clause) = where_clause {
                        self.emit_where(arena, *where_clause)?;
                    }
                    self.buffer.push_str(" WITH ");
                    if *distinct {
                        self.buffer.push_str("DISTINCT ");
                    }
                    for (index, proj) in projections.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.emit_projection_item(arena, proj)?;
                    }
                } else {
                    self.buffer.push_str("WITH ");
                    if *distinct {
                        self.buffer.push_str("DISTINCT ");
                    }
                    for (index, proj) in projections.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.emit_projection_item(arena, proj)?;
                    }
                    for name in &carried {
                        self.buffer.push_str(", ");
                        self.buffer.push_str(&gql_ident_text(name));
                    }
                    if let Some(where_clause) = where_clause {
                        self.emit_where(arena, *where_clause)?;
                    }
                    self.buffer.push_str(" WITH ");
                    let names: Vec<String> = projected_names
                        .iter()
                        .map(|name| gql_ident_text(name))
                        .collect();
                    self.buffer.push_str(&names.join(", "));
                }

                let order_extras: Vec<String> = in_scope_before
                    .iter()
                    .filter(|name| {
                        order_ids.iter().any(|order| order == *name)
                            && !projected_set.contains(name.as_str())
                    })
                    .cloned()
                    .collect();
                if !order_extras.is_empty() {
                    self.buffer.push_str(", ");
                    let names: Vec<String> = order_extras
                        .iter()
                        .map(|name| gql_ident_text(name))
                        .collect();
                    self.buffer.push_str(&names.join(", "));
                }
                self.emit_order_skip_limit(arena, order_by, skip, limit)?;
                if !order_extras.is_empty() {
                    self.buffer.push_str(" WITH ");
                    let names: Vec<String> = projected_names
                        .iter()
                        .map(|name| gql_ident_text(name))
                        .collect();
                    self.buffer.push_str(&names.join(", "));
                }
            } else {
                self.buffer.push_str("WITH ");
                if *distinct {
                    self.buffer.push_str("DISTINCT ");
                }
                for (index, proj) in projections.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_projection_item(arena, proj)?;
                }
                if let Some(where_clause) = where_clause {
                    self.emit_where(arena, *where_clause)?;
                }
                self.emit_order_skip_limit(arena, order_by, skip, limit)?;
            }

            // A WITH replaces the names in scope: keep the path kind only for names the
            // clause still projects from a known path, and drop it when an alias shadows
            // a path variable with a non-path value such as a string property.
            let mut path_variables_after = if has_wildcard {
                path_variables_before.clone()
            } else {
                HashSet::new()
            };
            for proj in projections {
                if proj.is_wildcard {
                    continue;
                }
                let preserves_path = proj.aggregation.is_none()
                    && matches!(
                        arena.get(proj.expression),
                        Ok(AstNode::Identifier(id)) if path_variables_before.contains(id)
                    );
                let Some(name) = projection_output_name(arena, proj).or_else(|| proj.alias.clone())
                else {
                    continue;
                };
                if preserves_path {
                    path_variables_after.insert(name);
                } else if path_variables_before.contains(&name) {
                    // A non-path expression that aliases a carried path variable
                    // shadows it with a scalar, so later `length(name)` must use
                    // the string function, not `path_length`.
                    path_variables_after.remove(&name);
                }
            }
            self.path_variables = path_variables_after;
            self.projection_scope = previous_projection_scope;

            Ok(projected_names)
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected WithClause, got {node:?}"
            )))
        }
    }

    fn emit_order_skip_limit(
        &mut self,
        arena: &QueryAstArena,
        order_by: &[(NodeHandle, bool)],
        skip: &Option<PaginationValue>,
        limit: &Option<PaginationValue>,
    ) -> Result<()> {
        if !order_by.is_empty() {
            self.buffer.push_str(" ORDER BY ");
            for (index, (order_expr, is_asc)) in order_by.iter().enumerate() {
                if index > 0 {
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
            self.buffer.push_str(&format!(" OFFSET {s}"));
        }
        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
        }
        Ok(())
    }

    fn emit_union_order_skip_limit(
        &mut self,
        arena: &QueryAstArena,
        order_by: &[(NodeHandle, bool)],
        skip: &Option<PaginationValue>,
        limit: &Option<PaginationValue>,
    ) -> Result<()> {
        if !order_by.is_empty() {
            self.buffer.push_str(" ORDER BY ");
            for (index, (order_expr, is_asc)) in order_by.iter().enumerate() {
                if index > 0 {
                    self.buffer.push_str(", ");
                }
                match arena.get(*order_expr)? {
                    AstNode::Identifier(name) => push_gql_ident(&mut self.buffer, name),
                    _ => self.emit_expression(arena, *order_expr, false)?,
                }
                if *is_asc {
                    self.buffer.push_str(" ASC");
                } else {
                    self.buffer.push_str(" DESC");
                }
            }
        }
        if let Some(s) = skip {
            self.buffer.push_str(&format!(" OFFSET {s}"));
        }
        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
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
        let visible_projections: Vec<&ProjectionItem> = projections
            .iter()
            .filter(|proj| !crate::emitters::is_selectin_metadata_projection(arena, proj))
            .collect();
        if visible_projections.is_empty() && !projections.is_empty() {
            return Err(Error::EmissionError(
                "ISO GQL RETURN requires at least one non-metadata projection".to_string(),
            ));
        }
        let dropped_aliases = crate::emitters::collect_dropped_selectin_aliases(arena, projections);
        if !dropped_aliases.is_empty() && !order_by.is_empty() {
            let visible_names: HashSet<String> = visible_projections
                .iter()
                .filter_map(|proj| projection_output_name(arena, proj))
                .collect();
            let pattern_vars: HashSet<String> = self.in_scope.iter().cloned().collect();
            for (order_expr, _) in order_by {
                if let Some(alias) = crate::emitters::find_dropped_selectin_alias_in_expr(
                    arena,
                    *order_expr,
                    &dropped_aliases,
                    &pattern_vars,
                    &visible_names,
                )? {
                    return Err(Error::InvalidClause(format!(
                        "ORDER BY cannot reference selectin metadata alias '{alias}' on iso_gql: iso_gql omits element metadata columns"
                    )));
                }
            }
        }

        self.buffer.push_str(" RETURN ");
        if distinct {
            self.buffer.push_str("DISTINCT ");
        }

        for (i, proj) in visible_projections.iter().enumerate() {
            if i > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_projection_item(arena, proj)?;
        }

        let previous_projection_scope = std::mem::replace(
            &mut self.projection_scope,
            visible_projections
                .iter()
                .filter_map(|proj| projection_output_name(arena, proj))
                .collect(),
        );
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
        self.projection_scope = previous_projection_scope;

        if let Some(s) = skip {
            self.buffer.push_str(&format!(" OFFSET {s}"));
        }

        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
        }

        Ok(())
    }

    fn emit_set_item(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::SetItem {
                target,
                value,
                is_merge,
            } => {
                self.emit_expression(arena, *target, false)?;
                if *is_merge {
                    self.buffer.push_str(" += ");
                } else {
                    self.buffer.push_str(" = ");
                }
                self.emit_expression(arena, *value, false)?;
                Ok(())
            }
            AstNode::SetLabels { .. } => Err(Error::UnsupportedFeature {
                dialect: "iso_gql".to_string(),
                feature: "adding labels to an existing node (ISO GQL has no SET label form)"
                    .to_string(),
            }),
            other => Err(Error::AstInvariantViolation(format!(
                "Expected SetItem, got {other:?}"
            ))),
        }
    }

    fn emit_create(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::CreateClause { paths } = node {
            self.buffer.push_str("INSERT ");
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
            if !set_lists_equivalent(arena, on_create_set, on_match_set)? {
                return Err(Error::UnsupportedFeature {
                    dialect: "iso_gql".to_string(),
                    feature: "MERGE with distinct ON CREATE SET / ON MATCH SET assignments"
                        .to_string(),
                });
            }

            self.buffer.push_str("UPSERT ");
            self.emit_path(arena, *path)?;

            let all_sets: &[NodeHandle] = if on_create_set.is_empty() {
                on_match_set
            } else {
                on_create_set
            };
            if !all_sets.is_empty() {
                self.buffer.push_str(" SET ");
                for (i, &item) in all_sets.iter().enumerate() {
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
                return Err(Error::UnsupportedFeature {
                    dialect: "iso_gql".to_string(),
                    feature: "DETACH DELETE clauses".to_string(),
                });
            }
            self.buffer.push_str("DELETE ");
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

    /// Writes a `CALL <namespace>.<procedure>(<args>) [YIELD ...]` clause.
    ///
    /// Names, arguments and yield entries are validated by
    /// `validate_query_identifiers` before this runs.
    fn emit_procedure_call(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::ProcedureCall {
            namespace,
            procedure,
            arguments,
            yield_items,
            ..
        } = node
        {
            self.buffer.push_str("CALL ");
            if let Some(namespace) = namespace {
                self.buffer.push_str(namespace);
                self.buffer.push('.');
            }
            self.buffer.push_str(procedure);
            self.buffer.push('(');
            for (index, &argument) in arguments.iter().enumerate() {
                if index > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, argument, false)?;
            }
            self.buffer.push(')');
            if !yield_items.is_empty() {
                self.buffer.push_str(" YIELD ");
                self.buffer.push_str(&yield_items.join(", "));
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected ProcedureCall, got {node:?}"
            )))
        }
    }

    /// Writes a `CALL (<vars>) { ... }` clause.
    ///
    /// ISO GQL uses the variable-scope form and has no `IN TRANSACTIONS`.
    fn emit_call_subquery(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let AstNode::CallSubquery {
            subquery,
            import_variables,
            in_transactions,
            batch_size,
        } = arena.get(handle)?
        else {
            return Err(Error::AstInvariantViolation(format!(
                "Expected CallSubquery, got {:?}",
                arena.get(handle)?
            )));
        };
        if let Some(size) = batch_size
            && *size > i64::MAX as u64
        {
            return Err(Error::InvalidClause(format!(
                "IN TRANSACTIONS batch size {size} does not fit in a signed 64-bit integer; use at most {}",
                i64::MAX
            )));
        }
        if *in_transactions {
            return Err(Error::UnsupportedFeature {
                dialect: "iso_gql".to_string(),
                feature: "CALL { ... } IN TRANSACTIONS (ISO GQL has no sub-transaction batching)"
                    .to_string(),
            });
        }
        self.buffer.push_str("CALL (");
        self.buffer.push_str(&import_variables.join(", "));
        self.buffer.push_str(") {");
        let start = self.buffer.len();
        self.emit_subquery_body(arena, *subquery)?;
        let body = self.buffer.split_off(start);
        self.buffer.push(' ');
        self.buffer.push_str(body.trim_start());
        self.buffer.push_str(" }");
        Ok(())
    }

    /// Binds the names a `CALL` subquery body returns into the emitter scope.
    fn bind_call_subquery_outputs(
        &mut self,
        arena: &QueryAstArena,
        subquery: NodeHandle,
    ) -> Result<()> {
        let output_query = match arena.get(subquery)? {
            AstNode::UnionStatement { queries, .. } => queries.first().copied(),
            AstNode::QueryStatement { .. } => Some(subquery),
            _ => None,
        };
        let Some(output_query) = output_query else {
            return Ok(());
        };
        let Some(return_clause) = arena.get(output_query)?.query_return_clause() else {
            return Ok(());
        };
        let AstNode::ReturnClause { projections, .. } = arena.get(return_clause)? else {
            return Ok(());
        };
        let names: Vec<String> = projections
            .iter()
            .filter(|projection| {
                !crate::emitters::is_selectin_metadata_projection(arena, projection)
            })
            .filter_map(|projection| projection_output_name(arena, projection))
            .collect();
        self.bind_names(names);
        Ok(())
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
}

/// Renders a `SetItem` in isolation so two assignments can be compared by effect.
///
/// ISO GQL `UPSERT ... SET` applies every assignment unconditionally, so it can only
/// stand in for `MERGE ... ON CREATE SET ... ON MATCH SET ...` when both lists are
/// empty or contain the same assignments. Rendering with a fresh emitter keeps the
/// comparison independent of the emitter's current parameter allocation state.
fn render_set_item_for_comparison(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<(String, HashMap<String, LiteralValue>)> {
    let mut emitter = IsoGqlEmitter::new();
    emitter.emit_set_item(arena, handle)?;
    Ok((emitter.buffer, emitter.parameters))
}

/// Returns `true` when the two SET lists are empty or have identical effect.
fn set_lists_equivalent(
    arena: &QueryAstArena,
    on_create_set: &[NodeHandle],
    on_match_set: &[NodeHandle],
) -> Result<bool> {
    if on_create_set.is_empty() && on_match_set.is_empty() {
        return Ok(true);
    }
    if on_create_set.len() != on_match_set.len() {
        return Ok(false);
    }

    for (&create_item, &match_item) in on_create_set.iter().zip(on_match_set.iter()) {
        let create = render_set_item_for_comparison(arena, create_item)?;
        let matched = render_set_item_for_comparison(arena, match_item)?;
        if create != matched {
            return Ok(false);
        }
    }
    Ok(true)
}

impl AstVisitor for IsoGqlEmitter {
    fn visit_query(&mut self, arena: &QueryAstArena, root: NodeHandle) -> Result<CompiledQuery> {
        crate::emitters::validate_query_identifiers(arena, root)?;
        if !self.preserve_state {
            self.buffer.clear();
            self.parameters.clear();
            self.node_params.clear();
            self.path_variables.clear();
            self.param_counter = 0;
        }

        let root_node = arena.get(root)?;
        if let AstNode::ProcedureCall { execution_mode, .. } = root_node {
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

            self.emit_procedure_call(arena, root)?;

            if !self.preserve_state && arena.has_selectin_metadata() {
                crate::scope::validate_selectin_dialect_scope(arena, root)?;
            }

            let final_mode = if self.ignore_execution_mode {
                ExecutionMode::Normal
            } else {
                *execution_mode
            };

            return Ok(CompiledQuery::with_execution_mode(
                std::mem::take(&mut self.buffer),
                std::mem::take(&mut self.parameters),
                final_mode,
            ));
        }

        if let AstNode::UnionStatement {
            execution_mode,
            queries,
            all,
            order_by,
            skip,
            limit,
        } = root_node
        {
            if queries.len() < 2 {
                return Err(Error::InvalidClause(
                    "UNION requires at least 2 branches".to_string(),
                ));
            }
            if !self.preserve_state && arena.has_selectin_metadata() {
                crate::scope::validate_selectin_dialect_scope(arena, root)?;
            }

            let final_mode = if self.ignore_execution_mode {
                ExecutionMode::Normal
            } else {
                *execution_mode
            };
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

            for &branch in queries {
                if let AstNode::UnionStatement {
                    all: nested_all,
                    order_by: nested_order_by,
                    skip: nested_skip,
                    limit: nested_limit,
                    ..
                } = arena.get(branch)?
                {
                    if nested_all != all {
                        return Err(Error::InvalidClause(
                            "UNION and UNION ALL cannot be mixed in one UNION chain; use the same operator for every branch".to_string(),
                        ));
                    }
                    if !nested_order_by.is_empty()
                        || nested_skip.is_some()
                        || nested_limit.is_some()
                    {
                        return Err(Error::UnsupportedFeature {
                            dialect: "iso_gql".to_string(),
                            feature: "a nested UNION with its own ORDER BY/OFFSET/LIMIT; apply the ordering and pagination to the outer UNION instead".to_string(),
                        });
                    }
                }
            }

            let mut columns = Vec::new();
            let mut branch_statements = Vec::with_capacity(queries.len());
            let saved_ignore_execution_mode = self.ignore_execution_mode;
            let saved_preserve_state = self.preserve_state;
            self.ignore_execution_mode = true;
            self.preserve_state = true;
            let mut emitted = Ok(());
            for (index, &branch) in queries.iter().enumerate() {
                match self.visit_query(arena, branch) {
                    Ok(compiled) => {
                        if index == 0 {
                            columns = compiled.columns;
                        } else if arena.has_selectin_metadata()
                            && (compiled.columns.len() != columns.len()
                                || compiled
                                    .columns
                                    .iter()
                                    .zip(columns.iter())
                                    .any(|(actual, expected)| actual.name != expected.name))
                        {
                            emitted = Err(Error::InvalidClause(format!(
                                "UNION branch {} returns {} column(s), expected {} to match branch 1 on iso_gql",
                                index + 1,
                                compiled.columns.len(),
                                columns.len(),
                            )));
                            break;
                        }
                        branch_statements.push(compiled.statement);
                        self.parameters.extend(compiled.parameters);
                    }
                    Err(error) => {
                        emitted = Err(error);
                        break;
                    }
                }
            }
            self.preserve_state = saved_preserve_state;
            self.ignore_execution_mode = saved_ignore_execution_mode;
            emitted?;

            self.buffer = branch_statements.join(if *all { " UNION ALL " } else { " UNION " });

            if !order_by.is_empty() || skip.is_some() || limit.is_some() {
                crate::emitters::validate_union_next_return_aliases(arena, queries, "iso_gql")?;
                if !order_by.is_empty() {
                    let dropped_aliases =
                        crate::emitters::collect_union_dropped_selectin_aliases(arena, queries)?;
                    if !dropped_aliases.is_empty() {
                        let output_names: HashSet<String> =
                            columns.iter().map(|c| c.name.clone()).collect();
                        let empty_vars = HashSet::new();
                        for &(order_expr, _) in order_by {
                            if let Some(alias) =
                                crate::emitters::find_dropped_selectin_alias_in_expr(
                                    arena,
                                    order_expr,
                                    &dropped_aliases,
                                    &empty_vars,
                                    &output_names,
                                )?
                            {
                                return Err(Error::InvalidClause(format!(
                                    "UNION ORDER BY cannot reference selectin metadata alias '{alias}' on iso_gql: iso_gql omits element metadata columns"
                                )));
                            }
                        }
                    }
                }
                self.buffer.push_str(" NEXT RETURN ");
                for (index, column) in columns.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    push_gql_ident(&mut self.buffer, &column.name);
                }
                self.emit_union_order_skip_limit(arena, order_by, skip, limit)?;
            }

            return Ok(CompiledQuery::with_columns(
                std::mem::take(&mut self.buffer),
                std::mem::take(&mut self.parameters),
                final_mode,
                columns,
            ));
        }

        if let AstNode::QueryStatement {
            execution_mode,
            clauses,
        } = root_node
        {
            if clauses
                .iter()
                .any(|clause| matches!(clause, QueryClause::LoadCsv(_)))
            {
                return Err(Error::UnsupportedFeature {
                    dialect: "iso_gql".to_string(),
                    feature: "LOAD CSV clauses".to_string(),
                });
            }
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
            let mut columns = Vec::new();
            self.in_scope.clear();
            self.mutation_barrier = false;

            for clause in clauses {
                match *clause {
                    QueryClause::LoadCsv(_) => {}
                    QueryClause::Unwind(unwind_handle) => {
                        self.emit_read_barrier();
                        if has_emitted {
                            self.buffer.push(' ');
                        }
                        has_emitted = true;
                        self.emit_unwind(arena, unwind_handle)?;
                        if let AstNode::UnwindClause { alias, .. } = arena.get(unwind_handle)? {
                            self.bind_names([alias.clone()]);
                        }
                    }
                    QueryClause::Match(match_handle) => {
                        self.emit_read_barrier();
                        if has_emitted {
                            self.buffer.push(' ');
                        }
                        has_emitted = true;

                        let match_node = arena.get(match_handle)?;
                        if let AstNode::MatchClause {
                            optional,
                            paths,
                            where_clause,
                            ..
                        } = match_node
                        {
                            if *optional {
                                self.buffer.push_str("OPTIONAL MATCH ");
                            } else {
                                self.buffer.push_str("MATCH ");
                            }

                            for (p_idx, &path_handle) in paths.iter().enumerate() {
                                if p_idx > 0 {
                                    self.buffer.push_str(", ");
                                }
                                self.emit_path(arena, path_handle)?;
                            }

                            if let Some(wh) = where_clause {
                                self.emit_where(arena, *wh)?;
                            }
                        }
                        self.bind_match_names(arena, match_handle)?;
                    }
                    QueryClause::Linear(lin_handle) => {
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
                                self.buffer.push_str("LET ");
                                self.buffer.push_str(variable);
                                self.buffer.push_str(" = ");
                                self.emit_expression(arena, *expression, false)?;
                                self.bind_names([variable.clone()]);
                            }
                            AstNode::FilterClause { predicate } => {
                                self.buffer.push_str("FILTER ");
                                self.emit_expression(arena, *predicate, false)?;
                            }
                            _ => {}
                        }
                    }
                    QueryClause::With(with_handle) => {
                        if has_emitted {
                            self.buffer.push(' ');
                        }
                        has_emitted = true;
                        let in_scope_before = self.in_scope.clone();
                        let in_scope_after =
                            self.emit_with(arena, with_handle, &in_scope_before)?;
                        self.replace_scope(in_scope_after);
                        self.mutation_barrier = false;
                    }
                    QueryClause::Mutation(mut_handle) => {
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
                                    "Unsupported mutation clause in ISO GQL: {other:?}"
                                )));
                            }
                        }
                        self.bind_mutation_names(arena, mut_handle)?;
                        self.mutation_barrier = true;
                    }
                    QueryClause::ProcedureCall(call_handle) => {
                        self.emit_read_barrier();
                        if has_emitted {
                            self.buffer.push(' ');
                        }
                        has_emitted = true;
                        self.emit_procedure_call(arena, call_handle)?;
                        if let AstNode::ProcedureCall { yield_items, .. } =
                            arena.get(call_handle)?
                        {
                            self.bind_names(crate::emitters::yield_item_output_names(yield_items));
                        }
                    }
                    QueryClause::CallSubquery(call_handle) => {
                        self.emit_read_barrier();
                        if has_emitted {
                            self.buffer.push(' ');
                        }
                        has_emitted = true;
                        self.emit_call_subquery(arena, call_handle)?;
                        if let AstNode::CallSubquery { subquery, .. } = arena.get(call_handle)? {
                            self.bind_call_subquery_outputs(arena, *subquery)?;
                        }
                    }
                    QueryClause::Return(ret_handle) => {
                        let ret_node = arena.get(ret_handle)?;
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
                            let visible_projections: Vec<ProjectionItem> = projections
                                .iter()
                                .filter(|proj| {
                                    !crate::emitters::is_selectin_metadata_projection(arena, proj)
                                })
                                .cloned()
                                .collect();
                            columns = crate::emitters::projection_columns(
                                arena,
                                &visible_projections,
                                &self.in_scope,
                            );
                        }
                    }
                }
            }

            if columns.is_empty()
                && let Some(QueryClause::ProcedureCall(call_handle)) = clauses.last()
                && let AstNode::ProcedureCall { yield_items, .. } = arena.get(*call_handle)?
            {
                columns = crate::emitters::yield_item_output_names(yield_items)
                    .into_iter()
                    .map(crate::visitor::ColumnMeta::new)
                    .collect();
            }

            if !self.preserve_state && arena.has_selectin_metadata() {
                crate::scope::validate_selectin_dialect_scope(arena, root)?;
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
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Invalid root AST node for ISO GQL: {root_node:?}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::QueryBuilder;

    fn named_path_builder() -> (QueryAstArena, NodeHandle) {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .path_variable("p")
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let p_ident = builder.ident("p");
        let len = builder.function("length", vec![p_ident]);
        builder.r#return().custom_expr(len, Some("len"));
        builder.build()
    }

    #[test]
    fn length_on_named_path_emits_path_length() {
        let (arena, root) = named_path_builder();
        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH p = (a:Person)-[r:KNOWS]->(b:Person) RETURN path_length(p) AS len"
        );
    }

    #[test]
    fn path_length_function_emits_path_length() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .path_variable("p")
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let p_ident = builder.ident("p");
        let len = builder.function("path_length", vec![p_ident]);
        builder.r#return().custom_expr(len, Some("len"));
        let (arena, root) = builder.build();

        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH p = (a:Person)-[r:KNOWS]->(b:Person) RETURN path_length(p) AS len"
        );
    }

    #[test]
    fn length_on_string_property_emits_char_length() {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        let name = builder.prop("p", "name");
        let len = builder.function("length", vec![name]);
        builder.r#return().custom_expr(len, Some("len"));
        let (arena, root) = builder.build();

        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN char_length(p.name) AS len"
        );
    }

    #[test]
    fn size_on_list_and_string_emit_cardinality() {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        let skills = builder.prop("p", "skills");
        let name = builder.prop("p", "name");
        let list_size = builder.function("size", vec![skills]);
        let string_size = builder.function("size", vec![name]);
        builder
            .r#return()
            .custom_expr(list_size, Some("list_size"))
            .custom_expr(string_size, Some("string_size"));
        let (arena, root) = builder.build();

        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) RETURN cardinality(p.skills) AS list_size, cardinality(p.name) AS string_size"
        );
    }

    #[test]
    fn with_alias_keeps_path_kind_for_length() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .path_variable("p")
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let p_ident = builder.ident("p");
        builder.with_clause(
            false,
            vec![ProjectionItem::aliased(p_ident, "q")],
            Vec::new(),
            None,
            None,
            None,
        );
        let q_ident = builder.ident("q");
        let len = builder.function("length", vec![q_ident]);
        builder.r#return().custom_expr(len, Some("len"));
        let (arena, root) = builder.build();

        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH p = (a:Person)-[r:KNOWS]->(b:Person) WITH p AS q RETURN path_length(q) AS len"
        );
    }

    #[test]
    fn with_string_alias_shadows_path_name() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .path_variable("p")
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"]);
        let name = builder.prop("a", "name");
        builder.with_clause(
            false,
            vec![ProjectionItem::aliased(name, "p")],
            Vec::new(),
            None,
            None,
            None,
        );
        let p_ident = builder.ident("p");
        let len = builder.function("length", vec![p_ident]);
        builder.r#return().custom_expr(len, Some("len"));
        let (arena, root) = builder.build();

        let mut emitter = IsoGqlEmitter::new();
        let compiled = emitter.visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH p = (a:Person)-[r:KNOWS]->(b:Person) WITH a.name AS p RETURN char_length(p) AS len"
        );
    }
}
