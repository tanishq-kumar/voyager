//! 32-bit Integer Handle Memory Arena and AST node definitions.

use crate::error::{Error, Result};
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use std::fmt;

/// Lightweight 32-bit handle referencing an AST node inside [`QueryAstArena`].
///
/// Using a 32-bit index avoids 64-bit pointer indirection overhead,
/// prevents reference cycles, and guarantees cache-local contiguous packing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[repr(transparent)]
pub struct NodeHandle(pub u32);

impl NodeHandle {
    /// Sentinel null handle indicating no node or absent relationship.
    pub const NULL: Self = Self(u32::MAX);

    /// Checks whether this handle is the sentinel null handle.
    #[inline(always)]
    pub const fn is_null(self) -> bool {
        self.0 == u32::MAX
    }

    /// Returns the raw 32-bit integer offset.
    #[inline(always)]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

impl fmt::Display for NodeHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_null() {
            write!(f, "NodeHandle(NULL)")
        } else {
            write!(f, "NodeHandle(#{})", self.0)
        }
    }
}

/// Traversal direction for relationship edge patterns.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum Direction {
    /// Outgoing edge: `(a)-[r]->(b)`
    Outgoing,
    /// Incoming edge: `(a)<-[r]-(b)`
    Incoming,
    /// Undirected edge: `(a)-[r]-(b)`
    Undirected,
}

impl fmt::Display for Direction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Outgoing => write!(f, "->"),
            Self::Incoming => write!(f, "<-"),
            Self::Undirected => write!(f, "-"),
        }
    }
}

/// Path traversal search mode (ISO/IEC 39075:2024 GQL).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum PathMode {
    /// Standard / Default traversal without explicit path mode modifier.
    #[default]
    None,
    /// WALK traversal mode (allows repeated nodes and relationships).
    Walk,
    /// TRAIL traversal mode (allows repeated nodes, but forbids duplicate relationships).
    Trail,
    /// SIMPLE traversal mode (forbids repeated nodes, except when start and end nodes are identical).
    Simple,
    /// ACYCLIC traversal mode (strictly forbids repeated nodes and cycles).
    Acyclic,
}

impl PathMode {
    /// Returns the uppercase keyword string representation.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::None => "",
            Self::Walk => "WALK",
            Self::Trail => "TRAIL",
            Self::Simple => "SIMPLE",
            Self::Acyclic => "ACYCLIC",
        }
    }
}

impl fmt::Display for PathMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Unary operators for boolean negation, arithmetic inversion, and null checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum UnaryOp {
    /// Logical NOT (`NOT`)
    Not,
    /// Arithmetic negation (`-`)
    Neg,
    /// IS NULL check (`IS NULL`)
    IsNull,
    /// IS NOT NULL check (`IS NOT NULL`)
    IsNotNull,
}

impl fmt::Display for UnaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Not => write!(f, "NOT"),
            Self::Neg => write!(f, "-"),
            Self::IsNull => write!(f, "IS NULL"),
            Self::IsNotNull => write!(f, "IS NOT NULL"),
        }
    }
}

/// Binary operators for filters and arithmetic expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum BinaryOp {
    /// Equality (`=`)
    Eq,
    /// Inequality (`!=` or `<>`)
    Neq,
    /// Less than (`<`)
    Lt,
    /// Less than or equal (`<=`)
    Lte,
    /// Greater than (`>`)
    Gt,
    /// Greater than or equal (`>=`)
    Gte,
    /// Membership test (`IN`)
    In,
    /// Non-membership test (`NOT IN`)
    NotIn,
    /// String contains substring (`CONTAINS`)
    Contains,
    /// String starts with prefix (`STARTS WITH`)
    StartsWith,
    /// String ends with suffix (`ENDS WITH`)
    EndsWith,
    /// Regular expression match (`=~`)
    RegexMatch,
    /// Logical conjunction (`AND`)
    And,
    /// Logical disjunction (`OR`)
    Or,
    /// Logical exclusion (`XOR`)
    Xor,
    /// Addition (`+`)
    Add,
    /// String concatenation (`||`)
    Concat,
    /// Subtraction (`-`)
    Sub,
    /// Multiplication (`*`)
    Mul,
    /// Division (`/`)
    Div,
    /// Modulo / Remainder (`%`)
    Mod,
}

impl fmt::Display for BinaryOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Eq => write!(f, "="),
            Self::Neq => write!(f, "<>"),
            Self::Lt => write!(f, "<"),
            Self::Lte => write!(f, "<="),
            Self::Gt => write!(f, ">"),
            Self::Gte => write!(f, ">="),
            Self::In => write!(f, "IN"),
            Self::NotIn => write!(f, "NOT IN"),
            Self::Contains => write!(f, "CONTAINS"),
            Self::StartsWith => write!(f, "STARTS WITH"),
            Self::EndsWith => write!(f, "ENDS WITH"),
            Self::RegexMatch => write!(f, "=~"),
            Self::And => write!(f, "AND"),
            Self::Or => write!(f, "OR"),
            Self::Xor => write!(f, "XOR"),
            Self::Add => write!(f, "+"),
            Self::Concat => write!(f, "||"),
            Self::Sub => write!(f, "-"),
            Self::Mul => write!(f, "*"),
            Self::Div => write!(f, "/"),
            Self::Mod => write!(f, "%"),
        }
    }
}

/// Literal values representable in AST query nodes and parameter maps.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum LiteralValue {
    /// Null literal
    Null,
    /// Boolean literal (`true` / `false`)
    Bool(bool),
    /// 64-bit integer literal
    Int64(i64),
    /// 64-bit floating point literal
    Float64(f64),
    /// String literal
    String(String),
    /// Parameter placeholder (e.g. `$limit` or `:limit`)
    ParameterRef(String),
    /// Array/List of literal values
    List(Vec<LiteralValue>),
    /// Key-value property map literal
    Map(Vec<(String, LiteralValue)>),
}

impl fmt::Display for LiteralValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => write!(f, "null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int64(i) => write!(f, "{i}"),
            Self::Float64(fl) => write!(f, "{fl}"),
            Self::String(s) => write!(f, "'{}'", s.replace('\'', "\\'")),
            Self::ParameterRef(p) => write!(f, "{p}"),
            Self::List(l) => {
                write!(f, "[")?;
                for (i, item) in l.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{item}")?;
                }
                write!(f, "]")
            }
            Self::Map(m) => {
                write!(f, "{{")?;
                for (i, (k, v)) in m.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{k}: {v}")?;
                }
                write!(f, "}}")
            }
        }
    }
}

/// A pagination value for `SKIP`/`OFFSET` and `LIMIT`: a literal row count or a
/// query parameter that is bound at execution time.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum PaginationValue {
    /// Literal non-negative row count.
    Count(u64),
    /// Query parameter name without the leading `$`.
    Parameter(String),
}

impl fmt::Display for PaginationValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count(count) => write!(f, "{count}"),
            Self::Parameter(name) => write!(f, "${name}"),
        }
    }
}

/// Standard aggregation functions supported across graph query dialects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum AggregationFunc {
    /// Total count of elements: `COUNT(x)`
    Count,
    /// Distinct count of elements: `COUNT(DISTINCT x)`
    CountDistinct,
    /// Sum of numeric elements: `SUM(x)`
    Sum,
    /// Average of numeric elements: `AVG(x)`
    Avg,
    /// Minimum value: `MIN(x)`
    Min,
    /// Maximum value: `MAX(x)`
    Max,
    /// Collect elements into a list: `COLLECT(x)`
    Collect,
}

impl fmt::Display for AggregationFunc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Count => write!(f, "count"),
            Self::CountDistinct => write!(f, "count_distinct"),
            Self::Sum => write!(f, "sum"),
            Self::Avg => write!(f, "avg"),
            Self::Min => write!(f, "min"),
            Self::Max => write!(f, "max"),
            Self::Collect => write!(f, "collect"),
        }
    }
}

/// Execution mode for graph query statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum ExecutionMode {
    /// Standard query execution without plan inspection.
    #[default]
    Normal,
    /// Dry run plan explanation without query execution.
    Explain,
    /// Live query execution with runtime profiling metrics.
    Profile,
    /// Both plan explanation and runtime profiling metrics requested.
    ExplainAndProfile,
}

impl ExecutionMode {
    /// Combines the current mode with explain.
    #[inline]
    pub fn with_explain(self) -> Self {
        match self {
            Self::Normal => Self::Explain,
            Self::Explain => Self::Explain,
            Self::Profile | Self::ExplainAndProfile => Self::ExplainAndProfile,
        }
    }

    /// Combines the current mode with profile.
    #[inline]
    pub fn with_profile(self) -> Self {
        match self {
            Self::Normal => Self::Profile,
            Self::Profile => Self::Profile,
            Self::Explain | Self::ExplainAndProfile => Self::ExplainAndProfile,
        }
    }

    /// Returns the string representation.
    #[inline]
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Normal => "normal",
            Self::Explain => "explain",
            Self::Profile => "profile",
            Self::ExplainAndProfile => "explain_and_profile",
        }
    }
}

impl fmt::Display for ExecutionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Projection column item inside a RETURN or SELECT clause.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct ProjectionItem {
    /// Target expression handle to project
    pub expression: NodeHandle,
    /// Optional output column alias (e.g. `AS alias_name`)
    pub alias: Option<String>,
    /// Optional aggregation function applied to the expression
    pub aggregation: Option<AggregationFunc>,
}

impl ProjectionItem {
    /// Creates a direct projection item without alias or aggregation.
    pub const fn simple(expression: NodeHandle) -> Self {
        Self {
            expression,
            alias: None,
            aggregation: None,
        }
    }

    /// Creates an aliased projection item.
    pub fn aliased(expression: NodeHandle, alias: impl Into<String>) -> Self {
        Self {
            expression,
            alias: Some(alias.into()),
            aggregation: None,
        }
    }

    /// Creates an aggregated projection item with alias.
    pub fn aggregate(
        expression: NodeHandle,
        func: AggregationFunc,
        alias: Option<impl Into<String>>,
    ) -> Self {
        Self {
            expression,
            alias: alias.map(Into::into),
            aggregation: Some(func),
        }
    }
}

/// Typed label expression supporting boolean combinations and wildcards.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum LabelExpression {
    /// Single label name (e.g. `Person`)
    Label(String),
    /// Logical AND conjunction (e.g. `:Person & :Employee`)
    And(Box<LabelExpression>, Box<LabelExpression>),
    /// Logical OR disjunction (e.g. `:Teacher | :Student`)
    Or(Box<LabelExpression>, Box<LabelExpression>),
    /// Logical NOT negation (e.g. `!Bot`)
    Not(Box<LabelExpression>),
    /// Wildcard label matching any label (`%` or `*`)
    Wildcard,
}

impl LabelExpression {
    /// Checks if this label expression contains the specified label (case-insensitive or exact).
    pub fn contains_label(&self, target: &str) -> bool {
        match self {
            LabelExpression::Label(l) => l.eq_ignore_ascii_case(target),
            LabelExpression::And(a, b) | LabelExpression::Or(a, b) => {
                a.contains_label(target) || b.contains_label(target)
            }
            LabelExpression::Not(n) => n.contains_label(target),
            LabelExpression::Wildcard => false,
        }
    }
    /// Creates a single label expression.
    #[inline]
    pub fn label(name: impl Into<String>) -> Self {
        Self::Label(name.into())
    }

    /// Creates an AND conjunction of two label expressions.
    #[inline]
    pub fn and(left: Self, right: Self) -> Self {
        Self::And(Box::new(left), Box::new(right))
    }

    /// Creates an OR disjunction of two label expressions.
    #[inline]
    pub fn or(left: Self, right: Self) -> Self {
        Self::Or(Box::new(left), Box::new(right))
    }

    /// Creates a NOT negation of a label expression.
    #[inline]
    #[allow(clippy::should_implement_trait)]
    pub fn not(inner: Self) -> Self {
        Self::Not(Box::new(inner))
    }

    /// Creates a wildcard matching any label (`%` or `*`).
    #[inline]
    pub fn wildcard() -> Self {
        Self::Wildcard
    }

    /// Parses a string label expression into a typed [`LabelExpression`].
    pub fn parse(input: &str) -> std::result::Result<Self, String> {
        let tokens = tokenize_label_expr(input)?;
        if tokens.is_empty() {
            return Err("Empty label expression".to_string());
        }
        let mut pos = 0;
        let expr = parse_disjunction(&tokens, &mut pos)?;
        if pos < tokens.len() {
            return Err(format!(
                "Unexpected trailing tokens in label expression '{input}'"
            ));
        }
        Ok(expr)
    }

    /// Parses a label string with heuristic fallback.
    ///
    /// If parsing succeeds, returns the typed expression. If parsing encounters
    /// an error, gracefully falls back to a literal single label with the trimmed text.
    pub fn parse_heuristic(input: &str) -> Self {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Self::Wildcard;
        }
        Self::parse(trimmed).unwrap_or_else(|_| Self::Label(trimmed.to_string()))
    }

    /// Constructs a conjunction expression from an iterator of label strings.
    ///
    /// Empty iterators return `None`. Each string is parsed using [`Self::parse_heuristic`]
    /// and joined with `And`.
    pub fn from_labels<I, S>(labels: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut iter = labels.into_iter();
        let first = iter.next()?;
        let mut current = Self::parse_heuristic(first.as_ref());
        for next in iter {
            let next_expr = Self::parse_heuristic(next.as_ref());
            current = Self::and(current, next_expr);
        }
        Some(current)
    }

    /// Constructs a disjunction expression from an iterator of relationship types.
    ///
    /// Empty iterators return `None`. In Cypher and ISO GQL, multiple relationship types
    /// (e.g. `[:KNOWS|FOLLOWS]`) indicate alternatives (`Or`).
    pub fn from_edge_types<I, S>(edge_types: I) -> Option<Self>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut iter = edge_types.into_iter();
        let first = iter.next()?;
        let mut current = Self::parse_heuristic(first.as_ref());
        for next in iter {
            let next_expr = Self::parse_heuristic(next.as_ref());
            current = Self::or(current, next_expr);
        }
        Some(current)
    }

    /// Collects all concrete label names referenced within this expression in order of appearance.
    pub fn collect_labels(&self) -> Vec<String> {
        let mut result = Vec::new();
        self.collect_labels_into(&mut result);
        result
    }

    fn collect_labels_into(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => {
                if !acc.contains(s) {
                    acc.push(s.clone());
                }
            }
            Self::And(l, r) | Self::Or(l, r) => {
                l.collect_labels_into(acc);
                r.collect_labels_into(acc);
            }
            Self::Not(inner) => {
                inner.collect_labels_into(acc);
            }
            Self::Wildcard => {}
        }
    }

    /// Returns `true` if this expression is a pure conjunction of one or more simple labels.
    pub fn is_simple_conjunction(&self) -> bool {
        match self {
            Self::Label(_) => true,
            Self::And(l, r) => l.is_simple_conjunction() && r.is_simple_conjunction(),
            _ => false,
        }
    }

    /// Returns `true` if this expression is a pure disjunction of one or more simple labels.
    pub fn is_simple_disjunction(&self) -> bool {
        match self {
            Self::Label(_) => true,
            Self::Or(l, r) => l.is_simple_disjunction() && r.is_simple_disjunction(),
            _ => false,
        }
    }

    /// If this expression is a simple conjunction, returns the flat list of label names.
    pub fn to_conjunction_labels(&self) -> Option<Vec<String>> {
        if self.is_simple_conjunction() {
            let mut labels = Vec::new();
            self.collect_conjunction_labels(&mut labels);
            Some(labels)
        } else {
            None
        }
    }

    fn collect_conjunction_labels(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => acc.push(s.clone()),
            Self::And(l, r) => {
                l.collect_conjunction_labels(acc);
                r.collect_conjunction_labels(acc);
            }
            _ => {}
        }
    }

    /// If this expression is a simple disjunction, returns the flat list of label names.
    pub fn to_disjunction_labels(&self) -> Option<Vec<String>> {
        if self.is_simple_disjunction() {
            let mut labels = Vec::new();
            self.collect_disjunction_labels(&mut labels);
            Some(labels)
        } else {
            None
        }
    }

    fn collect_disjunction_labels(&self, acc: &mut Vec<String>) {
        match self {
            Self::Label(s) => acc.push(s.clone()),
            Self::Or(l, r) => {
                l.collect_disjunction_labels(acc);
                r.collect_disjunction_labels(acc);
            }
            _ => {}
        }
    }
}

impl fmt::Display for LabelExpression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Label(s) => write!(f, "{s}"),
            Self::Wildcard => write!(f, "%"),
            Self::Not(inner) => match &**inner {
                Self::And(_, _) | Self::Or(_, _) => write!(f, "!({inner})"),
                _ => write!(f, "!{inner}"),
            },
            Self::And(left, right) => {
                let left_str = match &**left {
                    Self::Or(_, _) => format!("({left})"),
                    _ => format!("{left}"),
                };
                let right_str = match &**right {
                    Self::Or(_, _) => format!("({right})"),
                    _ => format!("{right}"),
                };
                write!(f, "{left_str} & {right_str}")
            }
            Self::Or(left, right) => {
                write!(f, "{left} | {right}")
            }
        }
    }
}

impl std::ops::Not for LabelExpression {
    type Output = Self;

    #[inline]
    fn not(self) -> Self::Output {
        Self::Not(Box::new(self))
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
enum LabelToken {
    Ident(String),
    And,
    Or,
    Not,
    Wildcard,
    LParen,
    RParen,
}

fn tokenize_label_expr(input: &str) -> std::result::Result<Vec<LabelToken>, String> {
    let mut tokens = Vec::new();
    let mut chars = input.chars().peekable();

    while let Some(&ch) = chars.peek() {
        match ch {
            ' ' | '\t' | '\r' | '\n' | ':' => {
                chars.next();
            }
            '&' => {
                chars.next();
                tokens.push(LabelToken::And);
            }
            '|' => {
                chars.next();
                tokens.push(LabelToken::Or);
            }
            '!' => {
                chars.next();
                tokens.push(LabelToken::Not);
            }
            '%' | '*' => {
                chars.next();
                tokens.push(LabelToken::Wildcard);
            }
            '(' => {
                chars.next();
                tokens.push(LabelToken::LParen);
            }
            ')' => {
                chars.next();
                tokens.push(LabelToken::RParen);
            }
            '`' => {
                chars.next();
                let mut name = String::new();
                for c in chars.by_ref() {
                    if c == '`' {
                        break;
                    }
                    name.push(c);
                }
                tokens.push(LabelToken::Ident(name));
            }
            _ if ch.is_alphanumeric() || ch == '_' || ch == '-' => {
                let mut ident = String::new();
                while let Some(&c) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' || c == '-' {
                        ident.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                match ident.to_ascii_uppercase().as_str() {
                    "AND" => tokens.push(LabelToken::And),
                    "OR" => tokens.push(LabelToken::Or),
                    "NOT" => tokens.push(LabelToken::Not),
                    _ => tokens.push(LabelToken::Ident(ident)),
                }
            }
            _ => {
                return Err(format!("Unexpected character '{ch}' in label expression"));
            }
        }
    }

    Ok(tokens)
}

fn parse_disjunction(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    let mut left = parse_conjunction(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == LabelToken::Or {
        *pos += 1;
        let right = parse_conjunction(tokens, pos)?;
        left = LabelExpression::or(left, right);
    }
    Ok(left)
}

fn parse_conjunction(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    let mut left = parse_unary(tokens, pos)?;
    while *pos < tokens.len() && tokens[*pos] == LabelToken::And {
        *pos += 1;
        let right = parse_unary(tokens, pos)?;
        left = LabelExpression::and(left, right);
    }
    Ok(left)
}

fn parse_unary(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    if *pos < tokens.len() && tokens[*pos] == LabelToken::Not {
        *pos += 1;
        let inner = parse_unary(tokens, pos)?;
        return Ok(LabelExpression::not(inner));
    }
    parse_primary(tokens, pos)
}

fn parse_primary(
    tokens: &[LabelToken],
    pos: &mut usize,
) -> std::result::Result<LabelExpression, String> {
    if *pos >= tokens.len() {
        return Err("Unexpected end of label expression".to_string());
    }

    match &tokens[*pos] {
        LabelToken::Ident(name) => {
            let expr = LabelExpression::label(name.clone());
            *pos += 1;
            Ok(expr)
        }
        LabelToken::Wildcard => {
            *pos += 1;
            Ok(LabelExpression::wildcard())
        }
        LabelToken::LParen => {
            *pos += 1;
            let expr = parse_disjunction(tokens, pos)?;
            if *pos >= tokens.len() || tokens[*pos] != LabelToken::RParen {
                return Err("Unclosed parenthesis in label expression".to_string());
            }
            *pos += 1;
            Ok(expr)
        }
        other => Err(format!("Unexpected token {other:?} in label expression")),
    }
}

/// One ordered clause in a [`AstNode::QueryStatement`] pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum QueryClause {
    /// `LOAD CSV` clause handle.
    LoadCsv(NodeHandle),
    /// `UNWIND` clause handle.
    Unwind(NodeHandle),
    /// `MATCH` / `OPTIONAL MATCH` clause handle.
    Match(NodeHandle),
    /// Linear `LET` / `FILTER` statement handle.
    Linear(NodeHandle),
    /// Intermediate `WITH` projection handle.
    With(NodeHandle),
    /// Mutation clause handle (`CREATE`, `MERGE`, `SET`, `DELETE`, `REMOVE`).
    Mutation(NodeHandle),
    /// Final `RETURN` projection handle.
    Return(NodeHandle),
}

impl QueryClause {
    /// Returns the AST handle backing this pipeline clause.
    #[inline(always)]
    pub fn handle(self) -> NodeHandle {
        match self {
            Self::LoadCsv(handle)
            | Self::Unwind(handle)
            | Self::Match(handle)
            | Self::Linear(handle)
            | Self::With(handle)
            | Self::Mutation(handle)
            | Self::Return(handle) => handle,
        }
    }
}

/// The core Abstract Syntax Tree (AST) node enum.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub enum AstNode {
    /// Graph Node pattern: `(variable:Label1:Label2 { predicates })`
    NodePattern {
        /// Optional node variable / binding alias (e.g. `p` in `(p:Person)`)
        variable: Option<String>,
        /// Typed label expression associated with the vertex (e.g. `Person & Developer`)
        label_expression: Option<LabelExpression>,
        /// Inlined or attached predicate handles
        predicates: Vec<NodeHandle>,
    },
    /// Relationship pattern: `-[variable:TYPE1|TYPE2*min..max]->`
    EdgePattern {
        /// Optional edge variable alias (e.g. `r` in `-[r:KNOWS]->`)
        variable: Option<String>,
        /// Typed relationship label expression (e.g. `KNOWS | FOLLOWS`)
        label_expression: Option<LabelExpression>,
        /// Edge traversal direction
        direction: Direction,
        /// Minimum path hops for variable-length traversals (e.g. `1` in `*1..3`)
        min_hops: Option<u32>,
        /// Maximum path hops for variable-length traversals (e.g. `3` in `*1..3`)
        max_hops: Option<u32>,
        /// Inlined predicates on relationship properties
        predicates: Vec<NodeHandle>,
        /// Destination target node handle
        target_node: NodeHandle,
    },
    /// Connected path sequence starting at a node followed by 1..N edge patterns.
    PathChain {
        /// Optional path variable alias (e.g. `p` in `p = ...`)
        path_variable: Option<String>,
        /// Path traversal search mode (WALK, TRAIL, SIMPLE, ACYCLIC)
        path_mode: PathMode,
        /// Starting node handle
        start_node: NodeHandle,
        /// Sequence of connected edge pattern handles
        edges: Vec<NodeHandle>,
    },
    /// Binary expression (e.g. `left = right`, `age > 21`, `a + b`, `a AND b`).
    BinaryExpression {
        /// Left-hand operand handle
        left: NodeHandle,
        /// Operator
        op: BinaryOp,
        /// Right-hand operand handle
        right: NodeHandle,
    },
    /// Unary expression (e.g. `NOT p.active`, `-p.score`, `p.name IS NOT NULL`).
    UnaryExpression {
        /// Operator
        op: UnaryOp,
        /// Operand handle
        operand: NodeHandle,
    },
    /// Scalar, string, or temporal function call (e.g. `toLower(p.name)`, `coalesce(a, b)`, `datetime()`).
    FunctionCall {
        /// Function name (e.g. "toLower", "toUpper", "trim", "split", "coalesce", "size", "head", "tail", "datetime", "date.truncate", "duration")
        name: String,
        /// Arguments expression handles
        arguments: Vec<NodeHandle>,
    },
    /// Conditional CASE expression: `CASE [operand] WHEN w1 THEN t1 ... [ELSE e] END`.
    CaseExpression {
        /// Optional operand for simple case: `CASE p.status WHEN 'A' THEN 1 ...`
        operand: Option<NodeHandle>,
        /// List of `(WHEN condition, THEN result)` branches
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        /// Optional `ELSE default_expr` branch
        else_branch: Option<NodeHandle>,
    },
    /// List comprehension: `[x IN list WHERE x > 5 | x * 2]`.
    ListComprehension {
        /// Iteration variable name (e.g. "x")
        variable: String,
        /// Source list expression handle
        list_expression: NodeHandle,
        /// Optional WHERE filter predicate handle
        where_filter: Option<NodeHandle>,
        /// Optional mapping/projection expression handle
        map_expression: Option<NodeHandle>,
    },
    /// Pattern comprehension: `[(u)-[:FRIENDS_WITH]->(f) WHERE f.age > 20 | f.name]`.
    PatternComprehension {
        /// Path pattern handle (NodePattern or PathChain)
        path: NodeHandle,
        /// Optional WHERE filter predicate handle
        where_filter: Option<NodeHandle>,
        /// Projection expression handle
        projection: NodeHandle,
    },
    /// Existential subquery block: `EXISTS { MATCH (u)-[:POSTED]->(p) WHERE p.views > 100 }`.
    ExistsSubquery {
        /// Target subquery handle (PathChain, MatchClause, or QueryStatement)
        subquery: NodeHandle,
    },
    /// Scalar subquery count block: `COUNT { (u)-[:FOLLOWS]->() }`.
    CountSubquery {
        /// Target subquery handle (PathChain, MatchClause, or QueryStatement)
        subquery: NodeHandle,
    },
    /// Explicit list literal of expressions: `[expr1, expr2, ...]`.
    ListLiteral(Vec<NodeHandle>),
    /// Property access: `target.property_name` (e.g. `p.age`).
    PropertyAccess {
        /// Variable / Target handle
        target: NodeHandle,
        /// Property name string
        property: String,
    },
    /// Label predicate on a bound node or relationship: `i:TextNode` or `i:A:B`.
    ///
    /// Every listed label must be present, matching the conjunction meaning of
    /// the Cypher form `i:A:B`.
    LabelPredicate {
        /// Bound variable name (for example `i`).
        variable: String,
        /// Labels that must all be present; always non-empty.
        labels: Vec<String>,
    },
    /// Literal constant value or query parameter.
    Literal(LiteralValue),
    /// Named identifier reference (e.g. `p`, `director_name`).
    Identifier(String),
    /// Explicit named query parameter reference: `$batch`, `$user_id`.
    Parameter(String),
    /// UNWIND clause for batch unrolling: `UNWIND $batch AS row`.
    UnwindClause {
        /// Expression handle representing the batch list (Parameter / Literal / Identifier)
        expression: NodeHandle,
        /// Alias identifier name for each unrolled row (e.g. "row")
        alias: String,
    },
    /// Dedicated WHERE clause block.
    WhereClause {
        /// Root predicate expression handle
        root_predicate: NodeHandle,
    },
    /// MATCH pattern clause block.
    MatchClause {
        /// Whether this is an `OPTIONAL MATCH`
        optional: bool,
        /// Path pattern handles in this match clause
        paths: Vec<NodeHandle>,
        /// Optional WHERE filter attached directly to this match block
        where_clause: Option<NodeHandle>,
    },
    /// RETURN / COLUMNS projection clause.
    ReturnClause {
        /// Whether to return distinct results (`RETURN DISTINCT`)
        distinct: bool,
        /// Projected column items
        projections: Vec<ProjectionItem>,
        /// Order by clauses: `(expression_handle, is_ascending)`
        order_by: Vec<(NodeHandle, bool)>,
        /// Skip / Offset count or parameter
        skip: Option<PaginationValue>,
        /// Limit count or parameter
        limit: Option<PaginationValue>,
    },
    /// Database procedure / function call (e.g. `CALL apoc.path.subgraphNodes(...) YIELD node`).
    ProcedureCall {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Procedure namespace (e.g. `Some("apoc.path")`)
        namespace: Option<String>,
        /// Procedure name (e.g. `"subgraphNodes"`)
        procedure: String,
        /// Arguments expression handles
        arguments: Vec<NodeHandle>,
        /// Output yield items
        yield_items: Vec<String>,
    },
    /// CREATE mutation clause creating nodes or relationship paths: `CREATE (p:Person {name: 'Alice'})`.
    CreateClause {
        /// Patterns to create (NodePattern or PathChain handles)
        paths: Vec<NodeHandle>,
    },
    /// MERGE idempotent upsert clause: `MERGE (p:Person {id: $__v0}) ON CREATE SET ... ON MATCH SET ...`.
    MergeClause {
        /// Target pattern to match or create (NodePattern or PathChain handle)
        path: NodeHandle,
        /// Optional ON CREATE SET mutation handles
        on_create_set: Vec<NodeHandle>,
        /// Optional ON MATCH SET mutation handles
        on_match_set: Vec<NodeHandle>,
    },
    /// SET property mutation clause: `SET p.age = $__v0, p += $props`.
    SetClause {
        /// Mutation assignment expression handles (SetItem handles)
        items: Vec<NodeHandle>,
    },
    /// Property assignment or map merge item in a SET clause.
    SetItem {
        /// Target PropertyAccess or Variable handle
        target: NodeHandle,
        /// Assigned value or map expression handle
        value: NodeHandle,
        /// Whether this is a map merge assignment (`+=`)
        is_merge: bool,
    },
    /// Label addition in a SET clause: `SET n:Label1:Label2`.
    ///
    /// Emitted as a SET item so `MERGE ... ON CREATE SET n:Extra` can add labels
    /// only when the node is created.
    SetLabels {
        /// Bound node variable receiving the labels.
        variable: String,
        /// Labels to add; always non-empty.
        labels: Vec<String>,
    },
    /// DELETE node or relationship entity clause: `DELETE p` or `DETACH DELETE p`.
    DeleteClause {
        /// Whether to detach connecting relationships before deleting (`DETACH DELETE`)
        detach: bool,
        /// Variable / Identifier handles of entities to delete
        targets: Vec<NodeHandle>,
    },
    /// REMOVE property or label clause: `REMOVE p.age` or `REMOVE p:Inactive`.
    RemoveClause {
        /// Target handles to remove (PropertyAccess or Variable/Label handles)
        items: Vec<NodeHandle>,
    },
    /// LOAD CSV file ingestion clause: `LOAD CSV WITH HEADERS FROM 'file:///...' AS row`.
    LoadCsvClause {
        /// URL literal or parameter expression handle
        url: NodeHandle,
        /// Whether headers are present: `WITH HEADERS`
        with_headers: bool,
        /// Row variable alias (e.g. `row`)
        alias: String,
    },
    /// WITH intermediate pipeline projection clause: `WITH p, count(m) AS cnt WHERE cnt > 5`.
    WithClause {
        /// Whether distinct: `WITH DISTINCT ...`
        distinct: bool,
        /// Projected column items
        projections: Vec<ProjectionItem>,
        /// Order by clauses: `(expression_handle, is_ascending)`
        order_by: Vec<(NodeHandle, bool)>,
        /// Skip / Offset count or parameter
        skip: Option<PaginationValue>,
        /// Limit count or parameter
        limit: Option<PaginationValue>,
        /// Optional WHERE filter attached directly to this WITH clause
        where_clause: Option<NodeHandle>,
    },
    /// LET linear computed variable assignment statement: `LET var = expression`.
    LetClause {
        /// Target computed variable alias name
        variable: String,
        /// Expression handle
        expression: NodeHandle,
    },
    /// FILTER standalone linear record filter statement: `FILTER predicate`.
    FilterClause {
        /// Filter predicate expression handle
        predicate: NodeHandle,
    },
    /// Complete graph query statement with clauses in emission order.
    QueryStatement {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Ordered clause pipeline (LOAD CSV, UNWIND, MATCH, linear statements,
        /// WITH, mutations, and RETURN).
        clauses: Vec<QueryClause>,
    },
    /// Set combination of two or more query branches: `q1 UNION [ALL] q2 ...`.
    UnionStatement {
        /// Execution mode (Normal, Explain, Profile, ExplainAndProfile)
        execution_mode: ExecutionMode,
        /// Two or more branch handles (`QueryStatement` or nested `UnionStatement`).
        queries: Vec<NodeHandle>,
        /// `true` for `UNION ALL`, `false` for `UNION` (distinct).
        all: bool,
        /// Optional whole-union `ORDER BY` entries: `(expression_handle, is_ascending)`.
        order_by: Vec<(NodeHandle, bool)>,
        /// Optional whole-union `SKIP` / `OFFSET`.
        skip: Option<PaginationValue>,
        /// Optional whole-union `LIMIT`.
        limit: Option<PaginationValue>,
    },
}

impl AstNode {
    /// Returns the ordered clause pipeline when this node is a `QueryStatement`.
    #[inline(always)]
    pub fn query_clauses(&self) -> Option<&[QueryClause]> {
        match self {
            Self::QueryStatement { clauses, .. } => Some(clauses),
            _ => None,
        }
    }

    /// Returns the handle of the first `LOAD CSV` clause in this statement's
    /// pipeline, or `None` when the pipeline has no `LOAD CSV` clause.
    ///
    /// A validated [`AstNode::QueryStatement`] has at most one `LOAD CSV`, so
    /// "first" is also "the only" one; scope validation rejects a second.
    pub fn query_load_csv(&self) -> Option<NodeHandle> {
        self.query_clauses()?
            .iter()
            .find_map(|clause| match clause {
                QueryClause::LoadCsv(handle) => Some(*handle),
                _ => None,
            })
    }

    /// Iterates over the handles of pipeline clauses accepted by `predicate`,
    /// in pipeline order, without allocating.
    ///
    /// Returns an empty iterator when this node is not a `QueryStatement`.
    pub fn query_clause_handles<'a>(
        &'a self,
        predicate: impl Fn(&QueryClause) -> bool + 'a,
    ) -> impl Iterator<Item = NodeHandle> + 'a {
        self.query_clauses()
            .into_iter()
            .flatten()
            .filter(move |clause| predicate(clause))
            .map(|clause| clause.handle())
    }

    /// Iterates over all `UNWIND` handles in pipeline order.
    pub fn query_unwinds(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Unwind(_)))
    }

    /// Iterates over all `MATCH` handles in pipeline order.
    pub fn query_matches(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Match(_)))
    }

    /// Iterates over all linear `LET` / `FILTER` handles in pipeline order.
    pub fn query_linear_clauses(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Linear(_)))
    }

    /// Iterates over all `WITH` handles in pipeline order.
    pub fn query_with_clauses(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::With(_)))
    }

    /// Iterates over all mutation handles in pipeline order.
    pub fn query_mutations(&self) -> impl Iterator<Item = NodeHandle> + '_ {
        self.query_clause_handles(|clause| matches!(clause, QueryClause::Mutation(_)))
    }

    /// Returns the handle of the first `RETURN` clause in this statement's
    /// pipeline, or `None` when the pipeline has no `RETURN` clause.
    ///
    /// A validated [`AstNode::QueryStatement`] has at most one `RETURN`, so
    /// "first" is also "the only" one and it is the final clause; scope
    /// validation rejects a second.
    pub fn query_return_clause(&self) -> Option<NodeHandle> {
        self.query_clauses()?
            .iter()
            .find_map(|clause| match clause {
                QueryClause::Return(handle) => Some(*handle),
                _ => None,
            })
    }
}

/// Procedure-name prefixes known to write to the graph or schema.
///
/// Unknown procedures are deliberately not blocked client-side; wire-level read-only
/// enforcement remains the backstop for them.
const MUTATING_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.create.",
    "apoc.merge.",
    "apoc.refactor.",
    "apoc.periodic.commit",
    "apoc.periodic.countdown",
    "apoc.periodic.iterate",
    "apoc.periodic.repeat",
    "apoc.periodic.submit",
    "apoc.nodes.create",
    "apoc.nodes.delete",
    "apoc.schema.assert",
    "apoc.cypher.doit",
    "apoc.cypher.runwrite",
    "apoc.cypher.runmanywrite",
    "apoc.trigger.add",
    "apoc.trigger.drop",
    "apoc.trigger.install",
    "apoc.trigger.remove",
    "apoc.trigger.start",
    "apoc.trigger.stop",
    "apoc.import.",
    "db.create",
    "db.index.fulltext.create",
    "db.index.fulltext.drop",
    "db.index.vector.create",
    "db.index.vector.drop",
    "db.idx.fulltext.create",
    "db.idx.fulltext.drop",
    "db.idx.vector.create",
    "db.idx.vector.drop",
    "db.constraint.create",
    "db.constraint.drop",
    "db.constraints.create",
    "db.constraints.drop",
];

/// Procedure-name prefixes treated as destructive for protected sessions.
const DESTRUCTIVE_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.periodic.commit",
    "apoc.periodic.countdown",
    "apoc.periodic.iterate",
    "apoc.periodic.repeat",
    "apoc.periodic.submit",
    "apoc.cypher.doit",
    "apoc.cypher.runwrite",
    "apoc.cypher.runmanywrite",
    "apoc.refactor.delete",
    "apoc.refactor.merge",
    "apoc.nodes.delete",
];

fn procedure_full_name(namespace: Option<&str>, procedure: &str) -> String {
    match namespace {
        Some(namespace) if !namespace.is_empty() => format!("{namespace}.{procedure}"),
        _ => procedure.to_string(),
    }
}

fn procedure_last_segment(full: &str) -> &str {
    full.rsplit('.').next().unwrap_or(full)
}

/// Returns `true` when a procedure call is known to mutate graph data or schema.
pub(crate) fn procedure_is_mutating(namespace: Option<&str>, procedure: &str) -> bool {
    let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
    if MUTATING_PROCEDURE_PREFIXES
        .iter()
        .any(|prefix| full.starts_with(prefix))
    {
        return true;
    }
    if full.ends_with(".write") || full.ends_with(".mutate") {
        return true;
    }
    let last = procedure_last_segment(&full);
    last.starts_with("write")
        || last.starts_with("mutate")
        || last.starts_with("create")
        || last.starts_with("update")
        || last.starts_with("insert")
        || last.starts_with("delete")
        || last.starts_with("detach")
        || last.starts_with("drop")
        || last.starts_with("remove")
        || last.starts_with("purge")
        || last.starts_with("merge")
        || last.starts_with("set")
}

/// Returns `true` when a procedure call is known to destroy data or schema.
pub(crate) fn procedure_is_destructive(namespace: Option<&str>, procedure: &str) -> bool {
    let full = procedure_full_name(namespace, procedure).to_ascii_lowercase();
    if DESTRUCTIVE_PROCEDURE_PREFIXES
        .iter()
        .any(|prefix| full.starts_with(prefix))
    {
        return true;
    }
    let last = procedure_last_segment(&full);
    full.contains(".drop")
        || last.starts_with("delete")
        || last.starts_with("detach")
        || last.starts_with("drop")
        || last.starts_with("remove")
        || last.starts_with("purge")
}

/// Lexical mutation classification for a raw statement string.
///
/// This is the classifier used for bulk plans, whose statements are plain text
/// rather than a built AST. It skips string literals, identifiers and comments
/// before looking for mutating clauses and procedure calls, so text such as a
/// property value containing `DELETE` does not count.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementMutationInfo {
    /// Whether the statement contains a known mutating clause or procedure.
    pub contains_mutation: bool,
    /// Whether the statement contains a known destructive clause or procedure.
    pub contains_destructive_mutation: bool,
    /// Canonical keyword of the first mutating clause, if any.
    pub mutation_clause: Option<&'static str>,
    /// Canonical keyword of the first destructive clause, if any.
    pub destructive_clause: Option<&'static str>,
    /// Whether at least one known statement or procedure keyword was found.
    ///
    /// `false` means the mutation status could not be determined from the text.
    pub recognized: bool,
}

/// Target query syntax rules used when lexing raw statements for governance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GovernanceSyntax {
    /// PostgreSQL / Apache AGE outer SQL (`standard_conforming_strings = on`;
    /// `cypher()` dollar-quoted bodies are still classified as Cypher).
    Sql,
    /// Cypher engines (Neo4j, Memgraph, FalkorDB) and AGE `cypher()` bodies.
    Cypher,
    /// Target dialect is unknown: run both SQL and Cypher rules and block if either
    /// detects a destructive mutation or cannot classify the statement.
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LexDialect {
    Sql,
    Cypher,
}

fn is_statement_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn is_sql_ident_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_' || ch == '$'
}

fn is_sql_dollar_tag_start(ch: char) -> bool {
    ch.is_alphabetic() || ch == '_'
}

fn is_sql_dollar_tag_cont(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Skips a single- or double-quoted SQL token under `standard_conforming_strings = on`.
///
/// `\` is literal in plain `'...'`, `"..."`, `U&'...'`, and `U&"..."` tokens; only
/// doubled quotes escape the delimiter. Backslash escapes apply only in `E'...'` / `e'...'`.
/// Returns `None` if the token is unterminated.
fn skip_sql_quoted(chars: &[char], index: usize) -> Option<usize> {
    let ch = chars[index];
    if (ch == 'E' || ch == 'e')
        && chars.get(index + 1) == Some(&'\'')
        && (index == 0 || !is_sql_ident_char(chars[index - 1]))
    {
        let mut cursor = index + 2;
        while cursor < chars.len() {
            match chars[cursor] {
                '\\' => {
                    if cursor + 1 >= chars.len() {
                        return None;
                    }
                    cursor += 2;
                }
                '\'' => {
                    if chars.get(cursor + 1) == Some(&'\'') {
                        cursor += 2;
                    } else {
                        return Some(cursor + 1);
                    }
                }
                _ => cursor += 1,
            }
        }
        return None;
    }

    let (quote, mut cursor) = if (ch == 'U' || ch == 'u')
        && chars.get(index + 1) == Some(&'&')
        && matches!(chars.get(index + 2), Some('\'' | '"'))
        && (index == 0 || !is_sql_ident_char(chars[index - 1]))
    {
        (chars[index + 2], index + 3)
    } else if ch == '\'' || ch == '"' {
        (ch, index + 1)
    } else {
        return None;
    };

    while cursor < chars.len() {
        if chars[cursor] == quote {
            if chars.get(cursor + 1) == Some(&quote) {
                cursor += 2;
            } else {
                return Some(cursor + 1);
            }
        } else {
            cursor += 1;
        }
    }
    None
}

fn starts_sql_quoted(chars: &[char], index: usize) -> bool {
    let ch = chars[index];
    if ch == '\'' || ch == '"' {
        return true;
    }
    if (ch == 'E' || ch == 'e')
        && chars.get(index + 1) == Some(&'\'')
        && (index == 0 || !is_sql_ident_char(chars[index - 1]))
    {
        return true;
    }
    (ch == 'U' || ch == 'u')
        && chars.get(index + 1) == Some(&'&')
        && matches!(chars.get(index + 2), Some('\'' | '"'))
        && (index == 0 || !is_sql_ident_char(chars[index - 1]))
}

/// Skips a Cypher quoted literal (`'...'` / `"..."` with `\` escapes) or backtick
/// identifier (`` `...` `` with `` `` `` escapes). Returns `None` if unterminated.
fn skip_cypher_quoted(chars: &[char], index: usize) -> Option<usize> {
    let quote = chars[index];
    let mut cursor = index + 1;
    if quote == '`' {
        while cursor < chars.len() {
            if chars[cursor] == '`' {
                if chars.get(cursor + 1) == Some(&'`') {
                    cursor += 2;
                } else {
                    return Some(cursor + 1);
                }
            } else {
                cursor += 1;
            }
        }
        return None;
    }
    if quote != '\'' && quote != '"' {
        return None;
    }
    while cursor < chars.len() {
        match chars[cursor] {
            '\\' => {
                if cursor + 1 >= chars.len() {
                    return None;
                }
                cursor += 2;
            }
            ch if ch == quote => return Some(cursor + 1),
            _ => cursor += 1,
        }
    }
    None
}

/// Returns `(body_start, body_end, past_end, terminated)` for a PostgreSQL dollar-quoted
/// string starting at `index`, or `None` when `$` continues an identifier (such as `x$$`)
/// or starts a parameter (such as `$1`).
fn sql_dollar_quote_bounds(chars: &[char], index: usize) -> Option<(usize, usize, usize, bool)> {
    if chars.get(index) != Some(&'$') {
        return None;
    }
    if index > 0 && is_sql_ident_char(chars[index - 1]) {
        return None;
    }
    let mut tag_end = index + 1;
    if tag_end >= chars.len() {
        return None;
    }
    if chars[tag_end] != '$' {
        if !is_sql_dollar_tag_start(chars[tag_end]) {
            return None;
        }
        tag_end += 1;
        while tag_end < chars.len() && is_sql_dollar_tag_cont(chars[tag_end]) {
            tag_end += 1;
        }
        if tag_end >= chars.len() || chars[tag_end] != '$' {
            return None;
        }
    }
    let delimiter_len = tag_end - index + 1;
    let body_start = tag_end + 1;
    let mut cursor = body_start;
    while cursor + delimiter_len <= chars.len() {
        if chars[cursor..cursor + delimiter_len] == chars[index..=tag_end] {
            return Some((body_start, cursor, cursor + delimiter_len, true));
        }
        cursor += 1;
    }
    Some((body_start, chars.len(), chars.len(), false))
}

fn skip_block_comment(chars: &[char], index: usize, nested_allowed: bool) -> Option<(usize, bool)> {
    let mut depth = 1usize;
    let mut saw_nested = false;
    let mut cursor = index + 2;
    while cursor < chars.len() {
        if nested_allowed
            && chars[cursor] == '/'
            && cursor + 1 < chars.len()
            && chars[cursor + 1] == '*'
        {
            saw_nested = true;
            depth += 1;
            cursor += 2;
        } else if chars[cursor] == '*' && cursor + 1 < chars.len() && chars[cursor + 1] == '/' {
            depth -= 1;
            cursor += 2;
            if depth == 0 {
                return Some((cursor, saw_nested));
            }
        } else {
            cursor += 1;
        }
    }
    None
}

/// Replaces comments, quoted tokens and (for SQL) dollar-quoted bodies with spaces
/// according to `dialect`. Returns `None` on unterminated strings, comments, or dollar quotes.
fn sanitize_statement_for_dialect(statement: &str, dialect: LexDialect) -> Option<String> {
    let chars: Vec<char> = statement.chars().collect();
    let mut out = String::with_capacity(chars.len());
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        match dialect {
            LexDialect::Sql => {
                if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
                    let start = index;
                    index += 2;
                    while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                        index += 1;
                    }
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
                if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
                    let start = index;
                    let (next, _) = skip_block_comment(&chars, index, true)?;
                    index = next;
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
                if starts_sql_quoted(&chars, index) {
                    let start = index;
                    let next = skip_sql_quoted(&chars, index)?;
                    index = next;
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
                if ch == '$'
                    && let Some((_, _, past_end, terminated)) =
                        sql_dollar_quote_bounds(&chars, index)
                {
                    if !terminated {
                        return None;
                    }
                    let start = index;
                    index = past_end;
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
            }
            LexDialect::Cypher => {
                if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '/' {
                    let start = index;
                    index += 2;
                    while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                        index += 1;
                    }
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
                if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
                    let start = index;
                    let (next, _) = skip_block_comment(&chars, index, false)?;
                    index = next;
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
                if ch == '\'' || ch == '"' || ch == '`' {
                    let start = index;
                    let next = skip_cypher_quoted(&chars, index)?;
                    index = next;
                    out.extend(chars[start..index].iter().map(|_| ' '));
                    continue;
                }
            }
        }
        out.push(ch);
        index += 1;
    }
    Some(out)
}

/// Clause keywords that can never name a procedure after `CALL`.
const PROCEDURE_CLAUSE_KEYWORDS: &[&str] = &[
    "ALTER", "AS", "CALL", "CREATE", "DELETE", "DETACH", "DROP", "FINISH", "FOREACH", "INSERT",
    "LIMIT", "LOAD", "MATCH", "MERGE", "OPTIONAL", "ORDER", "REMOVE", "RETURN", "SET", "SHOW",
    "SKIP", "TRUNCATE", "UNION", "UNWIND", "UPDATE", "UPSERT", "USE", "WHERE", "WITH", "YIELD",
];

fn is_procedure_clause_keyword(word: &str) -> bool {
    PROCEDURE_CLAUSE_KEYWORDS.contains(&word.to_ascii_uppercase().as_str())
}

fn parse_statement_procedure(chars: &[char], mut index: usize) -> (String, usize) {
    let clause_index = index;
    let mut name = String::new();
    loop {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        if start == index {
            return (name, index);
        }
        let segment: String = chars[start..index].iter().collect();
        if name.is_empty() && is_procedure_clause_keyword(&segment) {
            return (String::new(), clause_index);
        }
        if !name.is_empty() {
            name.push('.');
        }
        name.push_str(&segment);
        let mut next = index;
        while next < chars.len() && chars[next].is_whitespace() {
            next += 1;
        }
        if next < chars.len() && chars[next] == '.' {
            index = next + 1;
        } else {
            return (name, next);
        }
    }
}

fn next_statement_word(chars: &[char], mut index: usize) -> (String, usize) {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    let start = index;
    while index < chars.len() && is_statement_word_char(chars[index]) {
        index += 1;
    }
    (
        chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase(),
        index,
    )
}

fn is_set_clause_terminator(word: &str) -> bool {
    matches!(
        word,
        "MATCH"
            | "OPTIONAL"
            | "WHERE"
            | "WITH"
            | "RETURN"
            | "UNWIND"
            | "CREATE"
            | "MERGE"
            | "ON"
            | "SET"
            | "DELETE"
            | "DETACH"
            | "REMOVE"
            | "CALL"
            | "FOREACH"
            | "UNION"
            | "YIELD"
            | "ORDER"
            | "SKIP"
            | "LIMIT"
            | "LOAD"
            | "FINISH"
            | "USE"
            | "LET"
            | "FILTER"
            | "FOR"
            | "FROM"
            | "INTO"
            | "VALUES"
            | "RETURNING"
    )
}

fn trim_chars(chars: &[char]) -> &[char] {
    let mut first = 0usize;
    let mut last = chars.len();
    while first < last && chars[first].is_whitespace() {
        first += 1;
    }
    while last > first && chars[last - 1].is_whitespace() {
        last -= 1;
    }
    &chars[first..last]
}

fn strip_outer_parens(rhs: &[char]) -> &[char] {
    let mut value = trim_chars(rhs);
    loop {
        if value.len() < 2 || value[0] != '(' || value[value.len() - 1] != ')' {
            return value;
        }
        // Only unwrap parens that pair with each other across the whole value.
        let mut depth = 0usize;
        let mut wraps_all = true;
        for (offset, ch) in value.iter().enumerate() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 && offset + 1 < value.len() {
                        wraps_all = false;
                        break;
                    }
                }
                _ => {}
            }
        }
        if !wraps_all {
            return value;
        }
        value = trim_chars(&value[1..value.len() - 1]);
    }
}

/// Splits `chars` on `separator` at the top level, ignoring separators nested in
/// parentheses, brackets, braces, or quoted strings.
fn split_top_level_chars(chars: &[char], separator: char) -> Vec<&[char]> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\'' || ch == '"' || ch == '`' {
            if let Some(next) = skip_cypher_quoted(chars, index) {
                index = next;
                continue;
            }
            break;
        }
        match ch {
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            _ if ch == separator && paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&chars[start..index]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    parts.push(&chars[start..]);
    parts
}

fn find_top_level_colon(chars: &[char]) -> Option<usize> {
    let mut index = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\'' || ch == '"' || ch == '`' {
            if let Some(next) = skip_cypher_quoted(chars, index) {
                index = next;
                continue;
            }
            return None;
        }
        match ch {
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            ':' if paren == 0 && bracket == 0 && brace == 0 => return Some(index),
            _ => {}
        }
        index += 1;
    }
    None
}

fn is_numeric_literal(chars: &[char]) -> bool {
    let mut index = 0usize;
    let mut digits = 0usize;
    while index < chars.len() && chars[index].is_ascii_digit() {
        digits += 1;
        index += 1;
    }
    if index < chars.len() && chars[index] == '.' {
        index += 1;
        while index < chars.len() && chars[index].is_ascii_digit() {
            digits += 1;
            index += 1;
        }
    }
    if digits == 0 {
        return false;
    }
    if index < chars.len() && (chars[index] == 'e' || chars[index] == 'E') {
        index += 1;
        if index < chars.len() && (chars[index] == '+' || chars[index] == '-') {
            index += 1;
        }
        let mut exponent_digits = 0usize;
        while index < chars.len() && chars[index].is_ascii_digit() {
            exponent_digits += 1;
            index += 1;
        }
        if exponent_digits == 0 {
            return false;
        }
    }
    index == chars.len()
}

/// Returns `true` when `value` is a literal that cannot evaluate to `NULL`.
///
/// The sanitizer replaces quoted strings with spaces, so an empty token is a
/// non-null string literal. Parameters, identifiers, function calls, and any
/// other expression are not literals and may evaluate to `NULL`, so they are
/// treated as destructive.
fn is_non_null_literal(value: &[char]) -> bool {
    let value = trim_chars(value);
    if value.is_empty() {
        return true;
    }
    let word: String = value.iter().collect();
    if word.eq_ignore_ascii_case("NULL") {
        return false;
    }
    if word.eq_ignore_ascii_case("TRUE") || word.eq_ignore_ascii_case("FALSE") {
        return true;
    }
    match value[0] {
        '[' => {
            if value[value.len() - 1] != ']' {
                return false;
            }
            let inner = &value[1..value.len() - 1];
            split_top_level_chars(inner, ',')
                .iter()
                .all(|part| is_non_null_literal(part))
        }
        '{' => {
            if value[value.len() - 1] != '}' {
                return false;
            }
            let inner = trim_chars(&value[1..value.len() - 1]);
            if inner.is_empty() {
                return true;
            }
            split_top_level_chars(inner, ',').iter().all(|entry| {
                let entry = trim_chars(entry);
                let Some(colon) = find_top_level_colon(entry) else {
                    return false;
                };
                is_non_null_literal(&entry[colon + 1..])
            })
        }
        '-' | '+' => is_numeric_literal(trim_chars(&value[1..])),
        _ => is_numeric_literal(value),
    }
}

fn set_map_merge_is_destructive(rhs: &[char]) -> bool {
    let value = strip_outer_parens(rhs);
    if value.first() != Some(&'{') || value.last() != Some(&'}') {
        return true;
    }
    !is_non_null_literal(value)
}

fn set_item_is_destructive(item: &[char], allow_entity_replace: bool) -> bool {
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut i = 0usize;
    let mut eq_pos: Option<usize> = None;
    let mut merge_plus_pos: Option<usize> = None;

    while i < item.len() {
        match item[i] {
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '[' => bracket += 1,
            ']' => bracket = bracket.saturating_sub(1),
            '{' => brace += 1,
            '}' => brace = brace.saturating_sub(1),
            '+' if paren == 0 && bracket == 0 && brace == 0 && item.get(i + 1) == Some(&'=') => {
                merge_plus_pos = Some(i);
                eq_pos = Some(i + 1);
                break;
            }
            ':' if paren == 0 && bracket == 0 && brace == 0 => {
                // `SET n:Label` only adds labels.
                return false;
            }
            '=' if paren == 0 && bracket == 0 && brace == 0 => {
                eq_pos = Some(i);
                break;
            }
            _ => {}
        }
        i += 1;
    }

    let Some(eq) = eq_pos else {
        return false;
    };
    if let Some(plus) = merge_plus_pos {
        let lhs = &item[..plus];
        if lhs.iter().any(|&c| c == '.' || c == '[') {
            // `+=` on a property or element target has no portable merge meaning.
            return true;
        }
        return set_map_merge_is_destructive(&item[eq + 1..]);
    }
    let lhs = &item[..eq];
    let rhs = &item[eq + 1..];
    let has_property_target = lhs.iter().any(|&c| c == '.' || c == '[');
    if has_property_target {
        return !is_non_null_literal(rhs);
    }
    allow_entity_replace
}

/// Scans a sanitized `SET` clause starting right after `SET`, returning whether any
/// assignment item erases properties (`SET x.p = null`) or replaces an entity (`SET n = ...`).
fn scan_set_clause_destructive(
    chars: &[char],
    start: usize,
    allow_entity_replace: bool,
) -> (bool, usize) {
    let mut index = start;
    let mut item_start = start;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut destructive = false;

    while index < chars.len() {
        let ch = chars[index];
        match ch {
            '(' => {
                paren += 1;
                index += 1;
            }
            ')' => {
                if paren == 0 {
                    if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                paren -= 1;
                index += 1;
            }
            '[' => {
                bracket += 1;
                index += 1;
            }
            ']' => {
                bracket = bracket.saturating_sub(1);
                index += 1;
            }
            '{' => {
                brace += 1;
                index += 1;
            }
            '}' => {
                if brace == 0 {
                    if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                        destructive = true;
                    }
                    return (destructive, index);
                }
                brace -= 1;
                index += 1;
            }
            ';' if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                    destructive = true;
                }
                return (destructive, index);
            }
            ',' if paren == 0 && bracket == 0 && brace == 0 => {
                if set_item_is_destructive(&chars[item_start..index], allow_entity_replace) {
                    destructive = true;
                }
                index += 1;
                item_start = index;
            }
            _ if paren == 0 && bracket == 0 && brace == 0 && is_statement_word_char(ch) => {
                let word_start = index;
                let mut word_end = index;
                while word_end < chars.len() && is_statement_word_char(chars[word_end]) {
                    word_end += 1;
                }
                let word: String = chars[word_start..word_end]
                    .iter()
                    .collect::<String>()
                    .to_ascii_uppercase();
                let call_is_assignment_target =
                    word == "CALL" && set_word_is_assignment_target(chars, word_end);
                if is_set_clause_terminator(&word) && !call_is_assignment_target {
                    if set_item_is_destructive(&chars[item_start..word_start], allow_entity_replace)
                    {
                        destructive = true;
                    }
                    return (destructive, word_start);
                }
                index = word_end;
            }
            _ => {
                index += 1;
            }
        }
    }

    if set_item_is_destructive(&chars[item_start..chars.len()], allow_entity_replace) {
        destructive = true;
    }
    (destructive, chars.len())
}

/// Returns `true` when the `SET` word that ends at `index` is an assignment
/// target rather than the start of the next clause: it is followed by `.`, `=`,
/// or `+=`.
fn set_word_is_assignment_target(chars: &[char], mut index: usize) -> bool {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    match chars.get(index) {
        Some('.') | Some('=') => true,
        Some('+') => chars.get(index + 1) == Some(&'='),
        _ => false,
    }
}

/// Returns the leading clause of the first data-modifying SQL CTE body.
///
/// SQL data-modifying CTEs look like `WITH name AS (UPDATE ...) SELECT ...`; the
/// leading `WITH` would otherwise hide the mutation from the statement-leading
/// check. `AS MATERIALIZED (...)` and `AS NOT MATERIALIZED (...)` are accepted.
fn sql_data_modifying_cte_clause(chars: &[char]) -> Option<&'static str> {
    let mut index = 0usize;
    while index < chars.len() {
        if !is_statement_word_char(chars[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        let word: String = chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        if word != "AS" {
            continue;
        }
        let mut open = index;
        while open < chars.len() && chars[open].is_whitespace() {
            open += 1;
        }
        let (modifier, after_modifier) = next_statement_word(chars, open);
        if modifier == "MATERIALIZED" {
            open = after_modifier;
            while open < chars.len() && chars[open].is_whitespace() {
                open += 1;
            }
        } else if modifier == "NOT" {
            let (second, after_not) = next_statement_word(chars, after_modifier);
            if second != "MATERIALIZED" {
                continue;
            }
            open = after_not;
            while open < chars.len() && chars[open].is_whitespace() {
                open += 1;
            }
        }
        if chars.get(open) != Some(&'(') {
            continue;
        }
        let (body, _) = next_statement_word(chars, open + 1);
        match body.as_str() {
            "UPDATE" => return Some("UPDATE"),
            "DELETE" => return Some("DELETE"),
            "MERGE" => return Some("MERGE"),
            _ => {}
        }
    }
    None
}

/// Returns `true` for an `INSERT ... ON CONFLICT ... DO UPDATE` statement.
fn sql_insert_on_conflict_do_update(chars: &[char]) -> bool {
    let mut index = 0usize;
    let mut saw_on_conflict = false;
    let mut saw_do = false;
    while index < chars.len() {
        if !is_statement_word_char(chars[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        let word: String = chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        if word == "ON" {
            let (next_word, after) = next_statement_word(chars, index);
            if next_word == "CONFLICT" {
                saw_on_conflict = true;
                index = after;
                continue;
            }
        }
        if saw_on_conflict && word == "DO" {
            saw_do = true;
        } else if saw_do && word == "UPDATE" {
            return true;
        }
    }
    false
}

fn classify_sanitized_mutations(
    sanitized: &str,
    allow_entity_replace: bool,
) -> StatementMutationInfo {
    let chars: Vec<char> = sanitized.chars().collect();
    let mut index = 0usize;
    let mut recognized = false;
    let mut mutation_clause: Option<&'static str> = None;
    let mut destructive_clause: Option<&'static str> = None;

    while index < chars.len() {
        let ch = chars[index];
        if !is_statement_word_char(ch) {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        let word: String = chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        match word.as_str() {
            "CALL" => {
                recognized = true;
                if let Some((procedure, next)) = parse_statement_detach_procedure(&chars, index) {
                    // `DETACH` is a clause keyword, but the earlier classifier read
                    // a `call` followed by `DETACH` as a call to a procedure named
                    // `DETACH` and reported it as destructive. Keep that verdict for
                    // this spelling.
                    if procedure_is_mutating(None, &procedure) && mutation_clause.is_none() {
                        mutation_clause = Some("CALL");
                    }
                    if procedure_is_destructive(None, &procedure) && destructive_clause.is_none() {
                        destructive_clause = Some("CALL");
                    }
                    // A dotted `DETACH.<name>` was two tokens to the earlier
                    // classifier: it read the leading `DETACH` as a mutating
                    // clause and reported the statement as mutating even when the
                    // rest of the name is not a mutating procedure. Keep that
                    // verdict for this spelling so the dotted form is never
                    // weaker than it was.
                    if procedure.contains('.') && mutation_clause.is_none() {
                        mutation_clause = Some("DETACH DELETE");
                    }
                    index = next;
                    continue;
                }
                if !statement_call_starts_clause(&chars, index) {
                    // `call` used as a name: an ordinary word, so the word that
                    // follows is classified as the clause it spells.
                    continue;
                }
                let (procedure, next) = parse_statement_procedure(&chars, index);
                index = next;
                if !procedure.is_empty() {
                    if procedure_is_mutating(None, &procedure) && mutation_clause.is_none() {
                        mutation_clause = Some("CALL");
                    }
                    if procedure_is_destructive(None, &procedure) && destructive_clause.is_none() {
                        destructive_clause = Some("CALL");
                    }
                }
            }
            "DETACH" => {
                recognized = true;
                let (next_word, next) = next_statement_word(&chars, index);
                if next_word == "DELETE" {
                    index = next;
                    if mutation_clause.is_none() {
                        mutation_clause = Some("DETACH DELETE");
                    }
                    if destructive_clause.is_none() {
                        destructive_clause = Some("DETACH DELETE");
                    }
                } else if mutation_clause.is_none() {
                    mutation_clause = Some("DETACH DELETE");
                }
            }
            "SET" => {
                recognized = true;
                if mutation_clause.is_none() {
                    mutation_clause = Some("SET");
                }
                let (is_destructive, after_set) =
                    scan_set_clause_destructive(&chars, index, allow_entity_replace);
                if is_destructive && destructive_clause.is_none() {
                    destructive_clause = Some("SET");
                }
                index = after_set;
            }
            "CREATE" | "MERGE" | "INSERT" | "UPDATE" | "UPSERT" | "ALTER" => {
                recognized = true;
                if mutation_clause.is_none() {
                    mutation_clause = Some(match word.as_str() {
                        "CREATE" => "CREATE",
                        "MERGE" => "MERGE",
                        "INSERT" => "INSERT",
                        "UPDATE" => "UPDATE",
                        "UPSERT" => "UPSERT",
                        _ => "ALTER",
                    });
                }
            }
            "DELETE" => {
                recognized = true;
                if mutation_clause.is_none() {
                    mutation_clause = Some("DELETE");
                }
                if destructive_clause.is_none() {
                    destructive_clause = Some("DELETE");
                }
            }
            "REMOVE" => {
                recognized = true;
                if mutation_clause.is_none() {
                    mutation_clause = Some("REMOVE");
                }
                if destructive_clause.is_none() {
                    destructive_clause = Some("REMOVE");
                }
            }
            "DROP" | "TRUNCATE" => {
                recognized = true;
                if mutation_clause.is_none() {
                    mutation_clause = Some(if word == "DROP" { "DROP" } else { "TRUNCATE" });
                }
                if destructive_clause.is_none() {
                    destructive_clause = Some(if word == "DROP" { "DROP" } else { "TRUNCATE" });
                }
            }
            "MATCH" | "OPTIONAL" | "UNWIND" | "RETURN" | "WITH" | "LET" | "FILTER" | "FOR"
            | "LOAD" | "SELECT" | "VALUES" | "YIELD" | "FOREACH" | "USING" | "WHERE" | "ORDER"
            | "SKIP" | "LIMIT" | "AS" | "DISTINCT" | "UNION" | "CASE" | "WHEN" | "THEN"
            | "ELSE" | "END" | "SHOW" | "EXPLAIN" | "PROFILE" | "CYPHER" | "TABLE" | "USE" => {
                recognized = true;
            }
            _ => {}
        }
    }

    if !allow_entity_replace && destructive_clause.is_none() {
        if let Some(clause) = sql_data_modifying_cte_clause(&chars) {
            destructive_clause = Some(clause);
        } else if sql_insert_on_conflict_do_update(&chars) {
            destructive_clause = Some("UPDATE");
        }
    }

    StatementMutationInfo {
        contains_mutation: mutation_clause.is_some(),
        contains_destructive_mutation: destructive_clause.is_some(),
        mutation_clause,
        destructive_clause,
        recognized,
    }
}

fn has_nested_or_unterminated_block_comment(statement: &str) -> bool {
    let chars: Vec<char> = statement.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
            index += 2;
            while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                index += 1;
            }
            continue;
        }
        if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '/' {
            index += 2;
            while index < chars.len() && chars[index] != '\n' && chars[index] != '\r' {
                index += 1;
            }
            continue;
        }
        if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
            match skip_block_comment(&chars, index, true) {
                Some((next, saw_nested)) if !saw_nested => {
                    index = next;
                    continue;
                }
                _ => return true,
            }
        }
        if ch == '\'' || ch == '"' || ch == '`' {
            let Some(next) =
                skip_cypher_quoted(&chars, index).or_else(|| skip_sql_quoted(&chars, index))
            else {
                index += 1;
                continue;
            };
            index = next;
            continue;
        }
        if ch == '$'
            && let Some((_, _, past_end, terminated)) = sql_dollar_quote_bounds(&chars, index)
        {
            if !terminated {
                return true;
            }
            index = past_end;
            continue;
        }
        index += 1;
    }
    false
}

/// Classifies a raw statement's mutation footprint without executing it.
///
/// Statements with no recognized SQL/Cypher keyword return `recognized: false`;
/// callers that need a fail-closed policy can reject those. Block comments that
/// nest or never terminate are also unrecognized, because Cypher ends a block
/// comment at the first `*/` while PostgreSQL nests comments, so the remaining
/// text cannot be classified safely for both engines.
pub fn classify_statement_mutations(statement: &str) -> StatementMutationInfo {
    if has_nested_or_unterminated_block_comment(statement) {
        return unrecognized_statement_info();
    }
    let sql_sanitized = sanitize_statement_for_dialect(statement, LexDialect::Sql);
    let cypher_sanitized = sanitize_statement_for_dialect(statement, LexDialect::Cypher);
    let sql_info = sql_sanitized
        .as_deref()
        .map(|s| classify_sanitized_mutations(s, false))
        .unwrap_or_else(unrecognized_statement_info);
    let cypher_info = cypher_sanitized
        .as_deref()
        .map(|s| classify_sanitized_mutations(s, true))
        .unwrap_or_else(unrecognized_statement_info);

    let contains_destructive_mutation =
        sql_info.contains_destructive_mutation || cypher_info.contains_destructive_mutation;
    let contains_mutation = sql_info.contains_mutation || cypher_info.contains_mutation;
    StatementMutationInfo {
        contains_mutation,
        contains_destructive_mutation,
        mutation_clause: sql_info.mutation_clause.or(cypher_info.mutation_clause),
        destructive_clause: sql_info
            .destructive_clause
            .or(cypher_info.destructive_clause),
        recognized: sql_info.recognized && cypher_info.recognized,
    }
}

/// Statement-leading keywords that are known to start a read-only query.
const READ_STATEMENT_KEYWORDS: &[&str] = &[
    "MATCH", "OPTIONAL", "UNWIND", "RETURN", "WITH", "SELECT", "VALUES", "SHOW", "EXPLAIN",
    "TABLE", "USE", "LET", "FILTER", "FOR", "INSERT",
];

/// Exact procedure names that are known to read data or schema without writing it.
const READ_ONLY_PROCEDURES: &[&str] = &[
    // Neo4j and FalkorDB inspection and search procedures.
    "db.awaitIndex",
    "db.awaitIndexes",
    "db.constraints",
    "db.indexDetails",
    "db.indexes",
    "db.index.fulltext.queryNodes",
    "db.index.fulltext.queryRelationships",
    "db.index.vector.queryNodes",
    "db.index.vector.queryRelationships",
    "db.idx.fulltext.queryNodes",
    "db.idx.vector.queryNodes",
    "db.info",
    "db.labels",
    "db.ping",
    "db.propertyKeys",
    "db.relationshipTypes",
    "db.schema.nodeTypeProperties",
    "db.schema.relTypeProperties",
    "db.schema.visualization",
    "db.stats.retrieve",
    "dbms.cluster.overview",
    "dbms.components",
    "dbms.functions",
    "dbms.listConfig",
    "dbms.listConnections",
    "dbms.listQueries",
    "dbms.listTransactions",
    "dbms.procedures",
    "dbms.routing.getRoutingTable",
    "dbms.showCurrentUser",
    // Memgraph inspection and search procedures.
    "mg.functions",
    "mg.procedures",
    "schema.node_type_properties",
    "schema.rel_type_properties",
    "vector_search.search",
];

/// Procedure-name prefixes whose calls are known not to write graph data or schema.
///
/// Each family must contain only read-only procedures; families with a mutating
/// member (for example `apoc.index`, which can add and remove index entries) are
/// deliberately absent.
const READ_ONLY_PROCEDURE_PREFIXES: &[&str] = &[
    "apoc.meta",
    "apoc.help",
    "apoc.version",
    "apoc.coll",
    "apoc.text",
    "apoc.convert",
    "apoc.date",
    "apoc.map",
    "apoc.number",
    "apoc.path",
    "apoc.algo",
];

fn procedure_is_known_read(procedure: &str) -> bool {
    let full = procedure.to_ascii_lowercase();
    if full.is_empty()
        || procedure_is_mutating(None, &full)
        || procedure_is_destructive(None, &full)
    {
        return false;
    }
    if READ_ONLY_PROCEDURES
        .iter()
        .any(|name| full.eq_ignore_ascii_case(name))
    {
        return true;
    }
    if full.starts_with("text_search.search") {
        return true;
    }
    READ_ONLY_PROCEDURE_PREFIXES.iter().any(|prefix| {
        full == *prefix
            || full
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('.'))
    })
}

fn skip_balanced_delimiters(
    chars: &[char],
    open_index: usize,
    open: char,
    close: char,
) -> Option<usize> {
    if chars.get(open_index) != Some(&open) {
        return None;
    }
    let mut depth = 1usize;
    let mut index = open_index + 1;
    while index < chars.len() {
        if chars[index] == open {
            depth += 1;
        } else if chars[index] == close {
            depth -= 1;
            if depth == 0 {
                return Some(index + 1);
            }
        }
        index += 1;
    }
    None
}

/// Returns `true` when every procedure call in `sanitized` is on the read-only allowlist.
///
/// A `CALL` can appear after `UNION`, `WITH`, `MATCH` or any other clause, so every
/// occurrence is checked. `CALL { ... }` and `CALL (vars) { ... }` are subqueries
/// rather than procedure calls; their inner clauses and calls are still checked.
fn statement_calls_are_known_reads(sanitized: &str) -> bool {
    let chars: Vec<char> = sanitized.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        if !is_statement_word_char(chars[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < chars.len() && is_statement_word_char(chars[index]) {
            index += 1;
        }
        let word: String = chars[start..index]
            .iter()
            .collect::<String>()
            .to_ascii_uppercase();
        if word != "CALL" {
            continue;
        }
        let mut next = index;
        while next < chars.len() && chars[next].is_whitespace() {
            next += 1;
        }
        if next < chars.len() && chars[next] == '{' {
            continue;
        }
        if next < chars.len() && chars[next] == '(' {
            if let Some(after_paren) = skip_balanced_delimiters(&chars, next, '(', ')') {
                let mut brace = after_paren;
                while brace < chars.len() && chars[brace].is_whitespace() {
                    brace += 1;
                }
                if brace < chars.len() && chars[brace] == '{' {
                    index = brace + 1;
                    continue;
                }
            }
        }
        let (procedure, after) = parse_statement_procedure(&chars, index);
        if procedure.is_empty() || !statement_procedure_call_follows(&chars, after) {
            continue;
        }
        if !procedure_is_known_read(&procedure) {
            return false;
        }
        index = after;
    }
    true
}

/// Returns `true` when the name parsed after `CALL` is followed by a procedure-call
/// shape (`(`, `YIELD`, a statement end) rather than being an identifier that only
/// happens to be spelled `call`.
fn statement_procedure_call_follows(chars: &[char], mut index: usize) -> bool {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    if index >= chars.len() || chars[index] == '(' || chars[index] == ';' {
        return true;
    }
    let (word, _) = next_statement_word(chars, index);
    word == "YIELD"
}

/// Parses a procedure name after `CALL` when its first segment is `DETACH`.
///
/// `DETACH` is a clause keyword, so `parse_statement_procedure` refuses it as a
/// procedure name. The earlier classifier accepted it and reported a destructive
/// call, so this keeps that verdict without changing the shared parser.
///
/// A dotted `DETACH.<name>` is returned as the whole name, so a real procedure
/// call keeps the verdict of the name. When that name is not itself a mutating
/// procedure, the caller also keeps the earlier classifier's `DETACH` mutation
/// verdict for the leading word, so the dotted spelling is never weaker than it
/// was.
fn parse_statement_detach_procedure(chars: &[char], index: usize) -> Option<(String, usize)> {
    let (first, after) = next_statement_word(chars, index);
    if first != "DETACH" {
        return None;
    }
    let mut next = after;
    while next < chars.len() && chars[next].is_whitespace() {
        next += 1;
    }
    if next < chars.len() && chars[next] == '.' {
        let (rest, end) = parse_statement_procedure(chars, next + 1);
        if !rest.is_empty() {
            return Some((format!("{first}.{rest}"), end));
        }
    }
    Some((first, after))
}

/// Returns `true` when the `call` word that ends at `index` starts a procedure
/// clause rather than being an identifier or alias that happens to be spelled
/// `call`.
///
/// A procedure clause is either a subquery (`CALL { ... }` or `CALL (vars) { ... }`)
/// or a procedure name followed by an argument list or by the end of a standalone
/// call (`;`, end of statement, `YIELD`, or a following clause keyword).
fn statement_call_starts_clause(chars: &[char], index: usize) -> bool {
    let mut next = index;
    while next < chars.len() && chars[next].is_whitespace() {
        next += 1;
    }
    if next >= chars.len() {
        return false;
    }
    if chars[next] == '{' {
        return true;
    }
    if chars[next] == '(' {
        let Some(after_paren) = skip_balanced_delimiters(chars, next, '(', ')') else {
            return false;
        };
        let mut brace = after_paren;
        while brace < chars.len() && chars[brace].is_whitespace() {
            brace += 1;
        }
        return brace < chars.len() && chars[brace] == '{';
    }
    let (procedure, after) = parse_statement_procedure(chars, next);
    if procedure.is_empty() {
        return false;
    }
    statement_standalone_call_ends(chars, after)
}

/// Returns `true` when the name parsed after `CALL` is followed by an argument
/// list, `;`, end of statement, `YIELD`, or the next clause keyword.
fn statement_standalone_call_ends(chars: &[char], mut index: usize) -> bool {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    if index >= chars.len() || chars[index] == '(' || chars[index] == ';' {
        return true;
    }
    let (word, _) = next_statement_word(chars, index);
    word == "YIELD" || is_procedure_clause_keyword(&word)
}

/// Skips a comment, quoted token, or dollar-quoted string in SQL outer syntax.
fn skip_sql_opaque(chars: &[char], index: usize) -> Option<usize> {
    let ch = chars[index];
    if ch == '-' && index + 1 < chars.len() && chars[index + 1] == '-' {
        let mut cursor = index + 2;
        while cursor < chars.len() && chars[cursor] != '\n' && chars[cursor] != '\r' {
            cursor += 1;
        }
        return Some(cursor);
    }
    if ch == '/' && index + 1 < chars.len() && chars[index + 1] == '*' {
        return skip_block_comment(chars, index, true).map(|(next, _)| next);
    }
    if starts_sql_quoted(chars, index) {
        return skip_sql_quoted(chars, index);
    }
    if ch == '$' {
        return sql_dollar_quote_bounds(chars, index).map(|(_, _, past_end, _)| past_end);
    }
    None
}

/// Returns the trimmed span of the second argument, which is where AGE
/// `cypher(<graph>, <query>)` puts the query.
fn age_cypher_second_argument_span(chars: &[char], open: usize) -> Option<(usize, usize)> {
    let mut index = open + 1;
    let mut depth = 1usize;
    let mut argument = 0usize;
    let mut argument_start = index;
    while index < chars.len() {
        let ch = chars[index];
        if let Some(next) = skip_sql_opaque(chars, index) {
            index = next;
            continue;
        }
        if ch == '(' {
            depth += 1;
            index += 1;
            continue;
        }
        if ch == ')' {
            depth -= 1;
            if depth == 0 {
                return second_argument_span(chars, argument, argument_start, index);
            }
            index += 1;
            continue;
        }
        if ch == ',' && depth == 1 {
            if let Some(span) = second_argument_span(chars, argument, argument_start, index) {
                return Some(span);
            }
            argument += 1;
            argument_start = index + 1;
            index += 1;
            continue;
        }
        index += 1;
    }
    None
}

fn second_argument_span(
    chars: &[char],
    argument: usize,
    start: usize,
    end: usize,
) -> Option<(usize, usize)> {
    if argument != 1 {
        return None;
    }
    let mut first = start;
    while first < end && chars[first].is_whitespace() {
        first += 1;
    }
    let mut last = end;
    while last > first && chars[last - 1].is_whitespace() {
        last -= 1;
    }
    if first >= last {
        return None;
    }
    Some((first, last))
}

/// Returns the body spans of every dollar-quoted part of an AGE
/// `cypher(<graph>, $$...$$ ...)` query argument.
///
/// Both `cypher(...)` and `ag_catalog.cypher(...)` are recognized. The graph
/// argument may be a string literal, a parameter or a nested expression. A
/// query built by concatenating several dollar-quoted parts is classified part
/// by part rather than only when the whole argument is one literal.
fn age_cypher_body_spans(chars: &[char], sanitized: &[char]) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut index = 0usize;
    while index < sanitized.len() {
        if !is_statement_word_char(sanitized[index]) {
            index += 1;
            continue;
        }
        let start = index;
        while index < sanitized.len() && is_statement_word_char(sanitized[index]) {
            index += 1;
        }
        let word: String = sanitized[start..index].iter().collect();
        if !word.eq_ignore_ascii_case("cypher") {
            continue;
        }
        let mut open = index;
        while open < sanitized.len() && sanitized[open].is_whitespace() {
            open += 1;
        }
        if open >= sanitized.len() || sanitized[open] != '(' {
            continue;
        }
        let Some((argument_start, argument_end)) = age_cypher_second_argument_span(chars, open)
        else {
            continue;
        };
        let mut cursor = argument_start;
        while cursor < argument_end {
            if chars[cursor] == '$'
                && let Some((body_start, body_end, past_end, true)) =
                    sql_dollar_quote_bounds(chars, cursor)
                && body_end <= argument_end
            {
                spans.push((body_start, body_end));
                cursor = past_end;
                continue;
            }
            cursor += 1;
        }
    }
    spans
}

fn is_cypher_version_token(chars: &[char], mut index: usize) -> Option<usize> {
    while index < chars.len() && chars[index].is_whitespace() {
        index += 1;
    }
    let start = index;
    while index < chars.len() && (chars[index].is_ascii_digit() || chars[index] == '.') {
        index += 1;
    }
    if index == start || !chars[start..index].iter().any(|c| c.is_ascii_digit()) {
        return None;
    }
    if index < chars.len() && !chars[index].is_whitespace() && chars[index] != ';' {
        return None;
    }
    Some(index)
}

/// Returns `true` when every top-level statement in `chars` starts with a known
/// read keyword, a `CALL { ... }` subquery whose inner statement is also a known
/// read, a `CYPHER <version>` / `PROFILE` prefix followed by a known read, or a
/// known non-mutating procedure call.
fn leading_statement_chars_are_known_read(chars: &[char]) -> bool {
    let mut index = 0usize;
    let mut expecting_leading = true;
    let mut consumed_prefix = false;
    let mut saw_statement = false;

    while index < chars.len() {
        let ch = chars[index];
        if ch == ';' {
            if consumed_prefix {
                return false;
            }
            expecting_leading = true;
            index += 1;
            continue;
        }
        if ch.is_whitespace() {
            index += 1;
            continue;
        }
        if is_statement_word_char(ch) {
            let start = index;
            while index < chars.len() && is_statement_word_char(chars[index]) {
                index += 1;
            }
            let word: String = chars[start..index]
                .iter()
                .collect::<String>()
                .to_ascii_uppercase();
            if expecting_leading {
                if word == "CYPHER" {
                    let Some(after_version) = is_cypher_version_token(chars, index) else {
                        return false;
                    };
                    index = after_version;
                    consumed_prefix = true;
                    continue;
                }
                if word == "PROFILE" {
                    consumed_prefix = true;
                    continue;
                }
                consumed_prefix = false;
                expecting_leading = false;
                saw_statement = true;

                if word == "CALL" {
                    let mut next = index;
                    while next < chars.len() && chars[next].is_whitespace() {
                        next += 1;
                    }
                    if next < chars.len() && chars[next] == '{' {
                        let Some(after_brace) = skip_balanced_delimiters(chars, next, '{', '}')
                        else {
                            return false;
                        };
                        if !leading_statement_chars_are_known_read(
                            &chars[next + 1..after_brace - 1],
                        ) {
                            return false;
                        }
                        index = after_brace;
                        continue;
                    }
                    if next < chars.len() && chars[next] == '(' {
                        let Some(after_paren) = skip_balanced_delimiters(chars, next, '(', ')')
                        else {
                            return false;
                        };
                        let mut brace = after_paren;
                        while brace < chars.len() && chars[brace].is_whitespace() {
                            brace += 1;
                        }
                        if brace < chars.len() && chars[brace] == '{' {
                            let Some(after_brace) =
                                skip_balanced_delimiters(chars, brace, '{', '}')
                            else {
                                return false;
                            };
                            if !leading_statement_chars_are_known_read(
                                &chars[brace + 1..after_brace - 1],
                            ) {
                                return false;
                            }
                            index = after_brace;
                            continue;
                        }
                        return false;
                    }
                    let (procedure, next) = parse_statement_procedure(chars, index);
                    index = next;
                    if !procedure_is_known_read(&procedure) {
                        return false;
                    }
                } else if !READ_STATEMENT_KEYWORDS.contains(&word.as_str()) {
                    return false;
                }
            }
            continue;
        }
        if expecting_leading {
            return false;
        }
        index += 1;
    }

    saw_statement && !consumed_prefix
}

fn leading_statement_is_known_read(sanitized: &str) -> bool {
    let chars: Vec<char> = sanitized.chars().collect();
    leading_statement_chars_are_known_read(&chars)
}

/// Classifies a raw statement for fail-closed protected-profile governance using
/// conservative rules for both SQL and Cypher targets.
pub fn classify_statement_governance(statement: &str) -> StatementMutationInfo {
    classify_statement_governance_for_syntax(statement, GovernanceSyntax::Unknown)
}

/// Classifies a raw statement for fail-closed protected-profile governance under
/// the target engine's lexical rules (`Sql`, `Cypher`, or `Unknown` to require both).
pub fn classify_statement_governance_for_syntax(
    statement: &str,
    syntax: GovernanceSyntax,
) -> StatementMutationInfo {
    match syntax {
        GovernanceSyntax::Sql => {
            classify_statement_governance_for_dialect(statement, LexDialect::Sql, 0)
        }
        GovernanceSyntax::Cypher => {
            classify_statement_governance_for_dialect(statement, LexDialect::Cypher, 0)
        }
        GovernanceSyntax::Unknown => {
            let sql = classify_statement_governance_for_dialect(statement, LexDialect::Sql, 0);
            let cypher =
                classify_statement_governance_for_dialect(statement, LexDialect::Cypher, 0);
            StatementMutationInfo {
                contains_mutation: sql.contains_mutation || cypher.contains_mutation,
                contains_destructive_mutation: sql.contains_destructive_mutation
                    || cypher.contains_destructive_mutation,
                mutation_clause: sql.mutation_clause.or(cypher.mutation_clause),
                destructive_clause: sql.destructive_clause.or(cypher.destructive_clause),
                recognized: sql.recognized && cypher.recognized,
            }
        }
    }
}

/// Maximum nesting of AGE `cypher()` bodies classified recursively.
const MAX_GOVERNANCE_DEPTH: usize = 8;

fn unrecognized_statement_info() -> StatementMutationInfo {
    StatementMutationInfo {
        contains_mutation: false,
        contains_destructive_mutation: false,
        mutation_clause: None,
        destructive_clause: None,
        recognized: false,
    }
}

fn classify_statement_governance_for_dialect(
    statement: &str,
    dialect: LexDialect,
    depth: usize,
) -> StatementMutationInfo {
    if depth > MAX_GOVERNANCE_DEPTH {
        return unrecognized_statement_info();
    }
    let Some(sanitized) = sanitize_statement_for_dialect(statement, dialect) else {
        return unrecognized_statement_info();
    };
    let allow_entity_replace = dialect == LexDialect::Cypher;
    let mut mutations = classify_sanitized_mutations(&sanitized, allow_entity_replace);
    let mut recognized =
        leading_statement_is_known_read(&sanitized) && statement_calls_are_known_reads(&sanitized);

    if dialect == LexDialect::Sql {
        let chars: Vec<char> = statement.chars().collect();
        let sanitized_chars: Vec<char> = sanitized.chars().collect();
        let age_bodies = age_cypher_body_spans(&chars, &sanitized_chars);

        let mut index = 0usize;
        while index < chars.len() {
            if chars[index] == '$'
                && let Some((body_start, body_end, past_end, true)) =
                    sql_dollar_quote_bounds(&chars, index)
            {
                let body: String = chars[body_start..body_end].iter().collect();
                if age_bodies
                    .iter()
                    .any(|(start, end)| *start == body_start && *end == body_end)
                {
                    let body_info = classify_statement_governance_for_dialect(
                        &body,
                        LexDialect::Cypher,
                        depth + 1,
                    );
                    if body_info.contains_destructive_mutation {
                        mutations.contains_destructive_mutation = true;
                        if mutations.destructive_clause.is_none() {
                            mutations.destructive_clause = body_info.destructive_clause;
                        }
                    }
                    if body_info.contains_mutation {
                        mutations.contains_mutation = true;
                        if mutations.mutation_clause.is_none() {
                            mutations.mutation_clause = body_info.mutation_clause;
                        }
                    }
                    if !body_info.recognized {
                        recognized = false;
                    }
                } else {
                    // Any other dollar-quoted body is opaque, but a destructive
                    // clause inside it must fail closed rather than hide.
                    let body_info = classify_statement_mutations(&body);
                    if body_info.contains_destructive_mutation {
                        mutations.contains_destructive_mutation = true;
                        if mutations.destructive_clause.is_none() {
                            mutations.destructive_clause = body_info.destructive_clause;
                        }
                    }
                }
                index = past_end;
                continue;
            }
            index += 1;
        }
    }

    mutations.recognized = recognized;
    mutations
}

impl AstNode {
    /// Returns the primary variable name if defined on this node or relationship pattern.
    pub fn variable(&self) -> Option<&str> {
        match self {
            Self::NodePattern { variable, .. } | Self::EdgePattern { variable, .. } => {
                variable.as_deref()
            }
            Self::Identifier(id) => Some(id.as_str()),
            _ => None,
        }
    }

    /// Returns the list of concrete labels referenced by this node pattern, or empty if none.
    pub fn node_labels(&self) -> Vec<String> {
        match self {
            Self::NodePattern {
                label_expression: Some(expr),
                ..
            } => expr.collect_labels(),
            _ => Vec::new(),
        }
    }

    /// Returns the list of relationship types referenced by this edge pattern, or empty if none.
    pub fn edge_types(&self) -> Vec<String> {
        match self {
            Self::EdgePattern {
                label_expression: Some(expr),
                ..
            } => expr.collect_labels(),
            _ => Vec::new(),
        }
    }

    /// Returns the canonical clause keyword if this AST node represents a mutation.
    pub fn mutation_clause_name(&self) -> Option<&'static str> {
        match self {
            Self::CreateClause { .. } => Some("CREATE"),
            Self::MergeClause { .. } => Some("MERGE"),
            Self::SetClause { .. } | Self::SetItem { .. } | Self::SetLabels { .. } => Some("SET"),
            Self::DeleteClause { detach: true, .. } => Some("DETACH DELETE"),
            Self::DeleteClause { detach: false, .. } => Some("DELETE"),
            Self::RemoveClause { .. } => Some("REMOVE"),
            Self::ProcedureCall {
                namespace,
                procedure,
                ..
            } if procedure_is_mutating(namespace.as_deref(), procedure) => Some("CALL"),
            _ => None,
        }
    }

    /// Returns `true` if this AST node represents any graph mutation clause.
    pub fn is_mutation(&self) -> bool {
        self.mutation_clause_name().is_some()
    }

    /// Returns `true` if this AST node represents a destructive mutation (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn is_destructive_mutation(&self) -> bool {
        matches!(self, Self::DeleteClause { .. } | Self::RemoveClause { .. })
            || matches!(
                self,
                Self::ProcedureCall {
                    namespace,
                    procedure,
                    ..
                } if procedure_is_destructive(namespace.as_deref(), procedure)
            )
    }
}

/// Contiguous 32-bit memory arena allocator for AST nodes.
#[derive(Debug, Default, Clone)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct QueryAstArena {
    nodes: Vec<AstNode>,
    // Kept for the later edge-pushdown rule, which will reuse this marker for edge
    // patterns. The serialized key stays `pushed_node_predicates` so arenas written
    // before the field was generalised still deserialize.
    #[cfg_attr(feature = "serde", serde(default, rename = "pushed_node_predicates"))]
    pushed_pattern_predicates: std::collections::HashSet<(NodeHandle, NodeHandle)>,
}

impl QueryAstArena {
    /// Creates a new empty memory arena with standard default capacity.
    #[inline(always)]
    pub fn new() -> Self {
        Self {
            nodes: Vec::with_capacity(32),
            pushed_pattern_predicates: std::collections::HashSet::new(),
        }
    }

    /// Creates an arena with pre-allocated node capacity.
    #[inline(always)]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            nodes: Vec::with_capacity(capacity),
            pushed_pattern_predicates: std::collections::HashSet::new(),
        }
    }

    /// Allocates an AST node into the arena and returns its 32-bit handle.
    #[inline(always)]
    pub fn alloc(&mut self, node: AstNode) -> NodeHandle {
        let index = self.nodes.len() as u32;
        self.nodes.push(node);
        NodeHandle(index)
    }

    /// Retrieves an immutable reference to an AST node by handle.
    #[inline(always)]
    pub fn get(&self, handle: NodeHandle) -> Result<&AstNode> {
        self.nodes
            .get(handle.0 as usize)
            .ok_or(Error::InvalidNodeHandle(handle.0))
    }

    /// Retrieves a mutable reference to an AST node by handle.
    #[inline(always)]
    pub fn get_mut(&mut self, handle: NodeHandle) -> Result<&mut AstNode> {
        self.nodes
            .get_mut(handle.0 as usize)
            .ok_or(Error::InvalidNodeHandle(handle.0))
    }

    /// Returns the number of allocated AST nodes in the arena.
    #[inline(always)]
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Checks if the arena is empty.
    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    /// Resets the arena memory for reuse across query compilations without reallocating.
    #[inline(always)]
    pub fn clear(&mut self) {
        self.nodes.clear();
        self.pushed_pattern_predicates.clear();
    }

    /// Captures the current allocation checkpoint position of the arena.
    #[inline(always)]
    pub fn checkpoint(&self) -> usize {
        self.nodes.len()
    }

    /// Rolls back arena allocations to a prior checkpoint, discarding newly allocated nodes.
    #[inline(always)]
    pub fn rollback_to(&mut self, checkpoint: usize) {
        if checkpoint < self.nodes.len() {
            self.nodes.truncate(checkpoint);
            self.pushed_pattern_predicates
                .retain(|(node, pred)| node.index() < checkpoint && pred.index() < checkpoint);
        }
    }

    /// Records that `pred_handle` was moved onto a node or edge pattern by predicate
    /// pushdown.
    #[inline]
    pub(crate) fn mark_pushed_pattern_predicate(
        &mut self,
        pattern_handle: NodeHandle,
        pred_handle: NodeHandle,
    ) {
        self.pushed_pattern_predicates
            .insert((pattern_handle, pred_handle));
    }

    /// Returns `true` when `pred_handle` on `pattern_handle` came from predicate
    /// pushdown.
    #[inline]
    pub(crate) fn is_pushed_pattern_predicate(
        &self,
        pattern_handle: NodeHandle,
        pred_handle: NodeHandle,
    ) -> bool {
        self.pushed_pattern_predicates
            .contains(&(pattern_handle, pred_handle))
    }

    /// Returns an immutable slice of all nodes currently stored in the arena.
    #[inline(always)]
    pub fn nodes(&self) -> &[AstNode] {
        &self.nodes
    }

    /// Returns a mutable slice of all nodes currently stored in the arena.
    #[inline(always)]
    pub fn nodes_mut(&mut self) -> &mut [AstNode] {
        &mut self.nodes
    }

    /// Consumes the arena, returning the underlying node vector.
    #[inline(always)]
    pub fn into_nodes(self) -> Vec<AstNode> {
        self.nodes
    }

    /// Returns `true` if the arena contains any mutation AST node (`CREATE`, `MERGE`, `SET`, `DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn contains_mutation(&self) -> bool {
        self.first_mutation_clause().is_some()
    }

    /// Returns `true` if the arena contains any destructive mutation AST node (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn contains_destructive_mutation(&self) -> bool {
        self.first_destructive_clause().is_some()
    }

    /// Returns the canonical keyword of the first mutation clause in the arena, if any.
    pub fn first_mutation_clause(&self) -> Option<&'static str> {
        self.nodes.iter().find_map(AstNode::mutation_clause_name)
    }

    /// Returns the canonical keyword of the first destructive mutation clause in the arena, if any.
    pub fn first_destructive_clause(&self) -> Option<&'static str> {
        self.nodes.iter().find_map(|node| {
            if node.is_destructive_mutation() {
                return node.mutation_clause_name();
            }
            if let AstNode::SetItem {
                target,
                value,
                is_merge: false,
            } = node
            {
                let target_node = self.get(*target).ok();
                let value_node = self.get(*value).ok();
                let erases_property = matches!(
                    (target_node, value_node),
                    (
                        Some(AstNode::PropertyAccess { .. }),
                        Some(AstNode::Literal(LiteralValue::Null))
                    )
                );
                let replaces_entity = matches!(target_node, Some(AstNode::Identifier(_)));
                if erases_property || replaces_entity {
                    return Some("SET");
                }
            }
            None
        })
    }
}
