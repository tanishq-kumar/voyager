//! High-throughput bulk ingestion query template compiler.
//!
//! Generates parameterized batch queries leveraging `UNWIND $batch AS row`
//! for million-row bulk creations and upserts across graph dialects.

use crate::ast::{AstNode, Direction, ExecutionMode, LabelExpression, QueryAstArena, QueryClause};
use crate::compile::{CompileOptions, Dialect};
use crate::error::{Error, Result};
use crate::visitor::CompiledQuery;

/// Removes duplicate labels while preserving first-occurrence order.
fn deduplicate_label_refs<'a>(labels: &[&'a str]) -> Vec<&'a str> {
    let mut seen = std::collections::HashSet::new();
    labels
        .iter()
        .copied()
        .filter(|label| seen.insert(*label))
        .collect()
}

/// Rejects a label that cannot be written as a plain identifier, naming the label.
fn validate_bulk_label(label: &str) -> Result<()> {
    if crate::emitters::is_plain_identifier(label) {
        Ok(())
    } else {
        Err(Error::InvalidClause(format!(
            "Invalid label name {label:?}: labels must start with a Unicode letter or '_' and contain only Unicode letters, digits, and '_'"
        )))
    }
}

/// Emits a compiled bulk statement for `dialect`.
///
/// openCypher and the Cypher-speaking servers share the Cypher emitter, ISO GQL
/// and Apache AGE keep their own emitters, and SQL/PGQ is rejected: the bulk
/// compiler has no element-table schema, so it cannot name the vertex and edge
/// tables a `sql_pgq` or `duckpgq` `INSERT` would need.
fn emit_bulk_query(
    dialect: &str,
    graph_name: Option<&str>,
    arena: &QueryAstArena,
    root_handle: crate::ast::NodeHandle,
) -> Result<CompiledQuery> {
    let parsed_dialect: Dialect = dialect.parse()?;
    if matches!(parsed_dialect, Dialect::SqlPgq | Dialect::DuckPgq) {
        return Err(Error::UnsupportedFeature {
            dialect: dialect.to_string(),
            feature: "bulk ingestion needs the property graph's element tables (table and column names), \
                      which the bulk compiler does not receive; use the Cypher bulk plan for Neo4j, \
                      Memgraph or FalkorDB, or write SQL/PGQ rows with an explicit INSERT"
                .to_string(),
        });
    }
    let options = CompileOptions {
        graph_name: graph_name.map(str::to_owned),
        ..CompileOptions::default()
    };
    crate::compile((arena, root_handle), parsed_dialect, &options)
}

/// Compiles a high-throughput `UNWIND $batch AS row CREATE (n:Label1:Label2) SET n.prop = row.prop` query.
///
/// Every declared label is written; the first label is the storage label used for the
/// generated variable name. Apache AGE rejects more than one label because AGE vertices
/// support exactly one.
///
/// # Examples
/// ```rust
/// use voyager_ogm::bulk::compile_bulk_create;
///
/// let query = compile_bulk_create(&["Person"], &["name", "age"], "batch", "row", "cypher").unwrap();
/// assert_eq!(
///     query.statement,
///     "UNWIND $batch AS row CREATE (_person_0:Person) SET _person_0.name = row.name, _person_0.age = row.age"
/// );
/// ```
pub fn compile_bulk_create(
    labels: &[&str],
    properties: &[&str],
    batch_param: &str,
    row_alias: &str,
    dialect: &str,
) -> Result<CompiledQuery> {
    compile_bulk_create_with_graph(labels, properties, batch_param, row_alias, dialect, None)
}

/// Compiles a high-throughput `UNWIND $batch AS row CREATE (n:Label1:Label2) SET n.prop = row.prop` query with optional graph name.
pub fn compile_bulk_create_with_graph(
    labels: &[&str],
    properties: &[&str],
    batch_param: &str,
    row_alias: &str,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<CompiledQuery> {
    let labels = deduplicate_label_refs(labels);
    let storage_label = labels.first().copied().ok_or_else(|| {
        Error::InvalidClause("bulk create requires at least one declared label".to_string())
    })?;
    for &label in &labels {
        validate_bulk_label(label)?;
    }
    let mut arena = QueryAstArena::new();
    let node_var = format!("_{}_0", storage_label.to_lowercase());

    // 1. UNWIND $batch AS row
    let batch_param_handle = arena.alloc(AstNode::Parameter(batch_param.to_string()));
    let unwind_handle = arena.alloc(AstNode::UnwindClause {
        expression: batch_param_handle,
        alias: row_alias.to_string(),
    });

    // 2. CREATE (node_var:Label1:Label2)
    let label_expression = labels.iter().skip(1).fold(
        LabelExpression::Label(storage_label.to_string()),
        |left, label| LabelExpression::and(left, LabelExpression::Label((*label).to_string())),
    );
    let node_pattern_handle = arena.alloc(AstNode::NodePattern {
        variable: Some(node_var.clone()),
        label_expression: Some(label_expression),
        predicates: Vec::new(),
    });
    let create_handle = arena.alloc(AstNode::CreateClause {
        paths: vec![node_pattern_handle],
    });

    // 3. SET node_var.prop = row.prop
    let mut set_items = Vec::with_capacity(properties.len());
    let node_var_ident = arena.alloc(AstNode::Identifier(node_var.clone()));
    let row_alias_ident = arena.alloc(AstNode::Identifier(row_alias.to_string()));

    for &prop in properties {
        let target_prop = arena.alloc(AstNode::PropertyAccess {
            target: node_var_ident,
            property: prop.to_string(),
        });
        let row_prop = arena.alloc(AstNode::PropertyAccess {
            target: row_alias_ident,
            property: prop.to_string(),
        });
        let set_item = arena.alloc(AstNode::SetItem {
            target: target_prop,
            value: row_prop,
            is_merge: false,
        });
        set_items.push(set_item);
    }

    let mut mutations = vec![create_handle];
    if !set_items.is_empty() {
        let set_clause = arena.alloc(AstNode::SetClause { items: set_items });
        mutations.push(set_clause);
    }

    let root_handle = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: std::iter::once(QueryClause::Unwind(unwind_handle))
            .chain(mutations.into_iter().map(QueryClause::Mutation))
            .collect(),
    });

    emit_bulk_query(dialect, graph_name, &arena, root_handle)
}

/// Compiles a high-throughput `UNWIND $batch AS row MERGE (n:Label {id: row.id}) ON CREATE/MATCH SET` upsert query.
///
/// # Examples
/// ```rust
/// use voyager_ogm::bulk::compile_bulk_merge;
///
/// let query = compile_bulk_merge("Person", "id", &["name", "age"], "batch", "row", "cypher").unwrap();
/// assert!(query.statement.starts_with("UNWIND $batch AS row MERGE (_person_0:Person"));
/// ```
pub fn compile_bulk_merge(
    label: &str,
    key_property: &str,
    properties: &[&str],
    batch_param: &str,
    row_alias: &str,
    dialect: &str,
) -> Result<CompiledQuery> {
    compile_bulk_merge_split(&BulkMergeConfig {
        label,
        key_property,
        properties,
        create_only_properties: &[],
        extra_labels: &[],
        batch_param,
        row_alias,
        dialect,
        graph_name: None,
    })
}

/// Compiles a high-throughput `UNWIND $batch AS row MERGE (n:Label {id: row.id}) ON CREATE/MATCH SET` upsert query with optional graph name.
pub fn compile_bulk_merge_with_graph(
    label: &str,
    key_property: &str,
    properties: &[&str],
    batch_param: &str,
    row_alias: &str,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<CompiledQuery> {
    compile_bulk_merge_split(&BulkMergeConfig {
        label,
        key_property,
        properties,
        create_only_properties: &[],
        extra_labels: &[],
        batch_param,
        row_alias,
        dialect,
        graph_name,
    })
}

/// Configuration options for bulk MERGE query compilation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BulkMergeConfig<'a> {
    /// Storage label to merge on (the first declared label).
    pub label: &'a str,
    /// Property used to match an existing node.
    pub key_property: &'a str,
    /// Property names assigned on create and match.
    pub properties: &'a [&'a str],
    /// Property names assigned only on create.
    pub create_only_properties: &'a [&'a str],
    /// Additional declared labels added only when the node is created.
    pub extra_labels: &'a [&'a str],
    /// Batch parameter identifier name.
    pub batch_param: &'a str,
    /// Row alias identifier in the UNWIND clause.
    pub row_alias: &'a str,
    /// Target query dialect.
    pub dialect: &'a str,
    /// Optional graph name for Apache AGE or SQL:2023 PGQ.
    pub graph_name: Option<&'a str>,
}

impl<'a> BulkMergeConfig<'a> {
    /// Creates a bulk MERGE configuration using standard `batch` and `row` names.
    pub fn new(
        label: &'a str,
        key_property: &'a str,
        properties: &'a [&'a str],
        dialect: &'a str,
    ) -> Self {
        Self {
            label,
            key_property,
            properties,
            create_only_properties: &[],
            extra_labels: &[],
            batch_param: "batch",
            row_alias: "row",
            dialect,
            graph_name: None,
        }
    }

    /// Sets properties assigned only when creating a new node.
    pub fn with_create_only_properties(mut self, props: &'a [&'a str]) -> Self {
        self.create_only_properties = props;
        self
    }

    /// Sets additional labels added only when creating a new node.
    pub fn with_extra_labels(mut self, extra_labels: &'a [&'a str]) -> Self {
        self.extra_labels = extra_labels;
        self
    }

    /// Sets the `UNWIND` batch parameter name.
    pub fn with_batch_param(mut self, batch_param: &'a str) -> Self {
        self.batch_param = batch_param;
        self
    }

    /// Sets the `UNWIND` row alias name.
    pub fn with_row_alias(mut self, row_alias: &'a str) -> Self {
        self.row_alias = row_alias;
        self
    }

    /// Sets the optional graph name for Apache AGE or SQL:2023 PGQ.
    pub fn with_graph_name(mut self, graph_name: Option<&'a str>) -> Self {
        self.graph_name = graph_name;
        self
    }
}

/// Compiles a bulk upsert where some properties are assigned only on creation.
///
/// Properties listed in `create_only_properties` appear in `ON CREATE SET` but
/// never in `ON MATCH SET`, so an existing node keeps its stored values. They
/// are also excluded from the MERGE key by the caller. `extra_labels` likewise
/// appear only in `ON CREATE SET`.
///
/// # Errors
/// Returns [`Error::UnsupportedFeature`] when `extra_labels` is non-empty on
/// Apache AGE (vertices have exactly one label) or ISO GQL (its `UPSERT` has no
/// create-only branch).
pub fn compile_bulk_merge_split(config: &BulkMergeConfig<'_>) -> Result<CompiledQuery> {
    let label = config.label;
    validate_bulk_label(label)?;
    let key_property = config.key_property;
    let properties = config.properties;
    let create_only_properties = config.create_only_properties;
    let extra_labels: Vec<&str> = deduplicate_label_refs(config.extra_labels)
        .into_iter()
        .filter(|extra| *extra != label)
        .collect();
    for &extra in &extra_labels {
        validate_bulk_label(extra)?;
    }
    let batch_param = config.batch_param;
    let row_alias = config.row_alias;
    let dialect = config.dialect;
    let graph_name = config.graph_name;

    if !extra_labels.is_empty() {
        match dialect.parse::<Dialect>()? {
            Dialect::Age { .. } => {
                return Err(Error::UnsupportedFeature {
                    dialect: "age".to_string(),
                    feature: format!(
                        "bulk merge adding labels ({}) on create - Apache AGE vertices support exactly one label",
                        extra_labels.join(", ")
                    ),
                });
            }
            Dialect::IsoGql => {
                return Err(Error::UnsupportedFeature {
                    dialect: "iso_gql".to_string(),
                    feature: format!(
                        "bulk merge adding labels ({}) on create - ISO GQL UPSERT has no create-only branch",
                        extra_labels.join(", ")
                    ),
                });
            }
            _ => {}
        }
    }

    let mut arena = QueryAstArena::new();
    let node_var = format!("_{}_0", label.to_lowercase());

    // 1. UNWIND $batch AS row
    let batch_param_handle = arena.alloc(AstNode::Parameter(batch_param.to_string()));
    let unwind_handle = arena.alloc(AstNode::UnwindClause {
        expression: batch_param_handle,
        alias: row_alias.to_string(),
    });

    // 2. Node Pattern with key property predicate: `(node_var:Label {node_var.id = row.id})`
    let node_var_ident = arena.alloc(AstNode::Identifier(node_var.clone()));
    let row_alias_ident = arena.alloc(AstNode::Identifier(row_alias.to_string()));

    let node_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: node_var_ident,
        property: key_property.to_string(),
    });
    let row_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: row_alias_ident,
        property: key_property.to_string(),
    });
    let key_pred = arena.alloc(AstNode::BinaryExpression {
        left: node_key_prop,
        op: crate::ast::BinaryOp::Eq,
        right: row_key_prop,
    });

    let node_pattern_handle = arena.alloc(AstNode::NodePattern {
        variable: Some(node_var.clone()),
        label_expression: Some(LabelExpression::Label(label.to_string())),
        predicates: vec![key_pred],
    });

    // 3. ON CREATE / ON MATCH SET items
    let mut on_create_set = Vec::new();
    let mut on_match_set = Vec::new();

    if !extra_labels.is_empty() {
        on_create_set.push(
            arena.alloc(AstNode::SetLabels {
                variable: node_var.clone(),
                labels: extra_labels
                    .iter()
                    .map(|label| (*label).to_string())
                    .collect(),
            }),
        );
    }

    for &prop in properties {
        let target_prop = arena.alloc(AstNode::PropertyAccess {
            target: node_var_ident,
            property: prop.to_string(),
        });
        let row_prop = arena.alloc(AstNode::PropertyAccess {
            target: row_alias_ident,
            property: prop.to_string(),
        });
        let item = arena.alloc(AstNode::SetItem {
            target: target_prop,
            value: row_prop,
            is_merge: false,
        });
        on_create_set.push(item);
        on_match_set.push(item);
    }

    for &prop in create_only_properties {
        let target_prop = arena.alloc(AstNode::PropertyAccess {
            target: node_var_ident,
            property: prop.to_string(),
        });
        let row_prop = arena.alloc(AstNode::PropertyAccess {
            target: row_alias_ident,
            property: prop.to_string(),
        });
        on_create_set.push(arena.alloc(AstNode::SetItem {
            target: target_prop,
            value: row_prop,
            is_merge: false,
        }));
    }

    let merge_handle = arena.alloc(AstNode::MergeClause {
        path: node_pattern_handle,
        on_create_set,
        on_match_set,
    });

    let root_handle = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: vec![
            QueryClause::Unwind(unwind_handle),
            QueryClause::Mutation(merge_handle),
        ],
    });

    emit_bulk_query(dialect, graph_name, &arena, root_handle)
}

/// Configuration options for bulk relationship query compilation.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct BulkRelConfig<'a> {
    /// Relationship type label (e.g. "KNOWS").
    pub rel_type: &'a str,
    /// Property names to extract from the batch records.
    pub properties: &'a [&'a str],
    /// Source node label.
    pub from_label: &'a str,
    /// Source node primary/matching key property name.
    pub from_key: &'a str,
    /// Target node label.
    pub to_label: &'a str,
    /// Target node primary/matching key property name.
    pub to_key: &'a str,
    /// Batch parameter identifier name.
    pub batch_param: &'a str,
    /// Row alias identifier in the UNWIND clause.
    pub row_alias: &'a str,
    /// Target query dialect.
    pub dialect: &'a str,
    /// Optional graph name for Apache AGE or SQL:2023 PGQ.
    pub graph_name: Option<&'a str>,
}

impl<'a> BulkRelConfig<'a> {
    /// Creates a bulk relationship creation configuration using standard `batch` and `row` names.
    pub fn new(
        rel_type: &'a str,
        from_label: &'a str,
        from_key: &'a str,
        to_label: &'a str,
        to_key: &'a str,
        dialect: &'a str,
    ) -> Self {
        Self {
            rel_type,
            properties: &[],
            from_label,
            from_key,
            to_label,
            to_key,
            batch_param: "batch",
            row_alias: "row",
            dialect,
            graph_name: None,
        }
    }

    /// Sets property names to extract from batch records onto created relationships.
    pub fn with_properties(mut self, properties: &'a [&'a str]) -> Self {
        self.properties = properties;
        self
    }

    /// Sets the `UNWIND` batch parameter name.
    pub fn with_batch_param(mut self, batch_param: &'a str) -> Self {
        self.batch_param = batch_param;
        self
    }

    /// Sets the `UNWIND` row alias name.
    pub fn with_row_alias(mut self, row_alias: &'a str) -> Self {
        self.row_alias = row_alias;
        self
    }

    /// Sets the optional graph name for Apache AGE or SQL:2023 PGQ.
    pub fn with_graph_name(mut self, graph_name: Option<&'a str>) -> Self {
        self.graph_name = graph_name;
        self
    }
}

/// Compiles a high-throughput relationship bulk ingestion query with config.
pub fn compile_bulk_create_rel_with_config(config: &BulkRelConfig<'_>) -> Result<CompiledQuery> {
    let mut arena = QueryAstArena::new();
    let from_var = format!("_from_{}_0", config.from_label.to_lowercase());
    let to_var = format!("_to_{}_0", config.to_label.to_lowercase());
    let rel_var = format!("_{}_0", config.rel_type.to_lowercase());

    // 1. UNWIND $batch AS row
    let batch_param_handle = arena.alloc(AstNode::Parameter(config.batch_param.to_string()));
    let unwind_handle = arena.alloc(AstNode::UnwindClause {
        expression: batch_param_handle,
        alias: config.row_alias.to_string(),
    });

    // 2. MATCH from_node, to_node
    let from_var_ident = arena.alloc(AstNode::Identifier(from_var.clone()));
    let to_var_ident = arena.alloc(AstNode::Identifier(to_var.clone()));
    let row_alias_ident = arena.alloc(AstNode::Identifier(config.row_alias.to_string()));

    let from_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: from_var_ident,
        property: config.from_key.to_string(),
    });
    let row_from_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: row_alias_ident,
        property: format!("from_{}", config.from_key),
    });
    let from_pred = arena.alloc(AstNode::BinaryExpression {
        left: from_key_prop,
        op: crate::ast::BinaryOp::Eq,
        right: row_from_key_prop,
    });
    let from_node_handle = arena.alloc(AstNode::NodePattern {
        variable: Some(from_var.clone()),
        label_expression: Some(LabelExpression::Label(config.from_label.to_string())),
        predicates: vec![from_pred],
    });

    let to_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: to_var_ident,
        property: config.to_key.to_string(),
    });
    let row_to_key_prop = arena.alloc(AstNode::PropertyAccess {
        target: row_alias_ident,
        property: format!("to_{}", config.to_key),
    });
    let to_pred = arena.alloc(AstNode::BinaryExpression {
        left: to_key_prop,
        op: crate::ast::BinaryOp::Eq,
        right: row_to_key_prop,
    });
    let to_node_handle = arena.alloc(AstNode::NodePattern {
        variable: Some(to_var.clone()),
        label_expression: Some(LabelExpression::Label(config.to_label.to_string())),
        predicates: vec![to_pred],
    });

    let match_handle = arena.alloc(AstNode::MatchClause {
        optional: false,
        paths: vec![from_node_handle, to_node_handle],
        where_clause: None,
    });

    // 3. CREATE (from)-[rel:TYPE]->(to)
    let dest_node_ref = arena.alloc(AstNode::NodePattern {
        variable: Some(to_var),
        label_expression: None,
        predicates: Vec::new(),
    });
    let edge_pattern = arena.alloc(AstNode::EdgePattern {
        variable: Some(rel_var.clone()),
        label_expression: Some(LabelExpression::Label(config.rel_type.to_string())),
        direction: Direction::Outgoing,
        min_hops: None,
        max_hops: None,
        predicates: Vec::new(),
        target_node: dest_node_ref,
    });
    let src_node_ref = arena.alloc(AstNode::NodePattern {
        variable: Some(from_var),
        label_expression: None,
        predicates: Vec::new(),
    });
    let path_chain = arena.alloc(AstNode::PathChain {
        path_variable: None,
        path_mode: crate::ast::PathMode::None,
        start_node: src_node_ref,
        edges: vec![edge_pattern],
    });
    let create_handle = arena.alloc(AstNode::CreateClause {
        paths: vec![path_chain],
    });

    // 4. SET rel properties
    let mut set_items = Vec::new();
    let rel_var_ident = arena.alloc(AstNode::Identifier(rel_var));
    for &prop in config.properties {
        let target_prop = arena.alloc(AstNode::PropertyAccess {
            target: rel_var_ident,
            property: prop.to_string(),
        });
        let row_prop = arena.alloc(AstNode::PropertyAccess {
            target: row_alias_ident,
            property: prop.to_string(),
        });
        let item = arena.alloc(AstNode::SetItem {
            target: target_prop,
            value: row_prop,
            is_merge: false,
        });
        set_items.push(item);
    }

    let mut mutations = vec![create_handle];
    if !set_items.is_empty() {
        let set_clause = arena.alloc(AstNode::SetClause { items: set_items });
        mutations.push(set_clause);
    }

    let root_handle = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: [
            QueryClause::Unwind(unwind_handle),
            QueryClause::Match(match_handle),
        ]
        .into_iter()
        .chain(mutations.into_iter().map(QueryClause::Mutation))
        .collect(),
    });

    emit_bulk_query(config.dialect, config.graph_name, &arena, root_handle)
}

/// Compiles a high-throughput relationship bulk ingestion query.
#[allow(clippy::too_many_arguments)]
pub fn compile_bulk_create_rel(
    rel_type: &str,
    properties: &[&str],
    from_label: &str,
    from_key: &str,
    to_label: &str,
    to_key: &str,
    batch_param: &str,
    row_alias: &str,
    dialect: &str,
) -> Result<CompiledQuery> {
    compile_bulk_create_rel_with_config(&BulkRelConfig {
        rel_type,
        properties,
        from_label,
        from_key,
        to_label,
        to_key,
        batch_param,
        row_alias,
        dialect,
        graph_name: None,
    })
}
