//! Ergonomic Fluent Query Builder for constructing Voyager OGM ASTs.
//!
//! Designed after openCypher, ISO GQL, and Memgraph/GQLAlchemy chained traversal models:
//!
//! ```rust
//! use voyager_ogm::builder::QueryBuilder;
//! use voyager_ogm::ast::BinaryOp;
//!
//! let mut builder = QueryBuilder::new();
//! builder
//!     .r#match()
//!     .node(Some("p"), vec!["Person"])
//!     .to(vec!["ACTED_IN"], Some("r"))
//!     .node(Some("m"), vec!["Movie"])
//!     .from(vec!["DIRECTED"], Some("d_rel"))
//!     .node(Some("d"), vec!["Director"])
//!     .where_gt("p", "age", 21)
//!     .r#return()
//!     .field("p", "name", Some("actor_name"))
//!     .field("m", "title", Some("movie_title"))
//!     .order_by_desc("m", "released")
//!     .limit(10);
//!
//! let (arena, root_handle) = builder.build();
//! ```

use std::collections::HashSet;

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LabelExpression, LiteralValue,
    MapProjectionElement, NodeHandle, PaginationValue, PathMode, ProjectionItem, QueryAstArena,
    QueryClause, UnaryOp,
};
use crate::error::{Error, Result};
use crate::schema::{DdlDialect, resolve_fulltext_search};

#[derive(Debug, Clone)]
struct PendingEdge {
    direction: Direction,
    label_expression: Option<LabelExpression>,
    variable: Option<String>,
    min_hops: Option<u32>,
    max_hops: Option<u32>,
    predicates: Vec<NodeHandle>,
}

/// Property partition used by [`QueryBuilder::merge_relationship`].
///
/// Relationship MERGE follows the same key policy as node MERGE: `key` properties
/// are placed in the MERGE pattern, `shared` properties are assigned on both
/// create and match, and `create_only` properties (for example default-filled
/// values) are assigned only when the relationship is created.
#[derive(Debug, Clone, Default)]
pub struct MergeRelationshipProperties {
    /// Properties that identify the relationship inside the MERGE pattern.
    pub key: Vec<(String, LiteralValue)>,
    /// Properties applied with both `ON CREATE SET` and `ON MATCH SET`.
    pub shared: Vec<(String, LiteralValue)>,
    /// Properties applied with `ON CREATE SET` only.
    pub create_only: Vec<(String, LiteralValue)>,
}

impl MergeRelationshipProperties {
    /// Creates an empty property partition.
    pub fn new() -> Self {
        Self::default()
    }
}

/// One node endpoint of a relationship builder statement.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelationshipEndpoint {
    /// Query variable alias.
    pub variable: String,
    /// Node labels used in the match pattern.
    pub labels: Vec<String>,
    /// Property used to match the node.
    pub key: String,
    /// Value used for the match property.
    pub key_value: LiteralValue,
}

impl RelationshipEndpoint {
    /// Creates an endpoint from its alias, labels, key property and key value.
    pub fn new(
        variable: impl Into<String>,
        labels: Vec<impl Into<String>>,
        key: impl Into<String>,
        key_value: impl Into<LiteralValue>,
    ) -> Self {
        Self {
            variable: variable.into(),
            labels: labels.into_iter().map(Into::into).collect(),
            key: key.into(),
            key_value: key_value.into(),
        }
    }
}

/// Navigation pattern specification: match a source by key, traverse one edge.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelationshipNavigationSpec {
    /// Source endpoint matched by key.
    pub source: RelationshipEndpoint,
    /// Target endpoint variable and labels.
    pub target: RelationshipEndpoint,
    /// Graph relationship type.
    pub rel_type: String,
    /// Traversal direction from the source.
    pub direction: Direction,
    /// Optional relationship variable alias.
    pub rel_variable: Option<String>,
}

impl RelationshipNavigationSpec {
    /// Creates a navigation pattern specification between `source` and `target`.
    pub fn new(
        source: RelationshipEndpoint,
        target: RelationshipEndpoint,
        rel_type: impl Into<String>,
        direction: Direction,
    ) -> Self {
        Self {
            source,
            target,
            rel_type: rel_type.into(),
            direction,
            rel_variable: None,
        }
    }

    /// Sets an optional relationship variable alias.
    pub fn with_rel_variable(mut self, rel_variable: Option<String>) -> Self {
        self.rel_variable = rel_variable;
        self
    }
}

/// Connect specification: match both endpoints by key and create the edge.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelationshipConnectSpec {
    /// Source endpoint.
    pub source: RelationshipEndpoint,
    /// Target endpoint.
    pub target: RelationshipEndpoint,
    /// Graph relationship type.
    pub rel_type: String,
    /// Creation direction from the source.
    pub direction: Direction,
    /// Edge properties written inline on `CREATE`.
    pub properties: Vec<(String, LiteralValue)>,
}

impl RelationshipConnectSpec {
    /// Creates a connect specification between `source` and `target`.
    pub fn new(
        source: RelationshipEndpoint,
        target: RelationshipEndpoint,
        rel_type: impl Into<String>,
        direction: Direction,
    ) -> Self {
        Self {
            source,
            target,
            rel_type: rel_type.into(),
            direction,
            properties: Vec::new(),
        }
    }

    /// Sets edge properties written inline on `CREATE`.
    pub fn with_properties(mut self, properties: Vec<(String, LiteralValue)>) -> Self {
        self.properties = properties;
        self
    }
}

/// Disconnect specification: match both endpoints and the edge, then delete it.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelationshipDisconnectSpec {
    /// Source endpoint.
    pub source: RelationshipEndpoint,
    /// Target endpoint.
    pub target: RelationshipEndpoint,
    /// Graph relationship type.
    pub rel_type: String,
    /// Direction of the edge as seen from the source.
    pub direction: Direction,
    /// Relationship variable deleted by the statement.
    pub rel_variable: String,
}

impl RelationshipDisconnectSpec {
    /// Creates a disconnect specification matching `rel_variable` between `source` and `target`.
    pub fn new(
        source: RelationshipEndpoint,
        target: RelationshipEndpoint,
        rel_type: impl Into<String>,
        direction: Direction,
        rel_variable: impl Into<String>,
    ) -> Self {
        Self {
            source,
            target,
            rel_type: rel_type.into(),
            direction,
            rel_variable: rel_variable.into(),
        }
    }
}

/// Batched connect or disconnect specification driven by an `UNWIND` list.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RelationshipBatchSpec {
    /// Source endpoint matched once.
    pub source: RelationshipEndpoint,
    /// Target endpoint; only its variable, labels and key property are used.
    pub target: RelationshipEndpoint,
    /// Graph relationship type.
    pub rel_type: String,
    /// Direction of the edge as seen from the source.
    pub direction: Direction,
    /// Some for disconnect, `None` for connect.
    pub rel_variable: Option<String>,
    /// Edge properties for connect.
    pub properties: Vec<(String, LiteralValue)>,
    /// Parameter holding the list of target key values.
    pub batch_param: String,
    /// Row alias introduced by `UNWIND`.
    pub row_alias: String,
}

impl RelationshipBatchSpec {
    /// Creates a batched connect specification (`rel_variable = None`).
    pub fn new_connect(
        source: RelationshipEndpoint,
        target: RelationshipEndpoint,
        rel_type: impl Into<String>,
        direction: Direction,
    ) -> Self {
        Self {
            source,
            target,
            rel_type: rel_type.into(),
            direction,
            rel_variable: None,
            properties: Vec::new(),
            batch_param: "targets".to_string(),
            row_alias: "target_key".to_string(),
        }
    }

    /// Creates a batched disconnect specification deleting `rel_variable`.
    pub fn new_disconnect(
        source: RelationshipEndpoint,
        target: RelationshipEndpoint,
        rel_type: impl Into<String>,
        direction: Direction,
        rel_variable: impl Into<String>,
    ) -> Self {
        Self {
            source,
            target,
            rel_type: rel_type.into(),
            direction,
            rel_variable: Some(rel_variable.into()),
            properties: Vec::new(),
            batch_param: "targets".to_string(),
            row_alias: "target_key".to_string(),
        }
    }

    /// Sets edge properties for connect batches.
    pub fn with_properties(mut self, properties: Vec<(String, LiteralValue)>) -> Self {
        self.properties = properties;
        self
    }

    /// Sets the `UNWIND` batch parameter name.
    pub fn with_batch_param(mut self, batch_param: impl Into<String>) -> Self {
        self.batch_param = batch_param.into();
        self
    }

    /// Sets the `UNWIND` row alias name.
    pub fn with_row_alias(mut self, row_alias: impl Into<String>) -> Self {
        self.row_alias = row_alias.into();
        self
    }
}

/// Batched relationship eager-loading specification (`WHERE src.<key> IN $<keys_param>`).
///
/// Builds a portable single-hop traversal pattern with a batched membership filter on
/// `source_key`, projecting the source join key, target scalar columns, optional edge
/// property columns, and optional dialect-adaptive element metadata columns.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SelectInLoadSpec {
    /// Source node pattern variable (e.g. `"src"`).
    pub source_variable: String,
    /// Source node labels (e.g. `vec!["Person".to_string()]`).
    pub source_labels: Vec<String>,
    /// Source node primary key property name (e.g. `"id"`).
    pub source_key: String,
    /// Output projection alias for `src.<source_key>` (e.g. `"__voyager_src_key"`).
    pub source_key_alias: String,
    /// Parameter name holding the batch of source keys (without `$`, e.g. `"keys"`).
    pub keys_param: String,
    /// Graph relationship type (e.g. `"KNOWS"`).
    pub rel_type: String,
    /// Traversal direction from source to target.
    pub direction: Direction,
    /// Relationship pattern variable (e.g. `"rel"`).
    pub rel_variable: String,
    /// Target node pattern variable (e.g. `"dst"`).
    pub target_variable: String,
    /// Target node labels (e.g. `vec!["Person".to_string()]`).
    pub target_labels: Vec<String>,
    /// `(db_property_name, output_alias)` pairs for target scalar fields.
    pub target_columns: Vec<(String, String)>,
    /// Optional `(db_property_name, output_alias)` pairs for relationship model fields.
    pub edge_columns: Vec<(String, String)>,
    /// Optional output alias for target element identity (`elementId(dst)` / `id(dst)`).
    pub target_element_id_alias: Option<String>,
    /// Optional output alias for target labels (`labels(dst)`).
    pub target_labels_alias: Option<String>,
    /// Optional output alias for relationship element identity (`elementId(rel)` / `id(rel)`).
    pub edge_element_id_alias: Option<String>,
}

impl SelectInLoadSpec {
    /// Creates a batched relationship eager-loading specification with required traversal fields.
    pub fn new(
        source_variable: impl Into<String>,
        source_labels: Vec<String>,
        source_key: impl Into<String>,
        rel_type: impl Into<String>,
        direction: Direction,
        target_variable: impl Into<String>,
        target_labels: Vec<String>,
    ) -> Self {
        Self {
            source_variable: source_variable.into(),
            source_labels,
            source_key: source_key.into(),
            source_key_alias: "__voyager_src_key".to_string(),
            keys_param: "keys".to_string(),
            rel_type: rel_type.into(),
            direction,
            rel_variable: "rel".to_string(),
            target_variable: target_variable.into(),
            target_labels,
            target_columns: Vec::new(),
            edge_columns: Vec::new(),
            target_element_id_alias: None,
            target_labels_alias: None,
            edge_element_id_alias: None,
        }
    }

    /// Sets the output projection alias for `src.<source_key>`.
    pub fn with_source_key_alias(mut self, alias: impl Into<String>) -> Self {
        self.source_key_alias = alias.into();
        self
    }

    /// Sets the parameter name holding the batch of source keys (without `$`).
    pub fn with_keys_param(mut self, keys_param: impl Into<String>) -> Self {
        self.keys_param = keys_param.into();
        self
    }

    /// Sets the relationship pattern variable.
    pub fn with_rel_variable(mut self, rel_variable: impl Into<String>) -> Self {
        self.rel_variable = rel_variable.into();
        self
    }

    /// Sets `(db_property_name, output_alias)` pairs for target scalar fields.
    pub fn with_target_columns(mut self, target_columns: Vec<(String, String)>) -> Self {
        self.target_columns = target_columns;
        self
    }

    /// Sets optional `(db_property_name, output_alias)` pairs for relationship model fields.
    pub fn with_edge_columns(mut self, edge_columns: Vec<(String, String)>) -> Self {
        self.edge_columns = edge_columns;
        self
    }

    /// Sets the optional output alias for target element identity.
    pub fn with_target_element_id_alias(mut self, alias: Option<String>) -> Self {
        self.target_element_id_alias = alias;
        self
    }

    /// Sets the optional output alias for target labels.
    pub fn with_target_labels_alias(mut self, alias: Option<String>) -> Self {
        self.target_labels_alias = alias;
        self
    }

    /// Sets the optional output alias for relationship element identity.
    pub fn with_edge_element_id_alias(mut self, alias: Option<String>) -> Self {
        self.edge_element_id_alias = alias;
        self
    }
}

fn validate_selectin_spec(spec: &SelectInLoadSpec) -> Result<()> {
    crate::emitters::validate_identifier("source_variable", &spec.source_variable)?;
    crate::emitters::validate_identifier("source_key", &spec.source_key)?;
    crate::emitters::validate_identifier("source_key_alias", &spec.source_key_alias)?;
    crate::emitters::validate_parameter_name(&spec.keys_param)?;
    crate::emitters::validate_identifier("rel_type", &spec.rel_type)?;
    crate::emitters::validate_identifier("rel_variable", &spec.rel_variable)?;
    crate::emitters::validate_identifier("target_variable", &spec.target_variable)?;

    if spec.source_variable == spec.rel_variable
        || spec.source_variable == spec.target_variable
        || spec.rel_variable == spec.target_variable
    {
        return Err(Error::InvalidClause(format!(
            "SelectInLoadSpec requires distinct variables for source ('{}'), relationship ('{}'), and target ('{}')",
            spec.source_variable, spec.rel_variable, spec.target_variable
        )));
    }

    for label in &spec.source_labels {
        crate::emitters::validate_identifier("source_labels item", label)?;
    }
    for label in &spec.target_labels {
        crate::emitters::validate_identifier("target_labels item", label)?;
    }

    if spec.target_columns.is_empty() {
        return Err(Error::InvalidClause(
            "SelectInLoadSpec requires at least one column in 'target_columns'".to_string(),
        ));
    }

    let mut seen_aliases: HashSet<&str> = HashSet::new();
    seen_aliases.insert(spec.source_key_alias.as_str());

    for (prop, alias) in &spec.target_columns {
        crate::emitters::validate_identifier("target_columns property", prop)?;
        crate::emitters::validate_identifier("target_columns alias", alias)?;
        if !seen_aliases.insert(alias.as_str()) {
            return Err(Error::InvalidClause(format!(
                "Duplicate output column alias '{alias}' in SelectInLoadSpec"
            )));
        }
    }

    for (prop, alias) in &spec.edge_columns {
        crate::emitters::validate_identifier("edge_columns property", prop)?;
        crate::emitters::validate_identifier("edge_columns alias", alias)?;
        if !seen_aliases.insert(alias.as_str()) {
            return Err(Error::InvalidClause(format!(
                "Duplicate output column alias '{alias}' in SelectInLoadSpec"
            )));
        }
    }

    for (field_name, alias_opt) in [
        ("target_element_id_alias", &spec.target_element_id_alias),
        ("target_labels_alias", &spec.target_labels_alias),
        ("edge_element_id_alias", &spec.edge_element_id_alias),
    ] {
        if let Some(alias) = alias_opt {
            crate::emitters::validate_identifier(field_name, alias)?;
            if !seen_aliases.insert(alias.as_str()) {
                return Err(Error::InvalidClause(format!(
                    "Duplicate output column alias '{alias}' in SelectInLoadSpec"
                )));
            }
        }
    }

    Ok(())
}

/// Cypher `CREATE`/`MERGE` patterns require a direction, so an undirected
/// relationship is materialized left-to-right as outgoing.
fn direction_for_creation(direction: Direction) -> Direction {
    match direction {
        Direction::Undirected => Direction::Outgoing,
        other => other,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClauseMode {
    Match,
    OptionalMatch,
    Create,
    Merge,
    With,
}

/// Fluent query builder for assembling ASTs with type safety and zero pointer indirection.
#[derive(Debug, Default, Clone)]
pub struct QueryBuilder {
    arena: QueryAstArena,
    execution_mode: ExecutionMode,
    clauses: Vec<QueryClause>,
    procedure_call: Option<NodeHandle>,
    clause_mode: Option<ClauseMode>,
    is_optional_match: bool,
    current_path_start: Option<NodeHandle>,
    current_path_mode: PathMode,
    current_path_variable: Option<String>,
    current_edges: Vec<NodeHandle>,
    current_match_paths: Vec<NodeHandle>,
    pending_edge: Option<PendingEdge>,
    current_where_predicates: Vec<NodeHandle>,
    /// Predicates written while a procedure call is the current clause.
    ///
    /// They filter that call's rows and are lowered to a linear filter before
    /// the next clause starts, so a following mutation or call never sees them.
    call_where_predicates: Vec<NodeHandle>,
    /// True while `.where()` predicates still belong to the last procedure call.
    call_clause_active: bool,
    current_on_create_set: Vec<NodeHandle>,
    current_on_match_set: Vec<NodeHandle>,
    current_set_items: Vec<NodeHandle>,
    projections: Vec<ProjectionItem>,
    order_bys: Vec<(NodeHandle, bool)>,
    distinct: bool,
    limit: Option<PaginationValue>,
    skip: Option<PaginationValue>,
    build_error: Option<String>,
    last_merged_variable: Option<String>,
    ignore_clause_order: bool,
    has_return: bool,
    union_branches: Vec<NodeHandle>,
    union_all: bool,
    union_started: bool,
    union_order_bys: Vec<(NodeHandle, bool)>,
    union_skip: Option<PaginationValue>,
    union_limit: Option<PaginationValue>,
}

impl QueryBuilder {
    /// Creates a fresh query builder with pre-allocated arena capacity.
    pub fn new() -> Self {
        Self {
            arena: QueryAstArena::new(),
            execution_mode: ExecutionMode::Normal,
            build_error: None,
            last_merged_variable: None,
            ..Default::default()
        }
    }

    /// Disables fluent clause-order checks for callers that populate the builder
    /// from an unordered Query Spec document.
    #[cfg(feature = "serde")]
    pub(crate) fn ignore_clause_order(&mut self) {
        self.ignore_clause_order = true;
    }

    /// Returns and clears any deferred builder error recorded by `&mut Self` methods.
    pub fn take_build_error(&mut self) -> Option<String> {
        self.build_error.take()
    }

    fn record_build_error(&mut self, msg: String) {
        if self.build_error.is_none() {
            self.build_error = Some(msg);
        }
    }

    fn reject_clause_after_return(&mut self, clause: &str) -> bool {
        if self.union_started {
            self.record_build_error(format!(
                "{clause} after UNION is not supported: a UNION must be the final clause in a query statement. Move {clause} into one of the branches, or call .union()/.union_all() after the last clause."
            ));
            return true;
        }
        if !self.ignore_clause_order && self.has_return {
            self.record_build_error(format!(
                "{clause} after RETURN is not supported: RETURN must be the final clause in a query statement. Move {clause} before .return_(), or run a separate query."
            ));
            return true;
        }
        false
    }

    /// Rejects a projection appended after `.union()` / `.union_all()`.
    ///
    /// `finish()` builds the union from the branches recorded before the call,
    /// so later projections would be dropped silently. Only whole-union
    /// ordering and pagination may follow a union.
    fn reject_projection_after_union(&mut self) -> bool {
        if self.union_started {
            self.record_build_error(
                "projections after UNION are not supported: add the projection to a query before calling .union()/.union_all(), or apply .order_by()/.skip()/.limit() to the whole union".to_string(),
            );
            return true;
        }
        false
    }

    /// Sets or combines execution mode with Explain (dry run plan without query execution).
    pub fn explain(&mut self) -> &mut Self {
        self.execution_mode = self.execution_mode.with_explain();
        self
    }

    /// Sets or combines execution mode with Profile (query execution with live runtime metrics).
    pub fn profile(&mut self) -> &mut Self {
        self.execution_mode = self.execution_mode.with_profile();
        self
    }

    /// Returns whether this builder has an active `UNION` / `UNION ALL` combination.
    #[inline(always)]
    pub fn has_union(&self) -> bool {
        self.union_started
    }

    /// Returns the active execution mode of this builder.
    #[inline(always)]
    pub fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    /// Sets the explicit execution mode of this builder.
    #[inline(always)]
    pub fn set_execution_mode(&mut self, mode: ExecutionMode) -> &mut Self {
        self.execution_mode = mode;
        self
    }

    /// Returns the active clause mode of this builder ("match", "optional_match", "create", "merge", "with").
    #[inline(always)]
    pub fn clause_mode(&self) -> Option<&'static str> {
        self.clause_mode.map(|m| match m {
            ClauseMode::Match => "match",
            ClauseMode::OptionalMatch => "optional_match",
            ClauseMode::Create => "create",
            ClauseMode::Merge => "merge",
            ClauseMode::With => "with",
        })
    }

    /// Returns the variable name of the active MERGE clause pattern, if any.
    #[inline(always)]
    pub fn last_merged_variable(&self) -> Option<String> {
        self.last_merged_variable.clone()
    }

    /// Checks if a variable has already been declared in a pattern in this query.
    pub fn is_variable_declared(&self, var: &str) -> bool {
        if let Some(ref pending) = self.pending_edge
            && let Some(ref v) = pending.variable
            && v == var
        {
            return true;
        }
        if let Some(ref v) = self.current_path_variable
            && v == var
        {
            return true;
        }
        for node in self.arena.nodes() {
            match node {
                AstNode::NodePattern {
                    variable: Some(v), ..
                } if v == var => return true,
                AstNode::EdgePattern {
                    variable: Some(v), ..
                } if v == var => return true,
                AstNode::PathChain {
                    path_variable: Some(v),
                    ..
                } if v == var => return true,
                AstNode::UnwindClause { alias, .. } if alias == var => return true,
                _ => {}
            }
        }
        false
    }

    /// Finds all variable names in the query patterns whose label expression matches any of the given labels.
    pub fn find_variables_by_labels(&self, labels: &[String]) -> Vec<String> {
        let mut vars = Vec::new();
        for node in self.arena.nodes() {
            match node {
                AstNode::NodePattern {
                    variable: Some(var),
                    label_expression: Some(expr),
                    ..
                }
                | AstNode::EdgePattern {
                    variable: Some(var),
                    label_expression: Some(expr),
                    ..
                } if labels.iter().any(|lbl| expr.contains_label(lbl)) && !vars.contains(var) => {
                    vars.push(var.clone());
                }
                _ => {}
            }
        }
        if let Some(ref pending) = self.pending_edge
            && let (Some(var), Some(expr)) = (&pending.variable, &pending.label_expression)
            && labels.iter().any(|lbl| expr.contains_label(lbl))
            && !vars.contains(var)
        {
            vars.push(var.clone());
        }
        vars
    }

    /// Allocates an identifier variable node in the arena.
    #[inline(always)]
    pub fn ident(&mut self, name: impl Into<String>) -> NodeHandle {
        self.arena.alloc(AstNode::Identifier(name.into()))
    }

    /// Allocates a literal value node in the arena.
    #[inline(always)]
    pub fn literal(&mut self, val: impl Into<LiteralValue>) -> NodeHandle {
        self.arena.alloc(AstNode::Literal(val.into()))
    }

    /// Allocates a typed ISO-8601 date literal: `date($param)`.
    ///
    /// The value is validated here so an invalid calendar date fails with
    /// [`Error::InvalidClause`] before it reaches an emitter.
    pub fn lit_date(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::Date(value.into()))
    }

    /// Allocates a typed ISO-8601 zoned date-time literal: `datetime($param)`.
    pub fn lit_datetime(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::DateTime(value.into()))
    }

    /// Allocates a typed ISO-8601 local date-time literal: `localdatetime($param)`.
    pub fn lit_localdatetime(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::LocalDateTime(value.into()))
    }

    /// Allocates a typed ISO-8601 zoned time literal: `time($param)`.
    pub fn lit_time(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::Time(value.into()))
    }

    /// Allocates a typed ISO-8601 local time literal: `localtime($param)`.
    pub fn lit_localtime(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::LocalTime(value.into()))
    }

    /// Allocates a typed ISO-8601 duration literal: `duration($param)`.
    pub fn lit_duration(&mut self, value: impl Into<String>) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::Duration(value.into()))
    }

    /// Allocates a typed 2D spatial point literal: `point($param)`.
    pub fn lit_point_2d(&mut self, srid: u32, x: f64, y: f64) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::Point2D { srid, x, y })
    }

    /// Allocates a typed 3D spatial point literal: `point($param)`.
    pub fn lit_point_3d(&mut self, srid: u32, x: f64, y: f64, z: f64) -> Result<NodeHandle> {
        self.typed_literal(LiteralValue::Point3D { srid, x, y, z })
    }

    fn typed_literal(&mut self, value: LiteralValue) -> Result<NodeHandle> {
        value.validate().map_err(Error::InvalidClause)?;
        Ok(self.literal(value))
    }

    /// Allocates a property access expression node: `variable.property`.
    #[inline(always)]
    pub fn prop(&mut self, var_name: impl Into<String>, property: impl Into<String>) -> NodeHandle {
        let target = self.ident(var_name);
        self.arena.alloc(AstNode::PropertyAccess {
            target,
            property: property.into(),
        })
    }

    /// Allocates a label predicate expression: `variable:Label1:Label2`.
    ///
    /// Every label must be present on the bound node or relationship, matching
    /// the Cypher conjunction spelling `variable:Label1:Label2`.
    pub fn label_predicate(
        &mut self,
        variable: impl Into<String>,
        labels: Vec<String>,
    ) -> NodeHandle {
        self.arena.alloc(AstNode::LabelPredicate {
            variable: variable.into(),
            labels,
        })
    }

    /// Allocates a binary comparison, math, or logical expression.
    #[inline(always)]
    pub fn binary_expr(&mut self, left: NodeHandle, op: BinaryOp, right: NodeHandle) -> NodeHandle {
        self.arena
            .alloc(AstNode::BinaryExpression { left, op, right })
    }

    /// Allocates an arithmetic binary math expression.
    #[inline(always)]
    pub fn math_expr(&mut self, left: NodeHandle, op: BinaryOp, right: NodeHandle) -> NodeHandle {
        self.binary_expr(left, op, right)
    }

    /// Allocates a unary expression (`NOT`, `-`, `IS NULL`, `IS NOT NULL`).
    #[inline(always)]
    pub fn unary_expr(&mut self, op: UnaryOp, operand: NodeHandle) -> NodeHandle {
        self.arena.alloc(AstNode::UnaryExpression { op, operand })
    }

    /// Allocates a logical negation expression: `NOT (operand)`.
    #[inline(always)]
    pub fn not_expr(&mut self, operand: NodeHandle) -> NodeHandle {
        self.unary_expr(UnaryOp::Not, operand)
    }

    /// Allocates an arithmetic negation expression: `-operand`.
    #[inline(always)]
    pub fn neg_expr(&mut self, operand: NodeHandle) -> NodeHandle {
        self.unary_expr(UnaryOp::Neg, operand)
    }

    /// Allocates an `IS NULL` check expression.
    #[inline(always)]
    pub fn is_null_expr(&mut self, operand: NodeHandle) -> NodeHandle {
        self.unary_expr(UnaryOp::IsNull, operand)
    }

    /// Allocates an `IS NOT NULL` check expression.
    #[inline(always)]
    pub fn is_not_null_expr(&mut self, operand: NodeHandle) -> NodeHandle {
        self.unary_expr(UnaryOp::IsNotNull, operand)
    }

    /// Allocates a scalar, string, or temporal function call: `name(args...)`.
    pub fn function(&mut self, name: impl Into<String>, arguments: Vec<NodeHandle>) -> NodeHandle {
        self.arena.alloc(AstNode::FunctionCall {
            name: name.into(),
            arguments,
        })
    }

    /// Allocates a conditional CASE WHEN expression: `CASE [operand] WHEN ... THEN ... [ELSE ...] END`.
    pub fn case_when(
        &mut self,
        operand: Option<NodeHandle>,
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        else_branch: Option<NodeHandle>,
    ) -> NodeHandle {
        self.arena.alloc(AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        })
    }

    /// Allocates a list comprehension: `[x IN list WHERE ... | ...]`.
    pub fn list_comprehension(
        &mut self,
        variable: impl Into<String>,
        list_expression: NodeHandle,
        where_filter: Option<NodeHandle>,
        map_expression: Option<NodeHandle>,
    ) -> NodeHandle {
        self.arena.alloc(AstNode::ListComprehension {
            variable: variable.into(),
            list_expression,
            where_filter,
            map_expression,
        })
    }

    /// Allocates a pattern comprehension: `[(path) WHERE ... | ...]`.
    pub fn pattern_comprehension(
        &mut self,
        path: NodeHandle,
        where_filter: Option<NodeHandle>,
        projection: NodeHandle,
    ) -> NodeHandle {
        self.arena.alloc(AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        })
    }

    /// Allocates an existential subquery block: `EXISTS { MATCH ... }`.
    pub fn exists_subquery(&mut self, subquery: NodeHandle) -> NodeHandle {
        self.arena.alloc(AstNode::ExistsSubquery { subquery })
    }

    /// Allocates a scalar subquery count block: `COUNT { ... }`.
    pub fn count_subquery(&mut self, subquery: NodeHandle) -> NodeHandle {
        self.arena.alloc(AstNode::CountSubquery { subquery })
    }

    /// Builds and imports a scalar list-collecting subquery expression:
    /// `COLLECT { <subquery> }`.
    ///
    /// The subquery is built as an isolated fragment, so it may read names the
    /// enclosing query binds. A body that breaks a finish-time rule records
    /// [`Error::InvalidClause`] on this builder instead of panicking; scope
    /// validation later rejects a body that does not return exactly one column
    /// or that contains a mutation.
    pub fn collect_subquery(&mut self, subquery: QueryBuilder) -> NodeHandle {
        match subquery.try_build_unchecked() {
            Ok((sub_arena, sub_handle)) => {
                let sub_handle = self.import_subarena(sub_arena, sub_handle);
                self.collect_subquery_handle(sub_handle)
            }
            Err(error) => {
                self.record_build_error(error.to_string());
                self.literal(LiteralValue::Null)
            }
        }
    }

    /// Allocates a `COLLECT { ... }` expression around an already imported subquery handle.
    ///
    /// An empty body records [`Error::InvalidClause`] on this builder and
    /// returns a null literal placeholder.
    pub fn collect_subquery_handle(&mut self, subquery: NodeHandle) -> NodeHandle {
        if self.subquery_body_has_no_clauses(subquery) {
            self.record_build_error(
                "a COLLECT subquery body must contain at least one clause; build it with MATCH, UNWIND or another read clause and end it with a single RETURN projection".to_string(),
            );
            return self.literal(LiteralValue::Null);
        }
        self.arena.alloc(AstNode::CollectSubquery { subquery })
    }

    /// Appends an anonymous `CALL { [WITH imports] <subquery> }` clause.
    pub fn call_subquery(
        &mut self,
        subquery: QueryBuilder,
        import_variables: Vec<String>,
    ) -> &mut Self {
        match subquery.try_build_unchecked() {
            Ok((sub_arena, sub_handle)) => {
                let sub_handle = self.import_subarena(sub_arena, sub_handle);
                self.call_subquery_handle(sub_handle, import_variables)
            }
            Err(error) => {
                self.record_build_error(error.to_string());
                self
            }
        }
    }

    /// Appends an anonymous `CALL { [WITH imports] <subquery> } IN TRANSACTIONS
    /// [OF <batch_size> ROWS]` clause.
    pub fn call_subquery_in_transactions(
        &mut self,
        subquery: QueryBuilder,
        import_variables: Vec<String>,
        batch_size: Option<u64>,
    ) -> &mut Self {
        match subquery.try_build_unchecked() {
            Ok((sub_arena, sub_handle)) => {
                let sub_handle = self.import_subarena(sub_arena, sub_handle);
                self.call_subquery_in_transactions_handle(sub_handle, import_variables, batch_size)
            }
            Err(error) => {
                self.record_build_error(error.to_string());
                self
            }
        }
    }

    /// Appends a `CALL { [WITH imports] <subquery> }` clause around an already
    /// imported subquery handle.
    pub fn call_subquery_handle(
        &mut self,
        subquery: NodeHandle,
        import_variables: Vec<String>,
    ) -> &mut Self {
        self.push_call_subquery(subquery, import_variables, false, None)
    }

    /// Appends a `CALL { ... } IN TRANSACTIONS [OF <batch_size> ROWS]` clause
    /// around an already imported subquery handle.
    pub fn call_subquery_in_transactions_handle(
        &mut self,
        subquery: NodeHandle,
        import_variables: Vec<String>,
        batch_size: Option<u64>,
    ) -> &mut Self {
        self.push_call_subquery(subquery, import_variables, true, batch_size)
    }

    fn push_call_subquery(
        &mut self,
        subquery: NodeHandle,
        import_variables: Vec<String>,
        in_transactions: bool,
        batch_size: Option<u64>,
    ) -> &mut Self {
        if self.reject_clause_after_return("CALL") {
            return self;
        }
        if self.subquery_body_has_no_clauses(subquery) {
            self.record_build_error(
                "a CALL subquery body must contain at least one clause; build it with MATCH, UNWIND or a write clause and end it with a RETURN or a write clause".to_string(),
            );
            return self;
        }
        if !in_transactions && batch_size.is_some() {
            self.record_build_error(
                "batch_size is only valid for CALL { ... } IN TRANSACTIONS; drop batch_size or set in_transactions=true".to_string(),
            );
            return self;
        }
        if in_transactions && batch_size == Some(0) {
            self.record_build_error(
                "IN TRANSACTIONS batch size must be a positive integer".to_string(),
            );
            return self;
        }
        if let Some(size) = batch_size
            && size > i64::MAX as u64
        {
            self.record_build_error(format!(
                "IN TRANSACTIONS batch size {size} does not fit in a signed 64-bit integer; use at most {}",
                i64::MAX
            ));
            return self;
        }
        let mut seen: Vec<&str> = Vec::with_capacity(import_variables.len());
        for name in &import_variables {
            if let Err(error) = crate::emitters::validate_identifier("CALL subquery import", name) {
                self.record_build_error(error.to_string());
                return self;
            }
            if seen.contains(&name.as_str()) {
                self.record_build_error(format!(
                    "duplicate CALL subquery import `{name}`: each imported variable may appear only once"
                ));
                return self;
            }
            seen.push(name);
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = true;
        let call = self.arena.alloc(AstNode::CallSubquery {
            subquery,
            import_variables,
            in_transactions,
            batch_size,
        });
        self.clauses.push(QueryClause::CallSubquery(call));
        self
    }

    /// Returns true when `subquery` is an empty query statement or union with no
    /// clauses, which every engine rejects as a `CALL`/`COLLECT` body.
    fn subquery_body_has_no_clauses(&self, subquery: NodeHandle) -> bool {
        match self.arena.get(subquery) {
            Ok(AstNode::QueryStatement { clauses, .. }) => clauses.is_empty(),
            Ok(AstNode::UnionStatement { queries, .. }) => queries.is_empty(),
            _ => false,
        }
    }

    /// Allocates a list literal of expression handles: `[expr1, expr2, ...]`.
    pub fn list_literal(&mut self, items: Vec<NodeHandle>) -> NodeHandle {
        self.arena.alloc(AstNode::ListLiteral(items))
    }

    /// Allocates a map literal of expression handles: `{key1: expr1, key2: expr2}`.
    pub fn map_literal(&mut self, entries: Vec<(String, NodeHandle)>) -> NodeHandle {
        if let Err(error) = crate::emitters::validate_map_literal_structure(&entries) {
            self.record_build_error(error.to_string());
        }
        self.arena.alloc(AstNode::MapLiteral(entries))
    }

    /// Allocates a map projection over `target`: `target {.prop, .*, key: expr}`.
    pub fn map_projection(
        &mut self,
        target: NodeHandle,
        elements: Vec<MapProjectionElement>,
    ) -> NodeHandle {
        if let Err(error) = crate::emitters::validate_map_projection_structure(&elements) {
            self.record_build_error(error.to_string());
        }
        match crate::emitters::is_map_projection_target(&self.arena, target) {
            Ok(true) => {}
            Ok(false) => self.record_build_error(
                "Invalid map projection target: a map projection must target a bound variable (a node, a relationship, or a WITH/UNWIND-bound value); select the value with an identifier such as `p` instead of a property, literal or other expression".to_string(),
            ),
            Err(error) => self.record_build_error(error.to_string()),
        }
        self.arena
            .alloc(AstNode::MapProjection { target, elements })
    }

    /// Allocates an explicit named parameter node: `$param_name`.
    #[inline(always)]
    pub fn param(&mut self, name: impl Into<String>) -> NodeHandle {
        self.arena.alloc(AstNode::Parameter(name.into()))
    }

    /// Adds an UNWIND batch expansion clause: `UNWIND <expr> AS <alias>`.
    pub fn unwind(&mut self, expr: NodeHandle, alias: impl Into<String>) -> &mut Self {
        if self.reject_clause_after_return("UNWIND") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let unwind = self.arena.alloc(AstNode::UnwindClause {
            expression: expr,
            alias: alias.into(),
        });
        self.clauses.push(QueryClause::Unwind(unwind));
        self
    }

    /// Adds an UNWIND batch parameter expansion clause: `UNWIND $param_name AS <alias>`.
    pub fn unwind_param(
        &mut self,
        param_name: impl Into<String>,
        alias: impl Into<String>,
    ) -> &mut Self {
        if self.reject_clause_after_return("UNWIND") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let expr = self.param(param_name);
        let unwind = self.arena.alloc(AstNode::UnwindClause {
            expression: expr,
            alias: alias.into(),
        });
        self.clauses.push(QueryClause::Unwind(unwind));
        self
    }

    /// Adds a LOAD CSV ingestion clause: `LOAD CSV [WITH HEADERS] FROM <url> AS <alias>`.
    pub fn load_csv(
        &mut self,
        url: impl Into<String>,
        with_headers: bool,
        alias: impl Into<String>,
    ) -> &mut Self {
        if self.reject_clause_after_return("LOAD CSV") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let url_expr = self.literal(url.into());
        let clause = self.arena.alloc(AstNode::LoadCsvClause {
            url: url_expr,
            with_headers,
            alias: alias.into(),
        });
        self.clauses.push(QueryClause::LoadCsv(clause));
        self
    }

    /// Starts a database procedure call: `CALL <procedure_name>(<arguments>) [YIELD ...]`.
    ///
    /// The name is one or more identifiers joined by single dots and every
    /// argument is an expression handle. The call joins the ordered clause
    /// pipeline at this point, so a preceding `MATCH` keeps its bindings and a
    /// following `RETURN` or `WITH` sees the yielded names. When the call is the
    /// only clause (and no RETURN or pagination modifier is pending), the
    /// builder finishes with a standalone [`AstNode::ProcedureCall`] root and
    /// emits the same text as before.
    ///
    /// A predicate written after the call filters that call only: it is
    /// lowered to a linear filter before the next clause starts, so a following
    /// `CREATE`, `MERGE`, `SET`, `DELETE`, `MATCH`, `UNWIND`, `WITH` or `CALL`
    /// never absorbs it.
    pub fn call_procedure(
        &mut self,
        procedure_name: impl Into<String>,
        arguments: Vec<NodeHandle>,
    ) -> &mut Self {
        if self.reject_clause_after_return("CALL") {
            return self;
        }
        self.flush_current_path();
        self.clause_mode = None;
        self.flush_call_where_predicates();
        self.call_clause_active = true;
        let name_str: String = procedure_name.into();
        let (namespace, procedure) = if let Some(last_dot) = name_str.rfind('.') {
            (
                Some(name_str[..last_dot].to_string()),
                name_str[last_dot + 1..].to_string(),
            )
        } else {
            (None, name_str)
        };
        let call_handle = self.arena.alloc(AstNode::ProcedureCall {
            execution_mode: self.execution_mode,
            namespace,
            procedure,
            arguments,
            yield_items: vec![],
        });
        self.procedure_call = Some(call_handle);
        self.clauses.push(QueryClause::ProcedureCall(call_handle));
        self
    }

    /// Sets YIELD items for a procedure call: `YIELD col1, col2`.
    ///
    /// Each entry binds the procedure output field, or its alias in
    /// `<field> AS <alias>`; repeating a bound name is rejected because the
    /// engines reject the resulting duplicate variable declaration.
    pub fn yield_items(&mut self, items: Vec<String>) -> &mut Self {
        if self.reject_clause_after_return("YIELD") {
            return self;
        }
        let mut seen: Vec<&str> = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            let Some(output) = crate::emitters::yield_item_output_name(item) else {
                continue;
            };
            if seen.contains(&output) {
                self.record_build_error(format!(
                    "duplicate yield output name `{output}` at yield item {index}: each YIELD entry must bind a different name; rename one entry with `<field> AS <alias>`"
                ));
                return self;
            }
            seen.push(output);
        }
        if let Some(Ok(AstNode::ProcedureCall { yield_items, .. })) =
            self.procedure_call.map(|h| self.arena.get_mut(h))
        {
            *yield_items = items;
        }
        self
    }

    /// Constructs a cross-dialect full-text search procedure call and YIELD projection.
    ///
    /// Resolves target procedure names and query adaptations (e.g. Memgraph MAGE Tantivy
    /// `data.` prefixing, Neo4j `db.index.fulltext...`, FalkorDB `db.idx.fulltext...`)
    /// based on the target `dialect` and entity type.
    #[allow(clippy::too_many_arguments)]
    pub fn fulltext_search(
        &mut self,
        dialect: DdlDialect,
        is_relationship: bool,
        target_name: &str,
        falkordb_target: &str,
        query_string: &str,
        properties: &[String],
        yield_node: Option<&str>,
        yield_score: Option<&str>,
    ) -> &mut Self {
        let resolved = resolve_fulltext_search(
            dialect,
            is_relationship,
            target_name,
            falkordb_target,
            query_string,
            properties,
        );
        let arg0 = self.literal(resolved.target_argument);
        let arg1 = self.literal(resolved.query_string);
        self.call_procedure(resolved.procedure, vec![arg0, arg1]);

        let y_node = yield_node.unwrap_or(resolved.yield_entity);
        let y_score = yield_score.unwrap_or("score");

        let node_item = if y_node != resolved.yield_entity {
            format!("{} AS {}", resolved.yield_entity, y_node)
        } else {
            resolved.yield_entity.to_string()
        };
        let score_item = if y_score != "score" {
            format!("score AS {}", y_score)
        } else {
            "score".to_string()
        };
        self.yield_items(vec![node_item, score_item]);
        self
    }

    // ========================================================
    // MATCH & Path Chaining (Memgraph & GQLAlchemy Pattern)
    // ========================================================

    /// Starts a new mandatory `MATCH` block.
    pub fn r#match(&mut self) -> &mut Self {
        if self.reject_clause_after_return("MATCH") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.clause_mode = Some(ClauseMode::Match);
        self.is_optional_match = false;
        self.last_merged_variable = None;
        self
    }

    /// Starts a new `OPTIONAL MATCH` block.
    pub fn optional_match(&mut self) -> &mut Self {
        if self.reject_clause_after_return("OPTIONAL MATCH") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.clause_mode = Some(ClauseMode::OptionalMatch);
        self.is_optional_match = true;
        self.last_merged_variable = None;
        self
    }

    /// Starts a new `CREATE` mutation block: `CREATE (p:Person {name: 'Alice'})`.
    pub fn create(&mut self) -> &mut Self {
        if self.reject_clause_after_return("CREATE") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.clause_mode = Some(ClauseMode::Create);
        self.last_merged_variable = None;
        self
    }

    /// Starts a new `MERGE` idempotent upsert block: `MERGE (p:Person {id: $__v0})`.
    pub fn merge(&mut self) -> &mut Self {
        if self.reject_clause_after_return("MERGE") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.clause_mode = Some(ClauseMode::Merge);
        self.last_merged_variable = None;
        self
    }

    /// Creates a relationship between two variables already bound earlier in the query:
    /// `CREATE (source)-[variable:TYPE {props}]->(target)`.
    ///
    /// The source and target must already be bound by a `MATCH`/`OPTIONAL MATCH` or by
    /// an earlier `CREATE` in the same builder. Their pattern is emitted as a bare
    /// variable reference (e.g. `(a)`), never with labels or properties. Relationship
    /// properties are emitted inline and become query parameters.
    ///
    /// OpenCypher `CREATE` requires a direction, so an [`Direction::Undirected`]
    /// relationship is created as an outgoing edge from `source` to `target`.
    ///
    /// Returns an error naming the offending alias when an endpoint is unbound.
    pub fn create_relationship(
        &mut self,
        source: impl Into<String>,
        rel_type: impl Into<String>,
        direction: Direction,
        rel_variable: Option<impl Into<String>>,
        target: impl Into<String>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> Result<&mut Self> {
        let source: String = source.into();
        let target: String = target.into();
        let rel_type: String = rel_type.into();
        let rel_variable: Option<String> = rel_variable.map(Into::into);
        let properties: Vec<(String, LiteralValue)> = properties
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect();

        self.flush_current_path();
        self.require_bound_relationship_endpoint(&source, "source")?;
        self.require_bound_relationship_endpoint(&target, "target")?;

        self.create();
        self.append_relationship_path(
            &source,
            &rel_type,
            direction_for_creation(direction),
            rel_variable,
            &target,
            properties,
        );
        Ok(self)
    }

    /// Idempotently upserts a relationship between two already-bound variables:
    /// `MERGE (source)-[variable:TYPE {key_props}]->(target)` with optional
    /// `ON CREATE SET` / `ON MATCH SET` assignments.
    ///
    /// `key_properties` are emitted inline in the MERGE pattern. `shared_properties`
    /// are applied with `ON CREATE SET` and `ON MATCH SET`, while
    /// `create_only_properties` are applied with `ON CREATE SET` only, mirroring the
    /// node MERGE key policy. Supplying either kind of set property requires a
    /// relationship variable alias so the assignments have a target.
    ///
    /// An [`Direction::Undirected`] relationship is merged as an outgoing edge from
    /// `source` to `target`, because Cypher requires a direction.
    pub fn merge_relationship(
        &mut self,
        source: impl Into<String>,
        rel_type: impl Into<String>,
        direction: Direction,
        rel_variable: Option<impl Into<String>>,
        target: impl Into<String>,
        properties: MergeRelationshipProperties,
    ) -> Result<&mut Self> {
        let source: String = source.into();
        let target: String = target.into();
        let rel_type: String = rel_type.into();
        let rel_variable: Option<String> = rel_variable.map(Into::into);

        self.flush_current_path();
        self.require_bound_relationship_endpoint(&source, "source")?;
        self.require_bound_relationship_endpoint(&target, "target")?;

        if rel_variable.is_none()
            && !(properties.shared.is_empty() && properties.create_only.is_empty())
        {
            return Err(Error::InvalidClause(
                "merge_relationship requires a relationship variable alias when applying properties with ON CREATE SET / ON MATCH SET; pass a relationship variable (e.g. 'r')"
                    .to_string(),
            ));
        }

        self.merge();
        let variable_for_sets = rel_variable.clone();
        self.append_relationship_path(
            &source,
            &rel_type,
            direction_for_creation(direction),
            rel_variable,
            &target,
            properties.key,
        );

        if let Some(variable) = variable_for_sets {
            for (name, value) in properties.shared {
                self.on_create_and_match_set(variable.clone(), name, value);
            }
            for (name, value) in properties.create_only {
                self.on_create_set(variable.clone(), name, value);
            }
        }
        Ok(self)
    }

    /// Validates that a relationship endpoint alias is already bound in this query.
    fn require_bound_relationship_endpoint(&self, alias: &str, role: &str) -> Result<()> {
        if alias.trim().is_empty() {
            return Err(Error::InvalidClause(format!(
                "Cannot create relationship: {role} node alias must not be empty"
            )));
        }
        if !self.is_variable_declared(alias) {
            return Err(Error::InvalidClause(format!(
                "Cannot create relationship: {role} node alias '{alias}' is not bound by a MATCH or earlier CREATE clause in this query"
            )));
        }
        Ok(())
    }

    /// Appends a relationship path between two bound variables to the active clause.
    fn append_relationship_path(
        &mut self,
        source: &str,
        rel_type: &str,
        direction: Direction,
        rel_variable: Option<String>,
        target: &str,
        properties: Vec<(String, LiteralValue)>,
    ) {
        self.node_var(source);
        match direction {
            Direction::Outgoing => {
                self.to_with_props(vec![rel_type.to_string()], rel_variable, properties);
            }
            Direction::Incoming => {
                self.from_with_props(vec![rel_type.to_string()], rel_variable, properties);
            }
            Direction::Undirected => {
                self.edge_with_props(vec![rel_type.to_string()], rel_variable, properties);
            }
        }
        self.node_var(target);
    }

    /// Builds a relationship navigation pattern that matches a source node by a
    /// property key and traverses one relationship step in the declared
    /// direction:
    ///
    /// `MATCH (source:Source {key: key_value})-[rel:TYPE]->(target:Target)`.
    ///
    /// No `RETURN` clause is emitted, so callers can add filters with
    /// [`Self::where_property`] / [`Self::where_expr`] and project the targets
    /// with [`Self::select_expr`] and [`Self::return`].
    pub fn navigate_relationship(&mut self, spec: &RelationshipNavigationSpec) -> &mut Self {
        self.r#match();
        self.node_with_props(
            Some(spec.source.variable.clone()),
            spec.source.labels.clone(),
            vec![(spec.source.key.clone(), spec.source.key_value.clone())],
        );
        self.apply_edge_direction(
            spec.direction,
            spec.rel_type.clone(),
            spec.rel_variable.clone(),
        );
        self.node(
            Some(spec.target.variable.clone()),
            spec.target.labels.clone(),
        );
        self
    }

    /// Builds a complete navigation query: matches the source by key, traverses
    /// in the declared direction, applies optional target property filters and
    /// returns the target variable.
    ///
    /// Each filter is `(target_property, comparison, value)`. Pass an empty
    /// slice to return every traversed target.
    pub fn build_navigation_query(
        &mut self,
        spec: &RelationshipNavigationSpec,
        filters: &[(String, BinaryOp, LiteralValue)],
    ) -> &mut Self {
        self.navigate_relationship(spec);
        for (property, operator, value) in filters {
            self.where_property(
                spec.target.variable.clone(),
                property.clone(),
                *operator,
                value.clone(),
            );
        }
        self.r#return();
        let target = self.ident(spec.target.variable.clone());
        self.select_expr(target, None::<String>);
        self
    }

    /// Builds a statement that connects two nodes matched by key:
    ///
    /// `MATCH (source:Source {key: value}) MATCH (target:Target {key: value}) CREATE (source)-[:TYPE]->(target)`.
    ///
    /// Incoming direction is materialized as `(source)<-[:TYPE]-(target)`, so the
    /// edge still runs from `target` to `source`. Undirected is created outgoing
    /// from `source` to `target`, matching [`Self::create_relationship`].
    pub fn connect_relationship(&mut self, spec: &RelationshipConnectSpec) -> Result<&mut Self> {
        self.r#match();
        self.node_with_props(
            Some(spec.source.variable.clone()),
            spec.source.labels.clone(),
            vec![(spec.source.key.clone(), spec.source.key_value.clone())],
        );
        self.r#match();
        self.node_with_props(
            Some(spec.target.variable.clone()),
            spec.target.labels.clone(),
            vec![(spec.target.key.clone(), spec.target.key_value.clone())],
        );
        self.create_relationship(
            spec.source.variable.clone(),
            spec.rel_type.clone(),
            spec.direction,
            None::<String>,
            spec.target.variable.clone(),
            spec.properties.clone(),
        )
    }

    /// Builds a statement that disconnects two nodes matched by key:
    ///
    /// `MATCH (source:Source {key: value})-[rel:TYPE]->(target:Target {key: value}) DELETE rel`.
    ///
    /// The direction is applied to the matched pattern, so an incoming
    /// declaration deletes the edge that runs from `target` to `source`.
    pub fn disconnect_relationship(
        &mut self,
        spec: &RelationshipDisconnectSpec,
    ) -> Result<&mut Self> {
        self.r#match();
        self.node_with_props(
            Some(spec.source.variable.clone()),
            spec.source.labels.clone(),
            vec![(spec.source.key.clone(), spec.source.key_value.clone())],
        );
        self.apply_edge_direction(
            spec.direction,
            spec.rel_type.clone(),
            Some(spec.rel_variable.clone()),
        );
        self.node_with_props(
            Some(spec.target.variable.clone()),
            spec.target.labels.clone(),
            vec![(spec.target.key.clone(), spec.target.key_value.clone())],
        );
        self.delete(vec![spec.rel_variable.clone()]);
        Ok(self)
    }

    /// Batched connect and disconnect builder.
    ///
    /// Connect emits
    /// `UNWIND $batch AS row MATCH (source:Source {key: value}) MATCH (target:Target {key: row}) CREATE (source)-[:TYPE]->(target)`;
    /// disconnect emits the same match with a relationship variable and
    /// `DELETE rel`. The batch parameter is supplied at execution time as a list
    /// of target key values.
    pub fn relationship_batch(&mut self, spec: &RelationshipBatchSpec) -> Result<&mut Self> {
        let batch_expr = self.param(spec.batch_param.clone());
        self.unwind(batch_expr, spec.row_alias.clone());
        if let Some(rel_variable) = &spec.rel_variable {
            self.r#match();
            self.node_with_props(
                Some(spec.source.variable.clone()),
                spec.source.labels.clone(),
                vec![(spec.source.key.clone(), spec.source.key_value.clone())],
            );
            self.apply_edge_direction(
                spec.direction,
                spec.rel_type.clone(),
                Some(rel_variable.clone()),
            );
            let key_expr = self.ident(spec.row_alias.clone());
            self.node_with_prop_exprs(
                Some(spec.target.variable.clone()),
                spec.target.labels.clone(),
                vec![(spec.target.key.clone(), key_expr)],
            );
            self.delete(vec![rel_variable.clone()]);
            Ok(self)
        } else {
            self.r#match();
            self.node_with_props(
                Some(spec.source.variable.clone()),
                spec.source.labels.clone(),
                vec![(spec.source.key.clone(), spec.source.key_value.clone())],
            );
            self.r#match();
            let key_expr = self.ident(spec.row_alias.clone());
            self.node_with_prop_exprs(
                Some(spec.target.variable.clone()),
                spec.target.labels.clone(),
                vec![(spec.target.key.clone(), key_expr)],
            );
            self.create_relationship(
                spec.source.variable.clone(),
                spec.rel_type.clone(),
                spec.direction,
                None::<String>,
                spec.target.variable.clone(),
                spec.properties.clone(),
            )
        }
    }

    /// Builds a batched relationship eager-loading query:
    /// `MATCH (src:Source)<dir rel:TYPE>(dst:Target) WHERE src.<key> IN $<keys_param> RETURN ...`.
    ///
    /// Projects `src.<source_key> AS <source_key_alias>`, every `(prop, alias)` pair in
    /// `target_columns` and `edge_columns`, and any requested element metadata columns
    /// (`elementId`/`labels` on `cypher`/`cypher_25`, `id`/`labels` on `falkordb`/`age`,
    /// omitted on `iso_gql`/`sql_pgq`/`duck_pgq`).
    pub fn selectin_relationship(&mut self, spec: &SelectInLoadSpec) -> Result<&mut Self> {
        if let Some(err_msg) = self.build_error.take() {
            return Err(Error::InvalidClause(err_msg));
        }
        if self.has_return {
            return Err(Error::InvalidClause(
                "Cannot call selectin_relationship after RETURN".to_string(),
            ));
        }
        if self.union_started {
            return Err(Error::InvalidClause(
                "Cannot call selectin_relationship after UNION".to_string(),
            ));
        }
        validate_selectin_spec(spec)?;

        self.r#match();
        self.node(
            Some(spec.source_variable.clone()),
            spec.source_labels.clone(),
        );
        self.apply_edge_direction(
            spec.direction,
            spec.rel_type.clone(),
            Some(spec.rel_variable.clone()),
        );
        self.node(
            Some(spec.target_variable.clone()),
            spec.target_labels.clone(),
        );

        let left = self.prop(spec.source_variable.clone(), spec.source_key.clone());
        let right = self.param(spec.keys_param.clone());
        let pred = self.binary_expr(left, BinaryOp::In, right);
        self.where_expr(pred);

        self.r#return();
        self.field(
            spec.source_variable.clone(),
            spec.source_key.clone(),
            Some(spec.source_key_alias.clone()),
        );
        for (prop, alias) in &spec.target_columns {
            self.field(
                spec.target_variable.clone(),
                prop.clone(),
                Some(alias.clone()),
            );
        }
        for (prop, alias) in &spec.edge_columns {
            self.field(spec.rel_variable.clone(), prop.clone(), Some(alias.clone()));
        }
        if let Some(alias) = &spec.target_element_id_alias {
            let target_ident = self.ident(spec.target_variable.clone());
            let expr = self.function("elementId", vec![target_ident]);
            self.arena
                .mark_selectin_metadata(expr, crate::ast::SelectInMetadataKind::ElementId);
            self.select_expr(expr, Some(alias.clone()));
        }
        if let Some(alias) = &spec.target_labels_alias {
            let target_ident = self.ident(spec.target_variable.clone());
            let expr = self.function("labels", vec![target_ident]);
            self.arena
                .mark_selectin_metadata(expr, crate::ast::SelectInMetadataKind::Labels);
            self.select_expr(expr, Some(alias.clone()));
        }
        if let Some(alias) = &spec.edge_element_id_alias {
            let rel_ident = self.ident(spec.rel_variable.clone());
            let expr = self.function("elementId", vec![rel_ident]);
            self.arena
                .mark_selectin_metadata(expr, crate::ast::SelectInMetadataKind::ElementId);
            self.select_expr(expr, Some(alias.clone()));
        }
        if let Some(err_msg) = self.build_error.take() {
            return Err(Error::InvalidClause(err_msg));
        }
        Ok(self)
    }

    fn apply_edge_direction(
        &mut self,
        direction: Direction,
        rel_type: String,
        rel_variable: Option<String>,
    ) {
        match direction {
            Direction::Outgoing => {
                self.to(vec![rel_type], rel_variable);
            }
            Direction::Incoming => {
                self.from(vec![rel_type], rel_variable);
            }
            Direction::Undirected => {
                self.edge(vec![rel_type], rel_variable);
            }
        }
    }

    /// Adds an `ON CREATE SET target.prop = value` assignment to the active MERGE block.
    pub fn on_create_set(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        val: impl Into<LiteralValue>,
    ) -> &mut Self {
        let value = self.literal(val);
        self.on_create_set_expr(var, prop, value)
    }

    /// Adds an `ON CREATE SET target.prop = expr` assignment using an explicit AST expression handle.
    pub fn on_create_set_expr(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        expr: NodeHandle,
    ) -> &mut Self {
        let target = self.prop(var, prop);
        let item = self.arena.alloc(AstNode::SetItem {
            target,
            value: expr,
            is_merge: false,
        });
        self.current_on_create_set.push(item);
        self
    }

    /// Adds an `ON MATCH SET target.prop = value` assignment to the active MERGE block.
    pub fn on_match_set(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        val: impl Into<LiteralValue>,
    ) -> &mut Self {
        let value = self.literal(val);
        self.on_match_set_expr(var, prop, value)
    }

    /// Adds an `ON MATCH SET target.prop = expr` assignment using an explicit AST expression handle.
    pub fn on_match_set_expr(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        expr: NodeHandle,
    ) -> &mut Self {
        let target = self.prop(var, prop);
        let item = self.arena.alloc(AstNode::SetItem {
            target,
            value: expr,
            is_merge: false,
        });
        self.current_on_match_set.push(item);
        self
    }

    /// Adds assignments to BOTH `ON CREATE SET` and `ON MATCH SET` sharing the same literal value.
    pub fn on_create_and_match_set(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        val: impl Into<LiteralValue>,
    ) -> &mut Self {
        let var_s: String = var.into();
        let prop_s: String = prop.into();
        let value = self.literal(val);
        self.on_create_set_expr(var_s.clone(), prop_s.clone(), value);
        self.on_match_set_expr(var_s, prop_s, value);
        self
    }

    /// Adds a `SET target.prop = value` property assignment to the active statement.
    pub fn set_property(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        val: impl Into<LiteralValue>,
    ) -> &mut Self {
        let value = self.literal(val);
        self.set_property_expr(var, prop, value)
    }

    /// Adds a `SET target.prop = expr` property assignment using an explicit AST expression handle.
    pub fn set_property_expr(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        expr: NodeHandle,
    ) -> &mut Self {
        if self.reject_clause_after_return("SET") {
            return self;
        }
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let target = self.prop(var, prop);
        let item = self.arena.alloc(AstNode::SetItem {
            target,
            value: expr,
            is_merge: false,
        });
        self.current_set_items.push(item);
        self
    }

    /// Adds a `SET var += map` map merge assignment to the active statement.
    pub fn set_merge(
        &mut self,
        var: impl Into<String>,
        val_map: impl Into<LiteralValue>,
    ) -> &mut Self {
        let value = self.literal(val_map);
        self.set_merge_expr(var, value)
    }

    /// Adds a `SET var += expr` map merge assignment using an explicit AST expression handle.
    pub fn set_merge_expr(&mut self, var: impl Into<String>, expr: NodeHandle) -> &mut Self {
        if self.reject_clause_after_return("SET") {
            return self;
        }
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let target = self.ident(var);
        let item = self.arena.alloc(AstNode::SetItem {
            target,
            value: expr,
            is_merge: true,
        });
        self.current_set_items.push(item);
        self
    }

    /// Adds a `DELETE` clause for one or more entity variables.
    pub fn delete(&mut self, targets: Vec<impl Into<String>>) -> &mut Self {
        if self.reject_clause_after_return("DELETE") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let target_handles = targets.into_iter().map(|t| self.ident(t)).collect();
        let del = self.arena.alloc(AstNode::DeleteClause {
            detach: false,
            targets: target_handles,
        });
        self.clauses.push(QueryClause::Mutation(del));
        self
    }

    /// Adds a `DETACH DELETE` clause for one or more entity variables.
    pub fn detach_delete(&mut self, targets: Vec<impl Into<String>>) -> &mut Self {
        if self.reject_clause_after_return("DETACH DELETE") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let target_handles = targets.into_iter().map(|t| self.ident(t)).collect();
        let del = self.arena.alloc(AstNode::DeleteClause {
            detach: true,
            targets: target_handles,
        });
        self.clauses.push(QueryClause::Mutation(del));
        self
    }

    /// Adds a `REMOVE` clause for removing a property: `REMOVE var.prop`.
    pub fn remove_property(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
    ) -> &mut Self {
        if self.reject_clause_after_return("REMOVE") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let target = self.prop(var, prop);
        let rem = self.arena.alloc(AstNode::RemoveClause {
            items: vec![target],
        });
        self.clauses.push(QueryClause::Mutation(rem));
        self
    }

    /// Defines a node in the graph traversal path: `(variable:Label1:Label2)`.
    ///
    /// If an edge traversal (`.to()`, `.from()`, or `.edge()`) is currently pending,
    /// this node serves as the destination target for that relationship.
    pub fn node(
        &mut self,
        variable: Option<impl Into<String>>,
        labels: Vec<impl Into<String>>,
    ) -> &mut Self {
        let label_expr = LabelExpression::from_labels(labels.into_iter().map(Into::into));
        self.node_pattern_internal(variable.map(Into::into), label_expr)
    }

    /// Defines a node with an explicit typed [`LabelExpression`].
    pub fn node_expr(
        &mut self,
        variable: Option<impl Into<String>>,
        expr: LabelExpression,
    ) -> &mut Self {
        self.node_pattern_internal(variable.map(Into::into), Some(expr))
    }

    /// Defines a node with an explicit typed [`LabelExpression`] and inline
    /// property equality predicates whose right-hand sides are expression handles.
    pub fn node_expr_with_prop_exprs(
        &mut self,
        variable: Option<impl Into<String>>,
        expr: LabelExpression,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.node_pattern_internal_with_predicates(var, Some(expr), preds)
    }

    /// Defines a node with inline property equality predicates: `(variable:Label {prop: val, ...})`.
    pub fn node_with_props(
        &mut self,
        variable: Option<impl Into<String>>,
        labels: Vec<impl Into<String>>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> &mut Self {
        let label_expr = LabelExpression::from_labels(labels.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let mut preds = Vec::with_capacity(properties.len());
        for (prop, val) in properties {
            let p_str: String = prop.into();
            let v_lit: LiteralValue = val.into();
            let left = if let Some(ref v) = var {
                self.prop(v, &p_str)
            } else {
                self.ident(&p_str)
            };
            let right = self.literal(v_lit);
            let pred = self.arena.alloc(AstNode::BinaryExpression {
                left,
                op: BinaryOp::Eq,
                right,
            });
            preds.push(pred);
        }
        self.node_pattern_internal_with_predicates(var, label_expr, preds)
    }

    /// Defines a node with inline property equality predicates whose right-hand
    /// sides are arbitrary expression handles.
    ///
    /// This is the expression-handle counterpart of [`Self::node_with_props`]:
    /// it accepts parameters and other expressions, not only literals, and
    /// emits the same `(variable:Label {prop: expr, ...})` pattern shape.
    pub fn node_with_prop_exprs(
        &mut self,
        variable: Option<impl Into<String>>,
        labels: Vec<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let label_expr = LabelExpression::from_labels(labels.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.node_pattern_internal_with_predicates(var, label_expr, preds)
    }

    /// Alias for [`Self::node_with_props`].
    #[inline(always)]
    pub fn node_properties(
        &mut self,
        variable: Option<impl Into<String>>,
        labels: Vec<impl Into<String>>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> &mut Self {
        self.node_with_props(variable, labels, properties)
    }

    /// Builds `prop = expression` equality predicates for a pattern's inline
    /// property map, using the pattern variable when it has one and a bare
    /// property identifier otherwise.
    fn pattern_prop_predicates(
        &mut self,
        variable: Option<&str>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> Vec<NodeHandle> {
        let mut preds = Vec::with_capacity(properties.len());
        for (prop, right) in properties {
            let p_str: String = prop.into();
            let left = if let Some(v) = variable {
                self.prop(v, &p_str)
            } else {
                self.ident(&p_str)
            };
            let pred = self.arena.alloc(AstNode::BinaryExpression {
                left,
                op: BinaryOp::Eq,
                right,
            });
            preds.push(pred);
        }
        preds
    }

    pub(crate) fn node_pattern_internal(
        &mut self,
        variable: Option<String>,
        label_expression: Option<LabelExpression>,
    ) -> &mut Self {
        self.node_pattern_internal_with_predicates(variable, label_expression, Vec::new())
    }

    pub(crate) fn node_pattern_internal_with_predicates(
        &mut self,
        variable: Option<String>,
        label_expression: Option<LabelExpression>,
        predicates: Vec<NodeHandle>,
    ) -> &mut Self {
        if self.reject_clause_after_return("MATCH") {
            return self;
        }
        // `.call(...).where(...).node(...)` starts a new MATCH; the filter
        // belongs to the call and must be emitted before this pattern.
        if self.call_clause_active && self.current_path_start.is_none() {
            self.flush_call_where_predicates();
            self.call_clause_active = false;
        }
        if self.clause_mode == Some(ClauseMode::Merge)
            && let Some(ref v) = variable
        {
            self.last_merged_variable = Some(v.clone());
        }
        let node_handle = self.arena.alloc(AstNode::NodePattern {
            variable,
            label_expression,
            predicates,
        });

        if let Some(pending) = self.pending_edge.take() {
            let edge_handle = self.arena.alloc(AstNode::EdgePattern {
                variable: pending.variable,
                label_expression: pending.label_expression,
                direction: pending.direction,
                min_hops: pending.min_hops,
                max_hops: pending.max_hops,
                predicates: pending.predicates,
                target_node: node_handle,
            });
            self.current_edges.push(edge_handle);
        } else if self.current_path_start.is_some() {
            self.flush_current_path();
            self.current_path_start = Some(node_handle);
        } else {
            self.current_path_start = Some(node_handle);
        }

        self
    }

    /// Alias for [`Self::node`] matching a primary node.
    #[inline(always)]
    pub fn match_node(
        &mut self,
        variable: Option<impl Into<String>>,
        labels: Vec<impl Into<String>>,
    ) -> &mut Self {
        self.node(variable, labels)
    }

    /// Convenient single-label node shortcut without variable: `(:Label)`.
    #[inline(always)]
    pub fn node_label(&mut self, label: impl Into<String>) -> &mut Self {
        self.node(None::<String>, vec![label])
    }

    /// Convenient variable-only node shortcut without labels: `(variable)`.
    #[inline(always)]
    pub fn node_var(&mut self, variable: impl Into<String>) -> &mut Self {
        self.node(Some(variable), Vec::<String>::new())
    }

    /// Alias for [`Self::node_var`].
    #[inline(always)]
    pub fn node_alias(&mut self, variable: impl Into<String>) -> &mut Self {
        self.node_var(variable)
    }

    /// Convenient anonymous, unlabelled node shortcut: `()`.
    #[inline(always)]
    pub fn node_empty(&mut self) -> &mut Self {
        self.node(None::<String>, Vec::<String>::new())
    }

    /// Chains an **outgoing** relationship traversal: `(current)-[r:TYPE]->(next_node)`.
    pub fn to(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        self.to_expr_opt(expr, variable)
    }

    /// Chains an **outgoing** relationship traversal with an explicit [`LabelExpression`].
    pub fn to_expr(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.to_expr_opt(Some(expr), variable)
    }

    /// Chains an **outgoing** relationship traversal with an explicit
    /// [`LabelExpression`] and inline property predicates whose right-hand
    /// sides are expression handles.
    pub fn to_expr_with_prop_exprs(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Outgoing,
            label_expression: Some(expr),
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **outgoing** relationship traversal with an optional [`LabelExpression`].
    pub fn to_expr_opt(
        &mut self,
        expr: Option<LabelExpression>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        if self.reject_clause_after_return("relationship traversal") {
            return self;
        }
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Outgoing,
            label_expression: expr,
            variable: variable.map(Into::into),
            min_hops: None,
            max_hops: None,
            predicates: Vec::new(),
        });
        self
    }

    /// Chains an **outgoing** relationship traversal with inline property predicates: `-[r:TYPE {k: v}]->`.
    pub fn to_with_props(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let mut preds = Vec::with_capacity(properties.len());
        for (prop, val) in properties {
            let p_str: String = prop.into();
            let v_lit: LiteralValue = val.into();
            let left = if let Some(ref v) = var {
                self.prop(v, &p_str)
            } else {
                self.ident(&p_str)
            };
            let right = self.literal(v_lit);
            let pred = self.arena.alloc(AstNode::BinaryExpression {
                left,
                op: BinaryOp::Eq,
                right,
            });
            preds.push(pred);
        }
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Outgoing,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **outgoing** relationship traversal whose inline property
    /// predicates use arbitrary expression handles, for example parameters.
    pub fn to_with_prop_exprs(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Outgoing,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **outgoing** relationship traversal without variable alias: `(current)-[:TYPE]->(next_node)`.
    #[inline(always)]
    pub fn to_types(&mut self, edge_types: Vec<impl Into<String>>) -> &mut Self {
        self.to(edge_types, None::<String>)
    }

    /// Alias for [`Self::to`] representing an outgoing edge.
    #[inline(always)]
    pub fn out_edge(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.to(edge_types, variable)
    }

    /// Chains an **incoming** relationship traversal: `(current)<-[r:TYPE]-(next_node)`.
    pub fn from(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        self.from_expr_opt(expr, variable)
    }

    /// Chains an **incoming** relationship traversal with an explicit [`LabelExpression`].
    pub fn from_expr(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.from_expr_opt(Some(expr), variable)
    }

    /// Chains an **incoming** relationship traversal with an explicit
    /// [`LabelExpression`] and inline property predicates whose right-hand
    /// sides are expression handles.
    pub fn from_expr_with_prop_exprs(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Incoming,
            label_expression: Some(expr),
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **incoming** relationship traversal with an optional [`LabelExpression`].
    pub fn from_expr_opt(
        &mut self,
        expr: Option<LabelExpression>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Incoming,
            label_expression: expr,
            variable: variable.map(Into::into),
            min_hops: None,
            max_hops: None,
            predicates: Vec::new(),
        });
        self
    }

    /// Chains an **incoming** relationship traversal with inline property predicates: `<-[r:TYPE {k: v}]-`.
    pub fn from_with_props(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let mut preds = Vec::with_capacity(properties.len());
        for (prop, val) in properties {
            let p_str: String = prop.into();
            let v_lit: LiteralValue = val.into();
            let left = if let Some(ref v) = var {
                self.prop(v, &p_str)
            } else {
                self.ident(&p_str)
            };
            let right = self.literal(v_lit);
            let pred = self.arena.alloc(AstNode::BinaryExpression {
                left,
                op: BinaryOp::Eq,
                right,
            });
            preds.push(pred);
        }
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Incoming,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **incoming** relationship traversal whose inline property
    /// predicates use arbitrary expression handles, for example parameters.
    pub fn from_with_prop_exprs(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Incoming,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **incoming** relationship traversal without variable alias: `(current)<-[:TYPE]-(next_node)`.
    #[inline(always)]
    pub fn from_types(&mut self, edge_types: Vec<impl Into<String>>) -> &mut Self {
        self.from(edge_types, None::<String>)
    }

    /// Alias for [`Self::from`] representing an incoming edge.
    #[inline(always)]
    pub fn in_edge(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.from(edge_types, variable)
    }

    /// Chains an **undirected** relationship traversal: `(current)-[r:TYPE]-(next_node)`.
    pub fn edge(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        self.edge_expr_opt(expr, variable)
    }

    /// Chains an **undirected** relationship traversal with an explicit [`LabelExpression`].
    pub fn edge_expr(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.edge_expr_opt(Some(expr), variable)
    }

    /// Chains an **undirected** relationship traversal with an explicit
    /// [`LabelExpression`] and inline property predicates whose right-hand
    /// sides are expression handles.
    pub fn edge_expr_with_prop_exprs(
        &mut self,
        expr: LabelExpression,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Undirected,
            label_expression: Some(expr),
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **undirected** relationship traversal with an optional [`LabelExpression`].
    pub fn edge_expr_opt(
        &mut self,
        expr: Option<LabelExpression>,
        variable: Option<impl Into<String>>,
    ) -> &mut Self {
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Undirected,
            label_expression: expr,
            variable: variable.map(Into::into),
            min_hops: None,
            max_hops: None,
            predicates: Vec::new(),
        });
        self
    }

    /// Chains an **undirected** relationship traversal with inline property predicates: `-[r:TYPE {k: v}]-`.
    pub fn edge_with_props(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, impl Into<LiteralValue>)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let mut preds = Vec::with_capacity(properties.len());
        for (prop, val) in properties {
            let p_str: String = prop.into();
            let v_lit: LiteralValue = val.into();
            let left = if let Some(ref v) = var {
                self.prop(v, &p_str)
            } else {
                self.ident(&p_str)
            };
            let right = self.literal(v_lit);
            let pred = self.arena.alloc(AstNode::BinaryExpression {
                left,
                op: BinaryOp::Eq,
                right,
            });
            preds.push(pred);
        }
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Undirected,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Chains an **undirected** relationship traversal whose inline property
    /// predicates use arbitrary expression handles, for example parameters.
    pub fn edge_with_prop_exprs(
        &mut self,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        properties: Vec<(impl Into<String>, NodeHandle)>,
    ) -> &mut Self {
        let expr = LabelExpression::from_edge_types(edge_types.into_iter().map(Into::into));
        let var = variable.map(Into::into);
        let preds = self.pattern_prop_predicates(var.as_deref(), properties);
        self.pending_edge = Some(PendingEdge {
            direction: Direction::Undirected,
            label_expression: expr,
            variable: var,
            min_hops: None,
            max_hops: None,
            predicates: preds,
        });
        self
    }

    /// Combined helper to append an edge and target node pattern in one call.
    pub fn to_edge(
        &mut self,
        direction: Direction,
        edge_types: Vec<impl Into<String>>,
        variable: Option<impl Into<String>>,
        target_variable: Option<impl Into<String>>,
        target_labels: Vec<impl Into<String>>,
    ) -> &mut Self {
        match direction {
            Direction::Outgoing => self.to(edge_types, variable),
            Direction::Incoming => self.from(edge_types, variable),
            Direction::Undirected => self.edge(edge_types, variable),
        };
        self.node(target_variable, target_labels)
    }

    /// Configures variable-length hop repetition (e.g. `*1..3`) on the active edge pattern.
    ///
    /// A maximum smaller than the minimum cannot be expressed by any supported dialect,
    /// so it is recorded and surfaced from [`Self::try_build`] as [`Error::InvalidClause`].
    pub fn hops(&mut self, min: u32, max: u32) -> &mut Self {
        self.hops_opt(Some(min), Some(max))
    }

    /// Configures optional or open variable-length hop repetition (e.g. `*2..`, `*1..3`).
    ///
    /// When `max` is `None`, the upper bound is unbounded (`*min..`).
    /// When `min` is `None` and `max` is `Some`, `min` defaults to 1 (`*1..max`).
    pub fn hops_opt(&mut self, min: Option<u32>, max: Option<u32>) -> &mut Self {
        let min = if min.is_none() && max.is_some() {
            Some(1)
        } else {
            min
        };
        if let (Some(min_val), Some(max_val)) = (min, max)
            && max_val < min_val
        {
            self.build_error = Some(format!(
                "Invalid variable-length hop bounds: max_hops ({max_val}) must be greater than or equal to min_hops ({min_val})"
            ));
        }
        if let Some(pending) = self.pending_edge.as_mut() {
            pending.min_hops = min;
            pending.max_hops = max;
        } else if let Some(&edge_handle) = self.current_edges.last()
            && let Ok(AstNode::EdgePattern {
                min_hops, max_hops, ..
            }) = self.arena.get_mut(edge_handle)
        {
            *min_hops = min;
            *max_hops = max;
        }
        self
    }

    /// Sets traversal search mode to TRAIL (prevents duplicate edges, ISO GQL standard).
    pub fn trail(&mut self) -> &mut Self {
        self.apply_path_mode(PathMode::Trail)
    }

    /// Sets traversal search mode to SIMPLE (prevents duplicate nodes, except closed cycles, ISO GQL standard).
    pub fn simple(&mut self) -> &mut Self {
        self.apply_path_mode(PathMode::Simple)
    }

    /// Sets traversal search mode to ACYCLIC (strictly prevents cycles, ISO GQL standard).
    pub fn acyclic(&mut self) -> &mut Self {
        self.apply_path_mode(PathMode::Acyclic)
    }

    /// Sets traversal search mode to WALK (allows repeated elements, ISO GQL standard).
    pub fn walk(&mut self) -> &mut Self {
        self.apply_path_mode(PathMode::Walk)
    }

    /// Internal helper to set path mode.
    fn apply_path_mode(&mut self, mode: PathMode) -> &mut Self {
        self.current_path_mode = mode;
        self
    }

    /// Sets an explicit path variable alias (e.g. `p` in `p = TRAIL ...`).
    pub fn path_variable(&mut self, variable: impl Into<String>) -> &mut Self {
        self.current_path_variable = Some(variable.into());
        self
    }

    /// Sets the traversal search mode explicitly.
    pub fn path_mode(&mut self, mode: PathMode) -> &mut Self {
        self.current_path_mode = mode;
        self
    }

    /// Returns the active or configured traversal path search mode if set, or None.
    pub fn get_path_mode(&self) -> Option<String> {
        if self.current_path_mode != PathMode::None {
            return Some(self.current_path_mode.as_str().to_string());
        }
        for &p_h in &self.current_match_paths {
            if let Ok(AstNode::PathChain { path_mode, .. }) = self.arena.get(p_h)
                && *path_mode != PathMode::None
            {
                return Some(path_mode.as_str().to_string());
            }
        }
        for &m_h in self.clauses.iter().filter_map(|clause| match clause {
            QueryClause::Match(handle) => Some(handle),
            _ => None,
        }) {
            if let Ok(AstNode::MatchClause { paths, .. }) = self.arena.get(m_h) {
                for &p_h in paths {
                    if let Ok(AstNode::PathChain { path_mode, .. }) = self.arena.get(p_h)
                        && *path_mode != PathMode::None
                    {
                        return Some(path_mode.as_str().to_string());
                    }
                }
            }
        }
        for &branch in &self.union_branches {
            if let Some(mode) = crate::compile::extract_path_mode(&self.arena, branch) {
                return Some(mode);
            }
        }
        None
    }

    // ========================================================
    // WHERE Predicates & Filters
    // ========================================================

    /// Appends a WHERE predicate expression to the active match block.
    ///
    /// While the last clause is a procedure call the predicate filters that
    /// call's rows instead; it is lowered to a linear filter before the next
    /// clause starts.
    pub fn where_predicate(&mut self, predicate: NodeHandle) -> &mut Self {
        if self.reject_clause_after_return("WHERE") {
            return self;
        }
        if self.call_clause_active {
            self.call_where_predicates.push(predicate);
        } else {
            self.current_where_predicates.push(predicate);
        }
        self
    }

    /// Fluent alias for [`Self::where_predicate`].
    #[inline(always)]
    pub fn r#where(&mut self, predicate: NodeHandle) -> &mut Self {
        self.where_predicate(predicate)
    }

    /// Fluent alias for [`Self::where_predicate`].
    #[inline(always)]
    pub fn where_expr(&mut self, predicate: NodeHandle) -> &mut Self {
        self.where_predicate(predicate)
    }

    /// Fluent alias for [`Self::where_predicate`].
    #[inline(always)]
    pub fn filter(&mut self, predicate: NodeHandle) -> &mut Self {
        self.where_predicate(predicate)
    }

    /// Appends a property comparison WHERE condition: `var.prop OP literal`.
    pub fn where_property(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        op: BinaryOp,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        let left = self.prop(var, prop);
        let right = self.literal(value);
        let expr = self.binary_expr(left, op, right);
        self.where_predicate(expr)
    }

    /// Fluent alias for [`Self::where_property`].
    #[inline(always)]
    pub fn where_field(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        op: BinaryOp,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, op, value)
    }

    /// Shortcut for equality WHERE condition: `var.prop = value`.
    #[inline(always)]
    pub fn where_eq(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Eq, value)
    }

    /// Shortcut for greater-than WHERE condition: `var.prop > value`.
    #[inline(always)]
    pub fn where_gt(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Gt, value)
    }

    /// Shortcut for greater-than-or-equal WHERE condition: `var.prop >= value`.
    #[inline(always)]
    pub fn where_gte(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Gte, value)
    }

    /// Shortcut for less-than WHERE condition: `var.prop < value`.
    #[inline(always)]
    pub fn where_lt(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Lt, value)
    }

    /// Shortcut for less-than-or-equal WHERE condition: `var.prop <= value`.
    #[inline(always)]
    pub fn where_lte(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Lte, value)
    }

    /// Shortcut for string substring WHERE condition: `var.prop CONTAINS value`.
    #[inline(always)]
    pub fn where_contains(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        value: impl Into<LiteralValue>,
    ) -> &mut Self {
        self.where_property(var, prop, BinaryOp::Contains, value)
    }

    /// Folds an equality predicate `var.prop = val` into the inline properties of the active MERGE pattern.
    pub fn fold_merge_eq(&mut self, var: &str, prop: &str, val: LiteralValue) -> Result<()> {
        let mut target_handle: Option<NodeHandle> = None;
        if let Some(start_handle) = self.current_path_start
            && let Ok(AstNode::NodePattern { variable, .. }) = self.arena.get(start_handle)
            && (variable.as_deref() == Some(var) || (variable.is_none() && var.is_empty()))
        {
            target_handle = Some(start_handle);
        }
        if target_handle.is_none() {
            for &edge_handle in &self.current_edges {
                if let Ok(AstNode::EdgePattern { variable, .. }) = self.arena.get(edge_handle)
                    && variable.as_deref() == Some(var)
                {
                    target_handle = Some(edge_handle);
                    break;
                }
            }
        }
        let Some(handle) = target_handle else {
            return Err(Error::InvalidClause(format!(
                "Cannot fold WHERE equality predicate into MERGE pattern: variable '{var}' not found in current pattern"
            )));
        };

        let target_ident = self.arena.alloc(AstNode::Identifier(var.to_string()));
        let left = self.arena.alloc(AstNode::PropertyAccess {
            target: target_ident,
            property: prop.to_string(),
        });
        let right = self.arena.alloc(AstNode::Literal(val));
        let eq_node = self.arena.alloc(AstNode::BinaryExpression {
            left,
            op: BinaryOp::Eq,
            right,
        });

        match self.arena.get_mut(handle) {
            Ok(AstNode::NodePattern { predicates, .. }) => {
                predicates.push(eq_node);
            }
            Ok(AstNode::EdgePattern { predicates, .. }) => {
                predicates.push(eq_node);
            }
            _ => {}
        }
        Ok(())
    }

    // ========================================================
    // WITH / Intermediate Projections
    // ========================================================

    /// Starts a new intermediate `WITH` projection block: `WITH p.name, p.age [WHERE ...]`.
    pub fn r#with(&mut self) -> &mut Self {
        if self.reject_clause_after_return("WITH") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.clause_mode = Some(ClauseMode::With);
        self.last_merged_variable = None;
        self.projections.clear();
        self.order_bys.clear();
        self.distinct = false;
        self.skip = None;
        self.limit = None;
        self
    }

    /// Appends a fully-formed `WITH` clause with explicit projections, sorting, pagination, and optional WHERE filter.
    pub fn with_clause(
        &mut self,
        distinct: bool,
        projections: Vec<ProjectionItem>,
        order_by: Vec<(NodeHandle, bool)>,
        skip: Option<u64>,
        limit: Option<u64>,
        where_clause: Option<NodeHandle>,
    ) -> &mut Self {
        if self.reject_clause_after_return("WITH") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let with_handle = self.arena.alloc(AstNode::WithClause {
            distinct,
            projections,
            order_by,
            skip: skip.map(PaginationValue::Count),
            limit: limit.map(PaginationValue::Count),
            where_clause,
        });
        self.clauses.push(QueryClause::With(with_handle));
        self
    }

    // ========================================================
    // RETURN / Projections
    // ========================================================

    /// Starts or configures the `RETURN` clause.
    #[inline(always)]
    pub fn r#return(&mut self) -> &mut Self {
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.has_return = true;
        self
    }

    /// Adds expression projections to the RETURN clause.
    ///
    /// A projection whose expression is the `Identifier("*")` sentinel is
    /// normalized to the first-class wildcard, exactly like
    /// [`Self::select_expr`], so exporting and re-importing the AST keeps the
    /// wildcard meaning.
    pub fn select(&mut self, items: Vec<ProjectionItem>) -> &mut Self {
        if self.reject_projection_after_union() {
            return self;
        }
        for item in items {
            let item = self.normalize_wildcard_projection(item);
            self.projections.push(item);
        }
        self
    }

    /// Marks an `Identifier("*")` projection as the wildcard unless it already is.
    fn normalize_wildcard_projection(&self, mut item: ProjectionItem) -> ProjectionItem {
        if !item.is_wildcard && self.expression_is_wildcard_sentinel(item.expression) {
            item.is_wildcard = true;
        }
        item
    }

    /// True when `expression` is the `*` sentinel identifier or an empty-property access on it.
    fn expression_is_wildcard_sentinel(&self, expression: NodeHandle) -> bool {
        match self.arena.get(expression) {
            Ok(AstNode::Identifier(name)) => name == "*",
            Ok(AstNode::PropertyAccess { target, property }) => {
                property.is_empty()
                    && matches!(self.arena.get(*target), Ok(AstNode::Identifier(name)) if name == "*")
            }
            _ => false,
        }
    }

    /// Fluent alias for [`Self::select`].
    #[inline(always)]
    pub fn project(&mut self, items: Vec<ProjectionItem>) -> &mut Self {
        self.select(items)
    }

    /// Appends an aliased column projection: `expr AS alias`.
    ///
    /// An identifier `*` (or a property access with an empty property on it)
    /// is the wildcard projection, including the legacy `field("*", "")`
    /// spelling and the nested Query Spec forms
    /// `["expr", ["ident", "*"], alias]` / `["expr", ["prop", "*", ""], alias]`.
    /// Give it no alias: a wildcard carries every variable in scope and cannot
    /// be renamed.
    pub fn select_expr(
        &mut self,
        expression: NodeHandle,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        if self.reject_projection_after_union() {
            return self;
        }
        let is_wildcard = self.expression_is_wildcard_sentinel(expression);
        self.projections.push(ProjectionItem {
            expression,
            alias: alias.map(Into::into),
            aggregation: None,
            is_wildcard,
        });
        self
    }

    /// Appends the wildcard projection `*` to the current WITH or RETURN clause.
    pub fn select_wildcard(&mut self) -> &mut Self {
        if self.reject_projection_after_union() {
            return self;
        }
        let item = ProjectionItem::wildcard(&mut self.arena);
        self.projections.push(item);
        self
    }

    /// Starts a `WITH` clause that carries every variable in scope: `WITH *`.
    ///
    /// The wildcard is the first item of the clause. Follow it with ordinary
    /// projections to add computed columns, for example
    /// `builder.with_wildcard().select_property("p", "age", Some("age"))`.
    pub fn with_wildcard(&mut self) -> &mut Self {
        self.r#with();
        self.select_wildcard()
    }

    /// Starts a `RETURN` clause that returns every variable in scope: `RETURN *`.
    ///
    /// The wildcard is the first item of the clause; add computed columns after it.
    pub fn return_wildcard(&mut self) -> &mut Self {
        self.r#return();
        self.select_wildcard()
    }

    /// Fluent alias for [`Self::select_expr`].
    #[inline(always)]
    pub fn custom_expr(
        &mut self,
        expression: NodeHandle,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        self.select_expr(expression, alias)
    }

    /// Appends a property column projection directly: `var.prop AS alias`.
    pub fn select_property(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        let expr = self.prop(var, prop);
        self.select_expr(expr, alias)
    }

    /// Fluent alias for [`Self::select_property`].
    #[inline(always)]
    pub fn field(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        self.select_property(var, prop, alias)
    }

    /// Appends an aggregated column projection: `COUNT(expr) AS alias`.
    pub fn select_aggregate(
        &mut self,
        expression: NodeHandle,
        func: AggregationFunc,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        if self.reject_projection_after_union() {
            return self;
        }
        self.projections.push(ProjectionItem {
            expression,
            alias: alias.map(Into::into),
            aggregation: Some(func),
            is_wildcard: false,
        });
        self
    }

    /// Appends an aggregated property column projection directly: `AVG(var.prop) AS alias`.
    pub fn select_property_aggregate(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        func: AggregationFunc,
        alias: Option<impl Into<String>>,
    ) -> &mut Self {
        let expr = self.prop(var, prop);
        self.select_aggregate(expr, func, alias)
    }

    /// Enables distinct result projection (`RETURN DISTINCT`).
    pub fn distinct(&mut self, is_distinct: bool) -> &mut Self {
        if self.union_started {
            if is_distinct {
                self.record_build_error(
                    "DISTINCT after UNION is not supported: use .union() for deduplicated rows or .union_all() for all rows; a DISTINCT modifier cannot be applied to the combined UNION result".to_string(),
                );
            }
            return self;
        }
        self.distinct = is_distinct;
        self
    }

    // ========================================================
    // ORDER BY & Pagination
    // ========================================================

    /// Adds an ORDER BY sort specification.
    ///
    /// After `.union()` / `.union_all()` it applies to the whole union instead
    /// of the last branch, and the expression must name an output column: pass
    /// an identifier such as `builder.ident("name")`, not a property access.
    pub fn order_by(&mut self, expr: NodeHandle, ascending: bool) -> &mut Self {
        if self.union_started {
            if !matches!(self.arena.get(expr), Ok(AstNode::Identifier(_))) {
                self.record_build_error(
                    "whole-union ORDER BY may only reference an output column by name; pass an identifier such as builder.ident(\"name\") (Python: .order_by(\"name\"), or .order_by(\"a.b\") for a dotted output column) instead of a property or expression".to_string(),
                );
                return self;
            }
            self.union_order_bys.push((expr, ascending));
        } else {
            self.order_bys.push((expr, ascending));
        }
        self
    }

    /// Adds an ORDER BY sort on a property: `ORDER BY var.prop ASC/DESC`.
    ///
    /// An empty `prop` builds a bare identifier (`ORDER BY var`), matching the
    /// Query Spec `["ident", var]` form; a union-level ORDER BY only accepts
    /// that bare form.
    pub fn order_by_property(
        &mut self,
        var: impl Into<String>,
        prop: impl Into<String>,
        ascending: bool,
    ) -> &mut Self {
        let var = var.into();
        let prop = prop.into();
        let expr = if prop.is_empty() {
            self.ident(var)
        } else {
            self.prop(var, prop)
        };
        self.order_by(expr, ascending)
    }

    /// Sorts ascending by property: `ORDER BY var.prop ASC`.
    #[inline(always)]
    pub fn order_by_asc(&mut self, var: impl Into<String>, prop: impl Into<String>) -> &mut Self {
        self.order_by_property(var, prop, true)
    }

    /// Sorts descending by property: `ORDER BY var.prop DESC`.
    #[inline(always)]
    pub fn order_by_desc(&mut self, var: impl Into<String>, prop: impl Into<String>) -> &mut Self {
        self.order_by_property(var, prop, false)
    }

    /// Starts an additional branching path pattern within the current MATCH or CREATE clause: `MATCH p1, p2`.
    pub fn pattern(&mut self) -> &mut Self {
        if let Some(start_node) = self.current_path_start.take() {
            let is_mutation = matches!(
                self.clause_mode,
                Some(ClauseMode::Create | ClauseMode::Merge)
            );
            let path_mode = if is_mutation {
                self.current_path_mode = PathMode::None;
                PathMode::None
            } else {
                std::mem::take(&mut self.current_path_mode)
            };
            let path_variable = if is_mutation {
                self.current_path_variable = None;
                None
            } else {
                self.current_path_variable.take()
            };
            let path_handle = if self.current_edges.is_empty()
                && path_mode == PathMode::None
                && path_variable.is_none()
            {
                start_node
            } else {
                let edges = std::mem::take(&mut self.current_edges);
                self.arena.alloc(AstNode::PathChain {
                    path_variable,
                    path_mode,
                    start_node,
                    edges,
                })
            };
            self.current_match_paths.push(path_handle);
        }
        self
    }

    /// Sets query result limit. After `.union()` / `.union_all()` it applies to
    /// the whole union instead of the last branch.
    pub fn limit(&mut self, limit: u64) -> &mut Self {
        if self.union_started {
            self.union_limit = Some(PaginationValue::Count(limit));
        } else {
            self.limit = Some(PaginationValue::Count(limit));
        }
        self
    }

    /// Sets a bound query parameter as the result limit: `LIMIT $name`.
    pub fn limit_param(&mut self, name: impl Into<String>) -> &mut Self {
        let value = PaginationValue::Parameter(strip_parameter_marker(name.into()));
        if self.union_started {
            self.union_limit = Some(value);
        } else {
            self.limit = Some(value);
        }
        self
    }

    /// Sets query pagination offset / skip. After `.union()` / `.union_all()` it
    /// applies to the whole union instead of the last branch.
    pub fn skip(&mut self, skip: u64) -> &mut Self {
        if self.union_started {
            self.union_skip = Some(PaginationValue::Count(skip));
        } else {
            self.skip = Some(PaginationValue::Count(skip));
        }
        self
    }

    /// Sets a bound query parameter as the pagination offset: `SKIP $name` / `OFFSET $name`.
    pub fn skip_param(&mut self, name: impl Into<String>) -> &mut Self {
        let value = PaginationValue::Parameter(strip_parameter_marker(name.into()));
        if self.union_started {
            self.union_skip = Some(value);
        } else {
            self.skip = Some(value);
        }
        self
    }

    /// Sets query pagination offset / skip (first-class alias for [`Self::skip`]).
    #[inline(always)]
    pub fn offset(&mut self, offset: u64) -> &mut Self {
        self.skip(offset)
    }

    /// Sets a bound query parameter as the pagination offset.
    #[inline(always)]
    pub fn offset_param(&mut self, offset: impl Into<String>) -> &mut Self {
        self.skip_param(offset)
    }

    /// Adds a `LET variable = expression` linear statement (ISO GQL standard).
    ///
    /// The variable must be new; re-binding a name that is already in scope is
    /// rejected when the query is built, because the openCypher lowering
    /// `WITH *, <expression> AS <variable>` would duplicate an output column.
    pub fn let_(&mut self, variable: impl Into<String>, expression: NodeHandle) -> &mut Self {
        if self.reject_clause_after_return("LET") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let let_h = self.arena.alloc(AstNode::LetClause {
            variable: variable.into(),
            expression,
        });
        self.clauses.push(QueryClause::Linear(let_h));
        self
    }

    /// Adds a `FILTER predicate` standalone linear record filter statement (ISO GQL standard).
    pub fn filter_(&mut self, predicate: NodeHandle) -> &mut Self {
        if self.reject_clause_after_return("FILTER") {
            return self;
        }
        self.flush_current_path();
        self.flush_call_where_predicates();
        self.call_clause_active = false;
        let filter_h = self.arena.alloc(AstNode::FilterClause { predicate });
        self.clauses.push(QueryClause::Linear(filter_h));
        self
    }

    fn flush_current_path(&mut self) {
        if self.clause_mode == Some(ClauseMode::With) {
            let projections = std::mem::take(&mut self.projections);
            if !projections.is_empty() {
                let where_clause = if self.current_where_predicates.is_empty() {
                    None
                } else {
                    let preds = std::mem::take(&mut self.current_where_predicates);
                    let root_pred = if preds.len() == 1 {
                        preds[0]
                    } else {
                        let mut combined = preds[0];
                        for &next_pred in &preds[1..] {
                            combined = self.arena.alloc(AstNode::BinaryExpression {
                                left: combined,
                                op: BinaryOp::And,
                                right: next_pred,
                            });
                        }
                        combined
                    };
                    Some(self.arena.alloc(AstNode::WhereClause {
                        root_predicate: root_pred,
                    }))
                };

                let order_by = std::mem::take(&mut self.order_bys);
                let distinct = std::mem::take(&mut self.distinct);
                let skip = self.skip.take();
                let limit = self.limit.take();

                let with_handle = self.arena.alloc(AstNode::WithClause {
                    distinct,
                    projections,
                    order_by,
                    skip,
                    limit,
                    where_clause,
                });
                self.clauses.push(QueryClause::With(with_handle));
                if !self.current_set_items.is_empty() {
                    let items = std::mem::take(&mut self.current_set_items);
                    let set_clause = self.arena.alloc(AstNode::SetClause { items });
                    self.clauses.push(QueryClause::Mutation(set_clause));
                }
            } else {
                self.current_where_predicates.clear();
                self.order_bys.clear();
                self.distinct = false;
                self.skip = None;
                self.limit = None;
            }
            self.clause_mode = None;
            return;
        }

        let mut paths = std::mem::take(&mut self.current_match_paths);
        if let Some(start_node) = self.current_path_start.take() {
            let is_mutation = matches!(
                self.clause_mode,
                Some(ClauseMode::Create | ClauseMode::Merge)
            );
            let path_mode = if is_mutation {
                self.current_path_mode = PathMode::None;
                PathMode::None
            } else {
                std::mem::take(&mut self.current_path_mode)
            };
            let path_variable = if is_mutation {
                self.current_path_variable = None;
                None
            } else {
                self.current_path_variable.take()
            };
            let path_handle = if self.current_edges.is_empty()
                && path_mode == PathMode::None
                && path_variable.is_none()
            {
                start_node
            } else {
                let edges = std::mem::take(&mut self.current_edges);
                self.arena.alloc(AstNode::PathChain {
                    path_variable,
                    path_mode,
                    start_node,
                    edges,
                })
            };
            paths.push(path_handle);
        }

        if !paths.is_empty() {
            match self.clause_mode {
                Some(ClauseMode::Create) => {
                    let create_handle = self.arena.alloc(AstNode::CreateClause { paths });
                    self.clauses.push(QueryClause::Mutation(create_handle));
                }
                Some(ClauseMode::Merge) => {
                    if !self.current_where_predicates.is_empty() {
                        self.build_error = Some(
                            "MERGE clause does not support WHERE predicates; fold equality predicates into pattern properties or use ON CREATE SET / ON MATCH SET".to_string(),
                        );
                    }
                    let on_create_set = std::mem::take(&mut self.current_on_create_set);
                    let on_match_set = std::mem::take(&mut self.current_on_match_set);
                    let merge_handle = self.arena.alloc(AstNode::MergeClause {
                        path: paths[0],
                        on_create_set,
                        on_match_set,
                    });
                    self.clauses.push(QueryClause::Mutation(merge_handle));
                }
                _ => {
                    let where_clause = if self.current_where_predicates.is_empty() {
                        None
                    } else {
                        let preds = std::mem::take(&mut self.current_where_predicates);
                        let root_pred = if preds.len() == 1 {
                            preds[0]
                        } else {
                            let mut combined = preds[0];
                            for &next_pred in &preds[1..] {
                                combined = self.arena.alloc(AstNode::BinaryExpression {
                                    left: combined,
                                    op: BinaryOp::And,
                                    right: next_pred,
                                });
                            }
                            combined
                        };
                        Some(self.arena.alloc(AstNode::WhereClause {
                            root_predicate: root_pred,
                        }))
                    };

                    let match_handle = self.arena.alloc(AstNode::MatchClause {
                        optional: self.is_optional_match,
                        paths,
                        where_clause,
                    });

                    self.clauses.push(QueryClause::Match(match_handle));
                }
            }
        }

        if !self.current_set_items.is_empty() {
            let items = std::mem::take(&mut self.current_set_items);
            let set_clause = self.arena.alloc(AstNode::SetClause { items });
            self.clauses.push(QueryClause::Mutation(set_clause));
        }
    }

    /// Rejects a WITH projection that is not a bare variable and has no alias.
    ///
    /// openCypher names an unaliased `WITH p.name` column `p.name`, which later
    /// clauses cannot reference, and Neo4j rejects the statement with
    /// "Expression in WITH must be aliased (use AS)". RETURN keeps its
    /// alias-free property projections.
    fn validate_with_projection_aliases(&self) -> Result<()> {
        for (with_index, with_handle) in self
            .clauses
            .iter()
            .filter_map(|clause| match clause {
                QueryClause::With(handle) => Some(*handle),
                _ => None,
            })
            .enumerate()
        {
            let with_node = self.arena.get(with_handle)?;
            let AstNode::WithClause { projections, .. } = with_node else {
                continue;
            };
            for (projection_index, projection) in projections.iter().enumerate() {
                if projection.alias.is_some() || projection.is_wildcard {
                    continue;
                }
                let expression = self.arena.get(projection.expression)?;
                // `field(var, "")` builds a property access with an empty
                // property, which the emitters render as the bare variable.
                let bare_variable = projection.aggregation.is_none()
                    && match expression {
                        AstNode::Identifier(_) => true,
                        AstNode::PropertyAccess { target, property } => {
                            property.is_empty()
                                && matches!(self.arena.get(*target), Ok(AstNode::Identifier(_)))
                        }
                        _ => false,
                    };
                if bare_variable {
                    continue;
                }
                let rendered = render_with_projection(&self.arena, expression, projection);
                return Err(Error::InvalidClause(format!(
                    "WITH projection `{rendered}` needs an alias (for example `{rendered} AS name`); only a bare variable may be projected without one (with_clauses[{with_index}].projections[{projection_index}])"
                )));
            }
        }
        Ok(())
    }

    /// Lowers the predicates written after a procedure call into one `FILTER`.
    ///
    /// In openCypher, `CALL p() YIELD x WHERE cond` filters the procedure rows
    /// and can read the previous bindings, which is exactly the linear `FILTER`
    /// the emitters lower to `WITH * WHERE cond` (`FILTER cond` on Cypher 25 and
    /// ISO GQL). Every clause that can follow a call flushes these predicates
    /// before it records itself, so they never move past a mutation, a second
    /// call or a `MATCH` that binds a name the predicate cannot see yet.
    fn flush_call_where_predicates(&mut self) {
        if self.call_where_predicates.is_empty() {
            return;
        }
        let predicates = std::mem::take(&mut self.call_where_predicates);
        let root_predicate = if predicates.len() == 1 {
            predicates[0]
        } else {
            let mut combined = predicates[0];
            for &next_pred in &predicates[1..] {
                combined = self.arena.alloc(AstNode::BinaryExpression {
                    left: combined,
                    op: BinaryOp::And,
                    right: next_pred,
                });
            }
            combined
        };
        let filter = self.arena.alloc(AstNode::FilterClause {
            predicate: root_predicate,
        });
        self.clauses.push(QueryClause::Linear(filter));
    }

    /// Rejects a pagination or distinct modifier that a procedure-only query
    /// has no `RETURN` or `WITH` to consume.
    fn reject_dangling_call_modifiers(&self) -> Result<()> {
        if self.procedure_call.is_none() || !self.projections.is_empty() {
            return Ok(());
        }
        if self.has_return {
            return Err(Error::InvalidClause(
                "a .return_() with no projections cannot follow a procedure call: add a field, use .return_(\"*\"), or remove .return_()".to_string(),
            ));
        }
        let modifier = if !self.order_bys.is_empty() {
            "ORDER BY"
        } else if self.skip.is_some() {
            "SKIP"
        } else if self.limit.is_some() {
            "LIMIT"
        } else if self.distinct {
            "DISTINCT"
        } else {
            return Ok(());
        };
        Err(Error::InvalidClause(format!(
            "{modifier} after a procedure call needs a RETURN or a WITH to consume it: add .return_(...) or a WITH projection after the call, or remove the {modifier} modifier"
        )))
    }

    /// Rejects a wildcard item that is not first or that carries an alias or
    /// an aggregation.
    ///
    /// Unlike the scope validator this runs for every completed clause, so a
    /// fragment built with [`Self::build`] cannot reach an emitter that would
    /// silently drop the alias or the aggregation.
    fn validate_wildcard_projections(&self) -> Result<()> {
        for (with_index, with_handle) in self
            .clauses
            .iter()
            .filter_map(|clause| match clause {
                QueryClause::With(handle) => Some(*handle),
                _ => None,
            })
            .enumerate()
        {
            let AstNode::WithClause { projections, .. } = self.arena.get(with_handle)? else {
                continue;
            };
            Self::validate_wildcard_projection_list(
                projections,
                &format!("with_clauses[{with_index}].projections"),
            )?;
        }
        Self::validate_wildcard_projection_list(&self.projections, "projections")
    }

    fn validate_wildcard_projection_list(
        projections: &[ProjectionItem],
        path_prefix: &str,
    ) -> Result<()> {
        let wildcard_count = projections.iter().filter(|item| item.is_wildcard).count();
        if wildcard_count > 1 {
            return Err(Error::InvalidClause(
                "a WITH or RETURN clause may contain at most one wildcard projection: write `WITH *, <extra items>` or `RETURN *, <extra items>` instead of repeating `*`".to_string(),
            ));
        }
        for (index, item) in projections.iter().enumerate() {
            if !item.is_wildcard {
                continue;
            }
            if index != 0 {
                return Err(Error::InvalidClause(format!(
                    "the wildcard projection '*' must be the first item of its clause; it is item {index} at {path_prefix}[{index}]. Put `*` first, for example `RETURN *, <other items>`"
                )));
            }
            if item.alias.is_some() || item.aggregation.is_some() {
                return Err(Error::InvalidClause(format!(
                    "the wildcard projection '*' cannot have an alias or an aggregation ({path_prefix}[{index}]); project `*` on its own and add computed columns as separate items"
                )));
            }
        }
        Ok(())
    }

    /// Finalizes the AST and returns the completed arena alongside the root statement handle,
    /// or returns an Error if AST validation or clause rules were violated.
    ///
    /// Both the fluent API and the Query Spec consumer finish through this
    /// method, so variable scope is checked here for every query. A subquery
    /// used as an expression is built with [`Self::build`] first (it cannot see
    /// its enclosing scope yet) and is then checked as part of the enclosing
    /// statement.
    pub fn try_build(self) -> Result<(QueryAstArena, NodeHandle)> {
        self.finish(true)
    }

    /// Finalizes a query fragment that will be embedded in a larger statement.
    ///
    /// Unlike [`Self::try_build`], this skips the variable-scope check: a
    /// fragment such as a correlated subquery or pattern comprehension may read
    /// names that only the enclosing query binds. Structural and alias
    /// validation still run. Prefer [`Self::try_build`] for a complete query.
    fn finish(mut self, check_scope: bool) -> Result<(QueryAstArena, NodeHandle)> {
        if let Some(err_msg) = self.build_error.take() {
            return Err(Error::InvalidClause(err_msg));
        }
        if let Some(proc_handle) = self.procedure_call {
            if let Ok(AstNode::ProcedureCall { execution_mode, .. }) =
                self.arena.get_mut(proc_handle)
            {
                *execution_mode = self.execution_mode;
            }
            // A procedure call that is the whole query stays a standalone
            // `ProcedureCall` root, so its compiled text and root node kind are
            // unchanged.
            if self.clauses.len() == 1
                && matches!(self.clauses[0], QueryClause::ProcedureCall(handle) if handle == proc_handle)
                && self.projections.is_empty()
                && self.current_where_predicates.is_empty()
                && self.call_where_predicates.is_empty()
                && !self.has_return
                && self.order_bys.is_empty()
                && self.skip.is_none()
                && self.limit.is_none()
                && !self.distinct
                && !self.union_started
                && self.current_match_paths.is_empty()
                && self.current_path_start.is_none()
            {
                self.clauses.clear();
                if check_scope {
                    crate::scope::validate_query_scope(&self.arena, proc_handle)?;
                }
                return Ok((self.arena, proc_handle));
            }
        }

        let root_handle = if self.union_started {
            self.arena.alloc(AstNode::UnionStatement {
                execution_mode: self.execution_mode,
                queries: std::mem::take(&mut self.union_branches),
                all: self.union_all,
                order_by: std::mem::take(&mut self.union_order_bys),
                skip: self.union_skip.take(),
                limit: self.union_limit.take(),
            })
        } else {
            self.finish_current_branch()?
        };

        if check_scope {
            crate::scope::validate_query_scope(&self.arena, root_handle)?;
        }

        Ok((self.arena, root_handle))
    }

    /// Flushes the open clause and wraps the recorded clauses in a
    /// `QueryStatement`, returning its handle. Used for a standalone query and
    /// for each branch of a `UNION`.
    fn finish_current_branch(&mut self) -> Result<NodeHandle> {
        self.flush_current_path();

        if let Some(err_msg) = self.build_error.take() {
            return Err(Error::InvalidClause(err_msg));
        }

        self.flush_call_where_predicates();
        self.call_clause_active = false;
        self.reject_dangling_call_modifiers()?;

        self.validate_wildcard_projections()?;
        self.validate_with_projection_aliases()?;

        let return_clause = if self.projections.is_empty() {
            None
        } else {
            let ret = self.arena.alloc(AstNode::ReturnClause {
                distinct: self.distinct,
                projections: std::mem::take(&mut self.projections),
                order_by: std::mem::take(&mut self.order_bys),
                skip: self.skip.take(),
                limit: self.limit.take(),
            });
            Some(ret)
        };

        let mut clauses = std::mem::take(&mut self.clauses);
        if self.ignore_clause_order {
            clauses.sort_by_key(|clause| match clause {
                QueryClause::LoadCsv(_) => 0,
                QueryClause::Unwind(_) => 1,
                QueryClause::Match(_) => 2,
                QueryClause::Linear(_) => 3,
                QueryClause::With(_) => 4,
                QueryClause::Mutation(_) => 5,
                // A procedure call ranks before RETURN so a future path that
                // sorts clauses cannot move it after the projection that reads
                // its yielded names. The fluent API keeps the caller's order.
                QueryClause::ProcedureCall(_) => 6,
                // An anonymous CALL subquery is also a pipeline boundary and
                // ranks before RETURN for the same reason.
                QueryClause::CallSubquery(_) => 6,
                QueryClause::Return(_) => 7,
            });
        }
        if let Some(return_clause) = return_clause {
            clauses.push(QueryClause::Return(return_clause));
        }

        if self.procedure_call.is_some()
            && let Some(call_index) = clauses
                .iter()
                .rposition(|clause| matches!(clause, QueryClause::ProcedureCall(_)))
        {
            let closed_after_call = clauses[call_index + 1..]
                .iter()
                .any(|clause| matches!(clause, QueryClause::Mutation(_) | QueryClause::Return(_)));
            if !closed_after_call {
                return Err(Error::InvalidClause(
                    "a procedure call that is not the only clause needs a RETURN or a write clause after it: the Cypher engines reject a query that ends with CALL. Add .return_(...) or a CREATE/MERGE/SET/DELETE clause after the call".to_string(),
                ));
            }
        }

        // A returning CALL subquery cannot end the query; a unit (write-only)
        // subquery can, because the engines accept `CALL () { CREATE ... }` as
        // a complete statement.
        if let Some(call_index) = clauses
            .iter()
            .rposition(|clause| matches!(clause, QueryClause::CallSubquery(_)))
        {
            let closed_after_call = clauses[call_index + 1..]
                .iter()
                .any(|clause| matches!(clause, QueryClause::Mutation(_) | QueryClause::Return(_)));
            let QueryClause::CallSubquery(call_handle) = clauses[call_index] else {
                unreachable!("guarded by rposition above")
            };
            let returns = match self.arena.get(call_handle)? {
                AstNode::CallSubquery { subquery, .. } => match self.arena.get(*subquery)? {
                    AstNode::QueryStatement { .. } => {
                        self.arena.get(*subquery)?.query_return_clause().is_some()
                    }
                    AstNode::UnionStatement { .. } => true,
                    _ => false,
                },
                _ => false,
            };
            if returns && !closed_after_call {
                return Err(Error::InvalidClause(
                    "a CALL subquery that returns columns needs a RETURN or a write clause after it: the Cypher engines reject a query that ends with a returning CALL. Add .return_(...) or a CREATE/MERGE/SET/DELETE clause after the subquery, or make its body write-only".to_string(),
                ));
            }
            // A unit (write-only) body may end the query, but a tail of only
            // linear clauses (the WHERE flushed after the call, or LET/FILTER)
            // leaves the statement ending in WITH/FILTER, which every Cypher
            // engine rejects.
            let linear_only_tail = !clauses[call_index + 1..].is_empty()
                && clauses[call_index + 1..]
                    .iter()
                    .all(|clause| matches!(clause, QueryClause::Linear(_)));
            if !returns && linear_only_tail {
                return Err(Error::InvalidClause(
                    "a unit CALL subquery followed only by a filter or LET needs a RETURN or a write clause after it: the Cypher engines reject a query that ends with WITH or FILTER. Add .return_(...) or a CREATE/MERGE/SET/DELETE clause after the subquery, or move the filter into the subquery body".to_string(),
                ));
            }
        }

        Ok(self.arena.alloc(AstNode::QueryStatement {
            execution_mode: self.execution_mode,
            clauses,
        }))
    }

    /// Records a deferred error raised while finishing a `UNION` branch. The
    /// branch builder already turned it into [`Error::InvalidClause`].
    fn record_finish_error(&mut self, error: Error) {
        let message = match error {
            Error::InvalidClause(message) => message,
            other => other.to_string(),
        };
        self.record_build_error(message);
    }

    fn mixed_union_error() -> String {
        "UNION and UNION ALL cannot be mixed in one UNION chain; use the same operator for every branch".to_string()
    }

    /// Combines this query with `other` using `UNION` (deduplicated rows).
    ///
    /// Every branch must return the same column names in the same order. A
    /// branch may contain a procedure call, in any position, because each branch
    /// is its own query part. Branch variable scope is validated when the whole
    /// query is built, so a branch may read a variable imported by an enclosing
    /// `CALL` subquery; call
    /// [`Self::order_by`], [`Self::skip`] or [`Self::limit`] after the final
    /// `union` to apply them to the whole union; a later `union`/`union_all`
    /// call is rejected with [`Error::InvalidClause`]. A whole-union
    /// [`Self::order_by`] only accepts a bare output-column identifier.
    /// Mixing `union` and `union_all` on one chain is rejected because the
    /// Cypher engines do not accept it.
    pub fn union(&mut self, other: QueryBuilder) -> &mut Self {
        self.union_with(other, false)
    }

    /// Combines this query with `other` using `UNION ALL` (duplicates kept).
    ///
    /// See [`Self::union`] for the column rules and whole-union pagination.
    pub fn union_all(&mut self, other: QueryBuilder) -> &mut Self {
        self.union_with(other, true)
    }

    fn union_with(&mut self, other: QueryBuilder, all: bool) -> &mut Self {
        // Branch scope is validated when the whole query is built rather than
        // when the branch is appended: a `CALL` subquery body may read its
        // imported outer variables, which are only known once the body is
        // attached to the call. `try_build`/`compile` still validate every
        // branch against its enclosing scope.
        if self.build_error.is_some() {
            return self;
        }
        if self.union_started {
            if !self.union_order_bys.is_empty()
                || self.union_skip.is_some()
                || self.union_limit.is_some()
            {
                self.record_build_error(
                    "cannot combine a UNION that already has its own ORDER BY/SKIP/LIMIT; apply the ordering and pagination after the final .union()/.union_all() instead".to_string(),
                );
                return self;
            }
            if self.union_all != all {
                self.record_build_error(Self::mixed_union_error());
                return self;
            }
        } else {
            self.union_started = true;
            self.union_all = all;
            match self.finish_current_branch() {
                Ok(handle) => self.union_branches.push(handle),
                Err(error) => {
                    self.record_finish_error(error);
                    return self;
                }
            }
        }

        let (other_arena, other_root) = match other.finish(false) {
            Ok(result) => result,
            Err(error) => {
                self.record_finish_error(error);
                return self;
            }
        };
        let other_root = self.import_subarena(other_arena, other_root);
        let other_node = match self.arena.get(other_root) {
            Ok(node) => node.clone(),
            Err(error) => {
                self.record_finish_error(error);
                return self;
            }
        };
        match other_node {
            AstNode::UnionStatement {
                queries,
                all: other_all,
                order_by,
                skip,
                limit,
                ..
            } => {
                if other_all != all {
                    self.record_build_error(Self::mixed_union_error());
                    return self;
                }
                if !order_by.is_empty() || skip.is_some() || limit.is_some() {
                    self.record_build_error(
                        "cannot combine a UNION that already has its own ORDER BY/SKIP/LIMIT; apply the ordering and pagination after the final .union()/.union_all() instead".to_string(),
                    );
                    return self;
                }
                self.union_branches.extend(queries);
            }
            AstNode::QueryStatement { .. } => self.union_branches.push(other_root),
            _ => self.record_build_error(
                "UNION branches must be complete queries that end with a RETURN clause".to_string(),
            ),
        }
        self
    }

    /// Finalizes the AST and returns the completed arena alongside the root statement handle.
    /// Panics if AST construction rules were violated. Prefer [`Self::try_build`] for fallible queries.
    ///
    /// This is the unchecked-scope entry point used for embedded fragments; call
    /// [`Self::try_build`] on the complete query to validate variable scope.
    pub fn build(self) -> (QueryAstArena, NodeHandle) {
        self.finish(false).expect("QueryBuilder::build failed")
    }

    /// Fallible counterpart of [`Self::build`] for embedded query fragments.
    ///
    /// Returns [`Error::InvalidClause`] instead of panicking when a fragment
    /// breaks a structural rule. Like [`Self::build`], it skips the variable
    /// scope check because a correlated body may read names the enclosing query
    /// binds; use [`Self::try_build`] for a complete query.
    pub fn try_build_unchecked(self) -> Result<(QueryAstArena, NodeHandle)> {
        self.finish(false)
    }

    /// Compiles this query for `dialect` using [`crate::compile()`].
    ///
    /// Optimization defaults to [`crate::OptimizationLevel::Standard`] via
    /// [`crate::CompileOptions::default()`]; pass
    /// [`crate::CompileOptions::without_optimization`] to opt out.
    pub fn compile(
        &self,
        dialect: crate::Dialect,
        options: &crate::CompileOptions,
    ) -> Result<crate::CompiledQuery> {
        crate::compile(self, dialect, options)
    }

    /// Returns an immutable reference to the internal arena.
    #[inline(always)]
    pub fn arena(&self) -> &QueryAstArena {
        &self.arena
    }

    /// Consumes the builder and returns the underlying arena without wrapping in a QueryStatement.
    #[inline(always)]
    pub fn into_arena(self) -> QueryAstArena {
        self.arena
    }

    /// Imports nodes from an external arena into this builder's arena, remapping all internal handles.
    pub fn import_subarena(
        &mut self,
        mut sub_arena: QueryAstArena,
        sub_root: NodeHandle,
    ) -> NodeHandle {
        let offset = self.arena.len() as u32;
        for node in sub_arena.nodes_mut() {
            remap_ast_node(node, offset);
        }
        let pushed_predicates = sub_arena.take_pushed_pattern_predicates();
        let selectin_metadata = sub_arena.take_selectin_metadata();
        for node in sub_arena.into_nodes() {
            self.arena.alloc(node);
        }
        for (pattern, pred) in pushed_predicates {
            self.arena.mark_pushed_pattern_predicate(
                remap_handle(pattern, offset),
                remap_handle(pred, offset),
            );
        }
        for (handle_idx, kind) in selectin_metadata {
            self.arena
                .mark_selectin_metadata(remap_handle(NodeHandle(handle_idx), offset), kind);
        }
        remap_handle(sub_root, offset)
    }

    /// Helper to build and import an isolated subquery, path pattern, or nested statement into this builder.
    pub fn subquery<F>(&mut self, f: F) -> NodeHandle
    where
        F: FnOnce(&mut QueryBuilder),
    {
        let mut sub = QueryBuilder::new();
        f(&mut sub);
        let (sub_arena, sub_handle) = sub.build();
        self.import_subarena(sub_arena, sub_handle)
    }

    /// Returns true if this query builder contains any mutation clauses (CREATE, MERGE, SET, DELETE, REMOVE).
    pub fn has_mutations(&self) -> bool {
        self.clauses
            .iter()
            .any(|clause| matches!(clause, QueryClause::Mutation(_)))
            || !self.current_set_items.is_empty()
            || !self.current_on_create_set.is_empty()
            || !self.current_on_match_set.is_empty()
            || matches!(
                self.clause_mode,
                Some(ClauseMode::Create | ClauseMode::Merge)
            )
            || self.arena.contains_mutation()
    }

    /// Returns true if this query builder contains any destructive mutation clauses (`DELETE`, `DETACH DELETE`, `REMOVE`).
    pub fn has_destructive_mutations(&self) -> bool {
        self.arena.contains_destructive_mutation()
    }

    /// Returns the canonical keyword of the first mutation clause in this query builder, if any.
    pub fn first_mutation_clause(&self) -> Option<&'static str> {
        if let Some(clause) = self.arena.first_mutation_clause() {
            return Some(clause);
        }
        match self.clause_mode {
            Some(ClauseMode::Create) => return Some("CREATE"),
            Some(ClauseMode::Merge) => return Some("MERGE"),
            _ => {}
        }
        if !self.current_set_items.is_empty()
            || !self.current_on_create_set.is_empty()
            || !self.current_on_match_set.is_empty()
        {
            return Some("SET");
        }
        None
    }

    /// Returns the canonical keyword of the first destructive mutation clause in this query builder, if any.
    pub fn first_destructive_clause(&self) -> Option<&'static str> {
        self.arena.first_destructive_clause()
    }

    /// Imports match path patterns and associated filters from another QueryBuilder into this builder.
    ///
    /// Variable declarations are deduplicated against `seen_vars`: variables already present in `seen_vars`
    /// will be referenced by variable alias without repeating label declarations.
    pub fn import_match_patterns(
        &mut self,
        other: &mut QueryBuilder,
        seen_vars: &mut HashSet<String>,
    ) {
        other.flush_current_path();

        if self.clause_mode.is_none() {
            self.r#match();
        }

        for match_handle in other.clauses.iter().filter_map(|clause| match clause {
            QueryClause::Match(handle) => Some(*handle),
            _ => None,
        }) {
            let (paths, where_clause) = match other.arena.get(match_handle) {
                Ok(AstNode::MatchClause {
                    paths,
                    where_clause,
                    ..
                }) => (paths.clone(), *where_clause),
                _ => continue,
            };

            for path_handle in paths {
                if self.current_path_start.is_some() || !self.current_match_paths.is_empty() {
                    self.pattern();
                }

                match other.arena.get(path_handle) {
                    Ok(AstNode::NodePattern {
                        variable,
                        label_expression,
                        ..
                    }) => {
                        let (var, expr) = if let Some(v) = variable {
                            if seen_vars.contains(v) {
                                (Some(v.clone()), None)
                            } else {
                                seen_vars.insert(v.clone());
                                (Some(v.clone()), label_expression.clone())
                            }
                        } else {
                            (None, label_expression.clone())
                        };
                        self.node_pattern_internal(var, expr);
                    }
                    Ok(AstNode::PathChain {
                        start_node, edges, ..
                    }) => {
                        let start_handle = *start_node;
                        let edge_handles = edges.clone();

                        if let Ok(AstNode::NodePattern {
                            variable,
                            label_expression,
                            ..
                        }) = other.arena.get(start_handle)
                        {
                            let (var, expr) = if let Some(v) = variable {
                                if seen_vars.contains(v) {
                                    (Some(v.clone()), None)
                                } else {
                                    seen_vars.insert(v.clone());
                                    (Some(v.clone()), label_expression.clone())
                                }
                            } else {
                                (None, label_expression.clone())
                            };
                            self.node_pattern_internal(var, expr);
                        }

                        for edge_h in edge_handles {
                            if let Ok(AstNode::EdgePattern {
                                variable,
                                label_expression,
                                direction,
                                min_hops,
                                max_hops,
                                target_node,
                                ..
                            }) = other.arena.get(edge_h)
                            {
                                if let Some(e_var) = variable {
                                    seen_vars.insert(e_var.clone());
                                }
                                match direction {
                                    Direction::Outgoing => {
                                        self.to_expr_opt(
                                            label_expression.clone(),
                                            variable.clone(),
                                        );
                                    }
                                    Direction::Incoming => {
                                        self.from_expr_opt(
                                            label_expression.clone(),
                                            variable.clone(),
                                        );
                                    }
                                    Direction::Undirected => {
                                        self.edge_expr_opt(
                                            label_expression.clone(),
                                            variable.clone(),
                                        );
                                    }
                                }
                                if min_hops.is_some() || max_hops.is_some() {
                                    self.hops_opt(*min_hops, *max_hops);
                                }

                                if let Ok(AstNode::NodePattern {
                                    variable: target_var,
                                    label_expression: target_expr,
                                    ..
                                }) = other.arena.get(*target_node)
                                {
                                    let (t_var, t_expr) = if let Some(v) = target_var {
                                        if seen_vars.contains(v) {
                                            (Some(v.clone()), None)
                                        } else {
                                            seen_vars.insert(v.clone());
                                            (Some(v.clone()), target_expr.clone())
                                        }
                                    } else {
                                        (None, target_expr.clone())
                                    };
                                    self.node_pattern_internal(t_var, t_expr);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            if let Some(wh_handle) = where_clause
                && let Ok(AstNode::WhereClause { root_predicate }) = other.arena.get(wh_handle)
            {
                let pred = *root_predicate;
                let offset = self.arena.len() as u32;
                for node in other.arena.nodes() {
                    let mut cloned = node.clone();
                    remap_ast_node(&mut cloned, offset);
                    self.arena.alloc(cloned);
                }
                if other.arena.has_selectin_metadata() {
                    let reachable = collect_reachable_handles(&other.arena, pred);
                    for (handle, kind) in other.arena.selectin_metadata_entries() {
                        if reachable.contains(&handle) {
                            self.arena
                                .mark_selectin_metadata(remap_handle(handle, offset), kind);
                        }
                    }
                }
                let remapped_pred = remap_handle(pred, offset);
                self.where_expr(remapped_pred);
            }
        }
    }
}

/// Renders a WITH projection closely enough to name it in the alias error.
fn render_with_projection(
    arena: &QueryAstArena,
    expression: &AstNode,
    projection: &ProjectionItem,
) -> String {
    let base = match expression {
        AstNode::Identifier(name) => name.clone(),
        AstNode::PropertyAccess { target, property } => match arena.get(*target) {
            Ok(AstNode::Identifier(variable)) => format!("{variable}.{property}"),
            _ => "expression".to_string(),
        },
        _ => "expression".to_string(),
    };
    match projection.aggregation {
        Some(func) => format!("{func}({base})"),
        None => base,
    }
}

/// Strips one leading `$` from a parameter name, matching the spec consumer.
fn strip_parameter_marker(name: String) -> String {
    match name.strip_prefix('$') {
        Some(stripped) => stripped.to_string(),
        None => name,
    }
}

fn remap_handle(h: NodeHandle, offset: u32) -> NodeHandle {
    if h.is_null() {
        h
    } else {
        NodeHandle(h.0 + offset)
    }
}

fn remap_ast_node(node: &mut AstNode, offset: u32) {
    visit_ast_node_handles_mut(node, &mut |h| *h = remap_handle(*h, offset));
}

fn collect_reachable_handles(arena: &QueryAstArena, root: NodeHandle) -> HashSet<NodeHandle> {
    let mut visited = HashSet::new();
    let mut stack = vec![root];
    while let Some(handle) = stack.pop() {
        if handle.is_null() || !visited.insert(handle) {
            continue;
        }
        if let Ok(node) = arena.get(handle) {
            let mut cloned = node.clone();
            visit_ast_node_handles_mut(&mut cloned, &mut |child| {
                if !child.is_null() && !visited.contains(child) {
                    stack.push(*child);
                }
            });
        }
    }
    visited
}

fn visit_ast_node_handles_mut(node: &mut AstNode, visit: &mut impl FnMut(&mut NodeHandle)) {
    match node {
        AstNode::NodePattern { predicates, .. } => {
            for p in predicates {
                visit(p);
            }
        }
        AstNode::EdgePattern {
            predicates,
            target_node,
            ..
        } => {
            for p in predicates {
                visit(p);
            }
            visit(target_node);
        }
        AstNode::PathChain {
            start_node, edges, ..
        } => {
            visit(start_node);
            for e in edges {
                visit(e);
            }
        }
        AstNode::BinaryExpression { left, right, .. } => {
            visit(left);
            visit(right);
        }
        AstNode::UnaryExpression { operand, .. } => {
            visit(operand);
        }
        AstNode::FunctionCall { arguments, .. } => {
            for arg in arguments {
                visit(arg);
            }
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => {
            if let Some(op) = operand {
                visit(op);
            }
            for (w, t) in when_then_branches {
                visit(w);
                visit(t);
            }
            if let Some(el) = else_branch {
                visit(el);
            }
        }
        AstNode::ListComprehension {
            list_expression,
            where_filter,
            map_expression,
            ..
        } => {
            visit(list_expression);
            if let Some(wh) = where_filter {
                visit(wh);
            }
            if let Some(map) = map_expression {
                visit(map);
            }
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            visit(path);
            if let Some(wh) = where_filter {
                visit(wh);
            }
            visit(projection);
        }
        AstNode::ExistsSubquery { subquery } | AstNode::CountSubquery { subquery } => {
            visit(subquery);
        }
        AstNode::CollectSubquery { subquery } => {
            visit(subquery);
        }
        AstNode::CallSubquery { subquery, .. } => {
            visit(subquery);
        }
        AstNode::ListLiteral(items) => {
            for item in items {
                visit(item);
            }
        }
        AstNode::MapLiteral(entries) => {
            for (_, value) in entries {
                visit(value);
            }
        }
        AstNode::MapProjection { target, elements } => {
            visit(target);
            for element in elements {
                if let MapProjectionElement::Entry { expression, .. } = element {
                    visit(expression);
                }
            }
        }
        AstNode::PropertyAccess { target, .. } => {
            visit(target);
        }
        AstNode::UnwindClause { expression, .. } => {
            visit(expression);
        }
        AstNode::WhereClause { root_predicate } => {
            visit(root_predicate);
        }
        AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } => {
            for p in paths {
                visit(p);
            }
            if let Some(wh) = where_clause {
                visit(wh);
            }
        }
        AstNode::ReturnClause {
            projections,
            order_by,
            ..
        } => {
            for proj in projections {
                visit(&mut proj.expression);
            }
            for (expr, _) in order_by {
                visit(expr);
            }
        }
        AstNode::ProcedureCall { arguments, .. } => {
            for arg in arguments {
                visit(arg);
            }
        }
        AstNode::CreateClause { paths } => {
            for p in paths {
                visit(p);
            }
        }
        AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } => {
            visit(path);
            for item in on_create_set {
                visit(item);
            }
            for item in on_match_set {
                visit(item);
            }
        }
        AstNode::SetClause { items } => {
            for item in items {
                visit(item);
            }
        }
        AstNode::SetItem { target, value, .. } => {
            visit(target);
            visit(value);
        }
        AstNode::SetLabels { .. } => {}
        AstNode::DeleteClause { targets, .. } => {
            for t in targets {
                visit(t);
            }
        }
        AstNode::RemoveClause { items } => {
            for item in items {
                visit(item);
            }
        }
        AstNode::LoadCsvClause { url, .. } => {
            visit(url);
        }
        AstNode::WithClause {
            projections,
            order_by,
            where_clause,
            ..
        } => {
            for proj in projections {
                visit(&mut proj.expression);
            }
            for (expr, _) in order_by {
                visit(expr);
            }
            if let Some(wh) = where_clause {
                visit(wh);
            }
        }
        AstNode::LetClause { expression, .. } => {
            visit(expression);
        }
        AstNode::FilterClause { predicate } => {
            visit(predicate);
        }
        AstNode::QueryStatement { clauses, .. } => {
            for clause in clauses {
                match clause {
                    QueryClause::LoadCsv(h)
                    | QueryClause::Unwind(h)
                    | QueryClause::Match(h)
                    | QueryClause::Linear(h)
                    | QueryClause::With(h)
                    | QueryClause::Mutation(h)
                    | QueryClause::ProcedureCall(h)
                    | QueryClause::CallSubquery(h)
                    | QueryClause::Return(h) => visit(h),
                }
            }
        }
        AstNode::UnionStatement {
            queries, order_by, ..
        } => {
            for query in queries {
                visit(query);
            }
            for (expr, _) in order_by {
                visit(expr);
            }
        }
        AstNode::Literal(_) | AstNode::Identifier(_) | AstNode::Parameter(_) => {}
        AstNode::LabelPredicate { .. } => {}
    }
}

// Convert from Rust primitive types into LiteralValue
impl From<bool> for LiteralValue {
    fn from(v: bool) -> Self {
        Self::Bool(v)
    }
}

impl From<i32> for LiteralValue {
    fn from(v: i32) -> Self {
        Self::Int64(v as i64)
    }
}

impl From<i64> for LiteralValue {
    fn from(v: i64) -> Self {
        Self::Int64(v)
    }
}

impl From<f64> for LiteralValue {
    fn from(v: f64) -> Self {
        Self::Float64(v)
    }
}

impl From<&str> for LiteralValue {
    fn from(v: &str) -> Self {
        Self::String(v.to_string())
    }
}

impl From<String> for LiteralValue {
    fn from(v: String) -> Self {
        Self::String(v)
    }
}

impl From<Vec<LiteralValue>> for LiteralValue {
    fn from(v: Vec<LiteralValue>) -> Self {
        Self::List(v)
    }
}

impl From<Vec<(String, LiteralValue)>> for LiteralValue {
    fn from(v: Vec<(String, LiteralValue)>) -> Self {
        Self::Map(v)
    }
}
