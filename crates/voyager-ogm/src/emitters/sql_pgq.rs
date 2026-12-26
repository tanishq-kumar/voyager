//! SQL:2023 Property Graph Queries (PGQ) & DuckPGQ Emitter.

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LabelExpression, LiteralValue,
    MapProjectionElement, NodeHandle, ProjectionItem, QueryAstArena, UnaryOp,
};
use crate::emitters::{DisambiguatedColumn, push_pgq_quoted_ident, quote_sql_ident};
use crate::error::{Error, Result};
use crate::visitor::{AstVisitor, ColumnMeta, CompiledQuery};
use std::collections::HashMap;

/// Detects whether an expression is likely to produce a string value.
///
/// SQL/PGQ has no schema types at compile time, so string literals and known
/// string functions are used to choose `||` over numeric `+` for Cypher's
/// overloaded concatenation operator.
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

/// Returns true when the statement root already emits its own `ORDER BY`,
/// `LIMIT` or `OFFSET`, so a `UNION` branch must be parenthesized.
fn sql_pgq_statement_has_pagination(arena: &QueryAstArena, root: NodeHandle) -> Result<bool> {
    let node = arena.get(root)?;
    let (order_by, skip, limit) = match node {
        AstNode::QueryStatement { .. } => {
            let Some(return_clause) = node.query_return_clause() else {
                return Ok(false);
            };
            match arena.get(return_clause)? {
                AstNode::ReturnClause {
                    order_by,
                    skip,
                    limit,
                    ..
                } => (order_by, skip, limit),
                _ => return Ok(false),
            }
        }
        AstNode::UnionStatement {
            order_by,
            skip,
            limit,
            ..
        } => (order_by, skip, limit),
        _ => return Ok(false),
    };
    Ok(!order_by.is_empty() || skip.is_some() || limit.is_some())
}

/// Returns the AST node variant name without rendering its contents.
fn ast_node_kind(node: &AstNode) -> &'static str {
    match node {
        AstNode::NodePattern { .. } => "NodePattern",
        AstNode::EdgePattern { .. } => "EdgePattern",
        AstNode::PathChain { .. } => "PathChain",
        AstNode::BinaryExpression { .. } => "BinaryExpression",
        AstNode::UnaryExpression { .. } => "UnaryExpression",
        AstNode::FunctionCall { .. } => "FunctionCall",
        AstNode::CaseExpression { .. } => "CaseExpression",
        AstNode::ListComprehension { .. } => "ListComprehension",
        AstNode::PatternComprehension { .. } => "PatternComprehension",
        AstNode::ExistsSubquery { .. } => "ExistsSubquery",
        AstNode::CountSubquery { .. } => "CountSubquery",
        AstNode::CollectSubquery { .. } => "CollectSubquery",
        AstNode::CallSubquery { .. } => "CallSubquery",
        AstNode::ListLiteral(_) => "ListLiteral",
        AstNode::MapLiteral(_) => "MapLiteral",
        AstNode::MapProjection { .. } => "MapProjection",
        AstNode::PropertyAccess { .. } => "PropertyAccess",
        AstNode::LabelPredicate { .. } => "LabelPredicate",
        AstNode::Literal(_) => "Literal",
        AstNode::Identifier(_) => "Identifier",
        AstNode::Parameter(_) => "Parameter",
        AstNode::UnwindClause { .. } => "UnwindClause",
        AstNode::WhereClause { .. } => "WhereClause",
        AstNode::MatchClause { .. } => "MatchClause",
        AstNode::ReturnClause { .. } => "ReturnClause",
        AstNode::ProcedureCall { .. } => "ProcedureCall",
        AstNode::CreateClause { .. } => "CreateClause",
        AstNode::MergeClause { .. } => "MergeClause",
        AstNode::SetClause { .. } => "SetClause",
        AstNode::SetItem { .. } => "SetItem",
        AstNode::SetLabels { .. } => "SetLabels",
        AstNode::DeleteClause { .. } => "DeleteClause",
        AstNode::RemoveClause { .. } => "RemoveClause",
        AstNode::LoadCsvClause { .. } => "LoadCsvClause",
        AstNode::WithClause { .. } => "WithClause",
        AstNode::LetClause { .. } => "LetClause",
        AstNode::FilterClause { .. } => "FilterClause",
        AstNode::QueryStatement { .. } => "QueryStatement",
        AstNode::UnionStatement { .. } => "UnionStatement",
    }
}

/// Builds the compile-time rejection message for an aggregate over a whole element.
///
/// `COUNT(element)` is rewritten to `COUNT(*)` before this is reached; every
/// other aggregate is rejected because SQL/PGQ `COLUMNS` can only project
/// scalar expressions and properties, not a node or relationship value.
fn whole_entity_aggregate_feature(func: AggregationFunc, var: &str) -> String {
    let call = match func {
        AggregationFunc::Count => format!("COUNT({var})"),
        AggregationFunc::CountDistinct => format!("COUNT(DISTINCT {var})"),
        AggregationFunc::Sum => format!("SUM({var})"),
        AggregationFunc::Avg => format!("AVG({var})"),
        AggregationFunc::Min => format!("MIN({var})"),
        AggregationFunc::Max => format!("MAX({var})"),
        AggregationFunc::Collect => format!("COLLECT({var})"),
        AggregationFunc::CollectDistinct => format!("COLLECT(DISTINCT {var})"),
    };
    format!(
        "Aggregate '{call}' over a whole node or relationship variable - SQL:2023 PGQ GRAPH_TABLE COLUMNS clause only supports scalar expressions and properties, so a whole element cannot be aggregated; project a property instead"
    )
}

/// Maps an aggregate function spelled in function form (`fn.sum(x)`) to the
/// aggregation the SQL/PGQ emitter pushes outside `GRAPH_TABLE`.
///
/// Function-form aggregates reach the AST as a plain [`AstNode::FunctionCall`]
/// with no [`crate::ast::ProjectionItem::aggregation`], so without this mapping
/// they would be rendered inside `COLUMNS (...)` and produce invalid SQL with
/// no `GROUP BY`. The method form (`x.sum()`) already carries the aggregation.
fn aggregate_func_from_function_name(name: &str) -> Option<AggregationFunc> {
    if name.eq_ignore_ascii_case("count") {
        Some(AggregationFunc::Count)
    } else if name.eq_ignore_ascii_case("count_distinct")
        || name.eq_ignore_ascii_case("countdistinct")
    {
        Some(AggregationFunc::CountDistinct)
    } else if name.eq_ignore_ascii_case("sum") {
        Some(AggregationFunc::Sum)
    } else if name.eq_ignore_ascii_case("avg") {
        Some(AggregationFunc::Avg)
    } else if name.eq_ignore_ascii_case("min") {
        Some(AggregationFunc::Min)
    } else if name.eq_ignore_ascii_case("max") {
        Some(AggregationFunc::Max)
    } else if name.eq_ignore_ascii_case("collect") {
        Some(AggregationFunc::Collect)
    } else {
        None
    }
}

/// Returns the SQL column names the first branch of a union exposes.
///
/// SQL/PGQ names an unaliased property column after the property (`name`), while
/// Cypher renders the same projection as `p.name`, so a whole-union ORDER BY has
/// to be checked against the names SQL actually emits.
fn sql_pgq_union_output_column_names(
    arena: &QueryAstArena,
    mut root: NodeHandle,
) -> Result<Vec<String>> {
    while let AstNode::UnionStatement { queries, .. } = arena.get(root)? {
        let Some(&first) = queries.first() else {
            return Ok(Vec::new());
        };
        root = first;
    }
    let Some(return_clause) = arena.get(root)?.query_return_clause() else {
        return Ok(Vec::new());
    };
    let AstNode::ReturnClause { projections, .. } = arena.get(return_clause)? else {
        return Ok(Vec::new());
    };
    let normalized = projections
        .iter()
        .filter(|projection| !crate::emitters::is_selectin_metadata_projection(arena, projection))
        .map(|projection| normalize_function_form_aggregate(arena, projection))
        .collect::<Result<Vec<_>>>()?;
    let disambiguated = crate::emitters::disambiguate_projections(arena, &normalized)?;
    Ok(disambiguated
        .into_iter()
        .map(|column| column.name)
        .collect())
}

/// Rewrites one function-form aggregate projection into the equivalent
/// [`AggregationFunc`] projection so it uses the same outer `SELECT ... GROUP BY`
/// path as `field.sum()`.
fn normalize_function_form_aggregate(
    arena: &QueryAstArena,
    proj: &ProjectionItem,
) -> Result<ProjectionItem> {
    if proj.aggregation.is_some() {
        return Ok(proj.clone());
    }
    let Ok(AstNode::FunctionCall { name, arguments }) = arena.get(proj.expression) else {
        return Ok(proj.clone());
    };
    let Some(func) = aggregate_func_from_function_name(name) else {
        return Ok(proj.clone());
    };
    let [argument] = arguments.as_slice() else {
        return Err(Error::EmissionError(format!(
            "Function-form aggregate '{name}(...)' in a SQL/PGQ RETURN projection must take exactly one argument; write it as its own projection, for example 'fn.{name}(field).alias(...)' or the equivalent method form 'field.sum()' on one field, instead of nesting it in another expression"
        )));
    };
    Ok(ProjectionItem {
        expression: *argument,
        alias: proj.alias.clone(),
        aggregation: Some(func),
        is_wildcard: false,
    })
}

/// A plain entry inside an aggregate-bearing map projection.
#[derive(Debug, Clone)]
enum MapPlanValue {
    /// `.name` selector on the projection target.
    Property(String),
    /// A non-aggregate value expression.
    Expression(NodeHandle),
    /// A top-level aggregate function and its single argument.
    Aggregate(AggregationFunc, NodeHandle),
}

/// The split of one map projection into SQL group keys and aggregate calls.
#[derive(Debug, Clone)]
struct MapAggregatePlan {
    target: Option<NodeHandle>,
    entries: Vec<(String, MapPlanValue)>,
}

/// Splits a map literal or map projection whose top-level entries contain an
/// aggregate into inner group-key expressions and outer aggregate calls.
///
/// Returns `None` for any other expression, or for a map with no aggregate (its
/// plain rendering is already valid inside `COLUMNS`). Aggregates nested inside
/// a larger value expression are left to the normal emitter, which rejects them
/// with the same message as the equivalent non-map projection.
fn map_aggregate_plan(
    arena: &QueryAstArena,
    handle: NodeHandle,
) -> Result<Option<MapAggregatePlan>> {
    fn aggregate_value(
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<Option<(AggregationFunc, NodeHandle)>> {
        let Ok(AstNode::FunctionCall { name, arguments }) = arena.get(handle) else {
            return Ok(None);
        };
        let Some(func) = aggregate_func_from_function_name(name) else {
            return Ok(None);
        };
        let [argument] = arguments.as_slice() else {
            return Err(Error::EmissionError(format!(
                "Function-form aggregate '{name}(...)' inside a SQL/PGQ map projection must take exactly one argument; write it as its own projection, for example 'fn.{name}(field).alias(...)' or the equivalent method form 'field.sum()' on one field, instead of nesting it in another expression"
            )));
        };
        Ok(Some((func, *argument)))
    }

    let mut plan = MapAggregatePlan {
        target: None,
        entries: Vec::new(),
    };
    match arena.get(handle)? {
        AstNode::MapLiteral(entries) => {
            for (key, value) in entries {
                let value = match aggregate_value(arena, *value)? {
                    Some((func, argument)) => MapPlanValue::Aggregate(func, argument),
                    None => MapPlanValue::Expression(*value),
                };
                plan.entries.push((key.clone(), value));
            }
        }
        AstNode::MapProjection { target, elements } => {
            plan.target = Some(*target);
            for element in elements {
                match element {
                    MapProjectionElement::Property(property) => plan
                        .entries
                        .push((property.clone(), MapPlanValue::Property(property.clone()))),
                    MapProjectionElement::Entry { key, expression } => {
                        let value = match aggregate_value(arena, *expression)? {
                            Some((func, argument)) => MapPlanValue::Aggregate(func, argument),
                            None => MapPlanValue::Expression(*expression),
                        };
                        plan.entries.push((key.clone(), value));
                    }
                    MapProjectionElement::AllProperties => return Ok(None),
                }
            }
        }
        _ => return Ok(None),
    }
    if plan
        .entries
        .iter()
        .any(|(_, value)| matches!(value, MapPlanValue::Aggregate(..)))
    {
        Ok(Some(plan))
    } else {
        Ok(None)
    }
}

/// Quotes a string as a SQL string literal.
fn sql_string_literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// Renders a literal collection as the JSON text a JSON-typed parameter carries.
///
/// PostgreSQL and DuckDB both read the text through a JSON cast, so a list or
/// map value keeps its JSON shape (`[]` stays an array, `{}` an object)
/// whatever the driver's own list adaptation does. A non-finite float becomes
/// the same `"NaN"` / `"Infinity"` / `"-Infinity"` string PostgreSQL uses for
/// a scalar map value, because JSON has no non-finite number. The text is built
/// here rather than with `serde_json` because the emitter is compiled without
/// the optional `serde` feature too.
fn literal_collection_json_text(value: &LiteralValue) -> Result<String> {
    fn push_string(out: &mut String, text: &str) {
        out.push('"');
        for character in text.chars() {
            match character {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{08}' => out.push_str("\\b"),
                '\u{0c}' => out.push_str("\\f"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                character if (character as u32) < 0x20 => {
                    out.push_str(&format!("\\u{:04x}", character as u32));
                }
                character => out.push(character),
            }
        }
        out.push('"');
    }

    fn push_float(out: &mut String, value: f64) {
        if value.is_finite() {
            out.push_str(&format!("{value}"));
        } else {
            push_string(
                out,
                if value.is_nan() {
                    "NaN"
                } else if value.is_sign_negative() {
                    "-Infinity"
                } else {
                    "Infinity"
                },
            );
        }
    }

    fn push_point(out: &mut String, srid: u32, x: f64, y: f64, z: Option<f64>) {
        out.push('{');
        if srid == 4326 || srid == 4979 {
            out.push_str("\"latitude\":");
            push_float(out, y);
            out.push_str(",\"longitude\":");
            push_float(out, x);
            if let Some(z) = z {
                out.push_str(",\"height\":");
                push_float(out, z);
            }
        } else {
            out.push_str("\"x\":");
            push_float(out, x);
            out.push_str(",\"y\":");
            push_float(out, y);
            if let Some(z) = z {
                out.push_str(",\"z\":");
                push_float(out, z);
            }
        }
        out.push('}');
    }

    fn push_value(out: &mut String, value: &LiteralValue, depth: usize) -> Result<()> {
        if depth > 256 {
            return Err(Error::EmissionError(
                "A literal collection nested more than 256 levels deep cannot be lowered to JSON text"
                    .to_string(),
            ));
        }
        match value {
            LiteralValue::Null => out.push_str("null"),
            LiteralValue::Bool(boolean) => out.push_str(if *boolean { "true" } else { "false" }),
            LiteralValue::Int64(integer) => out.push_str(&integer.to_string()),
            LiteralValue::Float64(float) => push_float(out, *float),
            LiteralValue::String(string) => push_string(out, string),
            LiteralValue::List(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    push_value(out, item, depth + 1)?;
                }
                out.push(']');
            }
            LiteralValue::Map(entries) => {
                out.push('{');
                for (index, (key, entry)) in entries.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    push_string(out, key);
                    out.push(':');
                    push_value(out, entry, depth + 1)?;
                }
                out.push('}');
            }
            LiteralValue::Date(text)
            | LiteralValue::DateTime(text)
            | LiteralValue::LocalDateTime(text)
            | LiteralValue::Time(text)
            | LiteralValue::LocalTime(text)
            | LiteralValue::Duration(text) => push_string(out, text),
            LiteralValue::Point2D { srid, x, y } => push_point(out, *srid, *x, *y, None),
            LiteralValue::Point3D { srid, x, y, z } => push_point(out, *srid, *x, *y, Some(*z)),
            LiteralValue::ParameterRef(name) => {
                return Err(Error::EmissionError(format!(
                    "Unresolved parameter reference '${name}' inside a literal collection cannot be lowered to JSON text"
                )));
            }
        }
        Ok(())
    }

    let mut out = String::new();
    push_value(&mut out, value, 0)?;
    Ok(out)
}

/// Builds the outer SQL aggregate call for an already projected inner column.
fn aggregate_call_sql(func: AggregationFunc, inner: &str, empty_array: &str) -> String {
    match func {
        AggregationFunc::Count => format!("COUNT({inner})"),
        AggregationFunc::CountDistinct => format!("COUNT(DISTINCT {inner})"),
        AggregationFunc::Sum => format!("COALESCE(SUM({inner}), 0)"),
        AggregationFunc::Avg => format!("CAST(AVG({inner}) AS DOUBLE PRECISION)"),
        AggregationFunc::Min => format!("MIN({inner})"),
        AggregationFunc::Max => format!("MAX({inner})"),
        AggregationFunc::Collect => format!(
            "COALESCE(ARRAY_AGG({inner}) FILTER (WHERE {inner} IS NOT NULL), {empty_array})"
        ),
        AggregationFunc::CollectDistinct => format!(
            "COALESCE(ARRAY_AGG(DISTINCT {inner}) FILTER (WHERE {inner} IS NOT NULL), {empty_array})"
        ),
    }
}

/// Adds one expression to the inner `COLUMNS` list, reusing an alias when the
/// same SQL text is already projected, and returns the alias.
fn ensure_inner_column(
    inner_columns: &mut Vec<(String, String)>,
    expr_sql: String,
    fallback_name: &str,
) -> String {
    if let Some((_, alias)) = inner_columns.iter().find(|(expr, _)| expr == &expr_sql) {
        return alias.clone();
    }
    let base_name = if fallback_name.is_empty() {
        "col"
    } else {
        fallback_name
    };
    let mut alias = base_name.to_string();
    let mut counter = 1usize;
    while inner_columns.iter().any(|(_, existing)| existing == &alias) {
        alias = format!("{base_name}_{counter}");
        counter += 1;
    }
    inner_columns.push((expr_sql, alias.clone()));
    alias
}

/// Target dialect flavor for SQL:PGQ query emission.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SqlPgqFlavor {
    /// PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build; uses `'{}'` for empty array literal).
    #[default]
    Postgres,
    /// DuckDB DuckPGQ implementation (uses `[]` for empty list literal).
    DuckPgq,
}

/// Static type family of a list literal element, used to refuse PostgreSQL
/// arrays whose literal elements cannot share one element type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListElementFamily {
    Bool,
    Numeric,
    Text,
    Json,
    List,
}

const SQL_NUMBER_REGEX: &str = r"^[+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][+-]?[0-9]+)?$";
const SQL_FLOAT_STRING_REGEX: &str = r"^[ \t\n\r\f\v]*([+-]?([0-9]+(\.[0-9]*)?|\.[0-9]+)([eE][+-]?[0-9]+)?|NaN|[+-]?Infinity)[ \t\n\r\f\v]*$";
const SQL_HUGE_EXPONENT_REGEX: &str = r"[eE][+-]?[0-9]{11,}$";
const PG_TEXT_TYPES: &str =
    "'text'::regtype, 'character varying'::regtype, 'bpchar'::regtype, 'name'::regtype";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CypherIntegerString {
    Invalid,
    Value(i64),
    OutOfRange,
}

fn is_cypher_float_text(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let integer_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    let mut has_digits = index > integer_start;
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let fraction_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        has_digits = has_digits || index > fraction_start;
    }
    if !has_digits {
        return false;
    }
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        if index == exponent_start {
            return false;
        }
    }
    index == bytes.len()
}

fn parse_cypher_integer_string(value: &str) -> CypherIntegerString {
    if !is_cypher_float_text(value) {
        return CypherIntegerString::Invalid;
    }
    let bytes = value.as_bytes();
    let negative = bytes.first() == Some(&b'-');
    let mut index = 0;
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        index += 1;
    }
    let integer_start = index;
    while index < bytes.len() && bytes[index].is_ascii_digit() {
        index += 1;
    }
    let integer_part = &value[integer_start..index];
    let mut fraction_part = "";
    if index < bytes.len() && bytes[index] == b'.' {
        index += 1;
        let fraction_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        fraction_part = &value[fraction_start..index];
    }
    let mut exponent: i64 = 0;
    if index < bytes.len() && matches!(bytes[index], b'e' | b'E') {
        index += 1;
        let exponent_negative = bytes.get(index) == Some(&b'-');
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let exponent_start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
        }
        let exponent_digits = &value[exponent_start..index];
        if exponent_digits.len() > 10 {
            return CypherIntegerString::Invalid;
        }
        let parsed = exponent_digits.parse::<i64>().unwrap_or(0);
        if exponent_negative && parsed >= 2_147_483_648 {
            return CypherIntegerString::Invalid;
        }
        if !exponent_negative && parsed > 2_147_483_648 {
            return CypherIntegerString::Invalid;
        }
        exponent = if exponent_negative { -parsed } else { parsed };
    }
    let digits = format!("{integer_part}{fraction_part}");
    let trimmed = digits.trim_start_matches('0');
    if trimmed.is_empty() {
        return CypherIntegerString::Value(0);
    }
    let leading_zeros = digits.len() - trimmed.len();
    let point = integer_part.len() as i64 + exponent - leading_zeros as i64;
    if point <= 0 {
        return CypherIntegerString::Value(0);
    }
    if point > 19 {
        return CypherIntegerString::OutOfRange;
    }
    let point = point as usize;
    let mut integer_digits = String::with_capacity(point);
    if point >= trimmed.len() {
        integer_digits.push_str(trimmed);
        for _ in 0..(point - trimmed.len()) {
            integer_digits.push('0');
        }
    } else {
        integer_digits.push_str(&trimmed[..point]);
    }
    let fraction_nonzero =
        point < trimmed.len() && trimmed[point..].bytes().any(|byte| byte != b'0');
    let bound = if negative {
        "9223372036854775808"
    } else {
        "9223372036854775807"
    };
    let overflow = integer_digits.len() == bound.len()
        && (integer_digits.as_str() > bound
            || (integer_digits.as_str() == bound && fraction_nonzero));
    if overflow {
        return CypherIntegerString::OutOfRange;
    }
    let signed = if negative {
        format!("-{integer_digits}")
    } else {
        integer_digits
    };
    CypherIntegerString::Value(signed.parse::<i64>().unwrap())
}

fn trim_cypher_float_whitespace(value: &str) -> &str {
    value.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}'))
}

fn parse_cypher_float_string(value: &str) -> Option<f64> {
    let trimmed = trim_cypher_float_whitespace(value);
    match trimmed {
        "NaN" => Some(f64::NAN),
        "Infinity" | "+Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ if is_cypher_float_text(trimmed) => trimmed.parse::<f64>().ok(),
        _ => None,
    }
}

/// Truncates toward zero and saturates to the signed 64-bit range, matching
/// Cypher `toInteger` on floating-point values (NaN becomes zero).
fn saturating_trunc_to_i64(value: f64) -> i64 {
    if value.is_nan() {
        0
    } else if value >= 9_223_372_036_854_775_808.0 {
        i64::MAX
    } else if value <= -9_223_372_036_854_775_808.0 {
        i64::MIN
    } else {
        value.trunc() as i64
    }
}

fn pg_safe_cast_sql(text_expression: &str, pg_input_type: &str, sql_type: &str) -> String {
    format!(
        "CAST(CASE WHEN pg_input_is_valid(({text_expression}), '{pg_input_type}') THEN ({text_expression}) END AS {sql_type})"
    )
}

const PG_DOUBLE_OVERFLOW_BOUND: &str = "CAST('1.797693134862315807937289714053e308' AS NUMERIC)";
const PG_DOUBLE_UNDERFLOW_BOUND: &str = "CAST('2.470328229206232720882843964341e-324' AS NUMERIC)";

fn pg_numeric_to_int_sql(expression: &str) -> String {
    let value = format!("({expression})");
    format!(
        "CASE WHEN {value} = 'NaN'::numeric THEN CAST(0 AS BIGINT) \
         ELSE CAST(LEAST(GREATEST(TRUNC({value}), -9223372036854775808::numeric), 9223372036854775807::numeric) AS BIGINT) END"
    )
}

fn pg_double_to_int_sql(expression: &str, text: &str) -> String {
    let value = format!("({expression})");
    format!(
        "CASE WHEN {value} = 'NaN'::double precision THEN CAST(0 AS BIGINT) \
         WHEN abs({value}) >= CAST('9223372036854775808' AS double precision) THEN CASE WHEN left(({text}), 1) = '-' THEN CAST(-9223372036854775808 AS BIGINT) ELSE CAST(9223372036854775807 AS BIGINT) END \
         ELSE CAST(TRUNC(LEAST(GREATEST({value}, CAST('-9223372036854775808' AS double precision)), CAST('9223372036854774784' AS double precision))) AS BIGINT) END"
    )
}

fn pg_text_to_int_sql(expression: &str) -> String {
    let text = format!("CAST(({expression}) AS TEXT)");
    let numeric = pg_safe_cast_sql(&text, "numeric", "NUMERIC");
    let is_text = format!("pg_typeof(({expression})) IN ({PG_TEXT_TYPES})");
    let overflow = format!("CAST(CASE WHEN {is_text} THEN {numeric} * 2 ELSE 0 END AS BIGINT)");
    let invalid_numeric = format!(
        "CAST(CAST(CASE WHEN ({text}) ~ '{SQL_NUMBER_REGEX}' AND ({text}) !~ '{SQL_HUGE_EXPONENT_REGEX}' AND ({text}) !~ '[eE]-' AND COALESCE((regexp_match({text}, '[eE]([+-]?[0-9]+)$'))[1]::BIGINT, 0) BETWEEN -2147483647 AND 2147483648 THEN {text} ELSE '0' END AS NUMERIC) * 0 AS BIGINT)"
    );
    let truncated = format!(
        "CAST(LEAST(GREATEST(TRUNC({numeric}), -9223372036854775808::numeric), 9223372036854775807::numeric) AS BIGINT)"
    );
    format!(
        "CASE WHEN {text} IS NULL THEN CAST(NULL AS BIGINT) \
         WHEN {text} !~ '{SQL_NUMBER_REGEX}' THEN CAST(NULL AS BIGINT) \
         WHEN ({text}) ~ '[eE]' AND (({text}) ~ '{SQL_HUGE_EXPONENT_REGEX}' OR COALESCE((regexp_match({text}, '[eE]([+-]?[0-9]+)$'))[1]::BIGINT, 0) NOT BETWEEN -2147483647 AND 2147483648) THEN CAST(NULL AS BIGINT) \
         WHEN pg_input_is_valid({text}, 'numeric') THEN CASE WHEN {numeric} NOT BETWEEN -9223372036854775808::NUMERIC AND 9223372036854775807::NUMERIC THEN {overflow} ELSE {truncated} END \
         WHEN {text} ~ '[eE]-' THEN CAST(0 AS BIGINT) \
         ELSE {invalid_numeric} END"
    )
}

fn pg_numeric_to_float_sql(expression: &str, text: &str) -> String {
    let value = format!("({expression})");
    format!(
        "CASE WHEN {value} = 'NaN'::numeric THEN CAST('NaN' AS DOUBLE PRECISION) \
         WHEN abs({value}) >= {PG_DOUBLE_OVERFLOW_BOUND} THEN CASE WHEN left(({text}), 1) = '-' THEN CAST('-Infinity' AS DOUBLE PRECISION) ELSE CAST('Infinity' AS DOUBLE PRECISION) END \
         WHEN abs({value}) <= {PG_DOUBLE_UNDERFLOW_BOUND} AND {value} <> 0 THEN CASE WHEN left(({text}), 1) = '-' THEN CAST('-0.0' AS DOUBLE PRECISION) ELSE CAST(0.0 AS DOUBLE PRECISION) END \
         ELSE CAST({value} AS DOUBLE PRECISION) END"
    )
}

fn pg_text_to_float_sql(expression: &str) -> String {
    let text = format!("CAST(({expression}) AS TEXT)");
    let trimmed = format!("btrim(({text}), E' \\t\\n\\r\\f\\v')");
    let special = pg_safe_cast_sql(&trimmed, "double precision", "DOUBLE PRECISION");
    let signed_zero = format!(
        "CASE WHEN left(({trimmed}), 1) = '-' THEN CAST('-0.0' AS DOUBLE PRECISION) ELSE CAST(0.0 AS DOUBLE PRECISION) END"
    );
    let signed_infinity = format!(
        "CASE WHEN left(({trimmed}), 1) = '-' THEN CAST('-Infinity' AS DOUBLE PRECISION) ELSE CAST('Infinity' AS DOUBLE PRECISION) END"
    );
    format!(
        "CASE WHEN {text} IS NULL THEN CAST(NULL AS DOUBLE PRECISION) \
         WHEN {text} !~ '{SQL_FLOAT_STRING_REGEX}' THEN CAST(NULL AS DOUBLE PRECISION) \
         ELSE COALESCE({special}, CASE WHEN ({trimmed}) ~ '^[+-]?0*([.]0*)?([eE][+-]?[0-9]+)?$' OR ({trimmed}) ~ '^[+-]?0*[.]' OR ({trimmed}) ~ '[eE]-' THEN {signed_zero} \
              ELSE {signed_infinity} END) END"
    )
}

fn duck_double_to_int_sql(expression: &str) -> String {
    format!(
        "CASE WHEN isnan({expression}) THEN CAST(0 AS BIGINT) \
         WHEN ({expression}) >= 9223372036854775808.0 THEN CAST(9223372036854775807 AS BIGINT) \
         WHEN ({expression}) <= -9223372036854775808.0 THEN CAST(-9223372036854775808 AS BIGINT) \
         ELSE CAST(TRUNC({expression}) AS BIGINT) END"
    )
}

fn duck_text_to_int_case_sql() -> String {
    let overflow = "COALESCE(sat, error('integer value out of range'))";
    format!(
        "CASE WHEN NOT t ~ '{SQL_NUMBER_REGEX}' THEN NULL \
           WHEN t ~ '{SQL_HUGE_EXPONENT_REGEX}' THEN NULL \
           WHEN COALESCE(TRY_CAST(regexp_extract(t, '[eE]([+-]?[0-9]+)$', 1) AS BIGINT), 0) NOT BETWEEN -2147483647 AND 2147483648 THEN NULL \
           WHEN d IS NULL THEN CASE WHEN t ~ '[eE]-' THEN CAST(0 AS BIGINT) ELSE {overflow} END \
           WHEN d > CAST(9223372036854775807 AS DECIMAL(38,19)) OR d < CAST(-9223372036854775808 AS DECIMAL(38,19)) THEN {overflow} \
           ELSE CAST(TRUNC(d) AS BIGINT) END"
    )
}

fn duck_text_to_float_sql(expression: &str) -> String {
    let text = format!("CAST(({expression}) AS VARCHAR)");
    format!(
        "CASE WHEN {text} IS NULL THEN CAST(NULL AS DOUBLE) \
         WHEN {text} ~ '{SQL_FLOAT_STRING_REGEX}' THEN TRY_CAST({text} AS DOUBLE) \
         ELSE CAST(NULL AS DOUBLE) END"
    )
}

fn is_static_boolean_expression(node: &AstNode) -> bool {
    match node {
        AstNode::BinaryExpression { op, .. } => matches!(
            op,
            BinaryOp::Eq
                | BinaryOp::Neq
                | BinaryOp::Lt
                | BinaryOp::Lte
                | BinaryOp::Gt
                | BinaryOp::Gte
                | BinaryOp::In
                | BinaryOp::NotIn
                | BinaryOp::And
                | BinaryOp::Or
                | BinaryOp::Xor
                | BinaryOp::Contains
                | BinaryOp::StartsWith
                | BinaryOp::EndsWith
        ),
        AstNode::UnaryExpression { op, .. } => {
            matches!(op, UnaryOp::Not | UnaryOp::IsNull | UnaryOp::IsNotNull)
        }
        _ => false,
    }
}

/// Returns the static type family of a list element, or `None` when it is not
/// statically known (`NULL`, parameters, properties, function calls, ...).
fn list_element_family(node: &AstNode) -> Option<ListElementFamily> {
    match node {
        AstNode::Literal(LiteralValue::Bool(_)) => Some(ListElementFamily::Bool),
        AstNode::Literal(LiteralValue::Int64(_) | LiteralValue::Float64(_)) => {
            Some(ListElementFamily::Numeric)
        }
        AstNode::Literal(LiteralValue::String(_)) => Some(ListElementFamily::Text),
        AstNode::Literal(LiteralValue::Map(_)) => Some(ListElementFamily::Json),
        AstNode::Literal(LiteralValue::List(_)) | AstNode::ListLiteral(_) => {
            Some(ListElementFamily::List)
        }
        _ => None,
    }
}

/// Emits standardized ISO/IEC 9075-16:2023 SQL:PGQ `GRAPH_TABLE` queries.
///
/// Labels in `IS` patterns are double-quoted (for example `IS "User"`), so
/// PostgreSQL SQL/PGQ matches the declared label spelling exactly, the same
/// case-exact rule Cypher uses.
#[derive(Debug)]
pub struct SqlPgqEmitter {
    graph_name: String,
    param_counter: usize,
    parameters: HashMap<String, LiteralValue>,
    buffer: String,
    flavor: SqlPgqFlavor,
    dialect_name: String,
    preserve_state: bool,
    ignore_execution_mode: bool,
    /// Counter for fresh variables bound to anonymous patterns with an inline map.
    pgq_pattern_variable_counter: usize,
}

impl Default for SqlPgqEmitter {
    fn default() -> Self {
        Self::new("graph_name")
    }
}

impl SqlPgqEmitter {
    /// Creates a fresh SQL:PGQ emitter targeting a specific property graph schema name.
    pub fn new(graph_name: impl Into<String>) -> Self {
        Self {
            graph_name: graph_name.into(),
            param_counter: 0,
            parameters: HashMap::new(),
            buffer: String::with_capacity(256),
            flavor: SqlPgqFlavor::Postgres,
            dialect_name: "sql_pgq".to_string(),
            preserve_state: false,
            ignore_execution_mode: false,
            pgq_pattern_variable_counter: 0,
        }
    }

    /// Configures the emitter to target DuckPGQ dialect semantics (e.g. `[]` empty list literals).
    pub fn for_duckpgq(mut self) -> Self {
        self.flavor = SqlPgqFlavor::DuckPgq;
        self.dialect_name = "duck_pgq".to_string();
        self
    }

    /// Sets the target SQL:PGQ flavor.
    pub fn with_flavor(mut self, flavor: SqlPgqFlavor) -> Self {
        self.flavor = flavor;
        self.dialect_name = match flavor {
            SqlPgqFlavor::Postgres => "sql_pgq".to_string(),
            SqlPgqFlavor::DuckPgq => "duck_pgq".to_string(),
        };
        self
    }

    /// Overrides the dialect name reported in [`Error::UnsupportedFeature`] diagnostics.
    pub fn with_dialect_name(mut self, dialect_name: impl Into<String>) -> Self {
        self.dialect_name = dialect_name.into();
        self
    }

    /// Returns the target SQL:PGQ flavor.
    pub fn flavor(&self) -> SqlPgqFlavor {
        self.flavor
    }

    fn is_duckpgq(&self) -> bool {
        matches!(self.flavor, SqlPgqFlavor::DuckPgq)
    }

    /// Writes an SQL/PGQ identifier with every dotted segment double-quoted.
    fn emit_pgq_identifier(&mut self, ident: &str) {
        for (index, segment) in ident.split('.').enumerate() {
            if index > 0 {
                self.buffer.push('.');
            }
            push_pgq_quoted_ident(&mut self.buffer, segment);
        }
    }

    fn empty_array_literal(&self) -> &'static str {
        match self.flavor {
            SqlPgqFlavor::Postgres => "'{}'",
            SqlPgqFlavor::DuckPgq => "[]",
        }
    }

    /// Returns a fresh variable for an anonymous pattern whose inline property map
    /// must be qualified.
    ///
    /// SQL/PGQ evaluates `WHERE "since" = $__v0` inside an element pattern against
    /// no bound variable, so PostgreSQL cannot resolve the bare column. Binding the
    /// pattern to a generated name makes the property a real element property. The
    /// name is scanned against every name-bearing AST field so it can never capture
    /// or collide with a user variable, and it is never stored in the AST, so it
    /// cannot appear in `RETURN` / `COLUMNS` output. DuckPGQ uses the same
    /// generated variable because a bare column is ambiguous when any element in
    /// scope exposes a property with the same name.
    fn pgq_fresh_pattern_variable(&mut self, arena: &QueryAstArena, kind: &str) -> String {
        loop {
            let candidate = format!("__pgq_{kind}{}", self.pgq_pattern_variable_counter);
            self.pgq_pattern_variable_counter += 1;
            if !Self::pgq_pattern_variable_in_use(arena, &candidate) {
                return candidate;
            }
        }
    }

    /// Returns whether any name-bearing AST field already uses `candidate`.
    fn pgq_pattern_variable_in_use(arena: &QueryAstArena, candidate: &str) -> bool {
        arena.nodes().iter().any(|node| match node {
            AstNode::Identifier(name) => name == candidate,
            AstNode::NodePattern { variable, .. }
            | AstNode::EdgePattern { variable, .. }
            | AstNode::PathChain {
                path_variable: variable,
                ..
            } => variable.as_deref() == Some(candidate),
            AstNode::UnwindClause { alias, .. } | AstNode::LoadCsvClause { alias, .. } => {
                alias == candidate
            }
            AstNode::LetClause { variable, .. }
            | AstNode::ListComprehension { variable, .. }
            | AstNode::LabelPredicate { variable, .. }
            | AstNode::SetLabels { variable, .. } => variable == candidate,
            AstNode::ReturnClause { projections, .. } | AstNode::WithClause { projections, .. } => {
                projections
                    .iter()
                    .any(|projection| projection.alias.as_deref() == Some(candidate))
            }
            AstNode::ProcedureCall { yield_items, .. } => {
                yield_items.iter().any(|item| item == candidate)
            }
            _ => false,
        })
    }

    /// Returns the property name and value expression of a pattern property
    /// equality that belongs to `pattern_variable`.
    fn pgq_pattern_predicate_parts(
        arena: &QueryAstArena,
        pred_handle: NodeHandle,
        pattern_variable: Option<&str>,
    ) -> Result<Option<(String, NodeHandle)>> {
        let AstNode::BinaryExpression {
            left,
            op: BinaryOp::Eq,
            right,
        } = arena.get(pred_handle)?
        else {
            return Ok(None);
        };
        if let Some((property, target_variable)) = Self::pgq_pattern_property_side(arena, *left)?
            && Self::pgq_pattern_target_matches(pattern_variable, target_variable.as_deref())
        {
            return Ok(Some((property, *right)));
        }
        if let Some((property, target_variable)) = Self::pgq_pattern_property_side(arena, *right)?
            && Self::pgq_pattern_target_matches(pattern_variable, target_variable.as_deref())
        {
            return Ok(Some((property, *left)));
        }
        Ok(None)
    }

    fn pgq_pattern_property_side(
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<Option<(String, Option<String>)>> {
        match arena.get(handle)? {
            AstNode::PropertyAccess { target, property } => {
                let target_variable = match arena.get(*target)? {
                    AstNode::Identifier(variable) => Some(variable.clone()),
                    AstNode::NodePattern { variable, .. } => variable.clone(),
                    _ => None,
                };
                Ok(Some((property.clone(), target_variable)))
            }
            AstNode::Identifier(property) => Ok(Some((property.clone(), None))),
            _ => Ok(None),
        }
    }

    fn pgq_pattern_target_matches(
        pattern_variable: Option<&str>,
        target_variable: Option<&str>,
    ) -> bool {
        match (pattern_variable, target_variable) {
            (Some(pattern), Some(target)) => pattern == target,
            (Some(_), None) | (None, None) => true,
            (None, Some(_)) => false,
        }
    }

    /// Emits one inline-map predicate qualified with the generated pattern variable.
    fn emit_pgq_pattern_predicate(
        &mut self,
        arena: &QueryAstArena,
        pred_handle: NodeHandle,
        pattern_variable: &str,
    ) -> Result<()> {
        let Some((property, value)) =
            Self::pgq_pattern_predicate_parts(arena, pred_handle, Some(pattern_variable))?
        else {
            return self.emit_expression(arena, pred_handle, false);
        };
        self.emit_pgq_identifier(pattern_variable);
        self.buffer.push('.');
        push_pgq_quoted_ident(&mut self.buffer, &property);
        self.buffer.push_str(" = ");
        self.emit_expression(arena, value, true)
    }

    fn emit_node_pattern(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::NodePattern {
            variable,
            label_expression,
            predicates,
        } = node
        {
            if let Some(expr) = label_expression {
                self.validate_node_label_expression(expr)?;
            }
            self.buffer.push('(');
            let generated_variable = variable.is_none() && !predicates.is_empty();
            let pattern_variable = if generated_variable {
                Some(self.pgq_fresh_pattern_variable(arena, "n"))
            } else {
                variable.clone()
            };
            let mut has_prefix = false;
            if let Some(var) = pattern_variable.as_deref() {
                self.emit_pgq_identifier(var);
                has_prefix = true;
            }
            if label_expression.is_some() {
                crate::emitters::emit_pgq_node_labels(&mut self.buffer, label_expression.as_ref());
                has_prefix = true;
            }
            if !predicates.is_empty() {
                if has_prefix {
                    self.buffer.push(' ');
                }
                self.buffer.push_str("WHERE ");
                for (i, &pred_handle) in predicates.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(" AND ");
                    }
                    if generated_variable {
                        let pattern_variable = pattern_variable.as_deref().ok_or_else(|| {
                            Error::AstInvariantViolation(
                                "Generated SQL/PGQ node variable is missing".to_string(),
                            )
                        })?;
                        self.emit_pgq_pattern_predicate(arena, pred_handle, pattern_variable)?;
                    } else {
                        self.emit_expression(arena, pred_handle, false)?;
                    }
                }
            }
            self.buffer.push(')');
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected NodePattern, got {}",
                ast_node_kind(node)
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
                Direction::Incoming => self.buffer.push_str(" <-["),
                Direction::Outgoing | Direction::Undirected => self.buffer.push_str(" -["),
            }

            if let Some(expr) = label_expression {
                self.validate_edge_label_expression(expr)?;
            }
            self.validate_edge_quantifier(*min_hops, *max_hops)?;

            let generated_variable = variable.is_none() && !predicates.is_empty();
            let pattern_variable = if generated_variable {
                Some(self.pgq_fresh_pattern_variable(arena, "e"))
            } else {
                variable.clone()
            };
            if let Some(var) = pattern_variable.as_deref() {
                self.emit_pgq_identifier(var);
            }

            crate::emitters::emit_pgq_edge_labels(&mut self.buffer, label_expression.as_ref());

            if !predicates.is_empty() {
                self.buffer.push_str(" WHERE ");
                for (i, &pred_handle) in predicates.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(" AND ");
                    }
                    if generated_variable {
                        let pattern_variable = pattern_variable.as_deref().ok_or_else(|| {
                            Error::AstInvariantViolation(
                                "Generated SQL/PGQ edge variable is missing".to_string(),
                            )
                        })?;
                        self.emit_pgq_pattern_predicate(arena, pred_handle, pattern_variable)?;
                    } else {
                        self.emit_expression(arena, pred_handle, false)?;
                    }
                }
            }

            self.buffer.push(']');

            match direction {
                Direction::Outgoing => self.buffer.push_str("->"),
                Direction::Incoming | Direction::Undirected => self.buffer.push('-'),
            }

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

            self.buffer.push(' ');

            self.emit_node_pattern(arena, *target_node)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected EdgePattern, got {}",
                ast_node_kind(node)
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
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: format!(
                            "Path variable assignment ('{var} = ...') - SQL:2023 PGQ GRAPH_TABLE does not support path variables"
                        ),
                    });
                }
                if *path_mode != crate::ast::PathMode::None {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: format!(
                            "Path search mode '{}' - SQL:2023 PGQ GRAPH_TABLE does not support traversal search modes",
                            path_mode.as_str()
                        ),
                    });
                }
                self.emit_node_pattern(arena, *start_node)?;
                for &edge_handle in edges {
                    self.emit_edge_pattern(arena, edge_handle)?;
                }
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Expected PathChain or NodePattern, got {}",
                ast_node_kind(other)
            ))),
        }
    }

    /// Lowers a typed literal to a SQL cast over one bound parameter.
    ///
    /// Returns the SQL type name and the JSON-safe parameter value. Durations
    /// always travel as the equivalent SQL interval spelling, which both
    /// PostgreSQL and DuckDB accept for positive, negative and mixed-sign
    /// values. A zoned date-time whose offset PostgreSQL cannot represent is
    /// normalised to the same instant in UTC; a zoned time has no UTC form in a
    /// `TIMETZ` cast and is rejected instead.
    fn typed_literal_cast(
        &self,
        lit: &LiteralValue,
    ) -> Result<Option<(&'static str, LiteralValue)>> {
        let typed = match lit {
            LiteralValue::Date(value) => ("DATE", LiteralValue::String(value.clone())),
            LiteralValue::DateTime(value) => {
                let offset = crate::ast::iso_time_offset_seconds(
                    value
                        .split_once('T')
                        .map_or(value.as_str(), |(_, time)| time),
                );
                let text = match offset {
                    Some(offset) if offset % 60 != 0 || offset.abs() > 15 * 3_600 + 59 * 60 => {
                        crate::ast::normalise_iso_datetime_to_utc(value).ok_or_else(|| {
                            Error::InvalidClause(format!(
                                "Invalid date-time literal '{value}': expected ISO-8601 'YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)'"
                            ))
                        })?
                    }
                    _ => value.clone(),
                };
                ("TIMESTAMPTZ", LiteralValue::String(text))
            }
            LiteralValue::LocalDateTime(value) => {
                ("TIMESTAMP", LiteralValue::String(value.clone()))
            }
            LiteralValue::Time(value) => {
                if let Some(offset) = crate::ast::iso_time_offset_seconds(value)
                    && (offset % 60 != 0 || offset.abs() > 15 * 3_600 + 59 * 60)
                {
                    return Err(Error::InvalidClause(format!(
                        "Time literal '{value}' uses a UTC offset PostgreSQL and DuckDB TIMETZ cannot represent; the limit is +/-15:59 with whole minutes. Bind a local time or normalise the value to UTC first."
                    )));
                }
                ("TIMETZ", LiteralValue::String(value.clone()))
            }
            LiteralValue::LocalTime(value) => ("TIME", LiteralValue::String(value.clone())),
            LiteralValue::Duration(value) => {
                let text = crate::ast::iso_duration_to_sql_interval(value).ok_or_else(|| {
                    Error::InvalidClause(format!(
                        "Invalid duration literal '{value}': expected ISO-8601 such as 'P1Y2M3DT4H5M6S'"
                    ))
                })?;
                ("INTERVAL", LiteralValue::String(text))
            }
            LiteralValue::Point2D { .. } | LiteralValue::Point3D { .. } => {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Point literal; SQL/PGQ and DuckPGQ have no spatial literal and plain PostgreSQL has no PostGIS point type".to_string(),
                });
            }
            _ => return Ok(None),
        };
        Ok(Some(typed))
    }

    fn emit_typed_literal(&mut self, lit: &LiteralValue) -> Result<bool> {
        let Some((sql_type, value)) = self.typed_literal_cast(lit)? else {
            return Ok(false);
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
                self.emit_pgq_identifier(id);
                Ok(())
            }
            AstNode::Parameter(name) => {
                self.buffer.push('$');
                self.buffer.push_str(name);
                Ok(())
            }
            AstNode::NodePattern {
                variable: Some(var),
                ..
            } => {
                self.emit_pgq_identifier(var);
                Ok(())
            }
            AstNode::EdgePattern {
                variable: Some(var),
                ..
            } => {
                self.emit_pgq_identifier(var);
                Ok(())
            }
            AstNode::PropertyAccess { target, property } => {
                self.emit_expression(arena, *target, false)?;
                if !property.is_empty() {
                    self.buffer.push('.');
                    push_pgq_quoted_ident(&mut self.buffer, property);
                }
                Ok(())
            }
            AstNode::LabelPredicate { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "Label predicate expressions (label) - SQL:2023 PGQ GRAPH_TABLE only supports a label test inside an element pattern, not in a WHERE clause"
                    .to_string(),
            }),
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
                    let sql_type = match self.flavor {
                        SqlPgqFlavor::Postgres => "DOUBLE PRECISION",
                        SqlPgqFlavor::DuckPgq => "DOUBLE",
                    };
                    self.buffer.push_str("CAST('");
                    self.buffer.push_str(token);
                    self.buffer.push_str("' AS ");
                    self.buffer.push_str(sql_type);
                    self.buffer.push(')');
                    return Ok(());
                }
                let param_name = crate::emitters::generated_param_name(self.param_counter);
                self.param_counter += 1;
                self.buffer.push('$');
                self.buffer.push_str(&param_name);
                self.parameters.insert(param_name, lit.clone());
                Ok(())
            }
            AstNode::BinaryExpression { left, op, right } => {
                if matches!(op, BinaryOp::In | BinaryOp::NotIn) {
                    return self.emit_membership(arena, *left, *op, *right, nested);
                }
                if *op == BinaryOp::Xor {
                    return self.emit_xor(arena, *left, *right, nested);
                }
                if nested {
                    self.buffer.push('(');
                }
                if matches!(
                    op,
                    BinaryOp::Contains | BinaryOp::StartsWith | BinaryOp::EndsWith
                ) {
                    // Wildcard-free functions: LIKE would read `%` and `_` in the
                    // search value as wildcards, while Cypher matches it literally.
                    // A NULL operand still yields NULL.
                    let left_sql = self.render_expression_to_string(arena, *left)?;
                    let right_sql = self.render_expression_to_string(arena, *right)?;
                    match op {
                        BinaryOp::Contains => {
                            self.buffer
                                .push_str(&format!("strpos({left_sql}, {right_sql}) > 0"));
                        }
                        BinaryOp::StartsWith => {
                            self.buffer
                                .push_str(&format!("starts_with({left_sql}, {right_sql})"));
                        }
                        _ => {
                            self.buffer.push_str(&format!(
                                "right({left_sql}, length({right_sql})) = {right_sql}"
                            ));
                        }
                    }
                    if nested {
                        self.buffer.push(')');
                    }
                    return Ok(());
                }
                self.emit_expression(arena, *left, true)?;
                match op {
                    BinaryOp::Concat => {
                        self.buffer.push_str(" || ");
                        self.emit_expression(arena, *right, true)?;
                    }
                    BinaryOp::Add => {
                        let is_string = is_likely_string_expr(arena, *left)
                            || is_likely_string_expr(arena, *right);
                        self.buffer.push_str(if is_string { " || " } else { " + " });
                        self.emit_expression(arena, *right, true)?;
                    }
                    BinaryOp::RegexMatch => {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: "Regular expression match operator ('=~', regex) - SQL:2023 PGQ GRAPH_TABLE does not define a regex match operator"
                                .to_string(),
                        });
                    }
                    other => {
                        self.buffer.push(' ');
                        self.buffer.push_str(&other.to_string());
                        self.buffer.push(' ');
                        self.emit_expression(arena, *right, true)?;
                    }
                }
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
                if aggregate_func_from_function_name(name).is_some() {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: format!(
                            "Aggregate function '{name}(...)' nested inside another SQL/PGQ expression - an aggregate must be its own RETURN projection so it can be evaluated outside GRAPH_TABLE; write it as 'fn.{name}(field).alias(...)' or the equivalent method form 'field.sum()'"
                        ),
                    });
                }
                let lower = name.to_ascii_lowercase();
                match lower.as_str() {
                    "labels" | "type" | "keys" | "properties" | "elementid" | "element_id"
                    | "id" | "nodes" | "relationships" | "startnode" | "start_node"
                    | "endnode" | "end_node" => {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: format!(
                                "Graph introspection function '{name}(...)' - SQL:2023 PGQ GRAPH_TABLE operates on relational vertex and edge tables and does not expose Cypher node, relationship, or path metadata functions"
                            ),
                        });
                    }
                    "substring" => return self.emit_substring(arena, arguments),
                    "left" | "right" => {
                        return self.emit_left_right(arena, &lower, arguments);
                    }
                    "tostring" | "to_string" | "tointeger" | "to_integer" | "tofloat"
                    | "to_float" | "toboolean" | "to_boolean" => {
                        return self.emit_type_cast(arena, &lower, name, arguments);
                    }
                    "round" if arguments.is_empty() || arguments.len() > 2 => {
                        return Err(Error::EmissionError(format!(
                            "Function '{name}' expects 1 or 2 arguments, got {}",
                            arguments.len()
                        )));
                    }
                    "round" if !self.is_duckpgq() && arguments.len() == 1 => {
                        return self.emit_pg_round_single(arena, arguments);
                    }
                    "round" if arguments.len() == 2 => {
                        return self.emit_two_arg_round(arena, arguments);
                    }
                    "size" if arguments.len() == 1 => {
                        return self.emit_size(arena, arguments[0]);
                    }
                    _ => {}
                }
                let sql_func = match lower.as_str() {
                    "tolower" | "lower" => "LOWER",
                    "toupper" | "upper" => "UPPER",
                    "size" | "length" | "char_length" | "character_length" => "LENGTH",
                    "cardinality" => "CARDINALITY",
                    "distance" | "point.distance" | "point_distance" => "ST_Distance",
                    "coalesce" => "COALESCE",
                    "trim" => "TRIM",
                    "ltrim" => "LTRIM",
                    "rtrim" => "RTRIM",
                    "split" => {
                        if self.is_duckpgq() {
                            "STRING_SPLIT"
                        } else {
                            "STRING_TO_ARRAY"
                        }
                    }
                    "replace" => "REPLACE",
                    "reverse" => "REVERSE",
                    "left" => "LEFT",
                    "right" => "RIGHT",
                    "abs" => "ABS",
                    "sqrt" => "SQRT",
                    "ceil" => "CEIL",
                    "floor" => "FLOOR",
                    "round" => "ROUND",
                    "log" => "LN",
                    "log10" => "LOG10",
                    "exp" => "EXP",
                    "sin" => "SIN",
                    "cos" => "COS",
                    "tan" => "TAN",
                    "asin" => "ASIN",
                    "acos" => "ACOS",
                    "atan" => "ATAN",
                    _ => name.as_str(),
                };
                self.buffer.push_str(sql_func);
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
            AstNode::ExistsSubquery { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "EXISTS subquery expressions (exists) - SQL:2023 PGQ GRAPH_TABLE does not support Cypher existential subqueries"
                    .to_string(),
            }),
            AstNode::CountSubquery { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "COUNT subquery expressions (count) - SQL:2023 PGQ GRAPH_TABLE does not support Cypher count subqueries"
                    .to_string(),
            }),
            AstNode::CollectSubquery { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "COLLECT { ... } subquery expressions (collect_subquery) - SQL:2023 PGQ GRAPH_TABLE does not support Cypher COLLECT subqueries"
                    .to_string(),
            }),
            AstNode::CallSubquery { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "CALL { ... } subquery clauses (call_subquery) - a SQL/PGQ GRAPH_TABLE has no anonymous CALL subquery"
                    .to_string(),
            }),
            AstNode::ListComprehension { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "List comprehension expressions (list_comp) - SQL:2023 PGQ GRAPH_TABLE does not support Cypher list comprehensions"
                    .to_string(),
            }),
            AstNode::PatternComprehension { .. } => Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "Pattern comprehension expressions (pattern_comp) - SQL:2023 PGQ GRAPH_TABLE does not support Cypher pattern comprehensions"
                    .to_string(),
            }),
            AstNode::ListLiteral(items) => self.emit_list_literal(arena, items),
            AstNode::MapLiteral(entries) => self.emit_map_literal(arena, entries),
            AstNode::MapProjection { target, elements } => {
                self.emit_map_projection(arena, *target, elements)
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Unsupported expression node kind: {}",
                ast_node_kind(other)
            ))),
        }
    }

    /// Lowers a map literal to the dialect's JSON object constructor.
    fn emit_map_literal(
        &mut self,
        arena: &QueryAstArena,
        entries: &[(String, NodeHandle)],
    ) -> Result<()> {
        let function = match self.flavor {
            SqlPgqFlavor::Postgres => "jsonb_build_object",
            SqlPgqFlavor::DuckPgq => "json_object",
        };
        self.buffer.push_str(function);
        self.buffer.push('(');
        for (index, (key, value)) in entries.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            self.buffer.push('\'');
            self.buffer.push_str(&key.replace('\'', "''"));
            self.buffer.push_str("', ");
            self.emit_json_map_value(arena, *value)?;
        }
        self.buffer.push(')');
        Ok(())
    }

    /// Lowers a map projection to a JSON object constructor over the target's
    /// selected properties and computed entries.
    fn emit_map_projection(
        &mut self,
        arena: &QueryAstArena,
        target: NodeHandle,
        elements: &[MapProjectionElement],
    ) -> Result<()> {
        if elements
            .iter()
            .any(|element| matches!(element, MapProjectionElement::AllProperties))
        {
            return Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "Map projection `.*` selector - SQL:2023 PGQ GRAPH_TABLE requires an explicit list of scalar columns and cannot enumerate every property of a vertex or edge dynamically; list the properties with `.name` selectors instead".to_string(),
            });
        }
        let function = match self.flavor {
            SqlPgqFlavor::Postgres => "jsonb_build_object",
            SqlPgqFlavor::DuckPgq => "json_object",
        };
        self.buffer.push_str(function);
        self.buffer.push('(');
        for (index, element) in elements.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            match element {
                MapProjectionElement::Property(property) => {
                    self.buffer.push('\'');
                    self.buffer.push_str(&property.replace('\'', "''"));
                    self.buffer.push_str("', ");
                    self.emit_expression(arena, target, false)?;
                    self.buffer.push('.');
                    push_pgq_quoted_ident(&mut self.buffer, property);
                }
                MapProjectionElement::Entry { key, expression } => {
                    self.buffer.push('\'');
                    self.buffer.push_str(&key.replace('\'', "''"));
                    self.buffer.push_str("', ");
                    self.emit_json_map_value(arena, *expression)?;
                }
                MapProjectionElement::AllProperties => unreachable!(),
            }
        }
        self.buffer.push(')');
        Ok(())
    }

    /// Lowers a list literal to a standard SQL `ARRAY[...]` constructor.
    ///
    /// PostgreSQL rejects the bracket form `[a, b]` and cannot infer the type of
    /// an untyped `$n` placeholder inside `ARRAY[...]`, so scalar literal
    /// elements are wrapped in `CAST($__vN AS <type>)`. An empty list needs an
    /// explicit element type on PostgreSQL (`ARRAY[]::TEXT[]`); DuckPGQ accepts
    /// `[]`. PostgreSQL arrays are homogeneous, so a list whose literal elements
    /// mix type families (for example an integer and a string) is refused there.
    fn emit_list_literal(&mut self, arena: &QueryAstArena, items: &[NodeHandle]) -> Result<()> {
        if items.is_empty() {
            self.buffer.push_str(match self.flavor {
                SqlPgqFlavor::Postgres => "ARRAY[]::TEXT[]",
                SqlPgqFlavor::DuckPgq => "[]",
            });
            return Ok(());
        }
        if self.flavor == SqlPgqFlavor::Postgres {
            let mut family: Option<ListElementFamily> = None;
            for &item in items {
                let Some(item_family) = list_element_family(arena.get(item)?) else {
                    continue;
                };
                match family {
                    None => family = Some(item_family),
                    Some(existing) if existing != item_family => {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: "Heterogeneous list literal - PostgreSQL ARRAY[...] requires elements of a single compatible type".to_string(),
                        });
                    }
                    Some(_) => {}
                }
            }
        }
        self.buffer.push_str("ARRAY[");
        for (i, &item) in items.iter().enumerate() {
            if i > 0 {
                self.buffer.push_str(", ");
            }
            let cast = match arena.get(item)? {
                AstNode::Literal(LiteralValue::Int64(_)) => Some("BIGINT"),
                AstNode::Literal(LiteralValue::Float64(_)) => Some("DOUBLE PRECISION"),
                AstNode::Literal(LiteralValue::Bool(_)) => Some("BOOLEAN"),
                AstNode::Literal(LiteralValue::String(_)) => Some("TEXT"),
                AstNode::Literal(LiteralValue::Map(_)) => Some(match self.flavor {
                    SqlPgqFlavor::Postgres => "JSONB",
                    SqlPgqFlavor::DuckPgq => "JSON",
                }),
                _ => None,
            };
            if let Some(sql_type) = cast {
                self.buffer.push_str("CAST(");
                self.emit_expression(arena, item, false)?;
                self.buffer.push_str(" AS ");
                self.buffer.push_str(sql_type);
                self.buffer.push(')');
            } else {
                self.emit_expression(arena, item, false)?;
            }
        }
        self.buffer.push(']');
        Ok(())
    }

    fn emit_substring(&mut self, arena: &QueryAstArena, arguments: &[NodeHandle]) -> Result<()> {
        if arguments.len() != 2 && arguments.len() != 3 {
            return Err(Error::EmissionError(format!(
                "Function 'substring' expects 2 or 3 arguments, got {}",
                arguments.len()
            )));
        }
        // OGM substring uses 0-based start; SQL SUBSTRING is 1-based and
        // PostgreSQL requires INTEGER (int4) offsets rather than BIGINT/SMALLINT.
        self.buffer.push_str("SUBSTRING(");
        self.emit_expression(arena, arguments[0], false)?;
        self.buffer.push_str(", CAST((");
        self.emit_expression(arena, arguments[1], false)?;
        self.buffer.push_str(") + 1 AS INTEGER)");
        if let Some(&len_arg) = arguments.get(2) {
            self.buffer.push_str(", CAST(");
            self.emit_expression(arena, len_arg, false)?;
            self.buffer.push_str(" AS INTEGER)");
        }
        self.buffer.push(')');
        Ok(())
    }

    fn emit_left_right(
        &mut self,
        arena: &QueryAstArena,
        lower_name: &str,
        arguments: &[NodeHandle],
    ) -> Result<()> {
        let [value, length] = arguments else {
            return Err(Error::EmissionError(format!(
                "Function '{lower_name}' expects 2 arguments, got {}",
                arguments.len()
            )));
        };
        if let AstNode::Literal(lit) = arena.get(*length)? {
            let negative = match lit {
                LiteralValue::Int64(value) => *value < 0,
                LiteralValue::Float64(value) => *value < 0.0,
                _ => false,
            };
            if negative {
                return Err(Error::EmissionError(format!(
                    "Function '{lower_name}' length cannot be negative"
                )));
            }
        }
        let value_sql = self.render_expression_to_string(arena, *value)?;
        let length_sql = self.render_expression_to_string(arena, *length)?;
        let dynamic_guard = !matches!(
            arena.get(*length)?,
            AstNode::Literal(
                LiteralValue::Int64(_)
                    | LiteralValue::Float64(_)
                    | LiteralValue::Null
                    | LiteralValue::Bool(_)
            )
        );
        let function = if lower_name == "left" {
            "LEFT"
        } else {
            "RIGHT"
        };
        if self.is_duckpgq() {
            if dynamic_guard {
                self.buffer.push_str(&format!(
                    "CASE WHEN ({length_sql}) < 0 THEN error('negative length') ELSE {function}({value_sql}, {length_sql}) END"
                ));
            } else {
                self.buffer
                    .push_str(&format!("{function}({value_sql}, {length_sql})"));
            }
            return Ok(());
        }
        if dynamic_guard {
            self.buffer.push_str(&format!(
                "CASE WHEN CAST(({length_sql}) AS INTEGER) < 0 THEN CAST(CAST(({length_sql}) AS INTEGER) / 0 AS TEXT) ELSE {function}({value_sql}, CAST(({length_sql}) AS INTEGER)) END"
            ));
        } else {
            // PostgreSQL has only LEFT/RIGHT(text, integer); an integer literal
            // binds as BIGINT (int8) and resolves to no overload.
            self.buffer.push_str(&format!(
                "{function}({value_sql}, CAST({length_sql} AS INTEGER))"
            ));
        }
        Ok(())
    }

    fn emit_size(&mut self, arena: &QueryAstArena, operand: NodeHandle) -> Result<()> {
        let node = arena.get(operand)?;
        match node {
            AstNode::ListLiteral(items) => {
                if items.is_empty() {
                    self.buffer.push_str("CAST(0 AS BIGINT)");
                    return Ok(());
                }
                self.buffer.push_str("CARDINALITY(");
                self.emit_expression(arena, operand, false)?;
                self.buffer.push(')');
                return Ok(());
            }
            AstNode::Literal(LiteralValue::List(items)) => {
                self.buffer
                    .push_str(&format!("CAST({} AS BIGINT)", items.len()));
                return Ok(());
            }
            AstNode::Literal(LiteralValue::Null) => {
                self.buffer.push_str("CAST(NULL AS BIGINT)");
                return Ok(());
            }
            AstNode::Literal(LiteralValue::String(_)) => {
                self.buffer.push_str("LENGTH(CAST((");
                self.emit_expression(arena, operand, false)?;
                self.buffer.push_str(") AS TEXT))");
                return Ok(());
            }
            AstNode::Literal(
                LiteralValue::Map(_)
                | LiteralValue::Int64(_)
                | LiteralValue::Float64(_)
                | LiteralValue::Bool(_)
                | LiteralValue::ParameterRef(_)
                | LiteralValue::Date(_)
                | LiteralValue::DateTime(_)
                | LiteralValue::LocalDateTime(_)
                | LiteralValue::Time(_)
                | LiteralValue::LocalTime(_)
                | LiteralValue::Duration(_)
                | LiteralValue::Point2D { .. }
                | LiteralValue::Point3D { .. },
            ) => {
                return Err(Error::EmissionError(
                    "Function 'size' expects a list or string operand; map and other scalar literals are not supported on SQL/PGQ or DuckPGQ"
                        .to_string(),
                ));
            }
            AstNode::Parameter(name) => {
                let name = name.clone();
                if self.is_duckpgq() {
                    let expr = format!("${name}");
                    self.buffer.push_str(&self.duck_size_sql(&expr));
                } else {
                    self.buffer.push_str(&self.pg_parameter_size_sql(&name));
                }
                return Ok(());
            }
            _ => {}
        }
        let expression = self.render_expression_to_string(arena, operand)?;
        if self.is_duckpgq() {
            self.buffer.push_str(&self.duck_size_sql(&expression));
        } else {
            let safe_array = format!(
                "CASE WHEN jsonb_typeof(to_jsonb(({expression}))) = 'array' THEN to_jsonb(({expression})) ELSE CAST(NULL AS JSONB) END"
            );
            self.buffer.push_str(&format!(
                "CASE WHEN ({expression}) IS NULL THEN CAST(NULL AS BIGINT) \
                 WHEN jsonb_typeof(to_jsonb(({expression}))) = 'array' THEN CAST(jsonb_array_length({safe_array}) AS BIGINT) \
                 WHEN jsonb_typeof(to_jsonb(({expression}))) = 'string' THEN CAST(LENGTH(CAST(({expression}) AS TEXT)) AS BIGINT) \
                 ELSE CAST(NULL AS BIGINT) END"
            ));
        }
        Ok(())
    }

    fn duck_size_sql(&self, expression: &str) -> String {
        format!(
            "CASE WHEN ({expression}) IS NULL THEN CAST(NULL AS BIGINT) \
             WHEN json_type(to_json(({expression}))) = 'ARRAY' THEN CAST(json_array_length(to_json(({expression}))) AS BIGINT) \
             WHEN json_type(to_json(({expression}))) = 'VARCHAR' THEN CAST(LENGTH(CAST(({expression}) AS VARCHAR)) AS BIGINT) \
             ELSE CAST(NULL AS BIGINT) END"
        )
    }

    fn pg_parameter_size_sql(&self, name: &str) -> String {
        let element_text = format!("CAST((ARRAY[${name}])[1] AS TEXT)");
        let array_value = pg_safe_cast_sql(&element_text, "text[]", "text[]");
        let parsed_length = format!("array_length({array_value}, 1)");
        let nested_json = format!("CAST(translate({element_text}, '{{}}', '[]') AS jsonb)");
        let array_size = format!(
            "CASE WHEN left({element_text}, 1) = '{{' AND pg_input_is_valid({element_text}, 'text[]') \
             THEN CAST(CASE WHEN {parsed_length} IS NOT NULL THEN {parsed_length} \
                  WHEN {element_text} ~ '^[{{}},]+$' AND pg_input_is_valid(translate({element_text}, '{{}}', '[]'), 'jsonb') \
                  THEN jsonb_array_length({nested_json}) \
                  ELSE 0 END AS BIGINT) \
             ELSE CAST(LENGTH({element_text}) AS BIGINT) END"
        );
        format!(
            "CASE WHEN array_ndims(ARRAY[${name}]) > 1 THEN CAST(array_length(ARRAY[${name}], 2) AS BIGINT) \
             WHEN (ARRAY[${name}])[1] IS NULL THEN CAST(NULL AS BIGINT) \
             WHEN pg_typeof(ARRAY[${name}]) = 'text[]'::regtype THEN {array_size} \
             ELSE CAST(NULL AS BIGINT) END"
        )
    }

    fn emit_type_cast(
        &mut self,
        arena: &QueryAstArena,
        lower_name: &str,
        raw_name: &str,
        arguments: &[NodeHandle],
    ) -> Result<()> {
        let [arg] = arguments else {
            return Err(Error::EmissionError(format!(
                "Function '{raw_name}' expects 1 argument, got {}",
                arguments.len()
            )));
        };
        if matches!(
            lower_name,
            "tointeger" | "to_integer" | "tofloat" | "to_float"
        ) && let AstNode::Literal(literal) = arena.get(*arg)?
        {
            return self.emit_numeric_literal(literal, lower_name);
        }
        if !self.is_duckpgq()
            && matches!(
                lower_name,
                "tointeger" | "to_integer" | "tofloat" | "to_float"
            )
        {
            return self.emit_pg_numeric_conversion(arena, *arg, lower_name);
        }
        if self.is_duckpgq()
            && matches!(
                lower_name,
                "tointeger" | "to_integer" | "tofloat" | "to_float"
            )
        {
            return self.emit_duckpgq_numeric_conversion(arena, *arg, lower_name);
        }
        let target_type = match lower_name {
            "tostring" | "to_string" => "TEXT",
            "tointeger" | "to_integer" => "BIGINT",
            "tofloat" | "to_float" => "DOUBLE PRECISION",
            "toboolean" | "to_boolean" => "BOOLEAN",
            _ => unreachable!(),
        };
        self.buffer.push_str("CAST(");
        self.emit_expression(arena, *arg, false)?;
        self.buffer.push_str(" AS ");
        self.buffer.push_str(target_type);
        self.buffer.push(')');
        Ok(())
    }

    fn emit_numeric_literal(&mut self, literal: &LiteralValue, lower_name: &str) -> Result<()> {
        let float_type = if self.is_duckpgq() {
            "DOUBLE"
        } else {
            "DOUBLE PRECISION"
        };
        if matches!(lower_name, "tointeger" | "to_integer") {
            let sql = match literal {
                LiteralValue::Bool(value) => {
                    format!("CAST({} AS BIGINT)", if *value { 1 } else { 0 })
                }
                LiteralValue::Int64(value) => format!("CAST({value} AS BIGINT)"),
                LiteralValue::Float64(value) => {
                    format!("CAST({} AS BIGINT)", saturating_trunc_to_i64(*value))
                }
                LiteralValue::String(value) => match parse_cypher_integer_string(value) {
                    CypherIntegerString::Invalid => "CAST(NULL AS BIGINT)".to_string(),
                    CypherIntegerString::Value(parsed) => format!("CAST({parsed} AS BIGINT)"),
                    CypherIntegerString::OutOfRange if self.is_duckpgq() => {
                        "error('integer value out of range')".to_string()
                    }
                    CypherIntegerString::OutOfRange => {
                        format!("CAST({} AS BIGINT)", sql_string_literal(value))
                    }
                },
                _ => "CAST(NULL AS BIGINT)".to_string(),
            };
            self.buffer.push_str(&sql);
            return Ok(());
        }
        let sql = match literal {
            LiteralValue::Int64(value) => format!("CAST({value} AS {float_type})"),
            LiteralValue::Float64(value) => {
                if value.is_nan() {
                    format!("CAST('NaN' AS {float_type})")
                } else if value.is_infinite() {
                    let token = if value.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    };
                    format!("CAST('{token}' AS {float_type})")
                } else {
                    format!("CAST({value:?} AS {float_type})")
                }
            }
            LiteralValue::String(value) => match parse_cypher_float_string(value) {
                Some(parsed) if parsed.is_nan() => format!("CAST('NaN' AS {float_type})"),
                Some(parsed) if parsed.is_infinite() => {
                    let token = if parsed.is_sign_negative() {
                        "-Infinity"
                    } else {
                        "Infinity"
                    };
                    format!("CAST('{token}' AS {float_type})")
                }
                Some(parsed) => {
                    format!(
                        "CAST({} AS {float_type})",
                        sql_string_literal(&format!("{parsed:?}"))
                    )
                }
                None => format!("CAST(NULL AS {float_type})"),
            },
            _ => format!("CAST(NULL AS {float_type})"),
        };
        self.buffer.push_str(&sql);
        Ok(())
    }

    fn emit_pg_round_single(
        &mut self,
        arena: &QueryAstArena,
        arguments: &[NodeHandle],
    ) -> Result<()> {
        let [value] = arguments else {
            return Err(Error::EmissionError(format!(
                "Function 'round' expects 1 or 2 arguments, got {}",
                arguments.len()
            )));
        };
        // PostgreSQL's ROUND(double precision) uses banker's rounding; casting
        // to NUMERIC first rounds half away from zero like the Cypher engines.
        self.buffer.push_str("CAST(ROUND(CAST(");
        self.emit_expression(arena, *value, false)?;
        self.buffer.push_str(" AS NUMERIC)) AS DOUBLE PRECISION)");
        Ok(())
    }

    fn emit_pg_numeric_conversion(
        &mut self,
        arena: &QueryAstArena,
        arg: NodeHandle,
        lower_name: &str,
    ) -> Result<()> {
        let arg_node = arena.get(arg)?;
        if let AstNode::Parameter(name) = arg_node {
            let expression = format!("(ARRAY[${name}])[1]");
            let sql = self.pg_numeric_sql(&expression, lower_name);
            self.buffer.push_str(&sql);
            return Ok(());
        }
        let expression = self.render_expression_to_string(arena, arg)?;
        if matches!(lower_name, "tointeger" | "to_integer")
            && is_static_boolean_expression(arg_node)
        {
            self.buffer.push_str(&format!(
                "CASE WHEN ({expression}) IS NULL THEN CAST(NULL AS BIGINT) WHEN CAST(({expression}) AS TEXT) = 'true' THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END"
            ));
            return Ok(());
        }
        let sql = self.pg_numeric_sql(&expression, lower_name);
        self.buffer.push_str(&sql);
        Ok(())
    }

    fn pg_numeric_sql(&self, expression: &str, lower_name: &str) -> String {
        let integer_types = "'smallint'::regtype, 'integer'::regtype, 'bigint'::regtype";
        let float_types = "'real'::regtype, 'double precision'::regtype";
        let text_types = PG_TEXT_TYPES;
        let text = format!("CAST(({expression}) AS TEXT)");
        if matches!(lower_name, "tointeger" | "to_integer") {
            let integer = pg_safe_cast_sql(&text, "bigint", "BIGINT");
            let double = pg_double_to_int_sql(
                &pg_safe_cast_sql(&text, "double precision", "DOUBLE PRECISION"),
                &text,
            );
            let numeric = pg_numeric_to_int_sql(&pg_safe_cast_sql(&text, "numeric", "NUMERIC"));
            let text_conversion = pg_text_to_int_sql(expression);
            format!(
                "CASE WHEN ({expression}) IS NULL THEN CAST(NULL AS BIGINT) \
                 WHEN pg_typeof(({expression})) IN ({text_types}) THEN {text_conversion} \
                 WHEN pg_typeof(({expression})) = 'numeric'::regtype THEN {numeric} \
                 WHEN pg_typeof(({expression})) IN ({float_types}) THEN {double} \
                 WHEN pg_typeof(({expression})) IN ({integer_types}) THEN {integer} \
                 WHEN pg_typeof(({expression})) = 'boolean'::regtype THEN CASE WHEN CAST(({expression}) AS TEXT) = 'true' THEN CAST(1 AS BIGINT) ELSE CAST(0 AS BIGINT) END \
                 ELSE CAST(NULL AS BIGINT) END"
            )
        } else {
            let double = pg_safe_cast_sql(&text, "double precision", "DOUBLE PRECISION");
            let numeric =
                pg_numeric_to_float_sql(&pg_safe_cast_sql(&text, "numeric", "NUMERIC"), &text);
            let text_conversion = pg_text_to_float_sql(expression);
            format!(
                "CASE WHEN ({expression}) IS NULL THEN CAST(NULL AS DOUBLE PRECISION) \
                 WHEN pg_typeof(({expression})) IN ({text_types}) THEN {text_conversion} \
                 WHEN pg_typeof(({expression})) = 'numeric'::regtype THEN {numeric} \
                 WHEN pg_typeof(({expression})) IN ({integer_types}, {float_types}) THEN {double} \
                 WHEN pg_typeof(({expression})) = 'boolean'::regtype THEN CAST(NULL AS DOUBLE PRECISION) \
                 ELSE CAST(NULL AS DOUBLE PRECISION) END"
            )
        }
    }

    fn emit_duckpgq_numeric_conversion(
        &mut self,
        arena: &QueryAstArena,
        arg: NodeHandle,
        lower_name: &str,
    ) -> Result<()> {
        let expr = self.render_expression_to_string(arena, arg)?;
        let value = format!("({expr})");
        if matches!(lower_name, "tointeger" | "to_integer") {
            let clamped = duck_double_to_int_sql("dv");
            let text_conversion = duck_text_to_int_case_sql();
            self.buffer.push_str(&format!(
                "(SELECT CASE WHEN v IS NULL THEN NULL \
                 WHEN typeof(v) = 'VARCHAR' OR typeof(v) LIKE 'DECIMAL%' THEN {text_conversion} \
                 WHEN typeof(v) = 'BOOLEAN' OR typeof(v) LIKE '%INT%' THEN TRY_CAST(v AS BIGINT) \
                 WHEN typeof(v) IN ('FLOAT', 'DOUBLE') THEN {clamped} \
                 ELSE NULL END \
                 FROM (SELECT v, CAST(v AS VARCHAR) AS t, TRY_CAST(t AS DECIMAL(38,19)) AS d, TRY_CAST(v AS DOUBLE) AS dv, \
                              CASE WHEN typeof(v) LIKE 'DECIMAL%' THEN CASE WHEN left(t, 1) = '-' THEN CAST(-9223372036854775808 AS BIGINT) ELSE CAST(9223372036854775807 AS BIGINT) END ELSE NULL END AS sat \
                       FROM (SELECT {value} AS v) q1) q0)"
            ));
        } else {
            let text_conversion = duck_text_to_float_sql(&expr);
            self.buffer.push_str(&format!(
                "CASE WHEN {value} IS NULL THEN CAST(NULL AS DOUBLE) \
                 WHEN typeof({value}) = 'VARCHAR' THEN {text_conversion} \
                 WHEN typeof({value}) = 'BOOLEAN' THEN CAST(NULL AS DOUBLE) \
                 WHEN typeof({value}) LIKE '%INT%' OR typeof({value}) IN ('FLOAT', 'DOUBLE') OR typeof({value}) LIKE 'DECIMAL%' THEN TRY_CAST({value} AS DOUBLE) \
                 ELSE CAST(NULL AS DOUBLE) END"
            ));
        }
        Ok(())
    }

    fn emit_two_arg_round(
        &mut self,
        arena: &QueryAstArena,
        arguments: &[NodeHandle],
    ) -> Result<()> {
        let [value, precision] = arguments else {
            return Err(Error::EmissionError(format!(
                "Function 'round' expects 1 or 2 arguments, got {}",
                arguments.len()
            )));
        };
        if let AstNode::Literal(lit) = arena.get(*precision)? {
            let negative = match lit {
                LiteralValue::Int64(value) => *value < 0,
                LiteralValue::Float64(value) => *value < 0.0,
                _ => false,
            };
            if negative {
                return Err(Error::EmissionError(
                    "Function 'round' precision cannot be negative".to_string(),
                ));
            }
        }
        let dynamic_guard = !matches!(
            arena.get(*precision)?,
            AstNode::Literal(
                LiteralValue::Int64(_)
                    | LiteralValue::Float64(_)
                    | LiteralValue::Null
                    | LiteralValue::Bool(_)
            )
        );
        let value_sql = self.render_expression_to_string(arena, *value)?;
        let precision_sql = self.render_expression_to_string(arena, *precision)?;
        if self.is_duckpgq() {
            if dynamic_guard {
                self.buffer.push_str(&format!(
                    "CASE WHEN ({precision_sql}) < 0 THEN error('negative precision') ELSE ROUND({value_sql}, {precision_sql}) END"
                ));
            } else {
                self.buffer
                    .push_str(&format!("ROUND({value_sql}, {precision_sql})"));
            }
            return Ok(());
        }
        if dynamic_guard {
            self.buffer.push_str(&format!(
                "CASE WHEN CAST(({precision_sql}) AS INTEGER) < 0 THEN CAST(CAST(({precision_sql}) AS INTEGER) / 0 AS DOUBLE PRECISION) ELSE CAST(ROUND(CAST({value_sql} AS NUMERIC), CAST(({precision_sql}) AS INTEGER)) AS DOUBLE PRECISION) END"
            ));
        } else {
            self.buffer.push_str(&format!(
                "CAST(ROUND(CAST({value_sql} AS NUMERIC), CAST({precision_sql} AS INTEGER)) AS DOUBLE PRECISION)"
            ));
        }
        Ok(())
    }

    fn render_expression_to_string(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<String> {
        let saved_buffer = std::mem::take(&mut self.buffer);
        let res = self.emit_expression(arena, handle, false);
        let expr_str = std::mem::replace(&mut self.buffer, saved_buffer);
        res.map(|_| expr_str)
    }

    /// Emits one JSON object value. A null literal becomes SQL `NULL` rather
    /// than an untyped parameter, because PostgreSQL cannot infer the type of
    /// a bare `$n` passed to `jsonb_build_object`. A scalar literal is cast by
    /// its literal kind for the same reason: PG cannot infer an untyped
    /// placeholder inside a variadic `"any"` constructor.
    ///
    /// A literal collection is bound as its JSON text and cast to the JSON
    /// type, not bound as its own engine value. A list parameter is adapted to
    /// a PostgreSQL array by psycopg (which rejects a mixed list) and the SQL
    /// JSON type has no array-to-JSON cast, while an empty array renders as
    /// `{}` through that cast; the JSON text of `[]` is a JSON array and binds
    /// the same way in every driver. DuckPGQ uses the same text binding so its
    /// lowering does not depend on how DuckDB adapts a Python list.
    fn emit_json_map_value(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if matches!(node, AstNode::Literal(LiteralValue::Null)) {
            self.buffer.push_str("NULL");
            return Ok(());
        }
        if let AstNode::Literal(literal) = node
            && matches!(literal, LiteralValue::List(_) | LiteralValue::Map(_))
        {
            let json_text = literal_collection_json_text(literal)?;
            let param_name = crate::emitters::generated_param_name(self.param_counter);
            self.param_counter += 1;
            self.buffer.push_str("CAST($");
            self.buffer.push_str(&param_name);
            self.buffer.push_str(match self.flavor {
                SqlPgqFlavor::Postgres => " AS JSONB)",
                SqlPgqFlavor::DuckPgq => " AS JSON)",
            });
            self.parameters
                .insert(param_name, LiteralValue::String(json_text));
            return Ok(());
        }
        let sql_type = match node {
            AstNode::Literal(LiteralValue::String(_)) => Some("TEXT"),
            AstNode::Literal(LiteralValue::Int64(_)) => Some("BIGINT"),
            AstNode::Literal(LiteralValue::Float64(_)) => Some("DOUBLE PRECISION"),
            AstNode::Literal(LiteralValue::Bool(_)) => Some("BOOLEAN"),
            _ => None,
        };
        if let Some(sql_type) = sql_type {
            self.buffer.push_str("CAST(");
            self.emit_expression(arena, handle, false)?;
            self.buffer.push_str(" AS ");
            self.buffer.push_str(sql_type);
            self.buffer.push(')');
            Ok(())
        } else {
            self.emit_expression(arena, handle, false)
        }
    }

    fn render_json_map_value_to_string(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<String> {
        let saved_buffer = std::mem::take(&mut self.buffer);
        let res = self.emit_json_map_value(arena, handle);
        let expr_str = std::mem::replace(&mut self.buffer, saved_buffer);
        res.map(|_| expr_str)
    }

    /// Emits `IN` / `NOT IN` in the spellings PostgreSQL and DuckDB accept.
    ///
    /// A literal list becomes `x IN (a, b)` (and `x NOT IN (a, b)`); an empty
    /// literal list becomes `FALSE` (`TRUE` when negated), because `IN ()` is
    /// not valid SQL and Cypher's membership in an empty list is always false.
    /// Any other operand is a parameter or a list-valued expression, which is
    /// rendered as `x = ANY($p)` (`x <> ALL($p)` when negated).
    fn emit_membership(
        &mut self,
        arena: &QueryAstArena,
        left: NodeHandle,
        op: BinaryOp,
        right: NodeHandle,
        nested: bool,
    ) -> Result<()> {
        let negated = matches!(op, BinaryOp::NotIn);
        if let AstNode::ListLiteral(items) = arena.get(right)? {
            if items.is_empty() {
                self.buffer.push_str(if negated { "TRUE" } else { "FALSE" });
                return Ok(());
            }
            if nested {
                self.buffer.push('(');
            }
            self.emit_expression(arena, left, true)?;
            self.buffer
                .push_str(if negated { " NOT IN (" } else { " IN (" });
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, item, true)?;
            }
            self.buffer.push(')');
            if nested {
                self.buffer.push(')');
            }
            return Ok(());
        }
        // Model fields lower a Python list literal (including an empty one) as
        // LiteralValue::List rather than AstNode::ListLiteral. Treat it the
        // same way so `not_in([])` becomes TRUE and non-empty lists inline.
        if let AstNode::Literal(LiteralValue::List(items)) = arena.get(right)? {
            if items.is_empty() {
                self.buffer.push_str(if negated { "TRUE" } else { "FALSE" });
                return Ok(());
            }
            if nested {
                self.buffer.push('(');
            }
            self.emit_expression(arena, left, true)?;
            self.buffer
                .push_str(if negated { " NOT IN (" } else { " IN (" });
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_literal_value_operand(item)?;
            }
            self.buffer.push(')');
            if nested {
                self.buffer.push(')');
            }
            return Ok(());
        }
        if matches!(arena.get(right)?, AstNode::Literal(LiteralValue::Null)) {
            if nested {
                self.buffer.push('(');
            }
            self.buffer.push_str("NULL");
            if nested {
                self.buffer.push(')');
            }
            return Ok(());
        }

        if self.is_duckpgq() {
            // DuckDB evaluates `x <> ALL(NULL)` as TRUE and `x = ANY(NULL)`
            // as FALSE; guard a null RHS so membership against NULL yields
            // NULL like the Cypher engines and PostgreSQL.
            let left_sql = self.render_expression_to_string(arena, left)?;
            let right_sql = self.render_expression_to_string(arena, right)?;
            if nested {
                self.buffer.push('(');
            }
            self.buffer.push_str("CASE WHEN (");
            self.buffer.push_str(&right_sql);
            self.buffer.push_str(") IS NULL THEN NULL ELSE ");
            self.buffer.push_str(&left_sql);
            self.buffer
                .push_str(if negated { " <> ALL(" } else { " = ANY(" });
            self.buffer.push_str(&right_sql);
            self.buffer.push(')');
            self.buffer.push_str(" END");
            if nested {
                self.buffer.push(')');
            }
            return Ok(());
        }

        if nested {
            self.buffer.push('(');
        }
        self.emit_expression(arena, left, true)?;
        self.buffer
            .push_str(if negated { " <> ALL(" } else { " = ANY(" });
        self.emit_expression(arena, right, true)?;
        self.buffer.push(')');
        if nested {
            self.buffer.push(')');
        }
        Ok(())
    }

    /// Emits one `LiteralValue` list element as an operand (typed literals and
    /// non-finite floats inline, other values as generated parameters).
    fn emit_literal_value_operand(&mut self, lit: &LiteralValue) -> Result<()> {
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
            let sql_type = match self.flavor {
                SqlPgqFlavor::Postgres => "DOUBLE PRECISION",
                SqlPgqFlavor::DuckPgq => "DOUBLE",
            };
            self.buffer.push_str("CAST('");
            self.buffer.push_str(token);
            self.buffer.push_str("' AS ");
            self.buffer.push_str(sql_type);
            self.buffer.push(')');
            return Ok(());
        }
        let param_name = crate::emitters::generated_param_name(self.param_counter);
        self.param_counter += 1;
        self.buffer.push('$');
        self.buffer.push_str(&param_name);
        self.parameters.insert(param_name, lit.clone());
        Ok(())
    }

    /// Lowers `XOR` to SQL, which has no XOR operator.
    ///
    /// `(a OR b) AND NOT (a AND b)` has the same three-valued result as Cypher
    /// `XOR`, including when one or both operands are `NULL`. Each operand is
    /// rendered once, so a parameter used by the expansion keeps its name and
    /// the bridges bind it once (or once per occurrence, as they already do).
    fn emit_xor(
        &mut self,
        arena: &QueryAstArena,
        left: NodeHandle,
        right: NodeHandle,
        nested: bool,
    ) -> Result<()> {
        let left_sql = self.render_expression_to_string(arena, left)?;
        let right_sql = self.render_expression_to_string(arena, right)?;
        if nested {
            self.buffer.push('(');
        }
        self.buffer.push_str(&format!(
            "(({left_sql}) OR ({right_sql})) AND NOT (({left_sql}) AND ({right_sql}))"
        ));
        if nested {
            self.buffer.push(')');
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
                "Expected WhereClause, got {}",
                ast_node_kind(node)
            )))
        }
    }

    fn expressions_match(&self, arena: &QueryAstArena, a: NodeHandle, b: NodeHandle) -> bool {
        if a == b {
            return true;
        }
        match (arena.get(a), arena.get(b)) {
            (
                Ok(AstNode::PropertyAccess {
                    target: t1,
                    property: p1,
                }),
                Ok(AstNode::PropertyAccess {
                    target: t2,
                    property: p2,
                }),
            ) => p1 == p2 && self.expressions_match(arena, *t1, *t2),
            (Ok(AstNode::Identifier(id1)), Ok(AstNode::Identifier(id2))) => id1 == id2,
            (
                Ok(AstNode::NodePattern {
                    variable: Some(v1), ..
                }),
                Ok(AstNode::Identifier(id2)),
            ) => v1 == id2,
            (
                Ok(AstNode::Identifier(id1)),
                Ok(AstNode::NodePattern {
                    variable: Some(v2), ..
                }),
            ) => id1 == v2,
            (
                Ok(AstNode::NodePattern {
                    variable: Some(v1), ..
                }),
                Ok(AstNode::NodePattern {
                    variable: Some(v2), ..
                }),
            ) => v1 == v2,
            (
                Ok(AstNode::BinaryExpression {
                    left: l1,
                    op: op1,
                    right: r1,
                }),
                Ok(AstNode::BinaryExpression {
                    left: l2,
                    op: op2,
                    right: r2,
                }),
            ) => {
                op1 == op2
                    && self.expressions_match(arena, *l1, *l2)
                    && self.expressions_match(arena, *r1, *r2)
            }
            (
                Ok(AstNode::UnaryExpression {
                    op: op1,
                    operand: o1,
                }),
                Ok(AstNode::UnaryExpression {
                    op: op2,
                    operand: o2,
                }),
            ) => op1 == op2 && self.expressions_match(arena, *o1, *o2),
            (Ok(AstNode::Literal(lit1)), Ok(AstNode::Literal(lit2))) => lit1 == lit2,
            (Ok(AstNode::Parameter(p1)), Ok(AstNode::Parameter(p2))) => p1 == p2,
            _ => false,
        }
    }

    fn resolve_returned_column_name(
        &self,
        arena: &QueryAstArena,
        expr_handle: NodeHandle,
        projections: &[ProjectionItem],
        disambiguated: &[DisambiguatedColumn],
    ) -> Option<String> {
        for (idx, proj) in projections.iter().enumerate() {
            if self.expressions_match(arena, proj.expression, expr_handle) {
                return Some(disambiguated[idx].name.clone());
            }
        }
        for (idx, proj) in projections.iter().enumerate() {
            if let Some(func) = proj.aggregation
                && let Ok(AstNode::FunctionCall { name, arguments }) = arena.get(expr_handle)
            {
                let func_name_matches = match func {
                    AggregationFunc::Count => name.eq_ignore_ascii_case("count"),
                    AggregationFunc::CountDistinct => name.eq_ignore_ascii_case("count"),
                    AggregationFunc::Sum => name.eq_ignore_ascii_case("sum"),
                    AggregationFunc::Avg => name.eq_ignore_ascii_case("avg"),
                    AggregationFunc::Min => name.eq_ignore_ascii_case("min"),
                    AggregationFunc::Max => name.eq_ignore_ascii_case("max"),
                    AggregationFunc::Collect => name.eq_ignore_ascii_case("collect"),
                    AggregationFunc::CollectDistinct => false,
                };
                if arguments.len() == 1
                    && func_name_matches
                    && self.expressions_match(arena, proj.expression, arguments[0])
                {
                    return Some(disambiguated[idx].name.clone());
                }
            }
        }
        if let Ok(AstNode::Identifier(id)) = arena.get(expr_handle) {
            for (idx, proj) in projections.iter().enumerate() {
                if disambiguated[idx].name == *id {
                    return Some(disambiguated[idx].name.clone());
                }
                if let Some(alias) = &proj.alias {
                    if alias == id {
                        return Some(disambiguated[idx].name.clone());
                    }
                } else if let Ok(AstNode::PropertyAccess { property, .. }) =
                    arena.get(proj.expression)
                {
                    if property == id {
                        return Some(disambiguated[idx].name.clone());
                    }
                } else if let Ok(AstNode::Identifier(proj_id)) = arena.get(proj.expression)
                    && proj_id == id
                {
                    return Some(disambiguated[idx].name.clone());
                }
            }
        }
        if let Ok(AstNode::PropertyAccess { property, .. }) = arena.get(expr_handle) {
            for (idx, proj) in projections.iter().enumerate() {
                if let Some(alias) = &proj.alias
                    && alias == property
                {
                    return Some(disambiguated[idx].name.clone());
                }
            }
        }
        None
    }

    fn get_expr_leaf_name(&self, arena: &QueryAstArena, expr_handle: NodeHandle) -> String {
        match arena.get(expr_handle) {
            Ok(AstNode::PropertyAccess { property, .. }) => property.clone(),
            Ok(AstNode::Identifier(id)) => id.clone(),
            _ => String::new(),
        }
    }

    fn is_whole_entity_expression(
        &self,
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<Option<String>> {
        match arena.get(handle)? {
            AstNode::NodePattern { variable, .. } => {
                Ok(variable.clone().or_else(|| Some("entity".to_string())))
            }
            AstNode::EdgePattern { variable, .. } => {
                Ok(variable.clone().or_else(|| Some("entity".to_string())))
            }
            AstNode::PropertyAccess { target, property } => {
                if property.is_empty() {
                    match arena.get(*target)? {
                        AstNode::Identifier(id) => Ok(Some(id.clone())),
                        AstNode::NodePattern {
                            variable: Some(var),
                            ..
                        } => Ok(Some(var.clone())),
                        AstNode::EdgePattern {
                            variable: Some(var),
                            ..
                        } => Ok(Some(var.clone())),
                        _ => Ok(Some("entity".to_string())),
                    }
                } else {
                    Ok(None)
                }
            }
            AstNode::Identifier(id) => {
                if !id.contains('.') {
                    Ok(Some(id.clone()))
                } else {
                    Ok(None)
                }
            }
            _ => Ok(None),
        }
    }

    fn emit_matches_and_where(&mut self, arena: &QueryAstArena, root_node: &AstNode) -> Result<()> {
        // All path patterns come first, then a single WHERE: SQL/PGQ allows only
        // one graph pattern WHERE clause after the comma-separated path list, so
        // `MATCH (a) WHERE x, (b) WHERE y` is a syntax error. The predicates of
        // every MATCH clause are combined as `(x) AND (y)`.
        let mut where_clauses: Vec<NodeHandle> = Vec::new();
        let mut first_path = true;
        for match_handle in root_node.query_matches() {
            let match_node = arena.get(match_handle)?;
            if let AstNode::MatchClause {
                optional,
                paths,
                where_clause,
            } = match_node
            {
                if *optional {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: "OPTIONAL MATCH clauses (optional) - SQL:2023 PGQ GRAPH_TABLE has no direct outer-join form for Cypher OPTIONAL MATCH"
                            .to_string(),
                    });
                }
                for &path_handle in paths {
                    if !first_path {
                        self.buffer.push_str(", ");
                    }
                    first_path = false;
                    self.emit_path(arena, path_handle)?;
                }
                if let Some(wh) = where_clause {
                    where_clauses.push(*wh);
                }
            }
        }
        match where_clauses.as_slice() {
            [] => {}
            [single] => self.emit_where(arena, *single)?,
            many => {
                self.buffer.push_str(" WHERE ");
                for (i, &wh) in many.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(" AND ");
                    }
                    let AstNode::WhereClause { root_predicate } = arena.get(wh)? else {
                        return Err(Error::AstInvariantViolation(format!(
                            "Expected WhereClause, got {}",
                            ast_node_kind(arena.get(wh)?)
                        )));
                    };
                    self.buffer.push('(');
                    self.emit_expression(arena, *root_predicate, false)?;
                    self.buffer.push(')');
                }
            }
        }
        Ok(())
    }

    fn validate_node_label_expression(&self, expr: &LabelExpression) -> Result<()> {
        if self.is_duckpgq() {
            // DuckPGQ accepts a single label only; it rejects the SQL/PGQ
            // disjunction spelling that PostgreSQL accepts (live-verified).
            return match expr.to_conjunction_labels() {
                Some(labels) if labels.len() <= 1 => Ok(()),
                Some(_) => Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Node pattern with multiple labels - DuckPGQ does not support multiple labels per node pattern".to_string(),
                }),
                None => Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Label expression with disjunction ('|'), negation ('!'), conjunction ('&'), grouping, or wildcard ('%') - DuckPGQ only supports a single label per node pattern".to_string(),
                }),
            };
        }
        if expr.is_simple_disjunction() {
            // Single label or plain disjunction: (A) or (A | B | C)
            Ok(())
        } else if let Some(labels) = expr.to_conjunction_labels() {
            if labels.len() > 1 {
                Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Node pattern with multiple labels - SQL:2023 PGQ GRAPH_TABLE does not support multiple labels per node pattern".to_string(),
                })
            } else {
                Ok(())
            }
        } else {
            Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "Label expression with negation/conjunction/grouping or wildcard - SQL:2023 PGQ GRAPH_TABLE does not support label expressions using negation ('!'), conjunction ('&'), grouping, or wildcard ('%')".to_string(),
            })
        }
    }

    fn validate_edge_label_expression(&self, expr: &LabelExpression) -> Result<()> {
        if self.is_duckpgq() {
            // DuckPGQ accepts a single relationship type only; it rejects the
            // SQL/PGQ alternation spelling that PostgreSQL accepts (live-verified).
            return if matches!(expr, LabelExpression::Label(_)) {
                Ok(())
            } else {
                Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Relationship type expression with alternation ('|'), conjunction ('&'), negation ('!'), grouping, or wildcard ('%') - DuckPGQ only supports a single relationship type".to_string(),
                })
            };
        }
        if expr.is_simple_disjunction() {
            // Single type or plain disjunction: -[r IS "KNOWS"]-> or -[r IS "KNOWS" | "HATES"]->
            Ok(())
        } else {
            Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "Relationship type expression with negation/conjunction/grouping or wildcard - SQL:2023 PGQ GRAPH_TABLE does not support relationship type expressions using negation ('!'), conjunction ('&'), grouping, or wildcard ('%')".to_string(),
            })
        }
    }

    fn validate_node_pattern(&self, arena: &QueryAstArena, node_handle: NodeHandle) -> Result<()> {
        if let AstNode::NodePattern {
            label_expression: Some(expr),
            ..
        } = arena.get(node_handle)?
        {
            self.validate_node_label_expression(expr)?;
        }
        Ok(())
    }

    fn validate_edge_quantifier(&self, min_hops: Option<u32>, max_hops: Option<u32>) -> Result<()> {
        if self.flavor == SqlPgqFlavor::Postgres && (min_hops.is_some() || max_hops.is_some()) {
            let quantifier = format!(
                "{{{},{}}}",
                min_hops
                    .map(|min| min.to_string())
                    .unwrap_or_else(|| "1".to_string()),
                max_hops.map(|max| max.to_string()).unwrap_or_default()
            );
            return Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: format!(
                    "Variable-length path quantifier ('{quantifier}') - PostgreSQL 19 SQL/PGQ rejects element pattern quantifiers, including bounded paths such as hops(1, 2)"
                ),
            });
        }
        if min_hops.is_some() && max_hops.is_none() {
            let min = min_hops.unwrap_or(1);
            return Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: format!(
                    "Unbounded variable-length path quantifier ('{{{min},}}') - SQL/PGQ and DuckPGQ require an explicit upper bound on variable-length paths; give an upper bound such as hops({min}, max_hops)"
                ),
            });
        }
        if self.is_duckpgq() && (min_hops.is_some() || max_hops.is_some()) {
            let effective_min = min_hops.unwrap_or(1);
            let quantifier = format!(
                "{{{},{}}}",
                min_hops
                    .map(|min| min.to_string())
                    .unwrap_or_else(|| "1".to_string()),
                max_hops.map(|max| max.to_string()).unwrap_or_default()
            );
            if effective_min == 0 || max_hops == Some(0) {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: format!(
                        "Zero-hop variable-length path quantifier ('{quantifier}') - DuckPGQ element pattern quantifiers omit the 0-hop self match instead of returning it; match the zero-hop node separately or use hops(1, 1)"
                    ),
                });
            }
            let allows_multiple_hops = match max_hops {
                Some(max) => max > 1 || effective_min > 1,
                None => effective_min > 1,
            };
            if allows_multiple_hops {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: format!(
                        "Multi-hop variable-length path quantifier ('{quantifier}') - DuckPGQ element pattern quantifiers return deduplicated reachable endpoints instead of one row per path, which differs from Cypher trail semantics; write the hops explicitly as single-hop relationships or use hops(1, 1)"
                    ),
                });
            }
        }
        Ok(())
    }

    fn validate_edge_pattern(&self, arena: &QueryAstArena, edge_handle: NodeHandle) -> Result<()> {
        if let AstNode::EdgePattern {
            label_expression,
            min_hops,
            max_hops,
            ..
        } = arena.get(edge_handle)?
        {
            if let Some(expr) = label_expression {
                self.validate_edge_label_expression(expr)?;
            }
            self.validate_edge_quantifier(*min_hops, *max_hops)?;
        }
        Ok(())
    }

    fn validate_matches(&self, arena: &QueryAstArena, root_node: &AstNode) -> Result<()> {
        for match_handle in root_node.query_matches() {
            let match_node = arena.get(match_handle)?;
            if let AstNode::MatchClause {
                optional, paths, ..
            } = match_node
            {
                if *optional {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: "OPTIONAL MATCH clauses (optional) - SQL:2023 PGQ GRAPH_TABLE has no direct outer-join form for Cypher OPTIONAL MATCH"
                            .to_string(),
                    });
                }
                for &path_handle in paths {
                    let path_node = arena.get(path_handle)?;
                    match path_node {
                        AstNode::NodePattern { .. } => {
                            self.validate_node_pattern(arena, path_handle)?;
                        }
                        AstNode::PathChain {
                            path_variable,
                            path_mode,
                            start_node,
                            edges,
                        } => {
                            if let Some(var) = path_variable {
                                return Err(Error::UnsupportedFeature {
                                    dialect: self.dialect_name.clone(),
                                    feature: format!(
                                        "Path variable assignment ('{var} = ...') - SQL:2023 PGQ GRAPH_TABLE does not support path variables"
                                    ),
                                });
                            }
                            if *path_mode != crate::ast::PathMode::None {
                                return Err(Error::UnsupportedFeature {
                                    dialect: self.dialect_name.clone(),
                                    feature: format!(
                                        "Path search mode '{}' - SQL:2023 PGQ GRAPH_TABLE does not support traversal search modes",
                                        path_mode.as_str()
                                    ),
                                });
                            }
                            self.validate_node_pattern(arena, *start_node)?;
                            for &edge_handle in edges {
                                self.validate_edge_pattern(arena, edge_handle)?;
                                if let AstNode::EdgePattern { target_node, .. } =
                                    arena.get(edge_handle)?
                                {
                                    self.validate_node_pattern(arena, *target_node)?;
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        if self.flavor == SqlPgqFlavor::Postgres {
            let mut total_paths = 0usize;
            for match_handle in root_node.query_matches() {
                if let AstNode::MatchClause { paths, .. } = arena.get(match_handle)? {
                    total_paths += paths.len();
                }
            }
            if total_paths > 1 {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Multiple path patterns in one MATCH / GRAPH_TABLE clause - PostgreSQL 19 SQL/PGQ only supports a single path pattern per GRAPH_TABLE".to_string(),
                });
            }
        }
        Ok(())
    }

    /// Opens the row source of an outer `SELECT`: `GRAPH_TABLE (g MATCH ... COLUMNS (`
    /// for a graph pattern, or a derived table `(SELECT ` for a projection-only query.
    fn open_row_source(&mut self, arena: &QueryAstArena, root_node: &AstNode) -> Result<()> {
        if root_node.query_matches().next().is_none() {
            self.buffer.push_str(" FROM (SELECT ");
            return Ok(());
        }
        self.buffer.push_str(" FROM GRAPH_TABLE (");
        self.buffer.push_str(&self.graph_name);
        self.buffer.push_str(" MATCH ");
        self.emit_matches_and_where(arena, root_node)?;
        self.buffer.push_str(" COLUMNS (");
        Ok(())
    }

    /// Closes the row source opened by [`Self::open_row_source`].
    fn close_row_source(&mut self, root_node: &AstNode) {
        if root_node.query_matches().next().is_none() {
            self.buffer.push_str(") AS \"_q\"");
        } else {
            self.buffer.push_str("))");
        }
    }

    fn emit_columns(
        &mut self,
        arena: &QueryAstArena,
        projections: &[ProjectionItem],
        disambiguated: &[DisambiguatedColumn],
    ) -> Result<()> {
        self.buffer.push_str(" COLUMNS (");
        for (i, proj) in projections.iter().enumerate() {
            if i > 0 {
                self.buffer.push_str(", ");
            }
            if let Some(func) = proj.aggregation {
                match func {
                    AggregationFunc::Count => {
                        self.buffer.push_str("COUNT(");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push(')');
                    }
                    AggregationFunc::CountDistinct => {
                        self.buffer.push_str("COUNT(DISTINCT ");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push(')');
                    }
                    AggregationFunc::Sum => {
                        self.buffer.push_str("COALESCE(SUM(");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push_str("), 0)");
                    }
                    AggregationFunc::Avg => {
                        self.buffer.push_str("CAST(AVG(");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push_str(") AS DOUBLE PRECISION)");
                    }
                    AggregationFunc::Min => {
                        self.buffer.push_str("MIN(");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push(')');
                    }
                    AggregationFunc::Max => {
                        self.buffer.push_str("MAX(");
                        self.emit_expression(arena, proj.expression, false)?;
                        self.buffer.push(')');
                    }
                    AggregationFunc::Collect => {
                        let expr = self.render_expression_to_string(arena, proj.expression)?;
                        let empty_arr = self.empty_array_literal();
                        self.buffer.push_str(&format!(
                            "COALESCE(ARRAY_AGG({expr}) FILTER (WHERE {expr} IS NOT NULL), {empty_arr})"
                        ));
                    }
                    AggregationFunc::CollectDistinct => {
                        let expr = self.render_expression_to_string(arena, proj.expression)?;
                        let empty_arr = self.empty_array_literal();
                        self.buffer.push_str(&format!(
                            "COALESCE(ARRAY_AGG(DISTINCT {expr}) FILTER (WHERE {expr} IS NOT NULL), {empty_arr})"
                        ));
                    }
                }
            } else {
                self.emit_expression(arena, proj.expression, false)?;
            }

            if let Some(alias) = &disambiguated[i].emitted_alias {
                self.buffer.push_str(" AS ");
                self.buffer.push_str(&quote_sql_ident(alias));
            }
        }
        self.buffer.push(')');
        Ok(())
    }
}

impl AstVisitor for SqlPgqEmitter {
    fn visit_query(&mut self, arena: &QueryAstArena, root: NodeHandle) -> Result<CompiledQuery> {
        if crate::ident::sql_pgq::validate_graph_name(&self.graph_name).is_err() {
            return Err(Error::EmissionError(format!(
                "Invalid graph name '{}' for SQL:PGQ queries. Graph names must be valid identifiers (ASCII letters, digits, and underscores, starting with a letter or underscore, 1 to 63 characters).",
                self.graph_name
            )));
        }

        crate::emitters::validate_query_identifiers(arena, root)?;

        if !self.preserve_state {
            self.buffer.clear();
            self.parameters.clear();
            self.param_counter = 0;
            self.pgq_pattern_variable_counter = 0;
        }

        let root_node = arena.get(root)?;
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
            let final_mode = if self.ignore_execution_mode {
                ExecutionMode::Normal
            } else {
                *execution_mode
            };
            let prefix = if self.ignore_execution_mode {
                ""
            } else {
                match execution_mode {
                    ExecutionMode::Normal => "",
                    ExecutionMode::Explain => "EXPLAIN ",
                    ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => "EXPLAIN ANALYZE ",
                }
            };

            let mut statements = Vec::with_capacity(queries.len());
            let mut columns = Vec::new();
            let saved_preserve_state = self.preserve_state;
            let saved_ignore_execution_mode = self.ignore_execution_mode;
            self.preserve_state = true;
            self.ignore_execution_mode = true;
            let mut emitted = Ok(());
            for (index, &branch) in queries.iter().enumerate() {
                let branch_node = arena.get(branch)?;
                if let AstNode::UnionStatement {
                    all: nested_all,
                    order_by: nested_order_by,
                    skip: nested_skip,
                    limit: nested_limit,
                    ..
                } = branch_node
                {
                    if nested_all != all {
                        emitted = Err(Error::InvalidClause(
                            "UNION and UNION ALL cannot be mixed in one UNION chain; use the same operator for every branch".to_string(),
                        ));
                        break;
                    }
                    if !nested_order_by.is_empty()
                        || nested_skip.is_some()
                        || nested_limit.is_some()
                    {
                        emitted = Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: "a nested UNION with its own ORDER BY/SKIP/LIMIT; apply the ordering and pagination to the outer UNION instead".to_string(),
                        });
                        break;
                    }
                }
                match self.visit_query(arena, branch) {
                    Ok(compiled) => {
                        let mut statement = compiled.statement;
                        if sql_pgq_statement_has_pagination(arena, branch)? {
                            statement = format!("({statement})");
                        }
                        statements.push(statement);
                        self.parameters.extend(compiled.parameters);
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
                                "UNION branch {} returns {} column(s), expected {} to match branch 1 on {}",
                                index + 1,
                                compiled.columns.len(),
                                columns.len(),
                                self.dialect_name,
                            )));
                            break;
                        }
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
            if !self.preserve_state && arena.has_selectin_metadata() {
                crate::scope::validate_selectin_dialect_scope(arena, root)?;
            }

            self.buffer.push_str(prefix);
            self.buffer
                .push_str(&statements.join(if *all { " UNION ALL " } else { " UNION " }));

            if !order_by.is_empty() {
                let output_columns = sql_pgq_union_output_column_names(arena, root)?;
                let dropped_aliases =
                    crate::emitters::collect_union_dropped_selectin_aliases(arena, queries)?;
                let output_names: std::collections::HashSet<String> =
                    output_columns.iter().cloned().collect();
                let empty_vars = std::collections::HashSet::new();
                self.buffer.push_str(" ORDER BY ");
                for (index, &(expression, ascending)) in order_by.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    if let Some(alias) = crate::emitters::find_dropped_selectin_alias_in_expr(
                        arena,
                        expression,
                        &dropped_aliases,
                        &empty_vars,
                        &output_names,
                    )? {
                        return Err(Error::InvalidClause(format!(
                            "UNION ORDER BY cannot read '{alias}': it is omitted on {} because {} omits element metadata columns",
                            self.dialect_name, self.dialect_name
                        )));
                    }
                    match arena.get(expression)? {
                        AstNode::Identifier(name) => {
                            if !output_columns.iter().any(|column| column == name) {
                                return Err(Error::InvalidClause(format!(
                                    "UNION ORDER BY cannot read '{name}': it is not one of the {} union output columns ({}); order by an output column name",
                                    self.dialect_name,
                                    output_columns.join(", ")
                                )));
                            }
                            self.buffer.push_str(&quote_sql_ident(name));
                        }
                        _ => self.emit_expression(arena, expression, false)?,
                    }
                    self.buffer.push_str(if ascending {
                        " ASC NULLS LAST"
                    } else {
                        " DESC NULLS FIRST"
                    });
                }
            }
            if let Some(limit) = limit {
                self.buffer.push_str(&format!(" LIMIT {limit}"));
            }
            if let Some(skip) = skip {
                self.buffer.push_str(&format!(" OFFSET {skip}"));
            }

            return Ok(CompiledQuery::with_columns(
                std::mem::take(&mut self.buffer),
                std::mem::take(&mut self.parameters),
                final_mode,
                columns,
            ));
        }
        if let AstNode::QueryStatement { execution_mode, .. } = root_node {
            if root_node.query_call_subqueries().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "CALL { ... } subquery clauses (call_subquery) - a SQL/PGQ GRAPH_TABLE has no anonymous CALL subquery; run it on Neo4j, Memgraph or FalkorDB"
                        .to_string(),
                });
            }
            if root_node.query_procedure_calls().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "procedure calls (CALL ... YIELD ...) - a SQL/PGQ GRAPH_TABLE has no procedure call; run the procedure on Neo4j, Memgraph or FalkorDB, or join against a table that holds its output"
                        .to_string(),
                });
            }
            if root_node.query_mutations().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "DML mutations (CREATE, MERGE, SET, DELETE) - GRAPH_TABLE is a read-only query operator".to_string(),
                });
            }
            if root_node.query_load_csv().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "LOAD CSV clauses (load_csv) - GRAPH_TABLE is a read-only query operator over a registered property graph"
                        .to_string(),
                });
            }
            if root_node.query_unwinds().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "UNWIND clauses - GRAPH_TABLE is a read-only query operator"
                        .to_string(),
                });
            }
            if root_node.query_linear_clauses().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "Linear statements (LET, FILTER) - SQL:2023 PGQ GRAPH_TABLE does not support linear statements"
                        .to_string(),
                });
            }
            if root_node.query_with_clauses().next().is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.clone(),
                    feature: "WITH clauses - SQL:PGQ GRAPH_TABLE operator does not support Cypher-style intermediate WITH projection pipelines"
                        .to_string(),
                });
            }
            if !self.preserve_state && arena.has_selectin_metadata() {
                crate::scope::validate_selectin_dialect_scope(arena, root)?;
            }

            let mut order_by_clause = None;
            let mut limit_clause = None;
            let mut skip_clause = None;
            let mut distinct = false;
            let mut projections_list: Vec<ProjectionItem> = Vec::new();

            let mut dropped_selectin_aliases = std::collections::HashSet::new();
            if let Some(ret_handle) = root_node.query_return_clause() {
                let ret_node = arena.get(ret_handle)?;
                if let AstNode::ReturnClause {
                    distinct: return_distinct,
                    projections,
                    order_by,
                    skip,
                    limit,
                } = ret_node
                {
                    distinct = *return_distinct;
                    if projections.iter().any(|proj| proj.is_wildcard) {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: "Wildcard projections (RETURN *) - SQL:2023 PGQ GRAPH_TABLE COLUMNS requires an explicit list of scalar columns, so every returned variable or property must be projected by name".to_string(),
                        });
                    }
                    dropped_selectin_aliases =
                        crate::emitters::collect_dropped_selectin_aliases(arena, projections);
                    projections_list = projections
                        .iter()
                        .filter(|proj| {
                            !crate::emitters::is_selectin_metadata_projection(arena, proj)
                        })
                        .cloned()
                        .collect();
                    order_by_clause = Some(order_by);
                    limit_clause = limit.clone();
                    skip_clause = skip.clone();
                }
            }

            let prefix = if self.ignore_execution_mode {
                ""
            } else {
                match execution_mode {
                    ExecutionMode::Normal => "",
                    ExecutionMode::Explain => "EXPLAIN ",
                    ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => "EXPLAIN ANALYZE ",
                }
            };

            self.validate_matches(arena, root_node)?;

            if projections_list.is_empty() {
                return Err(Error::EmissionError(
                    "SQL:PGQ GRAPH_TABLE queries require at least one projection; add a RETURN clause with at least one field or expression."
                        .to_string(),
                ));
            }

            // Treat `fn.sum(x)` / `fn.count(x)` / ... exactly like `x.sum()`:
            // SQL/PGQ cannot put aggregates inside the `COLUMNS` clause, so the
            // aggregate has to become an outer SELECT over a projected value.
            projections_list = projections_list
                .iter()
                .map(|proj| normalize_function_form_aggregate(arena, proj))
                .collect::<Result<Vec<_>>>()?;

            for proj in &projections_list {
                if let Some(func) = proj.aggregation {
                    // An aggregate over a whole element cannot be expressed in
                    // `COLUMNS (...)`, which projects scalar value expressions only.
                    // COUNT is the exception: a variable bound by a non-optional
                    // pattern is never NULL, so COUNT(element) counts matched rows
                    // and compiles to COUNT(*). Every other aggregate over an
                    // element (COUNT(DISTINCT ...), SUM, AVG, MIN, MAX, COLLECT)
                    // has no SQL/PGQ equivalent and is rejected at compile time.
                    if func != AggregationFunc::Count
                        && let Some(var) =
                            self.is_whole_entity_expression(arena, proj.expression)?
                    {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.clone(),
                            feature: whole_entity_aggregate_feature(func, &var),
                        });
                    }
                } else if let Some(var) = self.is_whole_entity_expression(arena, proj.expression)? {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: format!(
                            "Whole entity column projection ('{var}') - SQL:2023 PGQ GRAPH_TABLE COLUMNS clause only supports scalar expressions and properties, not whole node or relationship variables"
                        ),
                    });
                }
            }

            let disambiguated =
                crate::emitters::disambiguate_projections(arena, &projections_list)?;
            // Aggregate expressions have no SQL-derived column name that matches
            // the advertised Cypher column (`COUNT(...)` is named `count`), so
            // every unaliased aggregate gets an explicit deterministic alias
            // built from its Cypher column name.
            let projection_columns = ColumnMeta::from_projections(arena, &projections_list);
            let mut disambiguated = disambiguated;
            let mut used_names: std::collections::HashSet<String> = disambiguated
                .iter()
                .enumerate()
                .filter(|(idx, _)| projections_list[*idx].aggregation.is_none())
                .map(|(_, column)| column.name.clone())
                .collect();
            for (idx, proj) in projections_list.iter().enumerate() {
                if proj.aggregation.is_some() && proj.alias.is_none() {
                    let base = projection_columns[idx].name.clone();
                    let mut name = base.clone();
                    let mut counter = 1usize;
                    while !used_names.insert(name.clone()) {
                        name = format!("{base}_{counter}");
                        counter += 1;
                    }
                    disambiguated[idx] = DisambiguatedColumn {
                        name: name.clone(),
                        emitted_alias: Some(name),
                    };
                }
            }

            let map_plans = projections_list
                .iter()
                .map(|proj| map_aggregate_plan(arena, proj.expression))
                .collect::<Result<Vec<_>>>()?;
            let has_aggregates = projections_list.iter().any(|p| p.aggregation.is_some())
                || map_plans.iter().any(Option::is_some);

            let mut hidden_columns: Vec<(NodeHandle, String)> = Vec::new();
            let mut order_by_compiled: Vec<(String, bool)> = Vec::new();

            if let Some(order_by) = order_by_clause
                && !order_by.is_empty()
            {
                let returned_names: std::collections::HashSet<String> =
                    disambiguated.iter().map(|d| d.name.clone()).collect();
                if !dropped_selectin_aliases.is_empty() {
                    let pattern_vars =
                        crate::emitters::collect_match_pattern_variables(arena, root_node)?;
                    for &(order_expr, _) in order_by {
                        if let Some(alias) = crate::emitters::find_dropped_selectin_alias_in_expr(
                            arena,
                            order_expr,
                            &dropped_selectin_aliases,
                            &pattern_vars,
                            &returned_names,
                        )? {
                            return Err(Error::InvalidClause(format!(
                                "ORDER BY cannot reference selectin metadata alias '{alias}' on {}: {} omits element metadata columns",
                                self.dialect_name, self.dialect_name
                            )));
                        }
                    }
                }

                let mut alias_counter = 0;
                for (order_expr, is_asc) in order_by {
                    if let Some(col_name) = self.resolve_returned_column_name(
                        arena,
                        *order_expr,
                        &projections_list,
                        &disambiguated,
                    ) {
                        order_by_compiled.push((col_name, *is_asc));
                    } else {
                        if let Some(var) = self.is_whole_entity_expression(arena, *order_expr)? {
                            return Err(Error::UnsupportedFeature {
                                dialect: self.dialect_name.clone(),
                                feature: format!(
                                    "Whole entity column projection ('{var}') - SQL:2023 PGQ GRAPH_TABLE COLUMNS clause only supports scalar expressions and properties, not whole node or relationship variables"
                                ),
                            });
                        }
                        let existing = hidden_columns
                            .iter()
                            .find(|(expr, _)| self.expressions_match(arena, *expr, *order_expr));
                        let alias = if let Some((_, alias)) = existing {
                            alias.clone()
                        } else {
                            loop {
                                let candidate = format!("_ord_{alias_counter}");
                                alias_counter += 1;
                                if !returned_names.contains(&candidate) {
                                    hidden_columns.push((*order_expr, candidate.clone()));
                                    break candidate;
                                }
                            }
                        };
                        order_by_compiled.push((alias, *is_asc));
                    }
                }
            }

            if !hidden_columns.is_empty() {
                if distinct {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: "ORDER BY on non-projected expressions with DISTINCT - SQL/PGQ requires ordering expressions under DISTINCT to be projected columns to preserve DISTINCT semantics".to_string(),
                    });
                }
                if has_aggregates {
                    return Err(Error::UnsupportedFeature {
                        dialect: self.dialect_name.clone(),
                        feature: "ORDER BY on unprojected expressions with aggregation - SQL/PGQ requires ordering expressions in aggregating queries to appear in the projection or GROUP BY".to_string(),
                    });
                }
            }

            if has_aggregates {
                let mut inner_columns: Vec<(String, String)> = Vec::new();
                let mut outer_select_items: Vec<String> = Vec::new();
                let mut group_by_keys: Vec<String> = Vec::new();

                for (idx, proj) in projections_list.iter().enumerate() {
                    if let Some(plan) = &map_plans[idx] {
                        let mut json_parts: Vec<String> = Vec::new();
                        for (key, value) in &plan.entries {
                            let key_sql = sql_string_literal(key);
                            match value {
                                MapPlanValue::Property(property) => {
                                    let Some(target) = plan.target else {
                                        return Err(Error::AstInvariantViolation(
                                            "map projection aggregate plan is missing its target"
                                                .to_string(),
                                        ));
                                    };
                                    let target_sql =
                                        self.render_expression_to_string(arena, target)?;
                                    let expr_sql =
                                        format!("{target_sql}.{}", quote_sql_ident(property));
                                    let inner =
                                        ensure_inner_column(&mut inner_columns, expr_sql, key);
                                    let quoted_inner = quote_sql_ident(&inner);
                                    if !group_by_keys.contains(&inner) {
                                        group_by_keys.push(inner);
                                    }
                                    json_parts.push(format!("{key_sql}, {quoted_inner}"));
                                }
                                MapPlanValue::Expression(expression) => {
                                    let expr_sql =
                                        self.render_json_map_value_to_string(arena, *expression)?;
                                    let inner =
                                        ensure_inner_column(&mut inner_columns, expr_sql, key);
                                    let quoted_inner = quote_sql_ident(&inner);
                                    if !group_by_keys.contains(&inner) {
                                        group_by_keys.push(inner);
                                    }
                                    json_parts.push(format!("{key_sql}, {quoted_inner}"));
                                }
                                MapPlanValue::Aggregate(func, argument) => {
                                    if let Some(var) =
                                        self.is_whole_entity_expression(arena, *argument)?
                                    {
                                        if *func == AggregationFunc::Count {
                                            json_parts.push(format!("{key_sql}, COUNT(*)"));
                                            continue;
                                        }
                                        return Err(Error::UnsupportedFeature {
                                            dialect: self.dialect_name.clone(),
                                            feature: whole_entity_aggregate_feature(*func, &var),
                                        });
                                    }
                                    let expr_sql =
                                        self.render_expression_to_string(arena, *argument)?;
                                    let inner =
                                        ensure_inner_column(&mut inner_columns, expr_sql, key);
                                    let quoted_inner = quote_sql_ident(&inner);
                                    let func_call = aggregate_call_sql(
                                        *func,
                                        &quoted_inner,
                                        self.empty_array_literal(),
                                    );
                                    json_parts.push(format!("{key_sql}, {func_call}"));
                                }
                            }
                        }
                        let json_fn = match self.flavor {
                            SqlPgqFlavor::Postgres => "jsonb_build_object",
                            SqlPgqFlavor::DuckPgq => "json_object",
                        };
                        outer_select_items.push(format!(
                            "{json_fn}({}) AS {}",
                            json_parts.join(", "),
                            quote_sql_ident(&disambiguated[idx].name)
                        ));
                        continue;
                    }
                    if let Some(func) = proj.aggregation {
                        if func == AggregationFunc::Count
                            && self
                                .is_whole_entity_expression(arena, proj.expression)?
                                .is_some()
                        {
                            // COUNT(element) counts matched rows: the element binding
                            // from a non-optional pattern is never NULL, so COUNT(*)
                            // is equivalent. No COLUMNS entry is needed for it.
                            let func_call = "COUNT(*)".to_string();
                            outer_select_items.push(format!(
                                "{func_call} AS {}",
                                quote_sql_ident(&disambiguated[idx].name)
                            ));
                            continue;
                        }

                        let expr_sql = self.render_expression_to_string(arena, proj.expression)?;
                        let fallback_name = self.get_expr_leaf_name(arena, proj.expression);
                        let inner_col_name = if let Some((_, existing_alias)) =
                            inner_columns.iter().find(|(e, _)| e == &expr_sql)
                        {
                            existing_alias.clone()
                        } else {
                            let base_name = if !fallback_name.is_empty() {
                                fallback_name
                            } else {
                                format!("col_{idx}")
                            };
                            let mut col_alias = base_name.clone();
                            let mut counter = 1usize;
                            while inner_columns.iter().any(|(_, a)| a == &col_alias) {
                                col_alias = format!("{base_name}_{counter}");
                                counter += 1;
                            }
                            inner_columns.push((expr_sql, col_alias.clone()));
                            col_alias
                        };

                        let quoted_inner = quote_sql_ident(&inner_col_name);
                        let func_call = match func {
                            AggregationFunc::Count => format!("COUNT({quoted_inner})"),
                            AggregationFunc::CountDistinct => {
                                format!("COUNT(DISTINCT {quoted_inner})")
                            }
                            AggregationFunc::Sum => format!("COALESCE(SUM({quoted_inner}), 0)"),
                            // PostgreSQL returns NUMERIC for AVG over integers;
                            // casting keeps the result a float on every engine.
                            AggregationFunc::Avg => {
                                format!("CAST(AVG({quoted_inner}) AS DOUBLE PRECISION)")
                            }
                            AggregationFunc::Min => format!("MIN({quoted_inner})"),
                            AggregationFunc::Max => format!("MAX({quoted_inner})"),
                            AggregationFunc::Collect => {
                                let empty_arr = self.empty_array_literal();
                                format!(
                                    "COALESCE(ARRAY_AGG({quoted_inner}) FILTER (WHERE {quoted_inner} IS NOT NULL), {empty_arr})"
                                )
                            }
                            AggregationFunc::CollectDistinct => {
                                let empty_arr = self.empty_array_literal();
                                format!(
                                    "COALESCE(ARRAY_AGG(DISTINCT {quoted_inner}) FILTER (WHERE {quoted_inner} IS NOT NULL), {empty_arr})"
                                )
                            }
                        };

                        outer_select_items.push(format!(
                            "{func_call} AS {}",
                            quote_sql_ident(&disambiguated[idx].name)
                        ));
                    } else {
                        let expr_sql = self.render_expression_to_string(arena, proj.expression)?;
                        let target_col_name = &disambiguated[idx].name;

                        let inner_alias = if let Some((_, existing_alias)) =
                            inner_columns.iter().find(|(e, _)| e == &expr_sql)
                        {
                            existing_alias.clone()
                        } else {
                            let mut col_alias = target_col_name.clone();
                            let mut counter = 1usize;
                            while inner_columns.iter().any(|(_, a)| a == &col_alias) {
                                col_alias = format!("{target_col_name}_{counter}");
                                counter += 1;
                            }
                            inner_columns.push((expr_sql, col_alias.clone()));
                            col_alias
                        };

                        if inner_alias != *target_col_name {
                            outer_select_items.push(format!(
                                "{} AS {}",
                                quote_sql_ident(&inner_alias),
                                quote_sql_ident(target_col_name)
                            ));
                        } else {
                            outer_select_items.push(quote_sql_ident(&inner_alias));
                        }

                        if !group_by_keys.contains(&inner_alias) {
                            group_by_keys.push(inner_alias);
                        }
                    }
                }

                if inner_columns.is_empty() {
                    // GRAPH_TABLE requires at least one COLUMNS entry. When every
                    // projection is COUNT(element) (now COUNT(*)), project a
                    // constant: both PostgreSQL SQL/PGQ and DuckPGQ accept a
                    // literal value expression here, and the outer query never
                    // reads it.
                    inner_columns.push(("1".to_string(), "_c0".to_string()));
                }

                self.buffer.push_str(prefix);
                self.buffer.push_str(if distinct {
                    "SELECT DISTINCT "
                } else {
                    "SELECT "
                });
                for (i, item) in outer_select_items.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.buffer.push_str(item);
                }
                self.open_row_source(arena, root_node)?;
                for (i, (expr_sql, alias)) in inner_columns.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.buffer.push_str(expr_sql);
                    self.buffer.push_str(" AS ");
                    self.buffer.push_str(&quote_sql_ident(alias));
                }
                self.close_row_source(root_node);

                if !group_by_keys.is_empty() {
                    self.buffer.push_str(" GROUP BY ");
                    for (i, key) in group_by_keys.iter().enumerate() {
                        if i > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.buffer.push_str(&quote_sql_ident(key));
                    }
                }
            } else if !hidden_columns.is_empty() {
                self.buffer.push_str(prefix);
                self.buffer.push_str("SELECT ");
                for (i, d) in disambiguated.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.buffer.push_str(&quote_sql_ident(&d.name));
                }
                self.open_row_source(arena, root_node)?;
                for (i, proj) in projections_list.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, proj.expression, false)?;
                    // A derived table has no GRAPH_TABLE property-name defaulting,
                    // so every column is named explicitly there.
                    let alias = if root_node.query_matches().next().is_none() {
                        Some(&disambiguated[i].name)
                    } else {
                        disambiguated[i].emitted_alias.as_ref()
                    };
                    if let Some(alias) = alias {
                        self.buffer.push_str(" AS ");
                        self.buffer.push_str(&quote_sql_ident(alias));
                    }
                }
                for (expr, alias) in &hidden_columns {
                    self.buffer.push_str(", ");
                    self.emit_expression(arena, *expr, false)?;
                    self.buffer.push_str(" AS ");
                    self.buffer.push_str(&quote_sql_ident(alias));
                }
                self.close_row_source(root_node);
            } else if root_node.query_matches().next().is_none() {
                // Projection-only query (`RETURN 1 AS x`): there is no graph pattern,
                // and GRAPH_TABLE requires one, so emit a plain SELECT.
                self.buffer.push_str(prefix);
                self.buffer.push_str(if distinct {
                    "SELECT DISTINCT "
                } else {
                    "SELECT "
                });
                for (i, proj) in projections_list.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, proj.expression, false)?;
                    self.buffer.push_str(" AS ");
                    self.buffer
                        .push_str(&quote_sql_ident(&disambiguated[i].name));
                }
            } else {
                self.buffer.push_str(prefix);
                self.buffer.push_str(if distinct {
                    "SELECT DISTINCT * FROM GRAPH_TABLE ("
                } else {
                    "SELECT * FROM GRAPH_TABLE ("
                });
                self.buffer.push_str(&self.graph_name);
                self.buffer.push_str(" MATCH ");

                self.emit_matches_and_where(arena, root_node)?;

                self.emit_columns(arena, &projections_list, &disambiguated)?;
                self.buffer.push(')');
            }

            if !order_by_compiled.is_empty() {
                self.buffer.push_str(" ORDER BY ");
                for (i, (col, is_asc)) in order_by_compiled.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.buffer.push_str(&quote_sql_ident(col));
                    if *is_asc {
                        self.buffer.push_str(" ASC NULLS LAST");
                    } else {
                        self.buffer.push_str(" DESC NULLS FIRST");
                    }
                }
            }

            if let Some(limit) = limit_clause {
                self.buffer.push_str(&format!(" LIMIT {limit}"));
            }

            if let Some(skip) = skip_clause {
                self.buffer.push_str(&format!(" OFFSET {skip}"));
            }

            let columns = projections_list
                .iter()
                .enumerate()
                .map(|(idx, proj)| {
                    let name = disambiguated[idx].name.clone();
                    ColumnMeta {
                        alias: proj.alias.as_ref().map(|_| name.clone()),
                        name,
                    }
                })
                .collect();

            Ok(CompiledQuery::with_columns(
                std::mem::take(&mut self.buffer),
                std::mem::take(&mut self.parameters),
                if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                },
                columns,
            ))
        } else if let AstNode::ProcedureCall { .. } = root_node {
            Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.clone(),
                feature: "procedure calls (CALL ... YIELD ...) - a SQL/PGQ GRAPH_TABLE has no procedure call; run the procedure on Neo4j, Memgraph or FalkorDB, or join against a table that holds its output"
                    .to_string(),
            })
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Invalid root AST node for SQL:PGQ: {}",
                ast_node_kind(root_node)
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::builder::QueryBuilder;

    fn string_predicate_statement(op: BinaryOp, value: &str) -> (String, String) {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_property("p", "name", op, value)
            .field("p", "name", None::<String>);
        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("g");
        let compiled = emitter.visit_query(&arena, root).unwrap();
        let p0 = compiled.parameters.get("__v0").cloned().unwrap();
        (compiled.statement, format!("{p0:?}"))
    }

    #[test]
    fn sql_pgq_string_predicates_avoid_like_wildcards() {
        let cases = [
            (BinaryOp::StartsWith, "starts_with(\"p\".\"name\", $__v0)"),
            (BinaryOp::Contains, "strpos(\"p\".\"name\", $__v0) > 0"),
            (
                BinaryOp::EndsWith,
                "right(\"p\".\"name\", length($__v0)) = $__v0",
            ),
        ];
        for (op, expected) in cases {
            let (statement, param) = string_predicate_statement(op, "10%_\\x");
            assert!(statement.contains(expected), "{statement}");
            assert!(!statement.contains("LIKE"), "{statement}");
            assert!(param.contains("10%_"), "{param}");
        }
    }

    #[test]
    fn sql_pgq_rejects_multi_label_node_patterns() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person", "Employee"])
            .r#return()
            .field("p", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("Node pattern with multiple labels"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_rejects_whole_entity_columns() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("Whole entity column projection ('p')"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    fn count_over_whole_entity(func: AggregationFunc, distinct: bool) -> Result<String> {
        let mut builder = QueryBuilder::new();
        let n = builder.ident("n");
        builder
            .match_node(Some("n"), vec!["Person"])
            .distinct(distinct)
            .select_aggregate(n, func, Some("cnt"));
        let (arena, root) = builder.build();
        SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .map(|compiled| compiled.statement)
    }

    #[test]
    fn sql_pgq_count_over_whole_entity_rewrites_to_count_star() {
        assert_eq!(
            count_over_whole_entity(AggregationFunc::Count, false).unwrap(),
            "SELECT COUNT(*) AS \"cnt\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (1 AS \"_c0\"))"
        );
    }

    #[test]
    fn sql_pgq_distinct_count_over_whole_entity_rewrites_to_count_star() {
        assert_eq!(
            count_over_whole_entity(AggregationFunc::Count, true).unwrap(),
            "SELECT DISTINCT COUNT(*) AS \"cnt\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (1 AS \"_c0\"))"
        );
    }

    #[test]
    fn duckpgq_count_over_whole_entity_rewrites_to_count_star() {
        let mut builder = QueryBuilder::new();
        let n = builder.ident("n");
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_aggregate(n, AggregationFunc::Count, Some("cnt"));
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT COUNT(*) AS \"cnt\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (1 AS \"_c0\"))"
        );
    }

    #[test]
    fn sql_pgq_count_over_whole_entity_with_grouping_keeps_columns() {
        let mut builder = QueryBuilder::new();
        let n = builder.ident("n");
        builder
            .match_node(Some("n"), vec!["Person"])
            .field("n", "city", Some("city"))
            .select_aggregate(n, AggregationFunc::Count, Some("cnt"));
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT \"city\", COUNT(*) AS \"cnt\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"city\" AS \"city\")) GROUP BY \"city\""
        );
    }

    #[test]
    fn sql_pgq_rejects_whole_entity_aggregates_without_an_equivalent() {
        let cases = [
            (AggregationFunc::CountDistinct, "COUNT(DISTINCT n)"),
            (AggregationFunc::Sum, "SUM(n)"),
            (AggregationFunc::Avg, "AVG(n)"),
            (AggregationFunc::Min, "MIN(n)"),
            (AggregationFunc::Max, "MAX(n)"),
            (AggregationFunc::Collect, "COLLECT(n)"),
        ];
        for (func, expected) in cases {
            for distinct in [false, true] {
                let err = count_over_whole_entity(func, distinct).unwrap_err();
                match err {
                    Error::UnsupportedFeature { dialect, feature } => {
                        assert_eq!(dialect, "sql_pgq");
                        assert!(
                            feature.contains(expected),
                            "expected {expected:?} in {feature:?}"
                        );
                        assert!(feature.contains("whole node or relationship"));
                    }
                    other => panic!("Expected UnsupportedFeature for {func:?}, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn duckpgq_rejects_whole_entity_aggregates_without_an_equivalent() {
        let mut builder = QueryBuilder::new();
        let n = builder.ident("n");
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_aggregate(n, AggregationFunc::Collect, Some("collected"));
        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap_err();
        match err {
            Error::UnsupportedFeature { feature, .. } => {
                assert!(feature.contains("COLLECT(n)"), "{feature}");
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_accepts_single_label_and_property_columns() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "name", Some("actor"));

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\" AS \"actor\"))"
        );
    }

    #[test]
    fn sql_pgq_accepts_alternative_relationship_types() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS", "HATES"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("b", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\" | \"HATES\"]-> (\"b\" IS \"Person\") COLUMNS (\"a\".\"name\", \"b\".\"name\" AS \"name_1\"))"
        );
    }

    #[test]
    fn sql_pgq_accepts_node_label_disjunction() {
        let mut builder = QueryBuilder::new();
        let expr = LabelExpression::parse("Person | Company").unwrap();
        builder
            .r#match()
            .node_expr(Some("n"), expr)
            .r#return()
            .field("n", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"n\" IS \"Person\" | \"Company\") COLUMNS (\"n\".\"name\"))"
        );
    }

    #[test]
    fn sql_pgq_rejects_node_label_negation_and_complex_expressions() {
        let mut builder = QueryBuilder::new();
        let expr = LabelExpression::parse("!Inactive").unwrap();
        builder
            .r#match()
            .node_expr(Some("n"), expr)
            .r#return()
            .field("n", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("Label expression with negation/conjunction/grouping"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    fn compile_in_predicate(
        right: NodeHandle,
        op: BinaryOp,
        mut builder: QueryBuilder,
    ) -> CompiledQuery {
        let name = builder.prop("p", "name");
        let predicate = builder.binary_expr(name, op, right);
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_predicate(predicate)
            .field("p", "name", None::<String>);
        let (arena, root) = builder.build();
        SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap()
    }

    #[test]
    fn sql_pgq_in_literal_list_uses_parenthesised_values() {
        let mut builder = QueryBuilder::new();
        let alice = builder.literal(LiteralValue::String("Alice".into()));
        let bob = builder.literal(LiteralValue::String("Bob".into()));
        let list = builder.list_literal(vec![alice, bob]);
        let compiled = compile_in_predicate(list, BinaryOp::In, builder);

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") WHERE \"p\".\"name\" IN ($__v0, $__v1) COLUMNS (\"p\".\"name\"))"
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("Alice".into()))
        );
        assert_eq!(
            compiled.parameters.get("__v1"),
            Some(&LiteralValue::String("Bob".into()))
        );
    }

    #[test]
    fn sql_pgq_not_in_literal_list_uses_parenthesised_values() {
        let mut builder = QueryBuilder::new();
        let alice = builder.literal(LiteralValue::String("Alice".into()));
        let list = builder.list_literal(vec![alice]);
        let compiled = compile_in_predicate(list, BinaryOp::NotIn, builder);

        assert!(
            compiled
                .statement
                .contains("WHERE \"p\".\"name\" NOT IN ($__v0) COLUMNS"),
            "statement was {}",
            compiled.statement
        );
    }

    #[test]
    fn sql_pgq_in_empty_literal_list_is_a_constant() {
        let mut builder = QueryBuilder::new();
        let list = builder.list_literal(vec![]);
        let compiled = compile_in_predicate(list, BinaryOp::In, builder);
        assert!(
            compiled.statement.contains("WHERE FALSE COLUMNS"),
            "statement was {}",
            compiled.statement
        );
        assert!(compiled.parameters.is_empty());

        let mut builder = QueryBuilder::new();
        let list = builder.list_literal(vec![]);
        let compiled = compile_in_predicate(list, BinaryOp::NotIn, builder);
        assert!(
            compiled.statement.contains("WHERE TRUE COLUMNS"),
            "statement was {}",
            compiled.statement
        );
        assert!(compiled.parameters.is_empty());
    }

    #[test]
    fn sql_pgq_in_parameter_uses_any_and_not_in_uses_all() {
        for (op, expected) in [
            (BinaryOp::In, "\"p\".\"name\" = ANY($names)"),
            (BinaryOp::NotIn, "\"p\".\"name\" <> ALL($names)"),
        ] {
            let mut builder = QueryBuilder::new();
            let param = builder.param("names");
            let compiled = compile_in_predicate(param, op, builder);
            assert!(
                compiled.statement.contains(expected),
                "statement was {}",
                compiled.statement
            );
            assert!(compiled.parameters.is_empty());
        }
    }

    #[test]
    fn sql_pgq_not_over_in_literal_list_stays_negated() {
        let mut builder = QueryBuilder::new();
        let name = builder.prop("p", "name");
        let alice = builder.literal(LiteralValue::String("Alice".into()));
        let list = builder.list_literal(vec![alice]);
        let predicate = builder.binary_expr(name, BinaryOp::In, list);
        let predicate = builder.unary_expr(UnaryOp::Not, predicate);
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_predicate(predicate)
            .field("p", "name", None::<String>);
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert!(
            compiled
                .statement
                .contains("WHERE NOT (\"p\".\"name\" IN ($__v0)) COLUMNS"),
            "statement was {}",
            compiled.statement
        );
    }

    #[test]
    fn sql_pgq_xor_lowers_without_the_keyword_and_reuses_parameters() {
        let mut builder = QueryBuilder::new();
        let age = builder.prop("p", "age");
        let min = builder.param("min_age");
        let lower = builder.binary_expr(age, BinaryOp::Gt, min);
        let city = builder.prop("p", "city");
        let paris = builder.literal(LiteralValue::String("Paris".into()));
        let upper = builder.binary_expr(city, BinaryOp::Eq, paris);
        let xor = builder.binary_expr(lower, BinaryOp::Xor, upper);
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_predicate(xor)
            .field("p", "name", None::<String>);
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert!(
            compiled.statement.contains(
                "WHERE ((\"p\".\"age\" > $min_age) OR (\"p\".\"city\" = $__v0)) AND NOT ((\"p\".\"age\" > $min_age) AND (\"p\".\"city\" = $__v0))"
            ),
            "statement was {}",
            compiled.statement
        );
        assert!(!compiled.statement.contains(" XOR "));
        assert_eq!(compiled.parameters.len(), 1);
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::String("Paris".into()))
        );
    }

    #[test]
    fn sql_pgq_rejects_edge_label_expressions_with_negation_or_conjunction() {
        let mut builder = QueryBuilder::new();
        let expr = LabelExpression::parse("!KNOWS").unwrap();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to_expr(expr, Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let err = emitter.visit_query(&arena, root).unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(
                    feature.contains(
                        "Relationship type expression with negation/conjunction/grouping"
                    )
                );
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_order_by_expression_exposed_in_columns() {
        let mut builder = QueryBuilder::new();
        let age = builder.prop("p", "age");
        let one = builder.literal(LiteralValue::Int64(1));
        let age_plus_one = builder.binary_expr(age, BinaryOp::Add, one);
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .field("p", "age", None::<String>)
            .order_by(age_plus_one, true);

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"name\", \"age\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\", \"p\".\"age\", \"p\".\"age\" + $__v0 AS \"_ord_0\")) ORDER BY \"_ord_0\" ASC NULLS LAST"
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::Int64(1))
        );
    }

    #[test]
    fn sql_pgq_order_by_non_returned_property_exposed_in_columns() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .order_by_asc("p", "age");

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"name\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\", \"p\".\"age\" AS \"_ord_0\")) ORDER BY \"_ord_0\" ASC NULLS LAST"
        );
        assert!(compiled.parameters.is_empty());
    }

    #[test]
    fn sql_pgq_order_by_returned_property_stays_select_star() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .field("p", "age", None::<String>)
            .order_by_asc("p", "age");

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\", \"p\".\"age\")) ORDER BY \"age\" ASC NULLS LAST"
        );
        assert!(compiled.parameters.is_empty());
    }

    #[test]
    fn sql_pgq_order_by_multiple_mixed_keys() {
        let mut builder = QueryBuilder::new();
        let age = builder.prop("p", "age");
        let one = builder.literal(LiteralValue::Int64(1));
        let age_plus_one = builder.binary_expr(age, BinaryOp::Add, one);
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .field("p", "city", None::<String>)
            .order_by_asc("p", "age")
            .order_by_desc("p", "city")
            .order_by(age_plus_one, true);

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"name\", \"city\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\", \"p\".\"city\", \"p\".\"age\" AS \"_ord_0\", \"p\".\"age\" + $__v0 AS \"_ord_1\")) ORDER BY \"_ord_0\" ASC NULLS LAST, \"city\" DESC NULLS FIRST, \"_ord_1\" ASC NULLS LAST"
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::Int64(1))
        );
    }

    #[test]
    fn sql_pgq_order_by_duplicate_non_returned_key_reuses_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .order_by_asc("p", "age")
            .order_by_desc("p", "age");

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"name\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\", \"p\".\"age\" AS \"_ord_0\")) ORDER BY \"_ord_0\" ASC NULLS LAST, \"_ord_0\" DESC NULLS FIRST"
        );
    }

    #[test]
    fn sql_pgq_order_by_asc_emits_nulls_last() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .order_by_asc("p", "name");

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\")) ORDER BY \"name\" ASC NULLS LAST"
        );
    }

    #[test]
    fn sql_pgq_order_by_desc_emits_nulls_first() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .order_by_desc("p", "name");

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\")) ORDER BY \"name\" DESC NULLS FIRST"
        );
    }

    #[test]
    fn sql_pgq_order_by_distinct_with_non_returned_key_rejected() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "name", None::<String>)
            .distinct(true)
            .order_by_asc("p", "age");

        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("ORDER BY on non-projected expressions with DISTINCT"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_order_by_aggregation_with_non_returned_key_rejected() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "city", None::<String>)
            .select_property_aggregate("p", "name", AggregationFunc::Count, Some("total"))
            .order_by_asc("p", "age");

        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();

        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("ORDER BY on unprojected expressions with aggregation"));
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_sum_emits_coalesce() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(SUM(\"age\"), 0) AS \"total_age\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"age\" AS \"age\"))"
        );
    }

    #[test]
    fn sql_pgq_collect_emits_coalesce_filter_where_not_null() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), '{}') AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"city\" AS \"city\"))"
        );
    }

    #[test]
    fn sql_pgq_collect_distinct() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .distinct(true)
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT DISTINCT COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), '{}') AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"city\" AS \"city\"))"
        );
    }

    #[test]
    fn sql_pgq_grouped_aggregations() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .field("n", "country", Some("country"))
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"))
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"country\", COALESCE(SUM(\"age\"), 0) AS \"total_age\", COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), '{}') AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"country\" AS \"country\", \"n\".\"age\" AS \"age\", \"n\".\"city\" AS \"city\")) GROUP BY \"country\""
        );
    }

    #[test]
    fn sql_pgq_empty_input_aggregates() {
        let mut builder = QueryBuilder::new();
        let p0 = builder.literal(false);
        builder
            .match_node(Some("n"), vec!["Person"])
            .where_expr(p0)
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"))
            .select_property_aggregate("n", "age", AggregationFunc::Collect, Some("ages"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(SUM(\"age\"), 0) AS \"total_age\", COALESCE(ARRAY_AGG(\"age\") FILTER (WHERE \"age\" IS NOT NULL), '{}') AS \"ages\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") WHERE $__v0 COLUMNS (\"n\".\"age\" AS \"age\"))"
        );
    }

    #[test]
    fn duckpgq_sum_emits_coalesce_zero() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(SUM(\"age\"), 0) AS \"total_age\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"age\" AS \"age\"))"
        );
    }

    #[test]
    fn duckpgq_collect_emits_coalesce_filter_empty_list() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), []) AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"city\" AS \"city\"))"
        );
    }

    #[test]
    fn duckpgq_collect_distinct() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .distinct(true)
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT DISTINCT COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), []) AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"city\" AS \"city\"))"
        );
    }

    #[test]
    fn duckpgq_grouped_aggregations() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("n"), vec!["Person"])
            .field("n", "country", Some("country"))
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"))
            .select_property_aggregate("n", "city", AggregationFunc::Collect, Some("cities"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"country\", COALESCE(SUM(\"age\"), 0) AS \"total_age\", COALESCE(ARRAY_AGG(\"city\") FILTER (WHERE \"city\" IS NOT NULL), []) AS \"cities\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") COLUMNS (\"n\".\"country\" AS \"country\", \"n\".\"age\" AS \"age\", \"n\".\"city\" AS \"city\")) GROUP BY \"country\""
        );
    }

    #[test]
    fn duckpgq_empty_input_aggregates() {
        let mut builder = QueryBuilder::new();
        let p0 = builder.literal(false);
        builder
            .match_node(Some("n"), vec!["Person"])
            .where_expr(p0)
            .select_property_aggregate("n", "age", AggregationFunc::Sum, Some("total_age"))
            .select_property_aggregate("n", "age", AggregationFunc::Collect, Some("ages"));

        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(SUM(\"age\"), 0) AS \"total_age\", COALESCE(ARRAY_AGG(\"age\") FILTER (WHERE \"age\" IS NOT NULL), []) AS \"ages\" FROM GRAPH_TABLE (g MATCH (\"n\" IS \"Person\") WHERE $__v0 COLUMNS (\"n\".\"age\" AS \"age\"))"
        );
    }

    fn compile_function_aggregate(name: &str, alias: &str) -> String {
        let mut builder = QueryBuilder::new();
        let amount = builder.prop("p", "amount");
        let aggregate = builder.function(name, vec![amount]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(aggregate, Some(alias));
        let (arena, root) = builder.build();
        SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap()
            .statement
    }

    #[test]
    fn sql_pgq_function_form_sum_matches_method_form() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_property_aggregate("p", "amount", AggregationFunc::Sum, Some("revenue"));
        let (arena, root) = builder.build();
        let method_form = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap()
            .statement;

        assert_eq!(compile_function_aggregate("sum", "revenue"), method_form);
        assert_eq!(
            method_form,
            "SELECT COALESCE(SUM(\"amount\"), 0) AS \"revenue\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"amount\" AS \"amount\"))"
        );
    }

    #[test]
    fn sql_pgq_function_form_aggregates_use_the_outer_select() {
        let cases = [
            ("count", "cnt", "COUNT(\"amount\")"),
            (
                "avg",
                "avg_amount",
                "CAST(AVG(\"amount\") AS DOUBLE PRECISION)",
            ),
            ("min", "min_amount", "MIN(\"amount\")"),
            ("max", "max_amount", "MAX(\"amount\")"),
        ];
        for (name, alias, call) in cases {
            let statement = compile_function_aggregate(name, alias);
            assert_eq!(
                statement,
                format!(
                    "SELECT {call} AS \"{alias}\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"amount\" AS \"amount\"))"
                )
            );
        }
    }

    #[test]
    fn sql_pgq_function_form_collect_uses_array_agg() {
        assert_eq!(
            compile_function_aggregate("collect", "amounts"),
            "SELECT COALESCE(ARRAY_AGG(\"amount\") FILTER (WHERE \"amount\" IS NOT NULL), '{}') AS \"amounts\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"amount\" AS \"amount\"))"
        );
    }

    #[test]
    fn sql_pgq_function_form_mixed_grouped_and_aggregate_columns() {
        let mut builder = QueryBuilder::new();
        let amount = builder.prop("p", "amount");
        let total = builder.function("sum", vec![amount]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "country", Some("country"))
            .select_expr(total, Some("total"));
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT \"country\", COALESCE(SUM(\"amount\"), 0) AS \"total\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"country\" AS \"country\", \"p\".\"amount\" AS \"amount\")) GROUP BY \"country\""
        );
    }

    #[test]
    fn sql_pgq_function_form_aggregate_can_order_by_its_projected_alias() {
        let mut builder = QueryBuilder::new();
        let amount = builder.prop("p", "amount");
        let total = builder.function("sum", vec![amount]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .field("p", "country", Some("country"))
            .select_expr(total, Some("total"))
            .order_by(total, false);
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT \"country\", COALESCE(SUM(\"amount\"), 0) AS \"total\" FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"country\" AS \"country\", \"p\".\"amount\" AS \"amount\")) GROUP BY \"country\" ORDER BY \"total\" DESC NULLS FIRST"
        );
    }

    #[test]
    fn sql_pgq_function_form_aggregate_over_a_whole_element_is_rejected() {
        let mut builder = QueryBuilder::new();
        let entity = builder.ident("p");
        let aggregate = builder.function("sum", vec![entity]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(aggregate, Some("total"));
        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();
        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("SUM(p)"), "{feature}");
                assert!(feature.contains("project a property instead"), "{feature}");
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_nested_function_form_aggregate_is_rejected() {
        let mut builder = QueryBuilder::new();
        let amount = builder.prop("p", "amount");
        let aggregate = builder.function("sum", vec![amount]);
        let one = builder.literal(1_i64);
        let nested = builder.binary_expr(aggregate, BinaryOp::Add, one);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(nested, Some("total"));
        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();
        match err {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(feature.contains("sum(...)"), "{feature}");
                assert!(feature.contains("own RETURN projection"), "{feature}");
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_function_form_aggregate_requires_one_argument() {
        let mut builder = QueryBuilder::new();
        let aggregate = builder.function("sum", Vec::new());
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(aggregate, Some("total"));
        let (arena, root) = builder.build();
        let err = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();
        match err {
            Error::EmissionError(message) => {
                assert!(
                    message.contains("must take exactly one argument"),
                    "{message}"
                );
            }
            other => panic!("Expected EmissionError, got {other:?}"),
        }
    }

    #[test]
    fn sql_pgq_emitter_two_unaliased_same_name_properties() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("c"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("c", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"c\" IS \"Person\") COLUMNS (\"a\".\"name\", \"c\".\"name\" AS \"name_1\"))"
        );
    }

    #[test]
    fn sql_pgq_emitter_three_unaliased_same_name_properties() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r1"))
            .node(Some("b"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r2"))
            .node(Some("c"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("b", "name", None::<String>)
            .field("c", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r1\" IS \"KNOWS\"]-> (\"b\" IS \"Person\") -[\"r2\" IS \"KNOWS\"]-> (\"c\" IS \"Person\") COLUMNS (\"a\".\"name\", \"b\".\"name\" AS \"name_1\", \"c\".\"name\" AS \"name_2\"))"
        );
    }

    #[test]
    fn sql_pgq_emitter_explicit_alias_colliding_with_default_name() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("c"), vec!["Person"])
            .r#return()
            .field("a", "name", Some("name"))
            .field("c", "name", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"c\" IS \"Person\") COLUMNS (\"a\".\"name\" AS \"name\", \"c\".\"name\" AS \"name_1\"))"
        );
    }

    #[test]
    fn sql_pgq_emitter_aggregate_path_with_clashing_names() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .field("a", "name", None::<String>)
            .field("b", "name", None::<String>)
            .select_property_aggregate("b", "age", AggregationFunc::Count, Some("cnt"));

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT \"name\", \"name_1\", COUNT(\"age\") AS \"cnt\" FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"b\" IS \"Person\") COLUMNS (\"a\".\"name\" AS \"name\", \"b\".\"name\" AS \"name_1\", \"b\".\"age\" AS \"age\")) GROUP BY \"name\", \"name_1\""
        );
    }

    #[test]
    fn sql_pgq_emitter_no_clash_output_unchanged() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("b", "age", None::<String>);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"b\" IS \"Person\") COLUMNS (\"a\".\"name\", \"b\".\"age\"))"
        );
    }

    #[test]
    fn sql_pgq_emitter_order_by_disambiguated_column() {
        let mut builder = QueryBuilder::new();
        let c_name = builder.prop("c", "name");
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("c"), vec!["Person"])
            .r#return()
            .field("a", "name", None::<String>)
            .field("c", "name", None::<String>)
            .order_by(c_name, false);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"a\" IS \"Person\") -[\"r\" IS \"KNOWS\"]-> (\"c\" IS \"Person\") COLUMNS (\"a\".\"name\", \"c\".\"name\" AS \"name_1\")) ORDER BY \"name_1\" DESC NULLS FIRST"
        );
    }

    #[test]
    fn sql_pgq_quotes_mixed_case_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "name", Some("ColumnName"));

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\" AS \"ColumnName\"))"
        );
    }

    #[test]
    fn sql_pgq_quotes_reserved_word_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "name", Some("select"))
            .field("p", "age", Some("order"));

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\" AS \"select\", \"p\".\"age\" AS \"order\"))"
        );
    }

    #[test]
    fn sql_pgq_emit_columns_escapes_embedded_double_quote() {
        let mut arena = QueryAstArena::new();
        let expr = arena.alloc(AstNode::Identifier("p".to_string()));
        let projections = vec![ProjectionItem {
            expression: expr,
            alias: Some("quoted\"alias".to_string()),
            aggregation: None,
            is_wildcard: false,
        }];
        let disambiguated = vec![DisambiguatedColumn {
            name: "quoted\"alias".to_string(),
            emitted_alias: Some("quoted\"alias".to_string()),
        }];

        let mut emitter = SqlPgqEmitter::new("test_graph");
        emitter
            .emit_columns(&arena, &projections, &disambiguated)
            .unwrap();

        assert_eq!(emitter.buffer, " COLUMNS (\"p\" AS \"quoted\"\"alias\")");
    }

    #[test]
    fn sql_pgq_order_by_alias_keeps_alias_case() {
        let mut builder = QueryBuilder::new();
        let name = builder.prop("p", "name");
        builder
            .r#match()
            .node(Some("p"), vec!["Person"])
            .r#return()
            .field("p", "name", Some("ColumnName"))
            .order_by(name, true);

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (test_graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\" AS \"ColumnName\")) ORDER BY \"ColumnName\" ASC NULLS LAST"
        );
    }

    #[test]
    fn sql_pgq_quotes_aggregate_alias() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_property_aggregate("p", "age", AggregationFunc::Sum, Some("TotalAge"));

        let (arena, root) = builder.build();
        let mut emitter = SqlPgqEmitter::new("test_graph");
        let compiled = emitter.visit_query(&arena, root).unwrap();

        assert_eq!(
            compiled.statement,
            "SELECT COALESCE(SUM(\"age\"), 0) AS \"TotalAge\" FROM GRAPH_TABLE (test_graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"age\" AS \"age\"))"
        );
    }

    #[test]
    fn sql_pgq_and_duckpgq_substring_adjusts_zero_based_start() {
        let mut builder = QueryBuilder::new();
        let name = builder.prop("p", "name");
        let lit_start = builder.literal(0);
        let lit_len = builder.literal(3);
        let two_arg_start = builder.literal(1);
        let param_start = builder.param("start");
        let param_len = builder.param("len");
        let age = builder.prop("p", "age");
        let offset = builder.literal(24);
        let expr_start = builder.binary_expr(age, BinaryOp::Sub, offset);
        let expr_len = builder.literal(2);

        let sub_lit3 = builder.function("substring", vec![name, lit_start, lit_len]);
        let sub_lit2 = builder.function("substring", vec![name, two_arg_start]);
        let sub_param = builder.function("substring", vec![name, param_start, param_len]);
        let sub_expr = builder.function("substring", vec![name, expr_start, expr_len]);

        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(sub_lit3, Some("s3"))
            .select_expr(sub_lit2, Some("s2"))
            .select_expr(sub_param, Some("sp"))
            .select_expr(sub_expr, Some("se"));

        let (arena, root) = builder.build();
        for emitter in [
            SqlPgqEmitter::new("g"),
            SqlPgqEmitter::new("g").for_duckpgq(),
        ] {
            let mut em = emitter;
            let compiled = em.visit_query(&arena, root).unwrap();
            assert_eq!(
                compiled.statement,
                "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (SUBSTRING(\"p\".\"name\", CAST(($__v0) + 1 AS INTEGER), CAST($__v1 AS INTEGER)) AS \"s3\", SUBSTRING(\"p\".\"name\", CAST(($__v2) + 1 AS INTEGER)) AS \"s2\", SUBSTRING(\"p\".\"name\", CAST(($start) + 1 AS INTEGER), CAST($len AS INTEGER)) AS \"sp\", SUBSTRING(\"p\".\"name\", CAST((\"p\".\"age\" - $__v3) + 1 AS INTEGER), CAST($__v4 AS INTEGER)) AS \"se\"))"
            );
        }
    }

    #[test]
    fn sql_pgq_split_branches_between_postgres_and_duckpgq() {
        let mut builder = QueryBuilder::new();
        let name = builder.prop("p", "name");
        let delim = builder.literal("i");
        let split_call = builder.function("split", vec![name, delim]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(split_call, Some("parts"));
        let (arena, root) = builder.build();

        let pg = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            pg.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (STRING_TO_ARRAY(\"p\".\"name\", $__v0) AS \"parts\"))"
        );

        let duck = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert_eq!(
            duck.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (STRING_SPLIT(\"p\".\"name\", $__v0) AS \"parts\"))"
        );
    }

    #[test]
    fn sql_pgq_and_duckpgq_type_casts_emit_sql_cast() {
        let mut builder = QueryBuilder::new();
        let age = builder.prop("p", "age");
        let age_str = builder.prop("p", "age_str");
        let bool_lit = builder.literal("true");
        let to_s = builder.function("toString", vec![age]);
        let to_i = builder.function("toInteger", vec![age_str]);
        let to_f = builder.function("toFloat", vec![age]);
        let to_b = builder.function("toBoolean", vec![bool_lit]);

        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(to_s, Some("s"))
            .select_expr(to_i, Some("i"))
            .select_expr(to_f, Some("f"))
            .select_expr(to_b, Some("b"));
        let (arena, root) = builder.build();

        let pg = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert!(
            pg.statement
                .contains("CAST(\"p\".\"age\" AS TEXT) AS \"s\""),
            "{}",
            pg.statement
        );
        assert!(
            pg.statement
                .contains("pg_typeof((\"p\".\"age_str\")) IN ('smallint'::regtype"),
            "{}",
            pg.statement
        );
        assert!(
            pg.statement
                .contains("pg_input_is_valid((CAST((\"p\".\"age_str\") AS TEXT)), 'numeric')"),
            "{}",
            pg.statement
        );
        assert!(
            pg.statement.contains("9223372036854775808::numeric"),
            "{}",
            pg.statement
        );
        assert!(
            pg.statement
                .contains("pg_input_is_valid((CAST((\"p\".\"age\") AS TEXT)), 'double precision')"),
            "{}",
            pg.statement
        );
        assert!(
            pg.statement.contains("CAST($__v0 AS BOOLEAN) AS \"b\""),
            "{}",
            pg.statement
        );

        let duck = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert!(
            duck.statement
                .contains("CAST(\"p\".\"age\" AS TEXT) AS \"s\""),
            "{}",
            duck.statement
        );
        assert!(
            duck.statement
                .contains("WHEN typeof(v) = 'VARCHAR' OR typeof(v) LIKE 'DECIMAL%'"),
            "{}",
            duck.statement
        );
        assert!(
            duck.statement.contains(
                "FROM (SELECT v, CAST(v AS VARCHAR) AS t, TRY_CAST(t AS DECIMAL(38,19)) AS d, TRY_CAST(v AS DOUBLE) AS dv, "
            ),
            "{}",
            duck.statement
        );
        assert!(
            duck.statement
                .contains("TRY_CAST((\"p\".\"age\") AS DOUBLE)"),
            "{}",
            duck.statement
        );
        assert!(
            duck.statement.contains("CAST($__v0 AS BOOLEAN) AS \"b\""),
            "{}",
            duck.statement
        );
    }

    #[test]
    fn sql_pgq_and_duckpgq_reject_graph_introspection_functions() {
        let funcs = [
            "labels",
            "type",
            "keys",
            "properties",
            "elementId",
            "id",
            "nodes",
            "relationships",
            "startNode",
            "endNode",
        ];
        for func_name in funcs {
            let mut builder = QueryBuilder::new();
            let p_ident = builder.ident("p");
            let call = builder.function(func_name, vec![p_ident]);
            builder
                .match_node(Some("p"), vec!["Person"])
                .select_expr(call, Some("v"));
            let (arena, root) = builder.build();

            for (emitter, expected_dialect) in [
                (SqlPgqEmitter::new("g"), "sql_pgq"),
                (SqlPgqEmitter::new("g").for_duckpgq(), "duck_pgq"),
            ] {
                let mut em = emitter;
                let err = em.visit_query(&arena, root).unwrap_err();
                match err {
                    Error::UnsupportedFeature { dialect, feature } => {
                        assert_eq!(dialect, expected_dialect);
                        assert!(
                            feature.contains(func_name),
                            "Expected '{func_name}' in feature message: {feature}"
                        );
                    }
                    other => panic!("Expected UnsupportedFeature for {func_name}, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn sql_pgq_two_arg_round_casts_for_postgres_and_keeps_duckpgq() {
        let mut builder = QueryBuilder::new();
        let score = builder.prop("p", "score");
        let prec = builder.literal(1);
        let r2 = builder.function("round", vec![score, prec]);
        let r1 = builder.function("round", vec![score]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(r2, Some("r2"))
            .select_expr(r1, Some("r1"));
        let (arena, root) = builder.build();

        let pg = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            pg.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (CAST(ROUND(CAST(\"p\".\"score\" AS NUMERIC), CAST($__v0 AS INTEGER)) AS DOUBLE PRECISION) AS \"r2\", CAST(ROUND(CAST(\"p\".\"score\" AS NUMERIC)) AS DOUBLE PRECISION) AS \"r1\"))"
        );

        let duck = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert_eq!(
            duck.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"p\" IS \"Person\") COLUMNS (ROUND(\"p\".\"score\", $__v0) AS \"r2\", ROUND(\"p\".\"score\") AS \"r1\"))"
        );
    }

    #[test]
    fn sql_pgq_and_duckpgq_reject_bounded_quantifiers() {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .r#return()
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        for (mut emitter, expected_dialect, expected_message) in [
            (
                SqlPgqEmitter::new("g"),
                "sql_pgq",
                "PostgreSQL 19 SQL/PGQ rejects element pattern quantifiers",
            ),
            (
                SqlPgqEmitter::new("g").for_duckpgq(),
                "duck_pgq",
                "Multi-hop variable-length path quantifier",
            ),
        ] {
            let err = emitter.visit_query(&arena, root).unwrap_err();
            match err {
                Error::UnsupportedFeature { dialect, feature } => {
                    assert_eq!(dialect, expected_dialect);
                    assert!(
                        feature.contains(expected_message),
                        "Expected {expected_message:?} in {feature:?}"
                    );
                }
                other => panic!("Expected UnsupportedFeature, got {other:?}"),
            }
        }
    }

    #[test]
    fn sql_pgq_and_duckpgq_reject_unbounded_quantifiers() {
        for min_hops in [0u32, 1u32, 2u32] {
            let mut builder = QueryBuilder::new();
            builder
                .r#match()
                .node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], Some("k"))
                .hops_opt(Some(min_hops), None)
                .node(Some("b"), vec!["Person"])
                .r#return()
                .field("a", "name", Some("a_name"))
                .field("b", "name", Some("b_name"));
            let (arena, root) = builder.build();

            for (mut emitter, expected_dialect) in [
                (SqlPgqEmitter::new("g"), "sql_pgq"),
                (SqlPgqEmitter::new("g").for_duckpgq(), "duck_pgq"),
            ] {
                let err = emitter.visit_query(&arena, root).unwrap_err();
                match err {
                    Error::UnsupportedFeature { dialect, feature } => {
                        assert_eq!(dialect, expected_dialect);
                        assert!(
                            feature.contains("quantifier"),
                            "Expected quantifier hint in feature message: {feature}"
                        );
                    }
                    other => panic!("Expected UnsupportedFeature, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn sql_pgq_anonymous_edge_inline_map_gets_a_qualified_variable() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"a\" IS \"Person\") -[\"__pgq_e0\" IS \"KNOWS\" WHERE \"__pgq_e0\".\"since\" = $__v0]-> (\"b\" IS \"Person\") COLUMNS (\"a\".\"name\" AS \"a_name\", \"b\".\"name\" AS \"b_name\"))"
        );
        assert!(
            !compiled
                .columns
                .iter()
                .any(|column| column.name.contains("__pgq_")),
            "the generated variable must not leak into the result columns: {:?}",
            compiled.columns
        );
    }

    #[test]
    fn sql_pgq_anonymous_node_inline_map_gets_a_qualified_variable() {
        let mut builder = QueryBuilder::new();
        builder
            .node_with_props(None::<String>, vec!["Person"], vec![("since", 2020i64)])
            .to(vec!["KNOWS"], None::<String>)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"__pgq_n0\" IS \"Person\" WHERE \"__pgq_n0\".\"since\" = $__v0) -[ IS \"KNOWS\"]-> (\"b\" IS \"Person\") COLUMNS (\"b\".\"name\" AS \"b_name\"))"
        );
        assert!(
            !compiled
                .columns
                .iter()
                .any(|column| column.name.contains("__pgq_")),
            "the generated variable must not leak into the result columns: {:?}",
            compiled.columns
        );
    }

    #[test]
    fn sql_pgq_anonymous_inline_map_variable_avoids_user_names() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("__pgq_e0"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("__pgq_e0", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e1\" IS \"KNOWS\" WHERE \"__pgq_e1\".\"since\" = $__v0]->"),
            "the generated variable must not collide with a user variable: {}",
            compiled.statement
        );
    }

    #[test]
    fn duck_pgq_anonymous_inline_map_gets_a_qualified_variable() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"a\" IS \"Person\") -[\"__pgq_e0\" IS \"KNOWS\" WHERE \"__pgq_e0\".\"since\" = $__v0]-> (\"b\" IS \"Person\") COLUMNS (\"b\".\"name\" AS \"b_name\"))"
        );
    }

    #[test]
    fn duck_pgq_anonymous_node_inline_map_gets_a_qualified_variable() {
        let mut builder = QueryBuilder::new();
        builder
            .node_with_props(None::<String>, vec!["Person"], vec![("since", 2020i64)])
            .to(vec!["KNOWS"], None::<String>)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert_eq!(
            compiled.statement,
            "SELECT * FROM GRAPH_TABLE (g MATCH (\"__pgq_n0\" IS \"Person\" WHERE \"__pgq_n0\".\"since\" = $__v0) -[ IS \"KNOWS\"]-> (\"b\" IS \"Person\") COLUMNS (\"b\".\"name\" AS \"b_name\"))"
        );
    }

    fn duckpgq_edge_map(
        variable: Option<&str>,
        min_hops: u32,
        max_hops: u32,
    ) -> std::result::Result<CompiledQuery, Error> {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                variable.map(str::to_string),
                vec![("since", 2020i64)],
            )
            .hops(min_hops, max_hops)
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("a_name"));
        let (arena, root) = builder.build();
        SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
    }

    #[test]
    fn duck_pgq_rejects_quantified_edge_maps_above_one_hop() {
        for variable in [None, Some("e0")] {
            for (min_hops, max_hops) in [(1, 2), (2, 2)] {
                let error = duckpgq_edge_map(variable, min_hops, max_hops).unwrap_err();
                assert!(matches!(
                    error.code(),
                    crate::error::ErrorCode::UnsupportedFeature
                ));
                match error {
                    Error::UnsupportedFeature { dialect, feature } => {
                        assert_eq!(dialect, "duck_pgq");
                        assert!(
                            feature.contains("Multi-hop variable-length path quantifier"),
                            "feature must name the multi-hop restriction: {feature}"
                        );
                        assert!(
                            feature.contains("DuckPGQ"),
                            "feature must name the engine: {feature}"
                        );
                        assert!(
                            feature.contains("hops(1, 1)"),
                            "feature must name a workaround: {feature}"
                        );
                    }
                    other => panic!("Expected UnsupportedFeature, got {other:?}"),
                }
            }
        }
    }

    #[test]
    fn duck_pgq_allows_map_less_and_single_hop_quantified_edges() {
        // A map-less multi-hop quantified edge is refused for the same reason.
        for variable in [None, Some("e0")] {
            let mut builder = QueryBuilder::new();
            builder
                .match_node(Some("a"), vec!["Person"])
                .to(vec!["KNOWS"], variable.map(str::to_string))
                .hops(1, 2)
                .node(Some("b"), vec!["Person"])
                .field("a", "name", Some("a_name"));
            let (arena, root) = builder.build();
            let error = SqlPgqEmitter::new("g")
                .for_duckpgq()
                .visit_query(&arena, root)
                .unwrap_err();
            assert!(matches!(
                error.code(),
                crate::error::ErrorCode::UnsupportedFeature
            ));
        }

        // A `{1,1}` bound with an inline map stays allowed, anonymous or user-named.
        for variable in [None, Some("e0")] {
            let compiled = duckpgq_edge_map(variable, 1, 1).unwrap();
            assert!(
                compiled.statement.contains("]->{1,1} "),
                "single-hop quantified edge must stay allowed: {}",
                compiled.statement
            );
            assert!(
                compiled.statement.contains("\"since\" = $__v0"),
                "single-hop inline map must stay qualified: {}",
                compiled.statement
            );
        }
    }

    #[test]
    fn sql_pgq_quantified_edge_map_keeps_its_quantifier_error() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("a_name"));
        let (arena, root) = builder.build();

        let error = SqlPgqEmitter::new("g")
            .visit_query(&arena, root)
            .unwrap_err();
        match error {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "sql_pgq");
                assert!(
                    feature.contains("PostgreSQL 19 SQL/PGQ rejects element pattern quantifiers"),
                    "SQL/PGQ must keep its existing quantifier rejection: {feature}"
                );
                assert!(
                    !feature.contains("inline property map"),
                    "SQL/PGQ must not report the DuckPGQ inline-map limitation: {feature}"
                );
            }
            other => panic!("Expected UnsupportedFeature, got {other:?}"),
        }
    }

    #[test]
    fn duck_pgq_anonymous_inline_map_variable_avoids_user_names() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("__pgq_e0"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("__pgq_e0", "name", Some("a_name"))
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e1\" IS \"KNOWS\" WHERE \"__pgq_e1\".\"since\" = $__v0]->"),
            "the generated edge variable must not collide with a user variable: {}",
            compiled.statement
        );

        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("__pgq_n0"), vec!["Person"])
            .to(vec!["KNOWS"], None::<String>)
            .node_with_props(None::<String>, vec!["Person"], vec![("since", 2020i64)])
            .field("__pgq_n0", "name", Some("a_name"));
        let (arena, root) = builder.build();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert!(
            compiled
                .statement
                .contains("(\"__pgq_n1\" IS \"Person\" WHERE \"__pgq_n1\".\"since\" = $__v0)"),
            "the generated node variable must not collide with a user variable: {}",
            compiled.statement
        );
    }

    #[test]
    fn pgq_emitter_reuse_resets_generated_variable_names() {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();

        for mut emitter in [
            SqlPgqEmitter::new("g"),
            SqlPgqEmitter::new("g").for_duckpgq(),
        ] {
            let first = emitter.visit_query(&arena, root).unwrap();
            let second = emitter.visit_query(&arena, root).unwrap();
            assert_eq!(
                first.statement, second.statement,
                "reusing one emitter must not change the generated variable names"
            );
            assert_eq!(first.parameters, second.parameters);
        }
    }

    fn union_with_anonymous_edge_maps() -> (QueryAstArena, NodeHandle) {
        let mut left = QueryBuilder::new();
        left.match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2020i64)])
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("name"));

        let mut right = QueryBuilder::new();
        right
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(vec!["KNOWS"], None::<String>, vec![("since", 2021i64)])
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("name"));

        left.union(right);
        left.build()
    }

    #[test]
    fn sql_pgq_union_branches_each_qualify_anonymous_inline_maps() {
        let (arena, root) = union_with_anonymous_edge_maps();
        let compiled = SqlPgqEmitter::new("g").visit_query(&arena, root).unwrap();
        assert!(
            compiled.statement.contains("UNION"),
            "expected a UNION statement: {}",
            compiled.statement
        );
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e0\" IS \"KNOWS\" WHERE \"__pgq_e0\".\"since\" = $__v0]->"),
            "first branch must qualify its map: {}",
            compiled.statement
        );
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e1\" IS \"KNOWS\" WHERE \"__pgq_e1\".\"since\" = $__v1]->"),
            "second branch must use a distinct qualified variable: {}",
            compiled.statement
        );
        assert!(
            !compiled
                .columns
                .iter()
                .any(|column| column.name.contains("__pgq_")),
            "the generated variables must not leak into the result columns: {:?}",
            compiled.columns
        );
    }

    #[test]
    fn duck_pgq_union_branches_each_qualify_anonymous_inline_maps() {
        let (arena, root) = union_with_anonymous_edge_maps();
        let compiled = SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
            .unwrap();
        assert!(
            compiled.statement.contains("UNION"),
            "expected a UNION statement: {}",
            compiled.statement
        );
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e0\" IS \"KNOWS\" WHERE \"__pgq_e0\".\"since\" = $__v0]->"),
            "first branch must qualify its map: {}",
            compiled.statement
        );
        assert!(
            compiled
                .statement
                .contains("-[\"__pgq_e1\" IS \"KNOWS\" WHERE \"__pgq_e1\".\"since\" = $__v1]->"),
            "second branch must use a distinct qualified variable: {}",
            compiled.statement
        );
    }
}
