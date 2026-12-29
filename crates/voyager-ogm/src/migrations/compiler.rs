//! Multi-engine DDL compilation, `SchemaDiff`-backed step safety classification,
//! guardrail checks, and deterministic plan hashing.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::emitters::ddl::{
    cypher_constraint_name, cypher_index_name, cypher_rel_constraint_name, cypher_rel_index_name,
    emit_node_constraint_ddl_with_graph, emit_node_drop_constraint_ddl_with_graph,
    emit_node_drop_index_ddl_with_graph, emit_node_index_ddl_with_graph, emit_node_table_ddl,
    emit_pgq_alter_add_edge_clauses_ddl, emit_pgq_alter_add_vertex_clauses_ddl,
    emit_pgq_alter_drop_edge_tables_ddl, emit_pgq_alter_drop_vertex_tables_ddl,
    emit_pgq_drop_property_graph_ddl, emit_pgq_property_graph_ddl_from_clauses,
    emit_rel_constraint_ddl_with_graph, emit_rel_drop_constraint_ddl_with_graph,
    emit_rel_drop_index_ddl_with_graph, emit_rel_index_ddl_with_graph, emit_rel_table_ddl,
    escape_sql_ident, field_type_to_neo4j, field_type_to_pgq, field_type_to_sql_field,
    pgq_add_unique_constraint_ddl, pgq_edge_table_clause, pgq_edge_table_name,
    pgq_vertex_table_clause, pgq_vertex_table_name,
};
use crate::error::{Error, Result};
use crate::schema::{
    DdlDialect, FieldDescriptor, FieldType, FullTextIndexConfig, NodeSchema, RelationshipSchema,
    VectorSimilarity, canonical_fulltext_index_name, canonical_vector_index_name,
};
use crate::schema_diff::{EngineCapabilities, EngineTarget, SchemaDiff};
use crate::schema_ir::{
    Confidence, ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, NodeEntry, PropertyEntry,
    RelationshipEntry, SchemaDocument,
};

use super::checksum::{sha256_hex, sha256_prefixed};
use super::loader::{
    dialect_config_for_engine_target, dialect_config_for_raw,
    split_raw_statements_for_dialect_checked, split_raw_statements_for_dialect_raw_file_checked,
    split_raw_statements_with_config, written_statement_segments,
};
use super::model::{LoadedRevision, MigrationChain, MigrationDirection, MigrationStep, StepSafety};
use crate::governance::GovernanceTarget;
use voyager_lex::pg_params::AgeBodyScanOptions;
use voyager_lex::{DialectConfig, Lexer, Span, Token, TokenKind};

/// Options controlling DDL compilation and guardrails for a migration plan.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct CompileMigrationOptions {
    /// Graph name for FalkorDB, PostgreSQL SQL/PGQ, or Apache AGE.
    pub graph_name: Option<String>,
    /// Target database name bound into the plan hash.
    pub database: Option<String>,
    /// Skip engine-unsupported statements (such as Neo4j Community Enterprise-only constraints) with warnings.
    pub allow_unsupported: bool,
    /// Refuse all mutating steps (`read_only` mode).
    pub read_only: bool,
    /// Refuse destructive steps unless `allow_destructive` is set.
    pub protected: bool,
    /// Explicitly allow destructive steps when `protected` is enabled.
    pub allow_destructive: bool,
    /// Optional expected `plan_hash` that must match the computed plan.
    pub expected_plan_hash: Option<String>,
    /// Scoped approvals (`<rev>:<idx>:<digest12>`) allowing specific destructive steps under protected mode.
    pub allowed_destructive_steps: Vec<String>,
}

impl CompileMigrationOptions {
    /// Creates default migration compilation options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the target graph name.
    pub fn with_graph_name(mut self, graph_name: Option<String>) -> Self {
        self.graph_name = graph_name;
        self
    }

    /// Sets the target database name bound into `plan_hash`.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }

    /// Configures whether unsupported constructs are skipped with warnings.
    pub fn with_allow_unsupported(mut self, allow_unsupported: bool) -> Self {
        self.allow_unsupported = allow_unsupported;
        self
    }

    /// Configures read-only guardrail mode.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Configures protected guardrail mode.
    pub fn with_protected(mut self, protected: bool) -> Self {
        self.protected = protected;
        self
    }

    /// Configures whether destructive steps are allowed under protected mode.
    pub fn with_allow_destructive(mut self, allow_destructive: bool) -> Self {
        self.allow_destructive = allow_destructive;
        self
    }

    /// Sets the expected `plan_hash` that must match the compiled plan.
    pub fn with_expected_plan_hash(mut self, expected_plan_hash: Option<String>) -> Self {
        self.expected_plan_hash = expected_plan_hash;
        self
    }

    /// Sets scoped destructive-step approvals formatted as `<rev>:<idx>:<digest12>`.
    pub fn with_allowed_destructive_steps(mut self, steps: Vec<String>) -> Self {
        self.allowed_destructive_steps = steps;
        self
    }
}

/// One compiled migration step with its generated statements and safety classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlannedStep {
    /// Zero-based step index inside the revision.
    pub step_index: usize,
    /// Short human-readable summary of the step.
    pub description: String,
    /// Safety bucket (`safe`, `caution`, `destructive`).
    pub safety: StepSafety,
    /// Executable statements for the target engine.
    pub statements: Vec<String>,
    /// Non-fatal warnings emitted during compilation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Statements unsupported by the target engine (e.g. Neo4j Community limits).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsupported: Vec<String>,
    /// Whether this step comes from a `raw` or `raw_file` migration step.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_raw: bool,
}

/// How a revision synchronizes the PostgreSQL SQL/PGQ property graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum GraphSyncMode {
    /// Drop the graph and recreate it from the complete schema state.
    Rebuild,
    /// Change the existing graph in place with `ALTER PROPERTY GRAPH`.
    InPlace,
    /// Drop the graph because no vertex or edge tables remain.
    Drop,
}

impl GraphSyncMode {
    /// Canonical lowercase label shown by `migrate plan`.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Rebuild => "rebuild",
            Self::InPlace => "in-place",
            Self::Drop => "drop",
        }
    }
}

impl fmt::Display for GraphSyncMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One compiled revision inside a [`MigrationPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PlannedRevision {
    /// Revision identifier.
    pub id: String,
    /// Parent revision id (`None` for root).
    pub parent: Option<String>,
    /// Revision SHA-256 checksum.
    pub checksum: String,
    /// Optional revision description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Property-graph synchronization mode for this revision, when it changes graph tables.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_mode: Option<GraphSyncMode>,
    /// Ordered steps in this revision.
    pub steps: Vec<PlannedStep>,
}

/// Complete compiled migration plan (usable for `plan`, `--dry-run`, `--plan-hash`, and execution).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MigrationPlan {
    /// `upgrade` or `downgrade`.
    pub direction: MigrationDirection,
    /// Target engine profile.
    #[serde(rename = "engine_target")]
    pub engine: EngineTarget,
    /// Current applied head revision before this plan (`None` when empty).
    #[serde(default)]
    pub from_revision: Option<String>,
    /// Target revision after this plan (`None` when downgrading to base).
    #[serde(default)]
    pub to_revision: Option<String>,
    /// Revisions to execute in order.
    pub revisions: Vec<PlannedRevision>,
    /// Highest safety severity across all planned steps.
    pub max_safety: StepSafety,
    /// Whether any step is `Destructive`.
    pub has_destructive: bool,
    /// Whether any step emitted unsupported statements for the target engine.
    pub has_unsupported: bool,
    /// Whether `allow_destructive` was enabled for this plan.
    #[serde(default)]
    pub allow_destructive: bool,
    /// Whether `allow_unsupported` was enabled for this plan.
    #[serde(default)]
    pub allow_unsupported: bool,
    /// Optional target graph name bound into the plan hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub graph_name: Option<String>,
    /// Optional target database name bound into the plan hash.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub database: Option<String>,
    /// Graph DDL executed only when an in-place run finds the property graph missing.
    ///
    /// This is a safety net, not part of the normal revision statements, so it is
    /// deliberately excluded from `plan_hash` and from resume parity checks.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub graph_repair_ddl: Vec<String>,
    /// Deterministic SHA-256 digest of this exact plan (`sha256:<hex>`).
    pub plan_hash: String,
}

impl MigrationPlan {
    /// Returns all compiled statements across every revision and step in execution order.
    pub fn all_statements(&self) -> Vec<&str> {
        self.revisions
            .iter()
            .flat_map(|r| r.steps.iter())
            .flat_map(|s| s.statements.iter().map(String::as_str))
            .collect()
    }

    /// Returns `true` when there are no revisions to apply.
    pub fn is_empty(&self) -> bool {
        self.revisions.is_empty()
    }
}

/// Returns the 12-character lowercase hex digest identifying a step's compiled statements.
#[must_use]
pub fn step_statements_digest(statements: &[String]) -> String {
    let bytes = serde_json::to_vec(statements).unwrap_or_default();
    let full = sha256_hex(&bytes);
    full[..12].to_string()
}

fn parse_destructive_step_approval(spec: &str) -> Result<(&str, usize, &str)> {
    let mut parts = spec.rsplitn(3, ':');
    let digest = parts.next().unwrap_or("");
    let Some(idx_raw) = parts.next() else {
        return Err(Error::MigrationGuardrailBlocked(format!(
            "Invalid destructive-step approval '{spec}': expected `<rev>:<idx>:<digest12>`"
        )));
    };
    let Some(rev_id) = parts.next() else {
        return Err(Error::MigrationGuardrailBlocked(format!(
            "Invalid destructive-step approval '{spec}': expected `<rev>:<idx>:<digest12>`"
        )));
    };
    if rev_id.is_empty()
        || digest.len() != 12
        || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(Error::MigrationGuardrailBlocked(format!(
            "Invalid destructive-step approval '{spec}': expected `<rev>:<idx>:<digest12>` with a 12-hex SHA-256 prefix"
        )));
    }
    let step_index = idx_raw.parse::<usize>().map_err(|_| {
        Error::MigrationGuardrailBlocked(format!(
            "Invalid destructive-step approval '{spec}': step index '{idx_raw}' is not a non-negative integer"
        ))
    })?;
    Ok((rev_id, step_index, digest))
}

/// Validates plan guardrails (`read_only`, `protected`, `allow_destructive`, `allowed_destructive_steps`, `plan_hash`, `allow_unsupported`).
pub fn check_plan_guardrails(plan: &MigrationPlan, opts: &CompileMigrationOptions) -> Result<()> {
    if opts.read_only {
        return Err(Error::MigrationGuardrailBlocked(
            "Operation refused: connection/runner is in read-only mode (--read-only)".to_string(),
        ));
    }

    if let Some(ref expected) = opts.expected_plan_hash {
        let expected_norm = expected
            .trim()
            .strip_prefix("sha256:")
            .unwrap_or(expected.trim());
        let actual_norm = plan
            .plan_hash
            .strip_prefix("sha256:")
            .unwrap_or(&plan.plan_hash);
        if !expected_norm.eq_ignore_ascii_case(actual_norm) {
            let actual_db = plan.database.as_deref().unwrap_or("(none)");
            let actual_graph = plan.graph_name.as_deref().unwrap_or("(none)");
            let hash_matches_identity = |graph: Option<&str>, db: Option<&str>| {
                let candidate = compute_plan_hash(
                    plan.direction,
                    plan.engine,
                    plan.from_revision.as_deref(),
                    plan.to_revision.as_deref(),
                    graph,
                    db,
                    &plan.revisions,
                );
                let cand_norm = candidate.strip_prefix("sha256:").unwrap_or(&candidate);
                expected_norm.eq_ignore_ascii_case(cand_norm)
            };

            let default_db = default_database_for_target(plan.engine);
            if let Some(def_db) = default_db
                && plan.database.as_deref() != Some(def_db)
                && hash_matches_identity(plan.graph_name.as_deref(), Some(def_db))
            {
                return Err(Error::MigrationGuardrailBlocked(format!(
                    "Plan hash mismatch: expected '{expected}' was computed for database '{def_db}', whereas target uses database '{actual_db}' (engine '{}', computed '{}')",
                    plan.engine, plan.plan_hash
                )));
            }
            if plan.database.is_some() && hash_matches_identity(plan.graph_name.as_deref(), None) {
                return Err(Error::MigrationGuardrailBlocked(format!(
                    "Plan hash mismatch: expected '{expected}' was computed with no database ('(none)'), whereas target uses database '{actual_db}' (engine '{}', computed '{}')",
                    plan.engine, plan.plan_hash
                )));
            }
            if let Some(ref g) = plan.graph_name
                && plan.database.as_deref() != Some(g.as_str())
                && hash_matches_identity(plan.graph_name.as_deref(), Some(g.as_str()))
            {
                return Err(Error::MigrationGuardrailBlocked(format!(
                    "Plan hash mismatch: expected '{expected}' was computed for database '{g}', whereas target uses database '{actual_db}' (engine '{}', computed '{}')",
                    plan.engine, plan.plan_hash
                )));
            }
            if plan.graph_name.is_some() && hash_matches_identity(None, plan.database.as_deref()) {
                return Err(Error::MigrationGuardrailBlocked(format!(
                    "Plan hash mismatch: expected '{expected}' was computed with no graph_name ('(none)'), whereas target uses graph_name '{actual_graph}' on database '{actual_db}' (engine '{}', computed '{}')",
                    plan.engine, plan.plan_hash
                )));
            }
            if plan.graph_name.is_some()
                && let Some(def_db) = default_db
                && hash_matches_identity(None, Some(def_db))
            {
                return Err(Error::MigrationGuardrailBlocked(format!(
                    "Plan hash mismatch: expected '{expected}' was computed for database '{def_db}' with no graph_name ('(none)'), whereas target uses graph_name '{actual_graph}' on database '{actual_db}' (engine '{}', computed '{}')",
                    plan.engine, plan.plan_hash
                )));
            }

            return Err(Error::MigrationGuardrailBlocked(format!(
                "Plan hash mismatch for target database '{actual_db}' (graph_name '{actual_graph}', engine '{}'): expected '{expected}', computed '{}'",
                plan.engine, plan.plan_hash
            )));
        }
    }

    let mut approved_steps: BTreeSet<(&str, usize)> = BTreeSet::new();
    for spec in &opts.allowed_destructive_steps {
        let (rev_id, step_index, expected_digest) = parse_destructive_step_approval(spec)?;
        let Some(planned_step) = plan
            .revisions
            .iter()
            .find(|r| r.id == rev_id)
            .and_then(|r| r.steps.iter().find(|s| s.step_index == step_index))
        else {
            return Err(Error::MigrationGuardrailBlocked(format!(
                "Destructive-step approval '{spec}' does not match any step in the compiled plan"
            )));
        };
        if planned_step.is_raw && planned_step.statements.is_empty() {
            return Err(Error::MigrationGuardrailBlocked(format!(
                "Destructive-step approval '{spec}' cannot approve an empty or unsplitable raw step"
            )));
        }
        let actual_digest = step_statements_digest(&planned_step.statements);
        if !expected_digest.eq_ignore_ascii_case(&actual_digest) {
            return Err(Error::MigrationGuardrailBlocked(format!(
                "Destructive-step approval digest mismatch for '{rev_id}:{step_index}': expected '{actual_digest}', got '{expected_digest}'"
            )));
        }
        approved_steps.insert((rev_id, step_index));
    }

    if opts.protected && !opts.allow_destructive && plan.has_destructive {
        let destructive_steps: Vec<String> = plan
            .revisions
            .iter()
            .flat_map(|rev| {
                let approved = &approved_steps;
                rev.steps
                    .iter()
                    .filter(move |s| {
                        s.safety == StepSafety::Destructive
                            && !approved.contains(&(rev.id.as_str(), s.step_index))
                    })
                    .map(move |s| {
                        let digest = step_statements_digest(&s.statements);
                        format!("{}:{}:{} ({})", rev.id, s.step_index, digest, s.description)
                    })
            })
            .collect();
        if !destructive_steps.is_empty() {
            return Err(Error::MigrationGuardrailBlocked(format!(
                "Destructive migration steps refused in protected mode (pass --allow-destructive or --allow-destructive-steps <rev>:<idx>:<digest> to override): {}",
                destructive_steps.join("; ")
            )));
        }
    }

    if !opts.allow_unsupported && plan.has_unsupported {
        let unsupported_msgs: Vec<String> = plan
            .revisions
            .iter()
            .flat_map(|rev| rev.steps.iter())
            .flat_map(|s| s.unsupported.iter().cloned())
            .collect();
        return Err(Error::SchemaError(format!(
            "Target engine '{}' does not support one or more migration operations: {}",
            plan.engine,
            unsupported_msgs.join("; ")
        )));
    }

    Ok(())
}

/// Single-entity pre-step snapshot so safety classification and drops are O(1) per step.
#[derive(Debug, Clone, Default)]
struct EntitySnapshot {
    node: Option<NodeSchema>,
    relationship: Option<RelationshipSchema>,
    type_constraints: BTreeSet<(EntityKind, String, String)>,
}

impl EntitySnapshot {
    fn capture(state: &SchemaState, step: &MigrationStep) -> Self {
        match step {
            MigrationStep::CreateNode(spec) | MigrationStep::DropNode(spec) => {
                let label = spec.primary_label();
                Self {
                    node: state.nodes.get(label).cloned(),
                    relationship: None,
                    type_constraints: state
                        .type_constraints
                        .iter()
                        .filter(|(e, owner, _)| *e == EntityKind::Node && owner == label)
                        .cloned()
                        .collect(),
                }
            }
            MigrationStep::CreateRelationship(spec) | MigrationStep::DropRelationship(spec) => {
                let rel_type = spec.resolved_type_name();
                Self {
                    node: None,
                    relationship: state.relationships.get(rel_type).cloned(),
                    type_constraints: state
                        .type_constraints
                        .iter()
                        .filter(|(e, owner, _)| *e == EntityKind::Relationship && owner == rel_type)
                        .cloned()
                        .collect(),
                }
            }
            MigrationStep::AddProperty {
                entity,
                label_or_type,
                ..
            }
            | MigrationStep::DropProperty {
                entity,
                label_or_type,
                ..
            }
            | MigrationStep::AddConstraint {
                entity,
                label_or_type,
                ..
            }
            | MigrationStep::DropConstraint {
                entity,
                label_or_type,
                ..
            } => Self::capture_owner(state, *entity, label_or_type),
            MigrationStep::AddIndex {
                entity,
                labels_or_types,
                ..
            }
            | MigrationStep::DropIndex {
                entity,
                labels_or_types,
                ..
            } => match labels_or_types.first() {
                Some(owner) => Self::capture_owner(state, *entity, owner),
                None => Self::default(),
            },
            MigrationStep::Raw { .. } | MigrationStep::RawFile { .. } => Self::default(),
        }
    }

    fn capture_owner(state: &SchemaState, entity: EntityKind, owner: &str) -> Self {
        match entity {
            EntityKind::Node => Self {
                node: state.nodes.get(owner).cloned(),
                relationship: None,
                type_constraints: state
                    .type_constraints
                    .iter()
                    .filter(|(e, o, _)| *e == EntityKind::Node && o == owner)
                    .cloned()
                    .collect(),
            },
            EntityKind::Relationship => Self {
                node: None,
                relationship: state.relationships.get(owner).cloned(),
                type_constraints: state
                    .type_constraints
                    .iter()
                    .filter(|(e, o, _)| *e == EntityKind::Relationship && o == owner)
                    .cloned()
                    .collect(),
            },
        }
    }

    fn to_schema_document(&self) -> SchemaDocument {
        let mut doc = SchemaDocument::new_declared();
        doc.confidence = Confidence::Catalog;
        let mut constraint_dedup: BTreeSet<ConstraintEntry> = BTreeSet::new();
        let mut indexes: Vec<IndexEntry> = Vec::new();

        if let Some(node) = &self.node {
            let primary_label = node.primary_label();
            let mut props = BTreeMap::new();
            for field in node.fields.values() {
                props.insert(field.name.clone(), property_entry_from_field(field));
                collect_constraints_and_indexes(
                    EntityKind::Node,
                    primary_label,
                    field,
                    self.type_constraints.contains(&(
                        EntityKind::Node,
                        primary_label.to_string(),
                        field.name.clone(),
                    )),
                    &mut constraint_dedup,
                    &mut indexes,
                );
            }
            for ft in &node.fulltext_indexes {
                indexes.push(fulltext_index_entry(EntityKind::Node, primary_label, ft));
            }
            doc.nodes.push(NodeEntry {
                name: node.name.clone(),
                model: None,
                labels: node.labels.clone(),
                description: node.description.clone(),
                primary_key: node.primary_key.clone(),
                properties: props,
                relationship_attributes: None,
                confidence: Some(Confidence::Catalog),
            });
        }

        if let Some(rel) = &self.relationship {
            let mut props = BTreeMap::new();
            for field in rel.fields.values() {
                props.insert(field.name.clone(), property_entry_from_field(field));
                collect_constraints_and_indexes(
                    EntityKind::Relationship,
                    &rel.type_name,
                    field,
                    self.type_constraints.contains(&(
                        EntityKind::Relationship,
                        rel.type_name.clone(),
                        field.name.clone(),
                    )),
                    &mut constraint_dedup,
                    &mut indexes,
                );
            }
            for ft in &rel.fulltext_indexes {
                indexes.push(fulltext_index_entry(
                    EntityKind::Relationship,
                    &rel.type_name,
                    ft,
                ));
            }
            doc.relationships.push(RelationshipEntry {
                name: rel.name.clone(),
                model: None,
                type_name: rel.type_name.clone(),
                source_labels: rel.source_labels.clone(),
                target_labels: rel.target_labels.clone(),
                directed: rel.directed,
                description: rel.description.clone(),
                properties: props,
                confidence: Some(Confidence::Catalog),
            });
        }

        doc.constraints = constraint_dedup.into_iter().collect();
        doc.indexes = indexes;
        doc
    }
}

/// Cumulative model state tracked across a revision chain so drops and PGQ graphs
/// know the full schema at every point in history.
#[derive(Debug, Clone, Default)]
struct SchemaState {
    nodes: BTreeMap<String, NodeSchema>,
    relationships: BTreeMap<String, RelationshipSchema>,
    /// Tracks explicit `type_constraint` flags per `(entity, owner, prop)`.
    type_constraints: BTreeSet<(EntityKind, String, String)>,
}

impl SchemaState {
    fn apply_step(&mut self, step: &MigrationStep) {
        match step {
            MigrationStep::CreateNode(spec) => {
                let node = spec.to_node_schema();
                let label = node.primary_label().to_string();
                for (pname, pspec) in &spec.properties {
                    if pspec.type_constraint {
                        self.type_constraints.insert((
                            EntityKind::Node,
                            label.clone(),
                            pname.clone(),
                        ));
                    }
                }
                self.nodes.insert(label, node);
            }
            MigrationStep::DropNode(spec) => {
                let label = spec.primary_label().to_string();
                self.nodes.remove(&label);
                self.type_constraints
                    .retain(|(e, owner, _)| !(*e == EntityKind::Node && owner == &label));
            }
            MigrationStep::CreateRelationship(spec) => {
                let rel = spec.to_relationship_schema();
                let type_name = rel.type_name.clone();
                for (pname, pspec) in &spec.properties {
                    if pspec.type_constraint {
                        self.type_constraints.insert((
                            EntityKind::Relationship,
                            type_name.clone(),
                            pname.clone(),
                        ));
                    }
                }
                self.relationships.insert(type_name, rel);
            }
            MigrationStep::DropRelationship(spec) => {
                let type_name = spec.resolved_type_name().to_string();
                self.relationships.remove(&type_name);
                self.type_constraints.retain(|(e, owner, _)| {
                    !(*e == EntityKind::Relationship && owner == &type_name)
                });
            }
            MigrationStep::AddProperty {
                entity,
                label_or_type,
                property,
                spec,
            } => {
                let fd = spec.to_field_descriptor(property);
                if spec.type_constraint {
                    self.type_constraints.insert((
                        *entity,
                        label_or_type.clone(),
                        property.clone(),
                    ));
                }
                match entity {
                    EntityKind::Node => {
                        let node = self.nodes.entry(label_or_type.clone()).or_insert_with(|| {
                            NodeSchema::new(label_or_type.clone(), vec![label_or_type.clone()])
                        });
                        if fd.primary_key {
                            node.primary_key = Some(property.clone());
                        }
                        node.fields.insert(property.clone(), fd);
                    }
                    EntityKind::Relationship => {
                        let rel = self
                            .relationships
                            .entry(label_or_type.clone())
                            .or_insert_with(|| {
                                RelationshipSchema::new(
                                    label_or_type.clone(),
                                    label_or_type.clone(),
                                )
                            });
                        rel.fields.insert(property.clone(), fd);
                    }
                }
            }
            MigrationStep::DropProperty {
                entity,
                label_or_type,
                property,
            } => {
                self.type_constraints
                    .remove(&(*entity, label_or_type.clone(), property.clone()));
                match entity {
                    EntityKind::Node => {
                        if let Some(node) = self.nodes.get_mut(label_or_type) {
                            node.fields.remove(property);
                            if node.primary_key.as_deref() == Some(property.as_str()) {
                                node.primary_key = None;
                            }
                        }
                    }
                    EntityKind::Relationship => {
                        if let Some(rel) = self.relationships.get_mut(label_or_type) {
                            rel.fields.remove(property);
                        }
                    }
                }
            }
            MigrationStep::AddConstraint {
                entity,
                label_or_type,
                properties,
                constraint_kind,
                property_type,
                ..
            } => {
                for prop in properties {
                    let ft = property_type
                        .as_deref()
                        .map(FieldType::parse_str)
                        .unwrap_or(FieldType::String);
                    match entity {
                        EntityKind::Node => {
                            let node =
                                self.nodes.entry(label_or_type.clone()).or_insert_with(|| {
                                    NodeSchema::new(
                                        label_or_type.clone(),
                                        vec![label_or_type.clone()],
                                    )
                                });
                            let entry = node
                                .fields
                                .entry(prop.clone())
                                .or_insert_with(|| FieldDescriptor::new(prop, ft));
                            match constraint_kind {
                                ConstraintKind::Unique => entry.unique = true,
                                ConstraintKind::Exists => {
                                    entry.nullable = false;
                                    entry.nullable_explicit = Some(false);
                                }
                                ConstraintKind::Key => {
                                    entry.primary_key = true;
                                    entry.unique = true;
                                    entry.nullable = false;
                                    node.primary_key = Some(prop.clone());
                                }
                                ConstraintKind::Type => {
                                    if let Some(pt) = property_type {
                                        entry.field_type = FieldType::parse_str(pt);
                                    }
                                    self.type_constraints.insert((
                                        EntityKind::Node,
                                        label_or_type.clone(),
                                        prop.clone(),
                                    ));
                                }
                            }
                        }
                        EntityKind::Relationship => {
                            let rel = self
                                .relationships
                                .entry(label_or_type.clone())
                                .or_insert_with(|| {
                                    RelationshipSchema::new(
                                        label_or_type.clone(),
                                        label_or_type.clone(),
                                    )
                                });
                            let entry = rel
                                .fields
                                .entry(prop.clone())
                                .or_insert_with(|| FieldDescriptor::new(prop, ft));
                            match constraint_kind {
                                ConstraintKind::Unique => entry.unique = true,
                                ConstraintKind::Exists => {
                                    entry.nullable = false;
                                    entry.nullable_explicit = Some(false);
                                }
                                ConstraintKind::Key => {
                                    entry.primary_key = true;
                                    entry.unique = true;
                                    entry.nullable = false;
                                }
                                ConstraintKind::Type => {
                                    if let Some(pt) = property_type {
                                        entry.field_type = FieldType::parse_str(pt);
                                    }
                                    self.type_constraints.insert((
                                        EntityKind::Relationship,
                                        label_or_type.clone(),
                                        prop.clone(),
                                    ));
                                }
                            }
                        }
                    }
                }
            }
            MigrationStep::DropConstraint {
                entity,
                label_or_type,
                properties,
                constraint_kind,
                ..
            } => {
                for prop in properties {
                    if *constraint_kind == ConstraintKind::Type {
                        self.type_constraints.remove(&(
                            *entity,
                            label_or_type.clone(),
                            prop.clone(),
                        ));
                    }
                    let fields = match entity {
                        EntityKind::Node => {
                            self.nodes.get_mut(label_or_type).map(|n| &mut n.fields)
                        }
                        EntityKind::Relationship => self
                            .relationships
                            .get_mut(label_or_type)
                            .map(|r| &mut r.fields),
                    };
                    if let Some(fields) = fields
                        && let Some(fd) = fields.get_mut(prop)
                    {
                        match constraint_kind {
                            ConstraintKind::Unique => fd.unique = false,
                            ConstraintKind::Exists => {
                                fd.nullable = true;
                                fd.nullable_explicit = None;
                            }
                            ConstraintKind::Key => {
                                fd.primary_key = false;
                                fd.unique = false;
                                fd.nullable = true;
                            }
                            ConstraintKind::Type => {}
                        }
                    }
                    if *constraint_kind == ConstraintKind::Key
                        && *entity == EntityKind::Node
                        && let Some(node) = self.nodes.get_mut(label_or_type)
                        && node.primary_key.as_deref() == Some(prop.as_str())
                    {
                        node.primary_key = None;
                    }
                }
            }
            MigrationStep::AddIndex {
                entity,
                labels_or_types,
                properties,
                index_type,
                name,
                options,
            } => {
                let Some(owner) = labels_or_types.first() else {
                    return;
                };
                if index_type.eq_ignore_ascii_case("FULLTEXT") {
                    let analyzer = options
                        .as_ref()
                        .and_then(|o| o.get("analyzer"))
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let mut cfg = FullTextIndexConfig::new(
                        name.clone().unwrap_or_default(),
                        properties.clone(),
                    );
                    if let Some(a) = analyzer {
                        cfg = cfg.with_analyzer(a);
                    }
                    match entity {
                        EntityKind::Node => {
                            let node = self.nodes.entry(owner.clone()).or_insert_with(|| {
                                NodeSchema::new(owner.clone(), vec![owner.clone()])
                            });
                            node.fulltext_indexes.push(cfg);
                        }
                        EntityKind::Relationship => {
                            let rel =
                                self.relationships.entry(owner.clone()).or_insert_with(|| {
                                    RelationshipSchema::new(owner.clone(), owner.clone())
                                });
                            rel.fulltext_indexes.push(cfg);
                        }
                    }
                    return;
                }
                let Some(prop) = properties.first() else {
                    return;
                };
                let parsed_kind = crate::schema::IndexType::parse_str(index_type)
                    .unwrap_or(crate::schema::IndexType::BTree);
                let vec_cfg = if parsed_kind == crate::schema::IndexType::Vector {
                    let dims = options
                        .as_ref()
                        .and_then(|o| o.get("dimensions"))
                        .and_then(Value::as_u64)
                        .unwrap_or(1536) as usize;
                    let sim = options
                        .as_ref()
                        .and_then(|o| o.get("similarity"))
                        .and_then(Value::as_str)
                        .and_then(VectorSimilarity::parse_str)
                        .unwrap_or(VectorSimilarity::Cosine);
                    Some(crate::schema::VectorIndexConfig {
                        dimensions: dims,
                        similarity: sim,
                        index_name: name.clone(),
                    })
                } else {
                    None
                };
                match entity {
                    EntityKind::Node => {
                        let node = self
                            .nodes
                            .entry(owner.clone())
                            .or_insert_with(|| NodeSchema::new(owner.clone(), vec![owner.clone()]));
                        let fd = node
                            .fields
                            .entry(prop.clone())
                            .or_insert_with(|| FieldDescriptor::new(prop, FieldType::Any));
                        fd.indexed = true;
                        fd.index_type = Some(parsed_kind);
                        if vec_cfg.is_some() {
                            fd.vector_config = vec_cfg;
                        }
                    }
                    EntityKind::Relationship => {
                        let rel = self.relationships.entry(owner.clone()).or_insert_with(|| {
                            RelationshipSchema::new(owner.clone(), owner.clone())
                        });
                        let fd = rel
                            .fields
                            .entry(prop.clone())
                            .or_insert_with(|| FieldDescriptor::new(prop, FieldType::Any));
                        fd.indexed = true;
                        fd.index_type = Some(parsed_kind);
                        if vec_cfg.is_some() {
                            fd.vector_config = vec_cfg;
                        }
                    }
                }
            }
            MigrationStep::DropIndex {
                entity,
                labels_or_types,
                properties,
                index_type,
                ..
            } => {
                let Some(owner) = labels_or_types.first() else {
                    return;
                };
                if index_type.eq_ignore_ascii_case("FULLTEXT") {
                    match entity {
                        EntityKind::Node => {
                            if let Some(node) = self.nodes.get_mut(owner) {
                                node.fulltext_indexes
                                    .retain(|ft| &ft.properties != properties);
                            }
                        }
                        EntityKind::Relationship => {
                            if let Some(rel) = self.relationships.get_mut(owner) {
                                rel.fulltext_indexes
                                    .retain(|ft| &ft.properties != properties);
                            }
                        }
                    }
                    return;
                }
                if let Some(prop) = properties.first() {
                    let fields = match entity {
                        EntityKind::Node => self.nodes.get_mut(owner).map(|n| &mut n.fields),
                        EntityKind::Relationship => {
                            self.relationships.get_mut(owner).map(|r| &mut r.fields)
                        }
                    };
                    if let Some(fields) = fields
                        && let Some(fd) = fields.get_mut(prop)
                    {
                        fd.indexed = false;
                        fd.index_type = None;
                        fd.vector_config = None;
                    }
                }
            }
            MigrationStep::Raw { .. } | MigrationStep::RawFile { .. } => {}
        }
    }
}

fn property_entry_from_field(field: &FieldDescriptor) -> PropertyEntry {
    PropertyEntry {
        name: field.name.clone(),
        attribute: Some(field.name.clone()),
        type_name: Some(field.field_type.as_str().to_string()),
        element_type: field.field_type.list_element_type(),
        nullable: field.nullable,
        primary_key: Some(field.primary_key),
        unique: field.unique,
        indexed: field.indexed,
        index_type: field.index_type.map(|it| it.as_str().to_string()),
        description: field.description.clone(),
        has_default: Some(false),
        default: None,
        constraints: Some(Map::new()),
        vector: field
            .vector_config
            .as_ref()
            .map(|vc| crate::schema_ir::VectorInfo {
                dimensions: Some(vc.dimensions as i64),
                similarity: Some(vc.similarity.as_str().to_string()),
                index_name: vc.index_name.clone(),
            }),
        confidence: Some(Confidence::Catalog),
    }
}

fn collect_constraints_and_indexes(
    entity: EntityKind,
    owner: &str,
    field: &FieldDescriptor,
    include_type_constraint: bool,
    constraints: &mut BTreeSet<ConstraintEntry>,
    indexes: &mut Vec<IndexEntry>,
) {
    if field.primary_key {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Key,
            property_type: None,
            name: None,
            engine_type: "PRIMARY_KEY".to_string(),
            confidence: Some(Confidence::Catalog),
        });
    } else if field.unique {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Unique,
            property_type: None,
            name: None,
            engine_type: "UNIQUE".to_string(),
            confidence: Some(Confidence::Catalog),
        });
    }
    if !field.primary_key && field.emits_existence_constraint() {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Exists,
            property_type: None,
            name: None,
            engine_type: "NOT NULL".to_string(),
            confidence: Some(Confidence::Catalog),
        });
    }
    if include_type_constraint {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Type,
            property_type: Some(field.field_type.canonical_name()),
            name: None,
            engine_type: "TYPE".to_string(),
            confidence: Some(Confidence::Catalog),
        });
    }
    if field.indexed && !field.primary_key && !field.unique {
        let idx_type = field.index_type.unwrap_or(crate::schema::IndexType::BTree);
        indexes.push(IndexEntry {
            entity,
            labels_or_types: vec![owner.to_string()],
            properties: vec![field.name.clone()],
            index_type: idx_type.as_str().to_string(),
            name: field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone()),
            owning_constraint: None,
            engine_type: idx_type.as_str().to_string(),
            options: None,
            confidence: Some(Confidence::Catalog),
        });
    }
}

fn fulltext_index_entry(entity: EntityKind, owner: &str, ft: &FullTextIndexConfig) -> IndexEntry {
    IndexEntry {
        entity,
        labels_or_types: vec![owner.to_string()],
        properties: ft.properties.clone(),
        index_type: "FULLTEXT".to_string(),
        name: (!ft.name.is_empty()).then(|| ft.name.clone()),
        owning_constraint: None,
        engine_type: "FULLTEXT".to_string(),
        options: ft.analyzer.as_ref().map(|a| {
            let mut m = Map::new();
            m.insert("analyzer".to_string(), Value::String(a.clone()));
            Value::Object(m)
        }),
        confidence: Some(Confidence::Catalog),
    }
}

fn ddl_dialect_for_engine(target: EngineTarget) -> (&'static str, DdlDialect) {
    match target {
        EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise => {
            ("cypher", DdlDialect::Cypher)
        }
        EngineTarget::Memgraph => ("memgraph", DdlDialect::Memgraph),
        EngineTarget::FalkorDb => ("falkordb", DdlDialect::FalkorDb),
        EngineTarget::PostgresPgq => ("postgres", DdlDialect::Sql),
        EngineTarget::Age => ("age", DdlDialect::Age),
        EngineTarget::DuckPgq => ("duckdb", DdlDialect::DuckDb),
    }
}

/// Classifies a step using `SchemaDiff` between `before` and `after` single-entity
/// snapshots, combined with structural safety checks for drops and raw statements.
fn classify_step_safety(
    step: &MigrationStep,
    before: &EntitySnapshot,
    after: &EntitySnapshot,
    target: EngineTarget,
) -> StepSafety {
    let diff_destructive = if before.node.is_some() || before.relationship.is_some() {
        let before_doc = before.to_schema_document();
        let after_doc = after.to_schema_document();
        SchemaDiff::diff(&after_doc, &before_doc, target).has_destructive()
    } else {
        false
    };

    match step {
        MigrationStep::DropNode(_)
        | MigrationStep::DropRelationship(_)
        | MigrationStep::DropProperty { .. }
        | MigrationStep::DropConstraint { .. }
        | MigrationStep::DropIndex { .. } => StepSafety::Destructive,
        MigrationStep::CreateNode(_) | MigrationStep::CreateRelationship(_) => {
            if diff_destructive {
                StepSafety::Destructive
            } else {
                StepSafety::Safe
            }
        }
        MigrationStep::AddProperty { spec, .. } => {
            if diff_destructive {
                StepSafety::Destructive
            } else if spec.unique || spec.primary_key || !spec.nullable || spec.type_constraint {
                StepSafety::Caution
            } else {
                StepSafety::Safe
            }
        }
        MigrationStep::AddConstraint { .. } => {
            if diff_destructive {
                StepSafety::Destructive
            } else {
                StepSafety::Caution
            }
        }
        MigrationStep::AddIndex { .. } => {
            if diff_destructive {
                StepSafety::Destructive
            } else {
                StepSafety::Safe
            }
        }
        MigrationStep::Raw { safety, .. } | MigrationStep::RawFile { safety, .. } => {
            // Raw steps are never `Safe`; default to `Caution`.
            match safety {
                Some(StepSafety::Destructive) => StepSafety::Destructive,
                _ => StepSafety::Caution,
            }
        }
    }
}

const MAX_SAFETY_DEPTH: usize = 8;

/// Maximum number of escape-decoding rounds applied to a Cypher string literal
/// body. A dynamic-execution procedure re-parses its body, so the effective
/// text can carry more than one escaping layer; four rounds cover the nested
/// spellings and keep the scan linear in the input length.
const MAX_CYPHER_DECODE_PASSES: usize = 4;

fn is_destructive_keyword(word: &str) -> bool {
    word.eq_ignore_ascii_case("DROP")
        || word.eq_ignore_ascii_case("DELETE")
        || word.eq_ignore_ascii_case("TRUNCATE")
        || word.eq_ignore_ascii_case("REMOVE")
}

fn age_cypher_body_spans_for_safety(tokens: &[Token], src: &str) -> Vec<(Span, bool)> {
    let opts = AgeBodyScanOptions::new()
        .with_match_quoted_name(true)
        .with_match_uescape(true);
    voyager_lex::pg_params::age_cypher_body_spans(tokens, src, opts)
        .into_iter()
        .map(|entry| (entry.span, entry.quoted_name))
        .collect()
}

/// Reads exactly `total` hexadecimal digits (the first may already be consumed)
/// and returns the decoded scalar value. Invalid or incomplete sequences yield
/// `None`; remaining digits stay in the iterator when one is not hexadecimal.
fn take_hex_escape(
    chars: &mut std::iter::Peekable<std::str::Chars<'_>>,
    first: Option<u32>,
    total: usize,
) -> Option<char> {
    let mut value = first.unwrap_or(0);
    let mut taken = usize::from(first.is_some());
    while taken < total {
        let digit = chars.peek().and_then(|c| c.to_digit(16))?;
        value = (value << 4) | digit;
        chars.next();
        taken += 1;
    }
    char::from_u32(value)
}

/// Decodes the body of a PostgreSQL `E'...'` literal (without the `E'` and the
/// closing quote). An unknown escape decodes to the escaped character itself.
fn decode_escape_string(inner: &str) -> String {
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            unescaped.push(ch);
            continue;
        }
        match chars.next() {
            Some('n' | 'r' | 't' | 'b' | 'f') => unescaped.push(' '),
            Some('x') => {
                let mut val = 0u8;
                let mut count = 0;
                while count < 2 {
                    if let Some(&d) = chars.peek()
                        && let Some(digit) = d.to_digit(16)
                    {
                        val = (val << 4) | (digit as u8);
                        chars.next();
                        count += 1;
                    } else {
                        break;
                    }
                }
                if count > 0 && val.is_ascii() {
                    unescaped.push(val as char);
                } else {
                    unescaped.push(' ');
                }
            }
            Some('u') => match take_hex_escape(&mut chars, None, 4) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some('U') => match take_hex_escape(&mut chars, None, 8) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some(c @ '0'..='7') => {
                let mut val = c.to_digit(8).unwrap_or(0);
                for _ in 0..2 {
                    if let Some(&d) = chars.peek()
                        && matches!(d, '0'..='7')
                    {
                        val = (val << 3) | d.to_digit(8).unwrap_or(0);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(ch) = char::from_u32(val) {
                    unescaped.push(ch);
                }
            }
            Some(other) => unescaped.push(other),
            None => break,
        }
    }
    unescaped
}

fn escape_string_unescaped_has_destructive_keyword(raw: &str) -> bool {
    let Some(inner) = raw
        .strip_prefix("E'")
        .or_else(|| raw.strip_prefix("e'"))
        .and_then(|s| s.strip_suffix('\''))
    else {
        return false;
    };
    if !inner.contains('\\') {
        return false;
    }
    crate::governance::safety_net::ascii_ident_subwords(&decode_escape_string(inner))
        .any(is_destructive_keyword)
}

/// Decodes an ordinary `'...'` literal with `E'...'` rules, as PostgreSQL does
/// when `standard_conforming_strings` is off (a setting the AGE server accepts).
/// This pass is OR'ed with the raw scan, so it can only add findings.
fn plain_string_unescaped_has_destructive_keyword(raw: &str) -> bool {
    let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) else {
        return false;
    };
    if !inner.contains('\\') {
        return false;
    }
    crate::governance::safety_net::ascii_ident_subwords(&decode_escape_string(inner))
        .any(is_destructive_keyword)
}

/// Decodes the body of a Cypher string literal (without its quotes). Cypher
/// decodes `\uXXXX`, `\UXXXXXXXX`, `\\`, `\'`, `\"`, `\n`, `\t`, `\r`, `\b`
/// and `\f`; an unknown escape keeps the escaped character.
fn decode_cypher_string(inner: &str) -> String {
    let mut decoded = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            decoded.push(ch);
            continue;
        }
        match chars.next() {
            Some('u') => match take_hex_escape(&mut chars, None, 4) {
                Some(decoded_char) => decoded.push(decoded_char),
                None => decoded.push(' '),
            },
            Some('U') => match take_hex_escape(&mut chars, None, 8) {
                Some(decoded_char) => decoded.push(decoded_char),
                None => decoded.push(' '),
            },
            Some('n' | 'r' | 't' | 'b' | 'f') => decoded.push(' '),
            Some(escaped) => decoded.push(escaped),
            None => break,
        }
    }
    decoded
}

/// Decodes a Cypher string literal (`'...'` or `"..."`) with its backslash
/// escapes. A dynamic-execution procedure hands the decoded body back to the
/// engine, which decodes escape sequences in it again, so the text is decoded
/// repeatedly (bounded at [`MAX_CYPHER_DECODE_PASSES`]) and every stage is
/// scanned. This pass is OR'ed with the raw scan, so it can only add findings.
fn cypher_string_unescaped_has_destructive_keyword(raw: &str) -> bool {
    let Some(inner) = raw
        .strip_prefix('\'')
        .and_then(|s| s.strip_suffix('\''))
        .or_else(|| raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')))
    else {
        return false;
    };
    if !inner.contains('\\') {
        return false;
    }
    let mut text = inner.to_string();
    for _ in 0..MAX_CYPHER_DECODE_PASSES {
        if crate::governance::safety_net::ascii_ident_subwords(&text).any(is_destructive_keyword) {
            return true;
        }
        if !text.contains('\\') {
            return false;
        }
        let next = decode_cypher_string(&text);
        // A decode pass never grows the text, so the pass bound keeps the work
        // linear in the input length; the equality check stops early if a pass
        // makes no progress.
        if next == text {
            return false;
        }
        text = next;
    }
    crate::governance::safety_net::ascii_ident_subwords(&text).any(is_destructive_keyword)
}

/// Returns the number of tokens a `UESCAPE <string constant>` clause occupies
/// when it starts at `index`, or `0` when no clause starts there.
fn uescape_clause_len(tokens: &[Token], index: usize, src: &str) -> usize {
    let Some(kw) = tokens.get(index) else {
        return 0;
    };
    if kw.kind != TokenKind::Ident || !kw.text(src).eq_ignore_ascii_case("UESCAPE") {
        return 0;
    }
    match tokens.get(index + 1).map(|t| t.kind) {
        Some(
            TokenKind::StringLit | TokenKind::EscapeStringLit | TokenKind::DollarStringLit { .. },
        ) => 2,
        _ => 0,
    }
}

/// Decodes the string constant following `UESCAPE` to its value, or `None` when
/// it is not a constant or does not decode to exactly one character.
fn decoded_uescape_char(tokens: &[Token], index: usize, src: &str) -> Option<char> {
    let lit = tokens.get(index)?;
    let raw = lit.text(src);
    let decoded = match lit.kind {
        TokenKind::StringLit => {
            let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
            decode_escape_string(inner)
        }
        TokenKind::EscapeStringLit => {
            let inner = raw
                .strip_prefix("E'")
                .or_else(|| raw.strip_prefix("e'"))?
                .strip_suffix('\'')?;
            decode_escape_string(inner)
        }
        TokenKind::DollarStringLit { tag_len } => {
            let tag_bytes = tag_len as usize;
            raw.get(tag_bytes..raw.len().saturating_sub(tag_bytes))?
                .to_string()
        }
        _ => return None,
    };
    let mut chars = decoded.chars();
    match (chars.next(), chars.next()) {
        (Some(c), None) => Some(c),
        _ => None,
    }
}

/// Returns the `UESCAPE` character that follows a `U&'...'` literal, or the
/// default backslash when no valid clause is present.
fn following_unicode_escape_char(tokens: &[Token], index: usize, src: &str) -> char {
    if uescape_clause_len(tokens, index, src) == 0 {
        return '\\';
    }
    decoded_uescape_char(tokens, index + 1, src).unwrap_or('\\')
}

/// Decodes the body of a `U&'...'` literal or `U&"..."` identifier. `escape`
/// is the `UESCAPE` character (backslash by default).
fn decode_unicode_escaped(inner: &str, escape: char) -> String {
    let mut unescaped = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != escape {
            unescaped.push(ch);
            continue;
        }
        match chars.next() {
            Some(c) if c == escape => unescaped.push(escape),
            Some('+') => match take_hex_escape(&mut chars, None, 6) {
                Some(decoded) => unescaped.push(decoded),
                None => unescaped.push(' '),
            },
            Some(c) if c.is_ascii_hexdigit() => {
                let first = c.to_digit(16).unwrap_or(0);
                match take_hex_escape(&mut chars, Some(first), 4) {
                    Some(decoded) => unescaped.push(decoded),
                    None => unescaped.push(' '),
                }
            }
            Some(_) => unescaped.push(' '),
            None => break,
        }
    }
    unescaped
}

fn unicode_escape_string_unescaped_has_destructive_keyword(raw: &str, escape: char) -> bool {
    let inner = raw
        .strip_prefix("U&'")
        .or_else(|| raw.strip_prefix("u&'"))
        .and_then(|s| s.strip_suffix('\''))
        .unwrap_or(raw);
    if !inner.contains(escape) {
        return false;
    }
    crate::governance::safety_net::ascii_ident_subwords(&decode_unicode_escaped(inner, escape))
        .any(is_destructive_keyword)
}

fn decode_sql_folded_literal(
    tok: Token,
    tokens: &[Token],
    index: usize,
    stmt: &str,
) -> Option<String> {
    let raw = tok.text(stmt);
    match tok.kind {
        TokenKind::StringLit => {
            let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
            Some(inner.replace("''", "'"))
        }
        TokenKind::EscapeStringLit => {
            let inner = raw
                .strip_prefix("E'")
                .or_else(|| raw.strip_prefix("e'"))?
                .strip_suffix('\'')?;
            Some(decode_escape_string(inner))
        }
        TokenKind::UnicodeStringLit => {
            let inner = raw
                .strip_prefix("U&'")
                .or_else(|| raw.strip_prefix("u&'"))?
                .strip_suffix('\'')?;
            let esc = following_unicode_escape_char(tokens, index + 1, stmt);
            Some(decode_unicode_escaped(inner, esc))
        }
        _ => None,
    }
}

fn scan_statement_safety(stmt: &str, cfg: DialectConfig, depth: usize) -> (bool, bool) {
    let tokens: Vec<Token> = Lexer::new(stmt, cfg).non_trivia().collect();
    let age_spans = if cfg.dollar_quotes {
        age_cypher_body_spans_for_safety(&tokens, stmt)
    } else {
        Vec::new()
    };
    let is_sql_cfg = cfg.dollar_quotes || cfg == DialectConfig::SQL_DUCKDB;
    let mut folded_sql_literal = String::new();
    let mut prev_sql_lit_end: Option<usize> = None;
    let mut saw_error = false;
    for (index, tok) in tokens.iter().enumerate() {
        if is_sql_cfg {
            if let Some(piece) = decode_sql_folded_literal(*tok, &tokens, index, stmt) {
                let has_newline_gap = prev_sql_lit_end.is_some_and(|prev_end| {
                    stmt.get(prev_end..tok.span.start as usize)
                        .is_some_and(|gap| gap.contains('\n') || gap.contains('\r'))
                });
                if has_newline_gap {
                    folded_sql_literal.push_str(&piece);
                    if crate::governance::safety_net::ascii_ident_subwords(&folded_sql_literal)
                        .any(is_destructive_keyword)
                    {
                        return (true, saw_error);
                    }
                } else {
                    folded_sql_literal = piece;
                }
                prev_sql_lit_end = Some(tok.span.end as usize);
            } else if prev_sql_lit_end.is_some() {
                folded_sql_literal.clear();
                prev_sql_lit_end = None;
            }
        }
        match tok.kind {
            TokenKind::Error(_) => {
                saw_error = true;
                return (true, saw_error);
            }
            TokenKind::Ident => {
                let word = tok.text(stmt);
                if is_destructive_keyword(word)
                    || ((!word.is_ascii() || word.contains('$'))
                        && crate::governance::safety_net::ascii_ident_subwords(word)
                            .any(is_destructive_keyword))
                {
                    return (true, saw_error);
                }
            }
            TokenKind::NamedParam
                if crate::governance::safety_net::ascii_ident_subwords(tok.text(stmt))
                    .any(is_destructive_keyword) =>
            {
                return (true, saw_error);
            }
            TokenKind::QuotedIdent
            | TokenKind::BitStringLit
            | TokenKind::HexStringLit
            | TokenKind::NationalStringLit => {
                if crate::governance::safety_net::ascii_ident_subwords(tok.text(stmt))
                    .any(is_destructive_keyword)
                {
                    return (true, saw_error);
                }
            }
            TokenKind::StringLit => {
                // Each literal is inspected on its own; SQL newline-separated
                // literals are also folded above.
                // `sql_prefixed_literals` is false for the Cypher-family
                // dialects, including the Cypher reading of an AGE body.
                if crate::governance::safety_net::ascii_ident_subwords(tok.text(stmt))
                    .any(is_destructive_keyword)
                    || (cfg.sql_prefixed_literals
                        && plain_string_unescaped_has_destructive_keyword(tok.text(stmt)))
                    || (!cfg.sql_prefixed_literals
                        && cypher_string_unescaped_has_destructive_keyword(tok.text(stmt)))
                {
                    return (true, saw_error);
                }
            }
            TokenKind::UnicodeStringLit => {
                let raw = tok.text(stmt);
                if crate::governance::safety_net::ascii_ident_subwords(raw)
                    .any(is_destructive_keyword)
                    || unicode_escape_string_unescaped_has_destructive_keyword(
                        raw,
                        following_unicode_escape_char(&tokens, index + 1, stmt),
                    )
                {
                    return (true, saw_error);
                }
            }
            TokenKind::EscapeStringLit => {
                let raw = tok.text(stmt);
                if crate::governance::safety_net::ascii_ident_subwords(raw)
                    .any(is_destructive_keyword)
                    || escape_string_unescaped_has_destructive_keyword(raw)
                {
                    return (true, saw_error);
                }
            }
            TokenKind::DollarStringLit { tag_len } if cfg.dollar_quotes => {
                if depth >= MAX_SAFETY_DEPTH {
                    return (true, saw_error);
                }
                let raw = tok.text(stmt);
                let tag_bytes = tag_len as usize;
                let body = &raw[tag_bytes..raw.len() - tag_bytes];
                if let Some((_, quoted)) = age_spans.iter().find(|(span, _)| *span == tok.span) {
                    let (cypher_destructive, cypher_err) =
                        scan_statement_safety(body, DialectConfig::CYPHER_AGE_BODY, depth + 1);
                    if cypher_destructive || cypher_err {
                        return (true, saw_error || cypher_err);
                    }
                    // A quoted function name was previously scanned as outer SQL. Keep
                    // that scan as well so the verdict can only gain, never lose, findings.
                    if *quoted {
                        let (sql_destructive, sql_err) =
                            scan_statement_safety(body, DialectConfig::SQL_POSTGRES, depth + 1);
                        if sql_destructive || sql_err {
                            return (true, saw_error || sql_err);
                        }
                    }
                } else {
                    let (sql_destructive, sql_err) =
                        scan_statement_safety(body, DialectConfig::SQL_POSTGRES, depth + 1);
                    if sql_destructive || sql_err {
                        return (true, saw_error || sql_err);
                    }
                }
            }
            _ => {}
        }
    }
    (false, saw_error)
}

/// Returns true when a raw Cypher step or file should be treated as destructive
/// after reading both its written text and its `\uXXXX`-decoded form.
///
/// Cypher engines can spell a clause keyword with escapes, so the whole original
/// text is read as written and decoded. When the whole text does not decode, each
/// written `;`-separated piece is read on its own; every reading can only add the
/// destructive flag. Non-Cypher dialects are unchanged and return false.
pub(super) fn raw_cypher_text_looks_destructive(text: &str, dialect: Option<&str>) -> bool {
    let cfg = dialect_config_for_raw(dialect);
    if !cypher_decoding_applies(cfg) {
        return false;
    }
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    if written_reading_looks_destructive(text, cfg) {
        return true;
    }
    if let Some(decoded) = crate::governance::dialect::decode_cypher_unicode_escapes(text) {
        return decoded_reading_looks_destructive(&decoded, cfg);
    }
    written_statement_segments(text, dialect)
        .iter()
        .any(|piece| {
            written_reading_looks_destructive(piece, cfg)
                || crate::governance::dialect::decode_cypher_unicode_escapes(piece)
                    .is_some_and(|decoded| decoded_reading_looks_destructive(&decoded, cfg))
        })
}

fn written_reading_looks_destructive(text: &str, cfg: DialectConfig) -> bool {
    // A written lexical error already fails the base split; only a decoded
    // reading can turn that error into a destructive verdict.
    let (destructive, saw_error) = scan_statement_safety(text, cfg, 0);
    destructive && !saw_error
}

fn cypher_decoding_applies(cfg: DialectConfig) -> bool {
    !cfg.dollar_quotes && cfg != DialectConfig::CYPHER_AGE_BODY
}

fn decoded_reading_looks_destructive(decoded: &str, cfg: DialectConfig) -> bool {
    let gov_target = if cfg == DialectConfig::CYPHER_FALKORDB {
        GovernanceTarget::CypherFalkorDb
    } else if cfg == DialectConfig::CYPHER_MEMGRAPH {
        GovernanceTarget::CypherMemgraph
    } else {
        GovernanceTarget::CypherNeo4j
    };
    scan_statement_safety(decoded, cfg, 0).0
        || crate::governance::classify_decoded_cypher_migration_statement(decoded, gov_target)
}

fn raw_label_governance_target(
    label: Option<&str>,
    standard_conforming_strings: bool,
) -> Option<GovernanceTarget> {
    let raw = label?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = EngineTarget::parse(raw, None) {
        return Some(GovernanceTarget::from_engine_target(
            parsed,
            standard_conforming_strings,
        ));
    }
    match raw.to_ascii_lowercase().as_str() {
        "cypher" | "opencypher" => Some(GovernanceTarget::CypherNeo4j),
        "sql" | "pgq" => Some(GovernanceTarget::PostgresPgq {
            standard_conforming_strings,
        }),
        _ => None,
    }
}

fn safety_net_flags_statement(stmt: &str, cfg: DialectConfig, decode_escapes: bool) -> bool {
    if scan_statement_safety(stmt, cfg, 0).0 {
        return true;
    }
    if !decode_escapes {
        return false;
    }
    if let Some(decoded) = crate::governance::dialect::decode_cypher_unicode_escapes(stmt) {
        return decoded_reading_looks_destructive(&decoded, cfg);
    }
    let mut start = 0usize;
    let mut segments = Vec::new();
    for tok in Lexer::new(stmt, cfg) {
        match tok.kind {
            TokenKind::Error(_) => {
                segments = vec![stmt.trim().to_string()];
                break;
            }
            TokenKind::Semicolon => {
                let seg = stmt[start..tok.span.start as usize].trim();
                if !seg.is_empty() {
                    segments.push(seg.to_string());
                }
                start = tok.span.end as usize;
            }
            _ => {}
        }
    }
    if segments.is_empty() {
        let tail = stmt[start..].trim();
        if !tail.is_empty() {
            segments.push(tail.to_string());
        }
    }
    segments.iter().any(|piece| {
        crate::governance::dialect::decode_cypher_unicode_escapes(piece)
            .is_some_and(|decoded| decoded_reading_looks_destructive(&decoded, cfg))
    })
}

fn statement_safety_for_migration(
    stmt: &str,
    target: EngineTarget,
    label: Option<&str>,
    standard_conforming_strings: bool,
) -> StepSafety {
    let exec_gov = GovernanceTarget::from_engine_target(target, standard_conforming_strings);
    if crate::governance::classify_raw_migration_statement(stmt, exec_gov) {
        return StepSafety::Destructive;
    }
    if let Some(label_gov) = raw_label_governance_target(label, standard_conforming_strings)
        && label_gov != exec_gov
        && crate::governance::classify_raw_migration_statement(stmt, label_gov)
    {
        return StepSafety::Destructive;
    }
    let exec_cfg = dialect_config_for_engine_target(target, standard_conforming_strings);
    if safety_net_flags_statement(stmt, exec_cfg, cypher_decoding_applies(exec_cfg)) {
        return StepSafety::Destructive;
    }
    if let Some(raw_label) = label {
        let label_cfg = dialect_config_for_raw(Some(raw_label));
        if label_cfg != exec_cfg
            && safety_net_flags_statement(stmt, label_cfg, cypher_decoding_applies(label_cfg))
        {
            return StepSafety::Destructive;
        }
    }
    StepSafety::Caution
}

fn raw_body_safety_is_destructive(
    text: &str,
    target: EngineTarget,
    label: Option<&str>,
    standard_conforming_strings: bool,
) -> bool {
    let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
    let exec_cfg = dialect_config_for_engine_target(target, standard_conforming_strings);
    // Avoid flagging written-form lexical errors here when an outer escape supplies
    // a comment break cleanly handled later, matching written_reading_looks_destructive.
    let (written_destr, saw_err) = scan_statement_safety(stripped, exec_cfg, 0);
    if written_destr && !saw_err {
        return true;
    }
    let exec_gov = GovernanceTarget::from_engine_target(target, standard_conforming_strings);
    if !saw_err && crate::governance::classify_raw_migration_statement(stripped, exec_gov) {
        return true;
    }
    if raw_cypher_text_looks_destructive(stripped, Some(target.as_str()))
        || (label.is_some() && raw_cypher_text_looks_destructive(stripped, label))
    {
        return true;
    }
    if !saw_err
        && let Some(label_gov) = raw_label_governance_target(label, standard_conforming_strings)
        && label_gov != exec_gov
        && crate::governance::classify_raw_migration_statement(stripped, label_gov)
    {
        return true;
    }
    false
}

fn raw_statements_look_destructive_for_target(
    statements: &[String],
    target: EngineTarget,
    label: Option<&str>,
    standard_conforming_strings: bool,
) -> bool {
    statements.iter().any(|stmt| {
        statement_safety_for_migration(stmt, target, label, standard_conforming_strings)
            == StepSafety::Destructive
    })
}

/// Step kinds mapped by declarative template validation (Addendum A2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DeclarativeStepKind {
    CreateNode,
    DropNode,
    CreateRelationship,
    DropRelationship,
    AddProperty,
    DropProperty,
    AddConstraint,
    DropConstraint,
    AddIndex,
    DropIndex,
    PropertyGraphSync,
}

impl DeclarativeStepKind {
    const fn from_step(step: &MigrationStep) -> Option<Self> {
        match step {
            MigrationStep::CreateNode(_) => Some(Self::CreateNode),
            MigrationStep::DropNode(_) => Some(Self::DropNode),
            MigrationStep::CreateRelationship(_) => Some(Self::CreateRelationship),
            MigrationStep::DropRelationship(_) => Some(Self::DropRelationship),
            MigrationStep::AddProperty { .. } => Some(Self::AddProperty),
            MigrationStep::DropProperty { .. } => Some(Self::DropProperty),
            MigrationStep::AddConstraint { .. } => Some(Self::AddConstraint),
            MigrationStep::DropConstraint { .. } => Some(Self::DropConstraint),
            MigrationStep::AddIndex { .. } => Some(Self::AddIndex),
            MigrationStep::DropIndex { .. } => Some(Self::DropIndex),
            MigrationStep::Raw { .. } | MigrationStep::RawFile { .. } => None,
        }
    }
}

/// Exact structural statement kinds allowed in declarative migration steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum DeclarativeStatementKind {
    SqlCreateTable,
    SqlDropTable,
    SqlAlterTableAddColumn,
    SqlAlterTableDropColumn,
    SqlUniqueDoBlock,
    SqlAlterTableAddConstraintOrColumn,
    SqlAlterTableDropConstraintOrColumn,
    SqlCreateIndex,
    SqlDropIndex,
    DuckDbFtsCreate,
    DuckDbFtsDrop,
    SqlCreatePropertyGraph,
    SqlAlterPropertyGraph,
    SqlDropPropertyGraph,
    CypherCreateConstraint,
    CypherDropConstraint,
    CypherCreateIndex,
    CypherDropIndex,
    FalkorCreateConstraint,
    FalkorDropConstraint,
}

const fn allowed_kinds_for_step(kind: DeclarativeStepKind) -> &'static [DeclarativeStatementKind] {
    use DeclarativeStatementKind as S;
    match kind {
        DeclarativeStepKind::CreateNode | DeclarativeStepKind::CreateRelationship => &[
            S::SqlCreateTable,
            S::SqlUniqueDoBlock,
            S::SqlCreateIndex,
            S::DuckDbFtsCreate,
            S::CypherCreateConstraint,
            S::CypherCreateIndex,
            S::FalkorCreateConstraint,
        ],
        DeclarativeStepKind::DropNode | DeclarativeStepKind::DropRelationship => &[
            S::SqlDropTable,
            S::CypherDropConstraint,
            S::CypherDropIndex,
            S::FalkorDropConstraint,
        ],
        DeclarativeStepKind::AddProperty => &[
            S::SqlAlterTableAddColumn,
            S::SqlUniqueDoBlock,
            S::SqlAlterTableAddConstraintOrColumn,
            S::SqlCreateIndex,
            S::DuckDbFtsCreate,
            S::CypherCreateConstraint,
            S::CypherCreateIndex,
            S::FalkorCreateConstraint,
        ],
        DeclarativeStepKind::DropProperty => &[
            S::SqlAlterTableDropColumn,
            S::CypherDropConstraint,
            S::CypherDropIndex,
            S::FalkorDropConstraint,
        ],
        DeclarativeStepKind::AddConstraint => &[
            S::SqlUniqueDoBlock,
            S::SqlAlterTableAddConstraintOrColumn,
            S::SqlCreateIndex,
            S::CypherCreateConstraint,
            S::CypherCreateIndex,
            S::FalkorCreateConstraint,
        ],
        DeclarativeStepKind::DropConstraint => &[
            S::SqlAlterTableDropConstraintOrColumn,
            S::SqlDropIndex,
            S::CypherDropConstraint,
            S::CypherDropIndex,
            S::FalkorDropConstraint,
        ],
        DeclarativeStepKind::AddIndex => {
            &[S::SqlCreateIndex, S::DuckDbFtsCreate, S::CypherCreateIndex]
        }
        DeclarativeStepKind::DropIndex => &[S::SqlDropIndex, S::DuckDbFtsDrop, S::CypherDropIndex],
        DeclarativeStepKind::PropertyGraphSync => &[
            S::SqlCreatePropertyGraph,
            S::SqlAlterPropertyGraph,
            S::SqlDropPropertyGraph,
        ],
    }
}

fn decl_tok_word<'a>(tokens: &[Token], index: usize, src: &'a str) -> Option<&'a str> {
    tokens
        .get(index)
        .filter(|t| t.kind == TokenKind::Ident)
        .map(|t| t.text(src))
}

fn decl_tok_is_word(tokens: &[Token], index: usize, src: &str, expected: &str) -> bool {
    decl_tok_word(tokens, index, src).is_some_and(|w| w.eq_ignore_ascii_case(expected))
}

fn decl_is_ident_or_quoted(tok: Option<&Token>) -> bool {
    tok.is_some_and(|t| matches!(t.kind, TokenKind::Ident | TokenKind::QuotedIdent))
}

fn decl_skip_sql_table_ref(tokens: &[Token], i: usize) -> Option<usize> {
    if !decl_is_ident_or_quoted(tokens.get(i)) {
        return None;
    }
    if tokens.get(i + 1).is_some_and(|t| t.kind == TokenKind::Dot)
        && decl_is_ident_or_quoted(tokens.get(i + 2))
    {
        Some(i + 3)
    } else {
        Some(i + 1)
    }
}

fn decl_skip_balanced(
    tokens: &[Token],
    i: usize,
    open: TokenKind,
    close: TokenKind,
) -> Option<usize> {
    if tokens.get(i).map(|t| t.kind) != Some(open) {
        return None;
    }
    let mut depth = 0usize;
    for (idx, tok) in tokens.iter().enumerate().skip(i) {
        if tok.kind == open {
            depth += 1;
        } else if tok.kind == close {
            depth -= 1;
            if depth == 0 {
                return Some(idx + 1);
            }
        }
    }
    None
}

const DECL_FORBIDDEN_IDENTS: &[&str] = &[
    "DROP", "DELETE", "DETACH", "TRUNCATE", "REMOVE", "EXECUTE", "COPY", "GRANT", "REVOKE",
    "UPDATE", "INSERT", "CALL", "DO", "SET", "MATCH", "MERGE", "RETURN", "ALTER", "CREATE",
];

fn decl_word_is_forbidden(word: &str) -> bool {
    DECL_FORBIDDEN_IDENTS
        .iter()
        .any(|forbidden| word.eq_ignore_ascii_case(forbidden))
}

fn decl_has_forbidden_ident(tokens: &[Token], src: &str, allow_list: &[&str]) -> bool {
    for tok in tokens {
        if tok.kind != TokenKind::Ident {
            continue;
        }
        let word = tok.text(src);
        if decl_word_is_forbidden(word)
            && !allow_list
                .iter()
                .any(|allowed| word.eq_ignore_ascii_case(allowed))
        {
            return true;
        }
    }
    false
}

fn decl_single_statement_tokens(stmt: &str, cfg: DialectConfig) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut semicolons = 0usize;
    for tok in Lexer::new(stmt, cfg).non_trivia() {
        match tok.kind {
            TokenKind::Error(_) => return None,
            TokenKind::Semicolon => {
                semicolons += 1;
            }
            _ => {
                if semicolons > 0 {
                    return None;
                }
                tokens.push(tok);
            }
        }
    }
    if tokens.is_empty() || semicolons > 1 {
        return None;
    }
    Some(tokens)
}

fn decl_is_pg_voyager_unique_do_block(tokens: &[Token], src: &str) -> bool {
    if tokens.len() != 2 || !decl_tok_is_word(tokens, 0, src, "DO") {
        return false;
    }
    let TokenKind::DollarStringLit { tag_len } = tokens[1].kind else {
        return false;
    };
    let raw = tokens[1].text(src);
    let tag_bytes = tag_len as usize;
    let tag = &raw[..tag_bytes];
    let tag_valid = tag == "$$"
        || tag == "$voyager$"
        || tag
            .strip_prefix("$voyager_")
            .and_then(|s| s.strip_suffix('$'))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()));
    if !tag_valid || raw.len() < tag_bytes * 2 {
        return false;
    }
    let body = &raw[tag_bytes..raw.len() - tag_bytes];
    let inner: Vec<Token> = Lexer::new(body, DialectConfig::SQL_POSTGRES)
        .non_trivia()
        .collect();
    if inner.iter().any(|t| matches!(t.kind, TokenKind::Error(_))) {
        return false;
    }
    // Exact skeleton:
    // BEGIN IF NOT EXISTS ( SELECT 1 FROM pg_constraint WHERE conname = <StringLit>
    // AND conrelid = <StringLit> :: regclass ) THEN ALTER TABLE <QuotedIdent>
    // ADD CONSTRAINT <Ident|QuotedIdent> UNIQUE ( <QuotedIdent> (, <QuotedIdent>)* ) ;
    // END IF ; END
    let mut i = 0usize;
    let check_words = ["BEGIN", "IF", "NOT", "EXISTS"];
    for w in check_words {
        if !decl_tok_is_word(&inner, i, body, w) {
            return false;
        }
        i += 1;
    }
    if inner.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
        return false;
    }
    i += 1;
    for w in ["SELECT", "1", "FROM", "pg_constraint", "WHERE", "conname"] {
        let ok = if w == "1" {
            inner
                .get(i)
                .is_some_and(|t| t.kind == TokenKind::IntLit && t.text(body) == "1")
        } else {
            decl_tok_is_word(&inner, i, body, w)
        };
        if !ok {
            return false;
        }
        i += 1;
    }
    if inner.get(i).map(|t| t.kind) != Some(TokenKind::Eq)
        || inner.get(i + 1).map(|t| t.kind) != Some(TokenKind::StringLit)
    {
        return false;
    }
    i += 2;
    if !decl_tok_is_word(&inner, i, body, "AND")
        || !decl_tok_is_word(&inner, i + 1, body, "conrelid")
        || inner.get(i + 2).map(|t| t.kind) != Some(TokenKind::Eq)
        || inner.get(i + 3).map(|t| t.kind) != Some(TokenKind::StringLit)
        || inner.get(i + 4).map(|t| t.kind) != Some(TokenKind::ColonColon)
        || !decl_tok_is_word(&inner, i + 5, body, "regclass")
        || inner.get(i + 6).map(|t| t.kind) != Some(TokenKind::RParen)
    {
        return false;
    }
    i += 7;
    if !decl_tok_is_word(&inner, i, body, "THEN")
        || !decl_tok_is_word(&inner, i + 1, body, "ALTER")
        || !decl_tok_is_word(&inner, i + 2, body, "TABLE")
        || inner.get(i + 3).map(|t| t.kind) != Some(TokenKind::QuotedIdent)
        || !decl_tok_is_word(&inner, i + 4, body, "ADD")
        || !decl_tok_is_word(&inner, i + 5, body, "CONSTRAINT")
        || !decl_is_ident_or_quoted(inner.get(i + 6))
        || !decl_tok_is_word(&inner, i + 7, body, "UNIQUE")
        || inner.get(i + 8).map(|t| t.kind) != Some(TokenKind::LParen)
    {
        return false;
    }
    i += 9;
    loop {
        if inner.get(i).map(|t| t.kind) != Some(TokenKind::QuotedIdent) {
            return false;
        }
        i += 1;
        match inner.get(i).map(|t| t.kind) {
            Some(TokenKind::Comma) => i += 1,
            Some(TokenKind::RParen) => {
                i += 1;
                break;
            }
            _ => return false,
        }
    }
    inner.get(i).map(|t| t.kind) == Some(TokenKind::Semicolon)
        && decl_tok_is_word(&inner, i + 1, body, "END")
        && decl_tok_is_word(&inner, i + 2, body, "IF")
        && inner.get(i + 3).map(|t| t.kind) == Some(TokenKind::Semicolon)
        && decl_tok_is_word(&inner, i + 4, body, "END")
        && i + 5 == inner.len()
}

fn decl_is_falkordb_graph_constraint(stmt: &str, expected_verb: &str) -> bool {
    let parts: Vec<&str> = stmt.split_whitespace().collect();
    if parts.len() < 9
        || !parts[0].eq_ignore_ascii_case("GRAPH.CONSTRAINT")
        || !parts[1].eq_ignore_ascii_case(expected_verb)
    {
        return false;
    }
    if crate::ident::falkordb::validate_graph_name(parts[2]).is_err() {
        return false;
    }
    let kind_ok =
        parts[3].eq_ignore_ascii_case("UNIQUE") || parts[3].eq_ignore_ascii_case("MANDATORY");
    let entity_ok =
        parts[4].eq_ignore_ascii_case("NODE") || parts[4].eq_ignore_ascii_case("RELATIONSHIP");
    if !kind_ok || !entity_ok || !parts[6].eq_ignore_ascii_case("PROPERTIES") {
        return false;
    }
    let Ok(prop_count) = parts[7].parse::<usize>() else {
        return false;
    };
    if prop_count == 0 || parts.len() != 8 + prop_count {
        return false;
    }
    let is_plain_ident = |s: &str| {
        let mut chars = s.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        let first_ok = (unicode_ident::is_xid_start(first) || first == '_')
            && !crate::governance::safety_net::is_default_ignorable(first);
        let rest_ok = chars.all(|ch| {
            unicode_ident::is_xid_continue(ch)
                && !crate::governance::safety_net::is_default_ignorable(ch)
        });
        first_ok && rest_ok && !decl_word_is_forbidden(s)
    };
    is_plain_ident(parts[5]) && parts[8..].iter().all(|p| is_plain_ident(p))
}

fn decl_skip_ident_list(tokens: &[Token], mut i: usize) -> Option<usize> {
    if !decl_is_ident_or_quoted(tokens.get(i)) {
        return None;
    }
    i += 1;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
        i += 1;
        if !decl_is_ident_or_quoted(tokens.get(i)) {
            return None;
        }
        i += 1;
    }
    Some(i)
}

fn decl_skip_ident_paren_list(tokens: &[Token], i: usize) -> Option<usize> {
    if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
        return None;
    }
    let after = decl_skip_ident_list(tokens, i + 1)?;
    if tokens.get(after).map(|t| t.kind) != Some(TokenKind::RParen) {
        return None;
    }
    Some(after + 1)
}

fn decl_skip_sql_type(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    let first = decl_tok_word(tokens, i, src)?;
    if first.eq_ignore_ascii_case("DOUBLE") && decl_tok_is_word(tokens, i + 1, src, "PRECISION") {
        i += 2;
    } else if ((first.eq_ignore_ascii_case("TIMESTAMP")
        && decl_tok_is_word(tokens, i + 1, src, "WITH"))
        || (first.eq_ignore_ascii_case("TIME") && decl_tok_is_word(tokens, i + 1, src, "WITHOUT")))
        && decl_tok_is_word(tokens, i + 2, src, "TIME")
        && decl_tok_is_word(tokens, i + 3, src, "ZONE")
    {
        i += 4;
    } else {
        const SINGLE_WORD_TYPES: &[&str] = &[
            "TEXT",
            "VARCHAR",
            "BIGINT",
            "INTEGER",
            "SMALLINT",
            "INT",
            "REAL",
            "FLOAT",
            "DOUBLE",
            "BOOLEAN",
            "DATE",
            "TIME",
            "TIMESTAMPTZ",
            "INTERVAL",
            "NUMERIC",
            "DECIMAL",
            "BYTEA",
            "BLOB",
            "POINT",
            "JSON",
            "JSONB",
            "VECTOR",
        ];
        if !SINGLE_WORD_TYPES
            .iter()
            .any(|ty| first.eq_ignore_ascii_case(ty))
        {
            return None;
        }
        i += 1;
        if tokens.get(i).map(|t| t.kind) == Some(TokenKind::LParen) {
            if tokens.get(i + 1).map(|t| t.kind) != Some(TokenKind::IntLit) {
                return None;
            }
            if tokens.get(i + 2).map(|t| t.kind) == Some(TokenKind::RParen) {
                i += 3;
            } else if tokens.get(i + 2).map(|t| t.kind) == Some(TokenKind::Comma)
                && tokens.get(i + 3).map(|t| t.kind) == Some(TokenKind::IntLit)
                && tokens.get(i + 4).map(|t| t.kind) == Some(TokenKind::RParen)
            {
                i += 5;
            } else {
                return None;
            }
        } else if tokens.get(i).map(|t| t.kind) == Some(TokenKind::LBracket)
            && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::IntLit)
            && tokens.get(i + 2).map(|t| t.kind) == Some(TokenKind::RBracket)
        {
            i += 3;
        }
    }
    while tokens.get(i).map(|t| t.kind) == Some(TokenKind::LBracket)
        && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::RBracket)
    {
        i += 2;
    }
    Some(i)
}

fn decl_parse_pgq_vertex_clause(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !decl_is_ident_or_quoted(tokens.get(i)) {
        return None;
    }
    i += 1;
    if decl_tok_is_word(tokens, i, src, "KEY") {
        i = decl_skip_ident_paren_list(tokens, i + 1)?;
    }
    let mut saw_label = false;
    while decl_tok_is_word(tokens, i, src, "LABEL") {
        if !decl_is_ident_or_quoted(tokens.get(i + 1)) {
            return None;
        }
        saw_label = true;
        i += 2;
    }
    if !saw_label {
        return None;
    }
    if decl_tok_is_word(tokens, i, src, "PROPERTIES") {
        i = decl_skip_ident_paren_list(tokens, i + 1)?;
    }
    Some(i)
}

fn decl_parse_pgq_edge_clause(tokens: &[Token], mut i: usize, src: &str) -> Option<usize> {
    if !decl_is_ident_or_quoted(tokens.get(i)) {
        return None;
    }
    i += 1;
    if !decl_tok_is_word(tokens, i, src, "SOURCE") || !decl_tok_is_word(tokens, i + 1, src, "KEY") {
        return None;
    }
    i = decl_skip_ident_paren_list(tokens, i + 2)?;
    if !decl_tok_is_word(tokens, i, src, "REFERENCES") {
        return None;
    }
    i = decl_skip_sql_table_ref(tokens, i + 1)?;
    i = decl_skip_ident_paren_list(tokens, i)?;
    if !decl_tok_is_word(tokens, i, src, "DESTINATION")
        || !decl_tok_is_word(tokens, i + 1, src, "KEY")
    {
        return None;
    }
    i = decl_skip_ident_paren_list(tokens, i + 2)?;
    if !decl_tok_is_word(tokens, i, src, "REFERENCES") {
        return None;
    }
    i = decl_skip_sql_table_ref(tokens, i + 1)?;
    i = decl_skip_ident_paren_list(tokens, i)?;
    if !decl_tok_is_word(tokens, i, src, "LABEL") || !decl_is_ident_or_quoted(tokens.get(i + 1)) {
        return None;
    }
    i += 2;
    if decl_tok_is_word(tokens, i, src, "PROPERTIES") {
        i = decl_skip_ident_paren_list(tokens, i + 1)?;
    }
    Some(i)
}

fn decl_parse_pgq_clause_list(
    tokens: &[Token],
    mut i: usize,
    src: &str,
    parse_elem: fn(&[Token], usize, &str) -> Option<usize>,
) -> Option<usize> {
    if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
        return None;
    }
    i += 1;
    loop {
        i = parse_elem(tokens, i, src)?;
        match tokens.get(i).map(|t| t.kind) {
            Some(TokenKind::Comma) => i += 1,
            Some(TokenKind::RParen) => return Some(i + 1),
            _ => return None,
        }
    }
}

fn decl_skip_cypher_node_pattern(tokens: &[Token], i: usize) -> Option<usize> {
    (tokens.get(i).map(|t| t.kind) == Some(TokenKind::LParen)
        && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Ident)
        && tokens.get(i + 2).map(|t| t.kind) == Some(TokenKind::Colon)
        && decl_is_ident_or_quoted(tokens.get(i + 3))
        && tokens.get(i + 4).map(|t| t.kind) == Some(TokenKind::RParen))
    .then_some(i + 5)
}

fn decl_skip_cypher_rel_pattern(tokens: &[Token], i: usize) -> Option<usize> {
    (tokens.get(i).map(|t| t.kind) == Some(TokenKind::LParen)
        && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::RParen)
        && tokens.get(i + 2).map(|t| t.kind) == Some(TokenKind::Minus)
        && tokens.get(i + 3).map(|t| t.kind) == Some(TokenKind::LBracket)
        && tokens.get(i + 4).map(|t| t.kind) == Some(TokenKind::Ident)
        && tokens.get(i + 5).map(|t| t.kind) == Some(TokenKind::Colon)
        && decl_is_ident_or_quoted(tokens.get(i + 6))
        && tokens.get(i + 7).map(|t| t.kind) == Some(TokenKind::RBracket)
        && tokens.get(i + 8).map(|t| t.kind) == Some(TokenKind::Minus)
        && tokens.get(i + 9).map(|t| t.kind) == Some(TokenKind::LParen)
        && tokens.get(i + 10).map(|t| t.kind) == Some(TokenKind::RParen))
    .then_some(i + 11)
}

fn decl_skip_cypher_pattern(tokens: &[Token], i: usize) -> Option<usize> {
    decl_skip_cypher_node_pattern(tokens, i).or_else(|| decl_skip_cypher_rel_pattern(tokens, i))
}

fn decl_skip_cypher_prop_ref(tokens: &[Token], i: usize) -> Option<usize> {
    (tokens.get(i).map(|t| t.kind) == Some(TokenKind::Ident)
        && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Dot)
        && decl_is_ident_or_quoted(tokens.get(i + 2)))
    .then_some(i + 3)
}

fn decl_skip_cypher_prop_ref_list(tokens: &[Token], mut i: usize) -> Option<usize> {
    i = decl_skip_cypher_prop_ref(tokens, i)?;
    while tokens.get(i).is_some_and(|t| t.kind == TokenKind::Comma) {
        i = decl_skip_cypher_prop_ref(tokens, i + 1)?;
    }
    Some(i)
}

fn decl_skip_cypher_config_map(tokens: &[Token], i: usize, src: &str) -> Option<usize> {
    let end = decl_skip_balanced(tokens, i, TokenKind::LBrace, TokenKind::RBrace)?;
    for tok in &tokens[i..end] {
        let ok = match tok.kind {
            TokenKind::LBrace
            | TokenKind::RBrace
            | TokenKind::LBracket
            | TokenKind::RBracket
            | TokenKind::Colon
            | TokenKind::Comma
            | TokenKind::StringLit
            | TokenKind::IntLit
            | TokenKind::FloatLit
            | TokenKind::QuotedIdent => true,
            TokenKind::Ident => !decl_word_is_forbidden(tok.text(src)),
            _ => false,
        };
        if !ok {
            return None;
        }
    }
    Some(end)
}

fn decl_skip_cypher_constraint_assertion(tokens: &[Token], i: usize, src: &str) -> Option<usize> {
    if decl_tok_is_word(tokens, i, src, "EXISTS")
        && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::LParen)
    {
        let after_prop = decl_skip_cypher_prop_ref(tokens, i + 2)?;
        if tokens.get(after_prop).map(|t| t.kind) == Some(TokenKind::RParen) {
            return Some(after_prop + 1);
        }
        return None;
    }
    let after_prop = decl_skip_cypher_prop_ref(tokens, i)?;
    if decl_tok_is_word(tokens, after_prop, src, "IS") {
        if decl_tok_is_word(tokens, after_prop + 1, src, "UNIQUE") {
            return Some(after_prop + 2);
        }
        if decl_tok_is_word(tokens, after_prop + 1, src, "TYPED")
            && decl_tok_word(tokens, after_prop + 2, src).is_some()
        {
            return Some(after_prop + 3);
        }
    }
    None
}

fn classify_declarative_statement(
    stmt: &str,
    target: EngineTarget,
) -> Option<DeclarativeStatementKind> {
    if target == EngineTarget::FalkorDb {
        let trimmed = stmt.trim_start();
        if trimmed
            .get(..16)
            .is_some_and(|p| p.eq_ignore_ascii_case("GRAPH.CONSTRAINT"))
        {
            let verb = trimmed.split_whitespace().nth(1)?;
            if verb.eq_ignore_ascii_case("CREATE")
                && decl_is_falkordb_graph_constraint(stmt, "CREATE")
            {
                return Some(DeclarativeStatementKind::FalkorCreateConstraint);
            }
            if verb.eq_ignore_ascii_case("DROP") && decl_is_falkordb_graph_constraint(stmt, "DROP")
            {
                return Some(DeclarativeStatementKind::FalkorDropConstraint);
            }
            return None;
        }
    }

    let cfg = dialect_config_for_engine_target(target, true);
    let tokens = decl_single_statement_tokens(stmt, cfg)?;
    let is_sql = matches!(
        target,
        EngineTarget::PostgresPgq | EngineTarget::Age | EngineTarget::DuckPgq
    );

    if is_sql {
        if decl_tok_is_word(&tokens, 0, stmt, "DO") {
            return decl_is_pg_voyager_unique_do_block(&tokens, stmt)
                .then_some(DeclarativeStatementKind::SqlUniqueDoBlock);
        }
        if decl_tok_is_word(&tokens, 0, stmt, "PRAGMA") {
            if decl_has_forbidden_ident(&tokens, stmt, &[]) {
                return None;
            }
            if decl_tok_is_word(&tokens, 1, stmt, "create_fts_index")
                && tokens.get(2).map(|t| t.kind) == Some(TokenKind::LParen)
                && decl_skip_balanced(&tokens, 2, TokenKind::LParen, TokenKind::RParen)
                    == Some(tokens.len())
            {
                let inner = &tokens[3..tokens.len() - 1];
                let args: Vec<&[Token]> = inner.split(|t| t.kind == TokenKind::Comma).collect();
                if args.len() >= 4
                    && args[..args.len() - 1]
                        .iter()
                        .all(|a| a.len() == 1 && a[0].kind == TokenKind::StringLit)
                    && args.last().is_some_and(|a| {
                        a.len() == 3
                            && a[0].kind == TokenKind::Ident
                            && a[0].text(stmt).eq_ignore_ascii_case("overwrite")
                            && a[1].kind == TokenKind::Eq
                            && a[2].kind == TokenKind::IntLit
                    })
                {
                    return Some(DeclarativeStatementKind::DuckDbFtsCreate);
                }
            }
            if decl_tok_is_word(&tokens, 1, stmt, "drop_fts_index")
                && tokens.len() == 5
                && tokens[2].kind == TokenKind::LParen
                && tokens[3].kind == TokenKind::StringLit
                && tokens[4].kind == TokenKind::RParen
            {
                return Some(DeclarativeStatementKind::DuckDbFtsDrop);
            }
            return None;
        }
        if decl_tok_is_word(&tokens, 0, stmt, "CREATE") {
            let mut i = 1usize;
            if decl_tok_is_word(&tokens, i, stmt, "OR")
                && decl_tok_is_word(&tokens, i + 1, stmt, "REPLACE")
            {
                i += 2;
            }
            if decl_tok_is_word(&tokens, i, stmt, "PROPERTY")
                && decl_tok_is_word(&tokens, i + 1, stmt, "GRAPH")
            {
                i += 2;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                    && decl_tok_is_word(&tokens, i + 2, stmt, "EXISTS")
                {
                    i += 3;
                }
                if !decl_is_ident_or_quoted(tokens.get(i)) {
                    return None;
                }
                i += 1;
                let mut saw_table_clause = false;
                if decl_tok_is_word(&tokens, i, stmt, "VERTEX")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "TABLES")
                {
                    i = decl_parse_pgq_clause_list(
                        &tokens,
                        i + 2,
                        stmt,
                        decl_parse_pgq_vertex_clause,
                    )?;
                    saw_table_clause = true;
                }
                if decl_tok_is_word(&tokens, i, stmt, "EDGE")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "TABLES")
                {
                    i = decl_parse_pgq_clause_list(
                        &tokens,
                        i + 2,
                        stmt,
                        decl_parse_pgq_edge_clause,
                    )?;
                    saw_table_clause = true;
                }
                if saw_table_clause
                    && i == tokens.len()
                    && !decl_has_forbidden_ident(&tokens[1..], stmt, &[])
                {
                    return Some(DeclarativeStatementKind::SqlCreatePropertyGraph);
                }
                return None;
            }
            if decl_tok_is_word(&tokens, i, stmt, "TABLE") {
                i += 1;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                    && decl_tok_is_word(&tokens, i + 2, stmt, "EXISTS")
                {
                    i += 3;
                }
                let after_tbl = decl_skip_sql_table_ref(&tokens, i)?;
                if decl_skip_balanced(&tokens, after_tbl, TokenKind::LParen, TokenKind::RParen)
                    == Some(tokens.len())
                    && !decl_has_forbidden_ident(&tokens[1..], stmt, &[])
                {
                    return Some(DeclarativeStatementKind::SqlCreateTable);
                }
                return None;
            }
            let is_unique = decl_tok_is_word(&tokens, i, stmt, "UNIQUE");
            if is_unique {
                i += 1;
            }
            if decl_tok_is_word(&tokens, i, stmt, "INDEX") {
                i += 1;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                    && decl_tok_is_word(&tokens, i + 2, stmt, "EXISTS")
                {
                    i += 3;
                }
                if !decl_is_ident_or_quoted(tokens.get(i)) {
                    return None;
                }
                i += 1;
                if !decl_tok_is_word(&tokens, i, stmt, "ON") {
                    return None;
                }
                i = decl_skip_sql_table_ref(&tokens, i + 1)?;
                if decl_tok_is_word(&tokens, i, stmt, "USING") {
                    if !decl_is_ident_or_quoted(tokens.get(i + 1)) {
                        return None;
                    }
                    i += 2;
                }
                let after_cols =
                    decl_skip_balanced(&tokens, i, TokenKind::LParen, TokenKind::RParen)?;
                let end_idx = if decl_tok_is_word(&tokens, after_cols, stmt, "WITH") {
                    decl_skip_balanced(
                        &tokens,
                        after_cols + 1,
                        TokenKind::LParen,
                        TokenKind::RParen,
                    )?
                } else {
                    after_cols
                };
                if end_idx == tokens.len() && !decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
                    return Some(DeclarativeStatementKind::SqlCreateIndex);
                }
            }
            return None;
        }
        if decl_tok_is_word(&tokens, 0, stmt, "DROP") {
            if decl_tok_is_word(&tokens, 1, stmt, "PROPERTY")
                && decl_tok_is_word(&tokens, 2, stmt, "GRAPH")
            {
                let mut i = 3usize;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "EXISTS")
                {
                    i += 2;
                }
                if decl_is_ident_or_quoted(tokens.get(i))
                    && (i + 1 == tokens.len()
                        || (i + 2 == tokens.len()
                            && decl_tok_is_word(&tokens, i + 1, stmt, "CASCADE")))
                    && !decl_has_forbidden_ident(&tokens[1..], stmt, &[])
                {
                    return Some(DeclarativeStatementKind::SqlDropPropertyGraph);
                }
                return None;
            }
            if decl_tok_is_word(&tokens, 1, stmt, "TABLE") {
                let mut i = 2usize;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "EXISTS")
                {
                    i += 2;
                }
                let after_tbl = decl_skip_sql_table_ref(&tokens, i)?;
                if (after_tbl == tokens.len()
                    || (after_tbl + 1 == tokens.len()
                        && decl_tok_is_word(&tokens, after_tbl, stmt, "CASCADE")))
                    && !decl_has_forbidden_ident(&tokens[1..], stmt, &[])
                {
                    return Some(DeclarativeStatementKind::SqlDropTable);
                }
                return None;
            }
            if decl_tok_is_word(&tokens, 1, stmt, "INDEX") {
                let mut i = 2usize;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "EXISTS")
                {
                    i += 2;
                }
                let after_idx = decl_skip_sql_table_ref(&tokens, i)?;
                if after_idx == tokens.len() && !decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
                    return Some(DeclarativeStatementKind::SqlDropIndex);
                }
                return None;
            }
            return None;
        }
        if decl_tok_is_word(&tokens, 0, stmt, "ALTER") {
            if decl_tok_is_word(&tokens, 1, stmt, "PROPERTY")
                && decl_tok_is_word(&tokens, 2, stmt, "GRAPH")
                && decl_is_ident_or_quoted(tokens.get(3))
            {
                if decl_tok_is_word(&tokens, 4, stmt, "ADD") {
                    let end = if decl_tok_is_word(&tokens, 5, stmt, "VERTEX")
                        && decl_tok_is_word(&tokens, 6, stmt, "TABLES")
                    {
                        decl_parse_pgq_clause_list(&tokens, 7, stmt, decl_parse_pgq_vertex_clause)?
                    } else if decl_tok_is_word(&tokens, 5, stmt, "EDGE")
                        && decl_tok_is_word(&tokens, 6, stmt, "TABLES")
                    {
                        decl_parse_pgq_clause_list(&tokens, 7, stmt, decl_parse_pgq_edge_clause)?
                    } else {
                        return None;
                    };
                    if end == tokens.len() && !decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
                        return Some(DeclarativeStatementKind::SqlAlterPropertyGraph);
                    }
                    return None;
                }
                if decl_tok_is_word(&tokens, 4, stmt, "DROP")
                    && (decl_tok_is_word(&tokens, 5, stmt, "VERTEX")
                        || decl_tok_is_word(&tokens, 5, stmt, "EDGE"))
                    && decl_tok_is_word(&tokens, 6, stmt, "TABLES")
                {
                    let end = decl_skip_ident_paren_list(&tokens, 7)?;
                    if end == tokens.len()
                        && !decl_has_forbidden_ident(&tokens[1..4], stmt, &[])
                        && !decl_has_forbidden_ident(&tokens[5..], stmt, &[])
                    {
                        return Some(DeclarativeStatementKind::SqlAlterPropertyGraph);
                    }
                    return None;
                }
                return None;
            }
            if decl_tok_is_word(&tokens, 1, stmt, "TABLE") {
                let i = decl_skip_sql_table_ref(&tokens, 2)?;
                if decl_tok_is_word(&tokens, i, stmt, "ADD")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "COLUMN")
                {
                    let mut j = i + 2;
                    if decl_tok_is_word(&tokens, j, stmt, "IF")
                        && decl_tok_is_word(&tokens, j + 1, stmt, "NOT")
                        && decl_tok_is_word(&tokens, j + 2, stmt, "EXISTS")
                    {
                        j += 3;
                    }
                    if !decl_is_ident_or_quoted(tokens.get(j)) {
                        return None;
                    }
                    j = decl_skip_sql_type(&tokens, j + 1, stmt)?;
                    if decl_tok_is_word(&tokens, j, stmt, "NOT")
                        && decl_tok_is_word(&tokens, j + 1, stmt, "NULL")
                    {
                        j += 2;
                    }
                    if j == tokens.len() && !decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
                        return Some(DeclarativeStatementKind::SqlAlterTableAddColumn);
                    }
                    return None;
                }
                if decl_tok_is_word(&tokens, i, stmt, "DROP")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "COLUMN")
                {
                    let mut j = i + 2;
                    if decl_tok_is_word(&tokens, j, stmt, "IF")
                        && decl_tok_is_word(&tokens, j + 1, stmt, "EXISTS")
                    {
                        j += 2;
                    }
                    if decl_is_ident_or_quoted(tokens.get(j))
                        && j + 1 == tokens.len()
                        && !decl_has_forbidden_ident(&tokens[1..i], stmt, &[])
                        && !decl_has_forbidden_ident(&tokens[i + 1..], stmt, &[])
                    {
                        return Some(DeclarativeStatementKind::SqlAlterTableDropColumn);
                    }
                    return None;
                }
                if decl_tok_is_word(&tokens, i, stmt, "ADD")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "CONSTRAINT")
                    && decl_is_ident_or_quoted(tokens.get(i + 2))
                {
                    let j = i + 3;
                    let cols_at = if decl_tok_is_word(&tokens, j, stmt, "UNIQUE") {
                        j + 1
                    } else if decl_tok_is_word(&tokens, j, stmt, "PRIMARY")
                        && decl_tok_is_word(&tokens, j + 1, stmt, "KEY")
                    {
                        j + 2
                    } else {
                        return None;
                    };
                    let end = decl_skip_ident_paren_list(&tokens, cols_at)?;
                    if end == tokens.len() && !decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
                        return Some(DeclarativeStatementKind::SqlAlterTableAddConstraintOrColumn);
                    }
                    return None;
                }
                if decl_tok_is_word(&tokens, i, stmt, "DROP")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "CONSTRAINT")
                {
                    let mut j = i + 2;
                    if decl_tok_is_word(&tokens, j, stmt, "IF")
                        && decl_tok_is_word(&tokens, j + 1, stmt, "EXISTS")
                    {
                        j += 2;
                    }
                    if decl_is_ident_or_quoted(tokens.get(j))
                        && j + 1 == tokens.len()
                        && !decl_has_forbidden_ident(&tokens[1..i], stmt, &[])
                        && !decl_has_forbidden_ident(&tokens[i + 1..], stmt, &[])
                    {
                        return Some(DeclarativeStatementKind::SqlAlterTableDropConstraintOrColumn);
                    }
                    return None;
                }
                if decl_tok_is_word(&tokens, i, stmt, "ALTER")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "COLUMN")
                    && decl_is_ident_or_quoted(tokens.get(i + 2))
                {
                    let op_idx = i + 3;
                    if decl_has_forbidden_ident(&tokens[1..i], stmt, &[])
                        || decl_has_forbidden_ident(&tokens[i + 1..op_idx], stmt, &[])
                    {
                        return None;
                    }
                    if decl_tok_is_word(&tokens, op_idx, stmt, "SET")
                        && decl_tok_is_word(&tokens, op_idx + 1, stmt, "NOT")
                        && decl_tok_is_word(&tokens, op_idx + 2, stmt, "NULL")
                        && op_idx + 3 == tokens.len()
                    {
                        return Some(DeclarativeStatementKind::SqlAlterTableAddConstraintOrColumn);
                    }
                    if decl_tok_is_word(&tokens, op_idx, stmt, "DROP")
                        && decl_tok_is_word(&tokens, op_idx + 1, stmt, "NOT")
                        && decl_tok_is_word(&tokens, op_idx + 2, stmt, "NULL")
                        && op_idx + 3 == tokens.len()
                    {
                        return Some(DeclarativeStatementKind::SqlAlterTableDropConstraintOrColumn);
                    }
                    if decl_tok_is_word(&tokens, op_idx, stmt, "TYPE")
                        && decl_skip_sql_type(&tokens, op_idx + 1, stmt) == Some(tokens.len())
                        && !decl_has_forbidden_ident(&tokens[op_idx + 1..], stmt, &[])
                    {
                        return Some(DeclarativeStatementKind::SqlAlterTableAddConstraintOrColumn);
                    }
                }
            }
            return None;
        }
        return None;
    }

    // Cypher DDL validation (Neo4j, Memgraph, FalkorDB CREATE/DROP INDEX/CONSTRAINT).
    if decl_tok_is_word(&tokens, 0, stmt, "CREATE") {
        if decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
            return None;
        }
        let mut i = 1usize;
        let is_fulltext = decl_tok_is_word(&tokens, i, stmt, "FULLTEXT");
        if is_fulltext
            || decl_tok_is_word(&tokens, i, stmt, "VECTOR")
            || decl_tok_is_word(&tokens, i, stmt, "TEXT")
            || decl_tok_is_word(&tokens, i, stmt, "POINT")
            || decl_tok_is_word(&tokens, i, stmt, "RANGE")
        {
            i += 1;
        }
        let is_edge = decl_tok_is_word(&tokens, i, stmt, "EDGE");
        if is_edge || decl_tok_is_word(&tokens, i, stmt, "LABEL") {
            i += 1;
        }
        if decl_tok_is_word(&tokens, i, stmt, "INDEX") {
            i += 1;
            if decl_tok_is_word(&tokens, i, stmt, "ON")
                && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Colon)
                && decl_is_ident_or_quoted(tokens.get(i + 2))
                && decl_skip_ident_paren_list(&tokens, i + 3) == Some(tokens.len())
            {
                // Memgraph: CREATE [EDGE] INDEX ON :Label(prop)
                return Some(DeclarativeStatementKind::CypherCreateIndex);
            }
            if decl_is_ident_or_quoted(tokens.get(i))
                && !decl_tok_is_word(&tokens, i, stmt, "FOR")
                && !decl_tok_is_word(&tokens, i, stmt, "IF")
            {
                i += 1;
            }
            if decl_tok_is_word(&tokens, i, stmt, "ON")
                && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Colon)
                && decl_is_ident_or_quoted(tokens.get(i + 2))
            {
                // Memgraph: CREATE TEXT/VECTOR [EDGE] INDEX name ON :Label(props) [WITH CONFIG {...}]
                let after_cols = decl_skip_ident_paren_list(&tokens, i + 3)?;
                let end = if decl_tok_is_word(&tokens, after_cols, stmt, "WITH")
                    && decl_tok_is_word(&tokens, after_cols + 1, stmt, "CONFIG")
                {
                    decl_skip_cypher_config_map(&tokens, after_cols + 2, stmt)?
                } else {
                    after_cols
                };
                if end == tokens.len() {
                    return Some(DeclarativeStatementKind::CypherCreateIndex);
                }
                return None;
            }
            if decl_tok_is_word(&tokens, i, stmt, "IF")
                && decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                && decl_tok_is_word(&tokens, i + 2, stmt, "EXISTS")
            {
                i += 3;
            }
            if !decl_tok_is_word(&tokens, i, stmt, "FOR") {
                return None;
            }
            i = decl_skip_cypher_pattern(&tokens, i + 1)?;
            if !decl_tok_is_word(&tokens, i, stmt, "ON") {
                return None;
            }
            i += 1;
            let after_props = if is_fulltext && decl_tok_is_word(&tokens, i, stmt, "EACH") {
                if tokens.get(i + 1).map(|t| t.kind) != Some(TokenKind::LBracket) {
                    return None;
                }
                let after = decl_skip_cypher_prop_ref_list(&tokens, i + 2)?;
                if tokens.get(after).map(|t| t.kind) != Some(TokenKind::RBracket) {
                    return None;
                }
                after + 1
            } else {
                if tokens.get(i).map(|t| t.kind) != Some(TokenKind::LParen) {
                    return None;
                }
                let after = decl_skip_cypher_prop_ref_list(&tokens, i + 1)?;
                if tokens.get(after).map(|t| t.kind) != Some(TokenKind::RParen) {
                    return None;
                }
                after + 1
            };
            let end = if decl_tok_is_word(&tokens, after_props, stmt, "OPTIONS") {
                decl_skip_cypher_config_map(&tokens, after_props + 1, stmt)?
            } else {
                after_props
            };
            if end == tokens.len() {
                return Some(DeclarativeStatementKind::CypherCreateIndex);
            }
            return None;
        }
        if decl_tok_is_word(&tokens, 1, stmt, "CONSTRAINT") {
            let mut i = 2usize;
            if decl_tok_is_word(&tokens, i, stmt, "ON") {
                // Memgraph: CREATE CONSTRAINT ON (n:Label) ASSERT ...
                i = decl_skip_cypher_node_pattern(&tokens, i + 1)?;
                if !decl_tok_is_word(&tokens, i, stmt, "ASSERT") {
                    return None;
                }
                let end = decl_skip_cypher_constraint_assertion(&tokens, i + 1, stmt)?;
                if end == tokens.len() {
                    return Some(DeclarativeStatementKind::CypherCreateConstraint);
                }
                return None;
            }
            if !decl_is_ident_or_quoted(tokens.get(i)) {
                return None;
            }
            i += 1;
            if decl_tok_is_word(&tokens, i, stmt, "IF")
                && decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                && decl_tok_is_word(&tokens, i + 2, stmt, "EXISTS")
            {
                i += 3;
            }
            if !decl_tok_is_word(&tokens, i, stmt, "FOR") {
                return None;
            }
            i = decl_skip_cypher_pattern(&tokens, i + 1)?;
            if !decl_tok_is_word(&tokens, i, stmt, "REQUIRE") {
                return None;
            }
            i = decl_skip_cypher_prop_ref(&tokens, i + 1)?;
            let end = if decl_tok_is_word(&tokens, i, stmt, "IS") {
                if decl_tok_is_word(&tokens, i + 1, stmt, "UNIQUE") {
                    i + 2
                } else if (decl_tok_is_word(&tokens, i + 1, stmt, "NOT")
                    && decl_tok_is_word(&tokens, i + 2, stmt, "NULL"))
                    || ((decl_tok_is_word(&tokens, i + 1, stmt, "NODE")
                        || decl_tok_is_word(&tokens, i + 1, stmt, "RELATIONSHIP"))
                        && decl_tok_is_word(&tokens, i + 2, stmt, "KEY"))
                {
                    i + 3
                } else {
                    return None;
                }
            } else if tokens.get(i).map(|t| t.kind) == Some(TokenKind::ColonColon)
                && decl_tok_word(&tokens, i + 1, stmt).is_some()
            {
                i + 2
            } else {
                return None;
            };
            if end == tokens.len() {
                return Some(DeclarativeStatementKind::CypherCreateConstraint);
            }
            return None;
        }
        return None;
    }
    if decl_tok_is_word(&tokens, 0, stmt, "DROP") {
        if decl_has_forbidden_ident(&tokens[1..], stmt, &[]) {
            return None;
        }
        if decl_tok_is_word(&tokens, 1, stmt, "CONSTRAINT") {
            let mut i = 2usize;
            if decl_tok_is_word(&tokens, i, stmt, "ON") {
                // Memgraph: DROP CONSTRAINT ON (n:Label) ASSERT ...
                i = decl_skip_cypher_node_pattern(&tokens, i + 1)?;
                if !decl_tok_is_word(&tokens, i, stmt, "ASSERT") {
                    return None;
                }
                let end = decl_skip_cypher_constraint_assertion(&tokens, i + 1, stmt)?;
                if end == tokens.len() {
                    return Some(DeclarativeStatementKind::CypherDropConstraint);
                }
                return None;
            }
            if !decl_is_ident_or_quoted(tokens.get(i)) {
                return None;
            }
            i += 1;
            if decl_tok_is_word(&tokens, i, stmt, "IF")
                && decl_tok_is_word(&tokens, i + 1, stmt, "EXISTS")
            {
                i += 2;
            }
            if i == tokens.len() {
                return Some(DeclarativeStatementKind::CypherDropConstraint);
            }
            return None;
        }
        let mut i = 1usize;
        let has_index_kind = decl_tok_is_word(&tokens, i, stmt, "FULLTEXT")
            || decl_tok_is_word(&tokens, i, stmt, "VECTOR")
            || decl_tok_is_word(&tokens, i, stmt, "TEXT")
            || decl_tok_is_word(&tokens, i, stmt, "POINT")
            || decl_tok_is_word(&tokens, i, stmt, "RANGE");
        if has_index_kind {
            i += 1;
        }
        if decl_tok_is_word(&tokens, i, stmt, "EDGE") || decl_tok_is_word(&tokens, i, stmt, "LABEL")
        {
            i += 1;
        }
        if decl_tok_is_word(&tokens, i, stmt, "INDEX") {
            i += 1;
            if decl_tok_is_word(&tokens, i, stmt, "ON")
                && tokens.get(i + 1).map(|t| t.kind) == Some(TokenKind::Colon)
                && decl_is_ident_or_quoted(tokens.get(i + 2))
                && decl_skip_ident_paren_list(&tokens, i + 3) == Some(tokens.len())
            {
                // Memgraph: DROP [EDGE] INDEX ON :Label(prop)
                return Some(DeclarativeStatementKind::CypherDropIndex);
            }
            if decl_tok_is_word(&tokens, i, stmt, "FOR") {
                // FalkorDB: DROP [VECTOR|FULLTEXT] INDEX FOR <pattern> ON (<prop_ref_list>)
                let after_pat = decl_skip_cypher_pattern(&tokens, i + 1)?;
                if !decl_tok_is_word(&tokens, after_pat, stmt, "ON")
                    || tokens.get(after_pat + 1).map(|t| t.kind) != Some(TokenKind::LParen)
                {
                    return None;
                }
                let after_props = decl_skip_cypher_prop_ref_list(&tokens, after_pat + 2)?;
                if tokens.get(after_props).map(|t| t.kind) == Some(TokenKind::RParen)
                    && after_props + 1 == tokens.len()
                {
                    return Some(DeclarativeStatementKind::CypherDropIndex);
                }
                return None;
            }
            if decl_is_ident_or_quoted(tokens.get(i)) {
                i += 1;
                if decl_tok_is_word(&tokens, i, stmt, "IF")
                    && decl_tok_is_word(&tokens, i + 1, stmt, "EXISTS")
                {
                    i += 2;
                }
                if i == tokens.len() {
                    return Some(DeclarativeStatementKind::CypherDropIndex);
                }
            }
            return None;
        }
    }
    None
}

fn validate_declarative_step(
    kind: DeclarativeStepKind,
    statements: &[String],
    target: EngineTarget,
) -> bool {
    let allowed = allowed_kinds_for_step(kind);
    statements.iter().all(|stmt| {
        classify_declarative_statement(stmt, target)
            .is_some_and(|stmt_kind| allowed.contains(&stmt_kind))
    })
}

fn step_description(step: &MigrationStep) -> String {
    match step {
        MigrationStep::CreateNode(n) => format!("create node '{}'", n.primary_label()),
        MigrationStep::DropNode(n) => format!("drop node '{}'", n.primary_label()),
        MigrationStep::CreateRelationship(r) => {
            format!("create relationship '{}'", r.resolved_type_name())
        }
        MigrationStep::DropRelationship(r) => {
            format!("drop relationship '{}'", r.resolved_type_name())
        }
        MigrationStep::AddProperty {
            entity,
            label_or_type,
            property,
            ..
        } => format!("add {entity:?} property '{label_or_type}.{property}'").to_ascii_lowercase(),
        MigrationStep::DropProperty {
            entity,
            label_or_type,
            property,
        } => format!("drop {entity:?} property '{label_or_type}.{property}'").to_ascii_lowercase(),
        MigrationStep::AddConstraint {
            entity,
            label_or_type,
            properties,
            constraint_kind,
            ..
        } => format!(
            "add {:?} constraint on {:?} '{}({})'",
            constraint_kind,
            entity,
            label_or_type,
            properties.join(", ")
        )
        .to_ascii_lowercase(),
        MigrationStep::DropConstraint {
            entity,
            label_or_type,
            properties,
            constraint_kind,
            ..
        } => format!(
            "drop {:?} constraint on {:?} '{}({})'",
            constraint_kind,
            entity,
            label_or_type,
            properties.join(", ")
        )
        .to_ascii_lowercase(),
        MigrationStep::AddIndex {
            entity,
            labels_or_types,
            properties,
            index_type,
            ..
        } => format!(
            "add {} index on {:?} '{}({})'",
            index_type,
            entity,
            labels_or_types.join("|"),
            properties.join(", ")
        ),
        MigrationStep::DropIndex {
            entity,
            labels_or_types,
            properties,
            index_type,
            ..
        } => format!(
            "drop {} index on {:?} '{}({})'",
            index_type,
            entity,
            labels_or_types.join("|"),
            properties.join(", ")
        ),
        MigrationStep::Raw { .. } => "execute raw migration statements".to_string(),
        MigrationStep::RawFile { path, .. } => format!("execute raw migration file '{path}'"),
    }
}

fn filter_neo4j_community_statements(
    stmts: Vec<String>,
    target: EngineTarget,
    warnings: &mut Vec<String>,
    unsupported: &mut Vec<String>,
) -> Vec<String> {
    if target != EngineTarget::Neo4jCommunity {
        return stmts;
    }
    let mut kept = Vec::new();
    for stmt in stmts {
        let upper = stmt.to_ascii_uppercase();
        let is_enterprise_only = upper.contains("IS NOT NULL")
            || upper.contains("IS NODE KEY")
            || upper.contains("IS RELATIONSHIP KEY")
            || upper.contains(" :: ")
            || (upper.contains("FOR ()-[") && upper.contains("REQUIRE"));
        if is_enterprise_only {
            let msg = format!("Neo4j Community does not support Enterprise constraint: {stmt}");
            warnings.push(msg.clone());
            unsupported.push(msg);
        } else {
            kept.push(stmt);
        }
    }
    kept
}

struct ConstraintDdlRequest<'a> {
    entity: EntityKind,
    label_or_type: &'a str,
    properties: &'a [String],
    kind: ConstraintKind,
    property_type: Option<&'a str>,
    name: Option<&'a str>,
    is_drop: bool,
}

fn compile_constraint_ddl(
    req: &ConstraintDdlRequest<'_>,
    target: EngineTarget,
    graph_name: Option<&str>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    let ConstraintDdlRequest {
        entity,
        label_or_type,
        properties,
        kind,
        property_type,
        name,
        is_drop,
    } = *req;
    let caps = EngineCapabilities::for_engine(target);
    let check_entry = ConstraintEntry {
        entity,
        label_or_type: label_or_type.to_string(),
        properties: properties.to_vec(),
        kind,
        property_type: property_type.map(str::to_string),
        name: name.map(str::to_string),
        engine_type: String::new(),
        confidence: None,
    };
    if !is_drop && !caps.supports_constraint(&check_entry) {
        unsupported.push(format!(
            "Engine '{target}' does not support {:?} constraint on '{label_or_type}({})'",
            kind,
            properties.join(", ")
        ));
        return Ok(Vec::new());
    }

    let (dialect_str, ddl_dialect) = ddl_dialect_for_engine(target);
    let mut stmts = Vec::new();

    match ddl_dialect {
        DdlDialect::Cypher => {
            for prop in properties {
                let kind_tag = match kind {
                    ConstraintKind::Unique => "unique",
                    ConstraintKind::Exists => "not_null",
                    ConstraintKind::Key => "key",
                    ConstraintKind::Type => "type",
                };
                let c_name = name.map(str::to_string).unwrap_or_else(|| match entity {
                    EntityKind::Node => cypher_constraint_name(label_or_type, prop, kind_tag),
                    EntityKind::Relationship => {
                        cypher_rel_constraint_name(label_or_type, prop, kind_tag)
                    }
                });
                if is_drop {
                    stmts.push(format!("DROP CONSTRAINT {c_name} IF EXISTS"));
                } else {
                    let pattern = match entity {
                        EntityKind::Node => format!("(n:{label_or_type}) REQUIRE n.{prop}"),
                        EntityKind::Relationship => {
                            format!("()-[r:{label_or_type}]-() REQUIRE r.{prop}")
                        }
                    };
                    let clause = match kind {
                        ConstraintKind::Unique => "IS UNIQUE".to_string(),
                        ConstraintKind::Exists => "IS NOT NULL".to_string(),
                        ConstraintKind::Key => match entity {
                            EntityKind::Node => "IS NODE KEY".to_string(),
                            EntityKind::Relationship => "IS RELATIONSHIP KEY".to_string(),
                        },
                        ConstraintKind::Type => {
                            let ft = property_type
                                .map(FieldType::parse_str)
                                .unwrap_or(FieldType::String);
                            format!(":: {}", field_type_to_neo4j(&ft))
                        }
                    };
                    stmts.push(format!(
                        "CREATE CONSTRAINT {c_name} IF NOT EXISTS FOR {pattern} {clause}"
                    ));
                }
            }
        }
        DdlDialect::Memgraph => {
            if entity == EntityKind::Relationship {
                unsupported.push(format!(
                    "Memgraph does not support relationship constraints on '{label_or_type}'"
                ));
                return Ok(Vec::new());
            }
            for prop in properties {
                let verb = if is_drop { "DROP" } else { "CREATE" };
                match kind {
                    ConstraintKind::Unique => stmts.push(format!(
                        "{verb} CONSTRAINT ON (n:{label_or_type}) ASSERT n.{prop} IS UNIQUE;"
                    )),
                    ConstraintKind::Exists => stmts.push(format!(
                        "{verb} CONSTRAINT ON (n:{label_or_type}) ASSERT EXISTS (n.{prop});"
                    )),
                    ConstraintKind::Type => {
                        let ft = property_type
                            .map(FieldType::parse_str)
                            .unwrap_or(FieldType::String);
                        let mg_type = field_type_to_neo4j(&ft);
                        stmts.push(format!(
                            "{verb} CONSTRAINT ON (n:{label_or_type}) ASSERT n.{prop} IS TYPED {mg_type};"
                        ));
                    }
                    ConstraintKind::Key => {
                        unsupported.push(format!(
                            "Memgraph does not support composite/key constraint on '{label_or_type}({prop})'"
                        ));
                    }
                }
            }
        }
        DdlDialect::FalkorDb => {
            let mut node_or_rel = NodeSchema::new(label_or_type, vec![label_or_type.to_string()]);
            let mut rel_schema = RelationshipSchema::new(label_or_type, label_or_type);
            for prop in properties {
                let mut fd = FieldDescriptor::new(prop, FieldType::String);
                match kind {
                    ConstraintKind::Unique => fd.unique = true,
                    ConstraintKind::Exists => {
                        fd.nullable = false;
                        fd.nullable_explicit = Some(false);
                    }
                    ConstraintKind::Key | ConstraintKind::Type => {
                        unsupported.push(format!(
                            "FalkorDB does not support {:?} constraint on '{label_or_type}({prop})'",
                            kind
                        ));
                        continue;
                    }
                }
                match entity {
                    EntityKind::Node => node_or_rel = node_or_rel.with_field(fd),
                    EntityKind::Relationship => rel_schema = rel_schema.with_field(fd),
                }
            }
            let generated = if is_drop {
                match entity {
                    EntityKind::Node => emit_node_drop_constraint_ddl_with_graph(
                        &node_or_rel,
                        dialect_str,
                        false,
                        graph_name,
                    )?,
                    EntityKind::Relationship => emit_rel_drop_constraint_ddl_with_graph(
                        &rel_schema,
                        dialect_str,
                        false,
                        graph_name,
                    )?,
                }
            } else {
                match entity {
                    EntityKind::Node => emit_node_constraint_ddl_with_graph(
                        &node_or_rel,
                        dialect_str,
                        false,
                        graph_name,
                    )?,
                    EntityKind::Relationship => emit_rel_constraint_ddl_with_graph(
                        &rel_schema,
                        dialect_str,
                        false,
                        graph_name,
                    )?,
                }
            };
            stmts.extend(generated);
        }
        DdlDialect::Sql => {
            let table = match entity {
                EntityKind::Node => pgq_vertex_table_name(label_or_type),
                EntityKind::Relationship => pgq_edge_table_name(label_or_type),
            };
            let q_table = escape_sql_ident(&table);
            let cols_joined = properties
                .iter()
                .map(|p| escape_sql_ident(p))
                .collect::<Vec<_>>()
                .join(", ");
            let props_slug = properties.join("_");
            match kind {
                ConstraintKind::Unique => {
                    let c_name = name
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("uq_{table}_{props_slug}"));
                    let q_c = escape_sql_ident(&c_name);
                    if is_drop {
                        stmts.push(format!(
                            "ALTER TABLE {q_table} DROP CONSTRAINT IF EXISTS {q_c};"
                        ));
                    } else {
                        let columns: Vec<&str> = properties.iter().map(String::as_str).collect();
                        stmts.push(pgq_add_unique_constraint_ddl(&table, &c_name, &columns)?);
                    }
                }
                ConstraintKind::Exists => {
                    for prop in properties {
                        let q_col = escape_sql_ident(prop);
                        if is_drop {
                            stmts.push(format!(
                                "ALTER TABLE {q_table} ALTER COLUMN {q_col} DROP NOT NULL;"
                            ));
                        } else {
                            stmts.push(format!(
                                "ALTER TABLE {q_table} ALTER COLUMN {q_col} SET NOT NULL;"
                            ));
                        }
                    }
                }
                ConstraintKind::Key => {
                    let c_name = name
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("{table}_pkey"));
                    let q_c = escape_sql_ident(&c_name);
                    if is_drop {
                        stmts.push(format!(
                            "ALTER TABLE {q_table} DROP CONSTRAINT IF EXISTS {q_c};"
                        ));
                    } else {
                        stmts.push(format!(
                            "ALTER TABLE {q_table} ADD CONSTRAINT {q_c} PRIMARY KEY ({cols_joined});"
                        ));
                    }
                }
                ConstraintKind::Type => {
                    if is_drop {
                        unsupported.push(format!(
                            "PostgreSQL cannot drop a column TYPE constraint on '{label_or_type}({})' without specifying a target column type",
                            properties.join(", ")
                        ));
                    } else {
                        let sql_type = property_type
                            .map(|pt| field_type_to_pgq(&FieldType::parse_str(pt)))
                            .unwrap_or("TEXT");
                        for prop in properties {
                            let q_col = escape_sql_ident(prop);
                            stmts.push(format!(
                                "ALTER TABLE {q_table} ALTER COLUMN {q_col} TYPE {sql_type};"
                            ));
                        }
                    }
                }
            }
        }
        DdlDialect::DuckDb => {
            let table = match entity {
                EntityKind::Node => pgq_vertex_table_name(label_or_type),
                EntityKind::Relationship => pgq_edge_table_name(label_or_type),
            };
            let q_table = escape_sql_ident(&table);
            if kind == ConstraintKind::Unique {
                let props_slug = properties.join("_");
                let idx_name = name
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("uq_{table}_{props_slug}"));
                let cols_joined = properties
                    .iter()
                    .map(|p| escape_sql_ident(p))
                    .collect::<Vec<_>>()
                    .join(", ");
                if is_drop {
                    stmts.push(format!("DROP INDEX IF EXISTS {idx_name};"));
                } else {
                    stmts.push(format!(
                        "CREATE UNIQUE INDEX IF NOT EXISTS {idx_name} ON {q_table} ({cols_joined});"
                    ));
                }
            } else {
                unsupported.push(format!(
                    "DuckDB does not support altering {kind:?} constraints after table creation"
                ));
            }
        }
        DdlDialect::Age => {
            unsupported.push(format!(
                "Apache AGE does not support portable constraint DDL on '{label_or_type}'"
            ));
        }
    }

    Ok(stmts)
}

struct IndexDdlRequest<'a> {
    entity: EntityKind,
    labels_or_types: &'a [String],
    properties: &'a [String],
    index_type: &'a str,
    name: Option<&'a str>,
    options: Option<&'a Value>,
    is_drop: bool,
}

fn compile_index_ddl(
    req: &IndexDdlRequest<'_>,
    target: EngineTarget,
    graph_name: Option<&str>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    let IndexDdlRequest {
        entity,
        labels_or_types,
        properties,
        index_type,
        name,
        options,
        is_drop,
    } = *req;
    let Some(owner) = labels_or_types.first() else {
        return Err(Error::MigrationError(
            "Index step requires at least one label or relationship type".to_string(),
        ));
    };
    let caps = EngineCapabilities::for_engine(target);
    let check_entry = IndexEntry {
        entity,
        labels_or_types: labels_or_types.to_vec(),
        properties: properties.to_vec(),
        index_type: index_type.to_string(),
        name: name.map(str::to_string),
        owning_constraint: None,
        engine_type: index_type.to_string(),
        options: options.cloned(),
        confidence: None,
    };
    if !is_drop && !caps.supports_index(&check_entry) {
        unsupported.push(format!(
            "Engine '{target}' does not support {index_type} index on '{owner}({})'",
            properties.join(", ")
        ));
        return Ok(Vec::new());
    }

    let (dialect_str, ddl_dialect) = ddl_dialect_for_engine(target);
    if index_type.eq_ignore_ascii_case("FULLTEXT") {
        let idx_name = name
            .map(str::to_string)
            .unwrap_or_else(|| canonical_fulltext_index_name(owner, properties, ddl_dialect));
        let analyzer = options
            .and_then(|o| o.get("analyzer"))
            .and_then(Value::as_str);
        let mut ft = FullTextIndexConfig::new(idx_name, properties.to_vec());
        if let Some(a) = analyzer {
            ft = ft.with_analyzer(a.to_string());
        }
        return match entity {
            EntityKind::Node => {
                let node = NodeSchema::new(owner, vec![owner.clone()]).with_fulltext_index(ft);
                if is_drop {
                    emit_node_drop_index_ddl_with_graph(&node, dialect_str, graph_name)
                } else {
                    emit_node_index_ddl_with_graph(&node, dialect_str, graph_name)
                }
            }
            EntityKind::Relationship => {
                let rel = RelationshipSchema::new(owner, owner).with_fulltext_index(ft);
                if is_drop {
                    emit_rel_drop_index_ddl_with_graph(&rel, dialect_str, graph_name)
                } else {
                    emit_rel_index_ddl_with_graph(&rel, dialect_str, graph_name)
                }
            }
        };
    }

    let Some(prop) = properties.first() else {
        return Err(Error::MigrationError(
            "Index step requires at least one property".to_string(),
        ));
    };

    // Multi-property BTREE index support on Neo4j / PG19.
    if properties.len() > 1 && index_type.eq_ignore_ascii_case("BTREE") {
        match ddl_dialect {
            DdlDialect::Cypher => {
                let props_slug = properties.join("_");
                let i_name = name.map(str::to_string).unwrap_or_else(|| match entity {
                    EntityKind::Node => cypher_index_name(owner, &props_slug),
                    EntityKind::Relationship => cypher_rel_index_name(owner, &props_slug),
                });
                if is_drop {
                    return Ok(vec![format!("DROP INDEX {i_name} IF EXISTS")]);
                }
                let on_clause = match entity {
                    EntityKind::Node => {
                        let cols = properties
                            .iter()
                            .map(|p| format!("n.{p}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("FOR (n:{owner}) ON ({cols})")
                    }
                    EntityKind::Relationship => {
                        let cols = properties
                            .iter()
                            .map(|p| format!("r.{p}"))
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!("FOR ()-[r:{owner}]-() ON ({cols})")
                    }
                };
                return Ok(vec![format!(
                    "CREATE INDEX {i_name} IF NOT EXISTS {on_clause}"
                )]);
            }
            DdlDialect::Sql | DdlDialect::DuckDb => {
                let table = match entity {
                    EntityKind::Node => pgq_vertex_table_name(owner),
                    EntityKind::Relationship => pgq_edge_table_name(owner),
                };
                let i_name = name
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("idx_{table}_{}", properties.join("_")));
                if is_drop {
                    return Ok(vec![format!("DROP INDEX IF EXISTS {i_name};")]);
                }
                let cols = properties
                    .iter()
                    .map(|p| escape_sql_ident(p))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Ok(vec![format!(
                    "CREATE INDEX IF NOT EXISTS {i_name} ON {} ({cols});",
                    escape_sql_ident(&table)
                )]);
            }
            _ => {}
        }
    }

    let parsed_kind =
        crate::schema::IndexType::parse_str(index_type).unwrap_or(crate::schema::IndexType::BTree);
    let mut fd = FieldDescriptor::new(prop, FieldType::Any).with_index_type(parsed_kind);
    if parsed_kind == crate::schema::IndexType::Vector {
        let dims = options
            .and_then(|o| o.get("dimensions"))
            .and_then(Value::as_u64)
            .unwrap_or(1536) as usize;
        let sim = options
            .and_then(|o| o.get("similarity"))
            .and_then(Value::as_str)
            .and_then(VectorSimilarity::parse_str)
            .unwrap_or(VectorSimilarity::Cosine);
        fd = fd.with_vector_index(dims, sim, name.map(str::to_string));
    } else if let Some(explicit) = name
        && ddl_dialect == DdlDialect::Cypher
        && !is_drop
    {
        let on_clause = match entity {
            EntityKind::Node => format!("FOR (n:{owner}) ON (n.{prop})"),
            EntityKind::Relationship => format!("FOR ()-[r:{owner}]-() ON (r.{prop})"),
        };
        let kw = match parsed_kind {
            crate::schema::IndexType::Text => "TEXT INDEX",
            crate::schema::IndexType::Point => "POINT INDEX",
            _ => "INDEX",
        };
        return Ok(vec![format!(
            "CREATE {kw} {explicit} IF NOT EXISTS {on_clause}"
        )]);
    } else if let Some(explicit) = name
        && ddl_dialect == DdlDialect::Cypher
        && is_drop
    {
        return Ok(vec![format!("DROP INDEX {explicit} IF EXISTS")]);
    }

    let _ = canonical_vector_index_name;
    match entity {
        EntityKind::Node => {
            let node = NodeSchema::new(owner, vec![owner.clone()]).with_field(fd);
            if is_drop {
                emit_node_drop_index_ddl_with_graph(&node, dialect_str, graph_name)
            } else {
                emit_node_index_ddl_with_graph(&node, dialect_str, graph_name)
            }
        }
        EntityKind::Relationship => {
            let rel = RelationshipSchema::new(owner, owner).with_field(fd);
            if is_drop {
                emit_rel_drop_index_ddl_with_graph(&rel, dialect_str, graph_name)
            } else {
                emit_rel_index_ddl_with_graph(&rel, dialect_str, graph_name)
            }
        }
    }
}

fn raw_dialect_matches_target(filter: &str, target: EngineTarget) -> bool {
    let norm = filter.trim().to_ascii_lowercase();
    if matches!(norm.as_str(), "cypher" | "opencypher") {
        return target.is_cypher_family();
    }
    let edition = (target == EngineTarget::Neo4jEnterprise).then_some("enterprise");
    EngineTarget::parse(&norm, edition).is_ok_and(|parsed| parsed == target)
}

fn compile_raw_statements(
    dialect_filter: Option<&str>,
    statement: Option<&str>,
    statements: &[String],
    statements_by_dialect: &BTreeMap<String, Vec<String>>,
    target: EngineTarget,
) -> Result<(Vec<String>, Option<String>)> {
    if !statements_by_dialect.is_empty() {
        let candidates = match target {
            EngineTarget::Neo4jCommunity => {
                vec!["neo4j_community", "neo4j", "cypher", "opencypher"]
            }
            EngineTarget::Neo4jEnterprise => {
                vec!["neo4j_enterprise", "neo4j", "cypher", "opencypher"]
            }
            EngineTarget::Memgraph => vec!["memgraph", "cypher"],
            EngineTarget::FalkorDb => vec!["falkordb", "falkor", "cypher"],
            EngineTarget::PostgresPgq => vec![
                "postgres_pgq",
                "sql_pgq",
                "postgresql",
                "postgres",
                "postgres19",
                "postgresql19",
                "pg19",
                "sql",
                "pgq",
            ],
            EngineTarget::Age => vec!["age", "apache_age", "postgres_age", "sql"],
            EngineTarget::DuckPgq => vec!["duck_pgq", "duckpgq", "duckdb", "sql"],
        };
        for key in candidates {
            if let Some(list) = statements_by_dialect.get(key) {
                return Ok((list.clone(), Some(key.to_string())));
            }
        }
        if let Some((key, list)) = statements_by_dialect
            .iter()
            .find(|(key, _)| raw_dialect_matches_target(key, target))
        {
            return Ok((list.clone(), Some(key.clone())));
        }
        if let Some(list) = statements_by_dialect.get("default") {
            return Ok((list.clone(), None));
        }
        return Err(Error::UnsupportedDialect {
            dialect: target.to_string(),
            feature: "raw migration step has no statements for this engine".to_string(),
        });
    }

    if let Some(filter) = dialect_filter
        && !raw_dialect_matches_target(filter, target)
    {
        return Err(Error::UnsupportedDialect {
            dialect: target.to_string(),
            feature: format!("raw migration step targets dialect '{filter}'"),
        });
    }

    let mut out = Vec::new();
    let target_dialect = Some(target.as_str());
    let target_cfg = dialect_config_for_engine_target(target, true);
    if let Some(single) = statement {
        if let Some(filter) = dialect_filter
            && dialect_config_for_raw(Some(filter)) != target_cfg
        {
            let _ = split_raw_statements_for_dialect_checked(single, Some(filter))?;
        }
        out.extend(split_raw_statements_for_dialect_checked(
            single,
            target_dialect,
        )?);
    }
    for s in statements {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    Ok((out, dialect_filter.map(str::to_string)))
}

/// Runs a DDL emitter, turning an engine-unsupported construct into an
/// `unsupported` entry when `allow_unsupported` is set.
fn emit_or_skip_unsupported<F>(
    allow_unsupported: bool,
    unsupported: &mut Vec<String>,
    emit: F,
) -> Result<Vec<String>>
where
    F: FnOnce() -> Result<Vec<String>>,
{
    match emit() {
        Ok(statements) => Ok(statements),
        Err(Error::UnsupportedDialect { feature, .. }) if allow_unsupported => {
            unsupported.push(feature);
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

fn compile_single_step(
    step_index: usize,
    step: &MigrationStep,
    raw_files: &BTreeMap<String, String>,
    before_snapshot: &EntitySnapshot,
    state_after: &SchemaState,
    target: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<PlannedStep> {
    let after_snapshot = EntitySnapshot::capture(state_after, step);
    let mut safety = classify_step_safety(step, before_snapshot, &after_snapshot, target);
    let description = step_description(step);
    let (dialect_str, ddl_dialect) = ddl_dialect_for_engine(target);
    let graph_name = opts.graph_name.as_deref();
    let mut warnings = Vec::new();
    let mut unsupported = Vec::new();
    let mut statements = Vec::new();

    match step {
        MigrationStep::CreateNode(spec) => {
            let node = spec.to_node_schema();
            let include_types = spec.properties.values().any(|p| p.type_constraint);
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                statements.push(emit_node_table_ddl(&node, dialect_str)?);
                statements.extend(emit_node_constraint_ddl_with_graph(
                    &node,
                    dialect_str,
                    false,
                    graph_name,
                )?);
                statements.extend(emit_node_index_ddl_with_graph(
                    &node,
                    dialect_str,
                    graph_name,
                )?);
            } else {
                let c_stmts =
                    emit_or_skip_unsupported(opts.allow_unsupported, &mut unsupported, || {
                        emit_node_constraint_ddl_with_graph(
                            &node,
                            dialect_str,
                            include_types,
                            graph_name,
                        )
                    })?;
                statements.extend(filter_neo4j_community_statements(
                    c_stmts,
                    target,
                    &mut warnings,
                    &mut unsupported,
                ));
                statements.extend(emit_or_skip_unsupported(
                    opts.allow_unsupported,
                    &mut unsupported,
                    || emit_node_index_ddl_with_graph(&node, dialect_str, graph_name),
                )?);
            }
        }
        MigrationStep::DropNode(spec) => {
            let label = spec.primary_label();
            let resolved = if spec.properties.is_empty() && spec.fulltext_indexes.is_empty() {
                before_snapshot
                    .node
                    .clone()
                    .unwrap_or_else(|| spec.to_node_schema())
            } else {
                spec.to_node_schema()
            };
            let include_types = spec.properties.values().any(|p| p.type_constraint)
                || before_snapshot
                    .type_constraints
                    .iter()
                    .any(|(e, owner, _)| *e == EntityKind::Node && owner == label);
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                let table = pgq_vertex_table_name(label);
                statements.push(format!(
                    "DROP TABLE IF EXISTS {} CASCADE;",
                    escape_sql_ident(&table)
                ));
            } else {
                let drop_c =
                    emit_or_skip_unsupported(opts.allow_unsupported, &mut unsupported, || {
                        emit_node_drop_constraint_ddl_with_graph(
                            &resolved,
                            dialect_str,
                            include_types,
                            graph_name,
                        )
                    })?;
                statements.extend(filter_neo4j_community_statements(
                    drop_c,
                    target,
                    &mut warnings,
                    &mut Vec::new(),
                ));
                statements.extend(emit_or_skip_unsupported(
                    opts.allow_unsupported,
                    &mut unsupported,
                    || emit_node_drop_index_ddl_with_graph(&resolved, dialect_str, graph_name),
                )?);
            }
        }
        MigrationStep::CreateRelationship(spec) => {
            let rel = spec.to_relationship_schema();
            let include_types = spec.properties.values().any(|p| p.type_constraint);
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                let node_refs: Vec<&NodeSchema> = state_after.nodes.values().collect();
                statements.push(emit_rel_table_ddl(&rel, &node_refs, dialect_str)?);
                statements.extend(emit_rel_constraint_ddl_with_graph(
                    &rel,
                    dialect_str,
                    false,
                    graph_name,
                )?);
                statements.extend(emit_rel_index_ddl_with_graph(
                    &rel,
                    dialect_str,
                    graph_name,
                )?);
            } else {
                let c_stmts =
                    emit_or_skip_unsupported(opts.allow_unsupported, &mut unsupported, || {
                        emit_rel_constraint_ddl_with_graph(
                            &rel,
                            dialect_str,
                            include_types,
                            graph_name,
                        )
                    })?;
                statements.extend(filter_neo4j_community_statements(
                    c_stmts,
                    target,
                    &mut warnings,
                    &mut unsupported,
                ));
                statements.extend(emit_or_skip_unsupported(
                    opts.allow_unsupported,
                    &mut unsupported,
                    || emit_rel_index_ddl_with_graph(&rel, dialect_str, graph_name),
                )?);
            }
        }
        MigrationStep::DropRelationship(spec) => {
            let type_name = spec.resolved_type_name();
            let resolved = if spec.properties.is_empty() && spec.fulltext_indexes.is_empty() {
                before_snapshot
                    .relationship
                    .clone()
                    .unwrap_or_else(|| spec.to_relationship_schema())
            } else {
                spec.to_relationship_schema()
            };
            let include_types = spec.properties.values().any(|p| p.type_constraint)
                || before_snapshot
                    .type_constraints
                    .iter()
                    .any(|(e, owner, _)| *e == EntityKind::Relationship && owner == type_name);
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                let table = pgq_edge_table_name(type_name);
                statements.push(format!(
                    "DROP TABLE IF EXISTS {} CASCADE;",
                    escape_sql_ident(&table)
                ));
            } else {
                let drop_c =
                    emit_or_skip_unsupported(opts.allow_unsupported, &mut unsupported, || {
                        emit_rel_drop_constraint_ddl_with_graph(
                            &resolved,
                            dialect_str,
                            include_types,
                            graph_name,
                        )
                    })?;
                statements.extend(filter_neo4j_community_statements(
                    drop_c,
                    target,
                    &mut warnings,
                    &mut Vec::new(),
                ));
                statements.extend(emit_or_skip_unsupported(
                    opts.allow_unsupported,
                    &mut unsupported,
                    || emit_rel_drop_index_ddl_with_graph(&resolved, dialect_str, graph_name),
                )?);
            }
        }
        MigrationStep::AddProperty {
            entity,
            label_or_type,
            property,
            spec,
        } => {
            let fd = spec.to_field_descriptor(property);
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                let table = match entity {
                    EntityKind::Node => pgq_vertex_table_name(label_or_type),
                    EntityKind::Relationship => pgq_edge_table_name(label_or_type),
                };
                let sql_type = field_type_to_sql_field(&fd, ddl_dialect, property)?;
                let nullability = if !spec.nullable { " NOT NULL" } else { "" };
                statements.push(format!(
                    "ALTER TABLE {} ADD COLUMN IF NOT EXISTS {} {sql_type}{nullability};",
                    escape_sql_ident(&table),
                    escape_sql_ident(property)
                ));
                if spec.unique || spec.primary_key {
                    let req = ConstraintDdlRequest {
                        entity: *entity,
                        label_or_type,
                        properties: std::slice::from_ref(property),
                        kind: if spec.primary_key {
                            ConstraintKind::Key
                        } else {
                            ConstraintKind::Unique
                        },
                        property_type: None,
                        name: None,
                        is_drop: false,
                    };
                    statements.extend(compile_constraint_ddl(
                        &req,
                        target,
                        graph_name,
                        &mut unsupported,
                    )?);
                }
                if spec.indexed && !spec.unique && !spec.primary_key {
                    let idx_type = spec.index_type.as_deref().unwrap_or("BTREE");
                    let labels = [label_or_type.to_string()];
                    let req = IndexDdlRequest {
                        entity: *entity,
                        labels_or_types: &labels,
                        properties: std::slice::from_ref(property),
                        index_type: idx_type,
                        name: spec.vector.as_ref().and_then(|v| v.index_name.as_deref()),
                        options: None,
                        is_drop: false,
                    };
                    statements.extend(compile_index_ddl(
                        &req,
                        target,
                        graph_name,
                        &mut unsupported,
                    )?);
                }
            } else {
                match entity {
                    EntityKind::Node => {
                        let node = NodeSchema::new(label_or_type, vec![label_or_type.clone()])
                            .with_field(fd);
                        let c_stmts = emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || {
                                emit_node_constraint_ddl_with_graph(
                                    &node,
                                    dialect_str,
                                    spec.type_constraint,
                                    graph_name,
                                )
                            },
                        )?;
                        statements.extend(filter_neo4j_community_statements(
                            c_stmts,
                            target,
                            &mut warnings,
                            &mut unsupported,
                        ));
                        statements.extend(emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || emit_node_index_ddl_with_graph(&node, dialect_str, graph_name),
                        )?);
                    }
                    EntityKind::Relationship => {
                        let rel =
                            RelationshipSchema::new(label_or_type, label_or_type).with_field(fd);
                        let c_stmts = emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || {
                                emit_rel_constraint_ddl_with_graph(
                                    &rel,
                                    dialect_str,
                                    spec.type_constraint,
                                    graph_name,
                                )
                            },
                        )?;
                        statements.extend(filter_neo4j_community_statements(
                            c_stmts,
                            target,
                            &mut warnings,
                            &mut unsupported,
                        ));
                        statements.extend(emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || emit_rel_index_ddl_with_graph(&rel, dialect_str, graph_name),
                        )?);
                    }
                }
            }
        }
        MigrationStep::DropProperty {
            entity,
            label_or_type,
            property,
        } => {
            if matches!(ddl_dialect, DdlDialect::Sql | DdlDialect::DuckDb) {
                let table = match entity {
                    EntityKind::Node => pgq_vertex_table_name(label_or_type),
                    EntityKind::Relationship => pgq_edge_table_name(label_or_type),
                };
                statements.push(format!(
                    "ALTER TABLE {} DROP COLUMN IF EXISTS {};",
                    escape_sql_ident(&table),
                    escape_sql_ident(property)
                ));
            } else {
                let maybe_fd = match entity {
                    EntityKind::Node => before_snapshot
                        .node
                        .as_ref()
                        .and_then(|n| n.fields.get(property))
                        .cloned(),
                    EntityKind::Relationship => before_snapshot
                        .relationship
                        .as_ref()
                        .and_then(|r| r.fields.get(property))
                        .cloned(),
                };
                let fd = maybe_fd.unwrap_or_else(|| FieldDescriptor::new(property, FieldType::Any));
                let had_type = before_snapshot.type_constraints.contains(&(
                    *entity,
                    label_or_type.clone(),
                    property.clone(),
                ));
                match entity {
                    EntityKind::Node => {
                        let node = NodeSchema::new(label_or_type, vec![label_or_type.clone()])
                            .with_field(fd);
                        let drop_c = emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || {
                                emit_node_drop_constraint_ddl_with_graph(
                                    &node,
                                    dialect_str,
                                    had_type,
                                    graph_name,
                                )
                            },
                        )?;
                        statements.extend(filter_neo4j_community_statements(
                            drop_c,
                            target,
                            &mut warnings,
                            &mut Vec::new(),
                        ));
                        statements.extend(emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || emit_node_drop_index_ddl_with_graph(&node, dialect_str, graph_name),
                        )?);
                    }
                    EntityKind::Relationship => {
                        let rel =
                            RelationshipSchema::new(label_or_type, label_or_type).with_field(fd);
                        let drop_c = emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || {
                                emit_rel_drop_constraint_ddl_with_graph(
                                    &rel,
                                    dialect_str,
                                    had_type,
                                    graph_name,
                                )
                            },
                        )?;
                        statements.extend(filter_neo4j_community_statements(
                            drop_c,
                            target,
                            &mut warnings,
                            &mut Vec::new(),
                        ));
                        statements.extend(emit_or_skip_unsupported(
                            opts.allow_unsupported,
                            &mut unsupported,
                            || emit_rel_drop_index_ddl_with_graph(&rel, dialect_str, graph_name),
                        )?);
                    }
                }
            }
        }
        MigrationStep::AddConstraint {
            entity,
            label_or_type,
            properties,
            constraint_kind,
            property_type,
            name,
        } => {
            let req = ConstraintDdlRequest {
                entity: *entity,
                label_or_type,
                properties,
                kind: *constraint_kind,
                property_type: property_type.as_deref(),
                name: name.as_deref(),
                is_drop: false,
            };
            statements.extend(compile_constraint_ddl(
                &req,
                target,
                graph_name,
                &mut unsupported,
            )?);
        }
        MigrationStep::DropConstraint {
            entity,
            label_or_type,
            properties,
            constraint_kind,
            name,
        } => {
            let req = ConstraintDdlRequest {
                entity: *entity,
                label_or_type,
                properties,
                kind: *constraint_kind,
                property_type: None,
                name: name.as_deref(),
                is_drop: true,
            };
            statements.extend(compile_constraint_ddl(
                &req,
                target,
                graph_name,
                &mut unsupported,
            )?);
        }
        MigrationStep::AddIndex {
            entity,
            labels_or_types,
            properties,
            index_type,
            name,
            options,
        } => {
            let req = IndexDdlRequest {
                entity: *entity,
                labels_or_types,
                properties,
                index_type,
                name: name.as_deref(),
                options: options.as_ref(),
                is_drop: false,
            };
            statements.extend(compile_index_ddl(
                &req,
                target,
                graph_name,
                &mut unsupported,
            )?);
        }
        MigrationStep::DropIndex {
            entity,
            labels_or_types,
            properties,
            index_type,
            name,
        } => {
            let req = IndexDdlRequest {
                entity: *entity,
                labels_or_types,
                properties,
                index_type,
                name: name.as_deref(),
                options: None,
                is_drop: true,
            };
            statements.extend(compile_index_ddl(
                &req,
                target,
                graph_name,
                &mut unsupported,
            )?);
        }
        MigrationStep::Raw {
            dialect,
            statement,
            statements: stmts,
            statements_by_dialect,
            safety: explicit_safety,
        } => {
            let label = dialect.as_deref();
            let whole_destructive = statement
                .as_deref()
                .is_some_and(|text| raw_body_safety_is_destructive(text, target, label, true));
            let protect_empty_fallback = opts.protected
                && !opts.allow_destructive
                && opts.allowed_destructive_steps.is_empty();
            let (compiled, matched_label) = match compile_raw_statements(
                dialect.as_deref(),
                statement.as_deref(),
                stmts,
                statements_by_dialect,
                target,
            ) {
                Ok(compiled) => compiled,
                // The whole written step is destructive even though the base
                // split rejects it (for example an escape supplies a comment
                // terminator). A protected plan without a destructive override
                // keeps the destructive empty step so the guardrail reports the
                // destructive class and refuses it; every other plan keeps the
                // base `MIGRATION_ERROR`, because an applyable plan must never
                // contain a step that stores no statements.
                Err(Error::MigrationError(_)) if whole_destructive && protect_empty_fallback => {
                    (Vec::new(), label.map(str::to_string))
                }
                Err(err) => return Err(err),
            };
            let eff_label = matched_label.as_deref().or(label);
            if whole_destructive
                || raw_statements_look_destructive_for_target(&compiled, target, eff_label, true)
                || *explicit_safety == Some(StepSafety::Destructive)
            {
                safety = StepSafety::Destructive;
            } else {
                // Raw steps are never `Safe` even if explicitly tagged `safety: "safe"`.
                safety = StepSafety::Caution;
            }
            statements.extend(compiled);
        }
        MigrationStep::RawFile {
            dialect,
            path,
            safety: explicit_safety,
        } => {
            let body = raw_files.get(path).ok_or_else(|| {
                Error::MigrationError(format!("Raw migration file '{path}' was not loaded"))
            })?;
            let label = dialect.as_deref();
            if let Some(filter) = label
                && !raw_dialect_matches_target(filter, target)
            {
                return Err(Error::UnsupportedDialect {
                    dialect: target.to_string(),
                    feature: format!("raw migration step targets dialect '{filter}'"),
                });
            }
            let whole_destructive = raw_body_safety_is_destructive(body, target, label, true);
            let protect_empty_fallback = opts.protected
                && !opts.allow_destructive
                && opts.allowed_destructive_steps.is_empty();
            let target_cfg = dialect_config_for_engine_target(target, true);
            if let Some(filter) = label
                && dialect_config_for_raw(Some(filter)) != target_cfg
                && let Err(err) =
                    split_raw_statements_for_dialect_raw_file_checked(body, Some(filter))
                && !(whole_destructive
                    && protect_empty_fallback
                    && matches!(err, Error::MigrationError(_)))
            {
                return Err(match err {
                    Error::MigrationError(msg) => {
                        Error::MigrationError(format!("In '{path}': {msg}"))
                    }
                    other => other,
                });
            }
            let split_result =
                split_raw_statements_for_dialect_raw_file_checked(body, Some(target.as_str()));
            let split = match split_result {
                Ok(split) => split,
                // Same fallback as an inline step: only a protected plan without
                // the destructive override keeps the empty destructive step, and
                // its guardrail refuses the plan.
                Err(Error::MigrationError(_)) if whole_destructive && protect_empty_fallback => {
                    Vec::new()
                }
                Err(err) => {
                    return Err(match err {
                        Error::MigrationError(msg) => {
                            Error::MigrationError(format!("In '{path}': {msg}"))
                        }
                        other => other,
                    });
                }
            };
            let (compiled, _) =
                compile_raw_statements(dialect.as_deref(), None, &split, &BTreeMap::new(), target)?;
            if whole_destructive
                || raw_statements_look_destructive_for_target(&compiled, target, label, true)
                || *explicit_safety == Some(StepSafety::Destructive)
            {
                safety = StepSafety::Destructive;
            } else {
                // Raw steps are never `Safe` even if explicitly tagged `safety: "safe"`.
                safety = StepSafety::Caution;
            }
            statements.extend(compiled);
        }
    }

    if let Some(decl_kind) = DeclarativeStepKind::from_step(step)
        && !validate_declarative_step(decl_kind, &statements, target)
    {
        safety = StepSafety::Destructive;
    }

    if target == EngineTarget::DuckPgq
        && statements
            .iter()
            .any(|stmt| is_property_graph_ddl_statement(stmt))
    {
        warnings.push(
            "DUCKPGQ_DDL_NOT_TRANSACTIONAL: DuckPGQ property-graph DDL is not transactional: ROLLBACK does not undo CREATE, ALTER or DROP PROPERTY GRAPH; recreate or drop the graph explicitly after a rollback."
                .to_string(),
        );
    }

    if opts.allow_unsupported && !unsupported.is_empty() {
        for msg in &unsupported {
            tracing::warn!(
                engine = %target,
                step = step_index,
                detail = %msg,
                "Skipping unsupported migration construct under allow_unsupported"
            );
        }
    }

    Ok(PlannedStep {
        step_index,
        description,
        safety,
        statements,
        warnings,
        unsupported,
        is_raw: matches!(
            step,
            MigrationStep::Raw { .. } | MigrationStep::RawFile { .. }
        ),
    })
}

/// Returns whether `statement` is a single DuckDB property-graph DDL statement.
fn is_property_graph_ddl_statement(statement: &str) -> bool {
    let tokens: Vec<Token> = Lexer::new(statement, DialectConfig::SQL_DUCKDB)
        .non_trivia()
        .collect();
    let is_word = |token: Token, word: &str| {
        token.kind == TokenKind::Ident && token.text(statement).eq_ignore_ascii_case(word)
    };
    let starts_with_verb = tokens.len() >= 3
        && ["CREATE", "ALTER", "DROP"]
            .iter()
            .any(|word| is_word(tokens[0], word))
        && is_word(tokens[1], "PROPERTY")
        && is_word(tokens[2], "GRAPH");
    let starts_with_create_or_replace = tokens.len() >= 5
        && is_word(tokens[0], "CREATE")
        && is_word(tokens[1], "OR")
        && is_word(tokens[2], "REPLACE")
        && is_word(tokens[3], "PROPERTY")
        && is_word(tokens[4], "GRAPH");
    if !starts_with_verb && !starts_with_create_or_replace {
        return false;
    }
    let mut statement_count = 0usize;
    let mut current_has_code = false;
    for token in &tokens {
        if token.kind == TokenKind::Semicolon {
            if current_has_code {
                statement_count += 1;
                current_has_code = false;
            }
        } else {
            current_has_code = true;
        }
    }
    if current_has_code {
        statement_count += 1;
    }
    statement_count == 1
}

fn compile_revision_steps(
    loaded: &LoadedRevision,
    direction: MigrationDirection,
    state: &mut SchemaState,
    target: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<PlannedRevision> {
    let raw_steps = match direction {
        MigrationDirection::Upgrade => &loaded.revision.upgrade,
        MigrationDirection::Downgrade => &loaded.revision.downgrade,
    };

    let mut steps = Vec::with_capacity(raw_steps.len());

    for (idx, step) in raw_steps.iter().enumerate() {
        let before_snapshot = EntitySnapshot::capture(state, step);
        state.apply_step(step);
        steps.push(compile_single_step(
            idx,
            step,
            &loaded.raw_files,
            &before_snapshot,
            state,
            target,
            opts,
        )?);
    }

    Ok(PlannedRevision {
        id: loaded.revision.id.clone(),
        parent: loaded.revision.parent.clone(),
        checksum: loaded.checksum.clone(),
        description: loaded.revision.description.clone(),
        graph_mode: None,
        steps,
    })
}

/// Rendered graph elements before and after one revision, used to plan property-graph updates.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GraphClauses {
    /// Vertex table name to `VERTEX TABLES` clause.
    pub(crate) vertices: BTreeMap<String, String>,
    /// Edge table name to `EDGE TABLES` clause. Only edges whose endpoints exist are present.
    pub(crate) edges: BTreeMap<String, String>,
    /// Edge table name to the vertex tables referenced by its endpoints.
    pub(crate) edge_endpoints: BTreeMap<String, BTreeSet<String>>,
}

/// Graph clauses recorded per revision so the delta can be planned without retaining schema clones.
#[derive(Debug, Clone)]
pub(crate) struct RevisionGraphState {
    pub(crate) before: GraphClauses,
    pub(crate) after: GraphClauses,
    pub(crate) recreated_vertices: BTreeSet<String>,
    pub(crate) recreated_edges: BTreeSet<String>,
}

fn compile_revision_with_graph(
    loaded: &LoadedRevision,
    direction: MigrationDirection,
    state: &mut SchemaState,
    target: EngineTarget,
    opts: &CompileMigrationOptions,
    graph_states: &mut Vec<RevisionGraphState>,
) -> Result<PlannedRevision> {
    let track_graph = ddl_dialect_for_engine(target).1 == DdlDialect::Sql
        && opts
            .graph_name
            .as_deref()
            .is_some_and(|g| !g.trim().is_empty());
    let before = if track_graph {
        graph_clauses(state)
    } else {
        GraphClauses::default()
    };
    let raw_steps = match direction {
        MigrationDirection::Upgrade => &loaded.revision.upgrade,
        MigrationDirection::Downgrade => &loaded.revision.downgrade,
    };
    let (recreated_vertices, recreated_edges) = if track_graph {
        recreated_graph_tables(raw_steps)
    } else {
        (BTreeSet::new(), BTreeSet::new())
    };
    let planned = compile_revision_steps(loaded, direction, state, target, opts)?;
    graph_states.push(RevisionGraphState {
        before,
        after: if track_graph {
            graph_clauses(state)
        } else {
            GraphClauses::default()
        },
        recreated_vertices,
        recreated_edges,
    });
    Ok(planned)
}

/// Returns the vertex and edge tables a revision drops and then recreates with the same name.
///
/// PostgreSQL `DROP TABLE ... CASCADE` removes a graph element, so a same-revision
/// drop+recreate needs an explicit graph element re-add even when its clause is unchanged.
fn recreated_graph_tables(steps: &[MigrationStep]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut dropped_vertices = BTreeSet::new();
    let mut recreated_vertices = BTreeSet::new();
    let mut dropped_edges = BTreeSet::new();
    let mut recreated_edges = BTreeSet::new();
    for step in steps {
        match step {
            MigrationStep::DropNode(spec) => {
                dropped_vertices.insert(pgq_vertex_table_name(spec.primary_label()));
            }
            MigrationStep::CreateNode(spec) => {
                let table = pgq_vertex_table_name(spec.primary_label());
                if dropped_vertices.remove(&table) {
                    recreated_vertices.insert(table);
                }
            }
            MigrationStep::DropRelationship(spec) => {
                dropped_edges.insert(pgq_edge_table_name(spec.resolved_type_name()));
            }
            MigrationStep::CreateRelationship(spec) => {
                let table = pgq_edge_table_name(&spec.type_name);
                if dropped_edges.remove(&table) {
                    recreated_edges.insert(table);
                }
            }
            _ => {}
        }
    }
    (recreated_vertices, recreated_edges)
}

fn pgq_vertex_clauses(state: &SchemaState) -> BTreeMap<String, String> {
    state
        .nodes
        .values()
        .map(|node| {
            (
                pgq_vertex_table_name(node.primary_label()),
                pgq_vertex_table_clause(node, false),
            )
        })
        .collect()
}

fn rel_endpoint_tables(rel: &RelationshipSchema) -> BTreeSet<String> {
    let mut endpoints = BTreeSet::new();
    if let Some(src) = rel.source_labels.first().filter(|s| !s.is_empty()) {
        endpoints.insert(pgq_vertex_table_name(src));
    }
    if let Some(tgt) = rel.target_labels.first().filter(|s| !s.is_empty()) {
        endpoints.insert(pgq_vertex_table_name(tgt));
    }
    endpoints
}

/// Rendered graph elements for a cumulative schema.
///
/// An edge element only exists when both of its endpoint vertex tables exist, so a
/// relationship left dangling by a node drop is not part of the graph.
fn graph_clauses(state: &SchemaState) -> GraphClauses {
    let vertices = pgq_vertex_clauses(state);
    let vertex_tables: BTreeSet<&String> = vertices.keys().collect();
    let nodes: Vec<&NodeSchema> = state.nodes.values().collect();
    let mut edges = BTreeMap::new();
    let mut edge_endpoints = BTreeMap::new();
    for rel in state.relationships.values() {
        let endpoints = rel_endpoint_tables(rel);
        if endpoints.is_empty() || !endpoints.iter().all(|t| vertex_tables.contains(t)) {
            continue;
        }
        let table = pgq_edge_table_name(&rel.type_name);
        if let Ok(clause) = pgq_edge_table_clause(rel, &nodes, false) {
            edges.insert(table.clone(), clause);
            edge_endpoints.insert(table, endpoints);
        }
    }
    GraphClauses {
        vertices,
        edges,
        edge_endpoints,
    }
}

/// Plans property-graph synchronization across a compiled revision run.
///
/// A revision that moves from an empty schema to a non-empty one creates the
/// graph once; one that removes the last table drops it; every other table
/// change uses in-place `ALTER PROPERTY GRAPH` statements. The strategy depends
/// only on the cumulative state before/after a revision, not on where the run
/// starts, so resumed plans keep the same hash.
fn apply_graph_sync(
    revisions: &mut [PlannedRevision],
    states: &[RevisionGraphState],
    target: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<()> {
    let (_, ddl_dialect) = ddl_dialect_for_engine(target);
    if ddl_dialect != DdlDialect::Sql {
        return Ok(());
    }
    let Some(graph) = opts.graph_name.as_deref().filter(|g| !g.trim().is_empty()) else {
        return Ok(());
    };
    for (idx, state) in states.iter().enumerate() {
        let before = &state.before;
        let after = &state.after;
        let before_empty = before.vertices.is_empty();
        let after_empty = after.vertices.is_empty();
        let unchanged = before.vertices == after.vertices && before.edges == after.edges;
        if unchanged && state.recreated_vertices.is_empty() && state.recreated_edges.is_empty() {
            continue;
        }
        if before_empty && after_empty {
            continue;
        }
        let revision = &mut revisions[idx];
        if before_empty || after_empty {
            // A rebuild (or a final drop) starts by removing the old graph before
            // any table DDL, then recreates it from the state after this revision.
            let mut before_statements = Vec::new();
            if !before_empty {
                before_statements.push(emit_pgq_drop_property_graph_ddl(graph)?);
            }
            if after_empty {
                attach_graph_statements(revision, before_statements, Vec::new(), target);
                revision.graph_mode = Some(GraphSyncMode::Drop);
            } else {
                let vertex_clauses: Vec<String> = after.vertices.values().cloned().collect();
                let edge_clauses: Vec<String> = after.edges.values().cloned().collect();
                let create =
                    emit_pgq_property_graph_ddl_from_clauses(graph, &vertex_clauses, &edge_clauses);
                attach_graph_statements(revision, before_statements, vec![create], target);
                revision.graph_mode = Some(GraphSyncMode::Rebuild);
            }
            continue;
        }

        let mut dropped_vertices: BTreeSet<String> = before
            .vertices
            .iter()
            .filter(|(table, clause)| after.vertices.get(*table) != Some(*clause))
            .map(|(table, _)| table.clone())
            .collect();
        let mut added_vertices: BTreeSet<String> = after
            .vertices
            .iter()
            .filter(|(table, clause)| before.vertices.get(*table) != Some(*clause))
            .map(|(table, _)| table.clone())
            .collect();
        dropped_vertices.extend(state.recreated_vertices.iter().cloned());
        added_vertices.extend(state.recreated_vertices.iter().cloned());

        let mut dropped_edges: BTreeSet<String> = before
            .edges
            .iter()
            .filter(|(table, clause)| after.edges.get(*table) != Some(*clause))
            .map(|(table, _)| table.clone())
            .collect();
        dropped_edges.extend(state.recreated_edges.iter().cloned());
        for (edge_table, endpoints) in &before.edge_endpoints {
            if !endpoints.is_disjoint(&dropped_vertices) {
                dropped_edges.insert(edge_table.clone());
            }
        }

        let mut added_edges: BTreeSet<String> = after
            .edges
            .iter()
            .filter(|(table, clause)| before.edges.get(*table) != Some(*clause))
            .map(|(table, _)| table.clone())
            .collect();
        added_edges.extend(state.recreated_edges.iter().cloned());
        for (edge_table, endpoints) in &after.edge_endpoints {
            if !endpoints.is_disjoint(&dropped_vertices) {
                added_edges.insert(edge_table.clone());
            }
        }

        let mut before_statements = Vec::new();
        if !dropped_edges.is_empty() {
            before_statements.push(emit_pgq_alter_drop_edge_tables_ddl(
                graph,
                &dropped_edges.iter().cloned().collect::<Vec<_>>(),
            )?);
        }
        if !dropped_vertices.is_empty() {
            before_statements.push(emit_pgq_alter_drop_vertex_tables_ddl(
                graph,
                &dropped_vertices.iter().cloned().collect::<Vec<_>>(),
            )?);
        }

        let mut after_statements = Vec::new();
        let add_vertex_clauses: Vec<String> = added_vertices
            .iter()
            .filter_map(|table| after.vertices.get(table).cloned())
            .collect();
        let add_vertex = emit_pgq_alter_add_vertex_clauses_ddl(graph, &add_vertex_clauses);
        if !add_vertex.is_empty() {
            after_statements.push(add_vertex);
        }
        let add_edge_clauses: Vec<String> = added_edges
            .iter()
            .filter_map(|table| after.edges.get(table).cloned())
            .collect();
        let add_edge = emit_pgq_alter_add_edge_clauses_ddl(graph, &add_edge_clauses);
        if !add_edge.is_empty() {
            after_statements.push(add_edge);
        }
        attach_graph_statements(revision, before_statements, after_statements, target);
        revision.graph_mode = Some(GraphSyncMode::InPlace);
    }
    Ok(())
}

/// Attaches synthesized graph statements without inheriting a user raw step's `is_raw` marker.
///
/// Graph synchronization statements must stay resume-idempotent even when the revision
/// contains raw steps, so they are inserted into dedicated non-raw steps at the revision
/// boundaries instead of a raw step that happens to be first or last.
fn attach_graph_statements(
    revision: &mut PlannedRevision,
    before: Vec<String>,
    after: Vec<String>,
    target: EngineTarget,
) {
    let before_valid =
        validate_declarative_step(DeclarativeStepKind::PropertyGraphSync, &before, target);
    let after_valid =
        validate_declarative_step(DeclarativeStepKind::PropertyGraphSync, &after, target);
    if !before.is_empty() {
        match revision.steps.first_mut() {
            Some(first) if !first.is_raw => {
                if !before_valid {
                    first.safety = StepSafety::Destructive;
                }
                for (offset, stmt) in before.into_iter().enumerate() {
                    first.statements.insert(offset, stmt);
                }
            }
            _ => {
                let safety = if !before_valid {
                    StepSafety::Destructive
                } else {
                    revision
                        .steps
                        .first()
                        .map(|step| step.safety)
                        .unwrap_or(StepSafety::Safe)
                };
                revision.steps.insert(
                    0,
                    PlannedStep {
                        step_index: 0,
                        description: "property graph synchronization (before)".to_string(),
                        safety,
                        statements: before,
                        warnings: Vec::new(),
                        unsupported: Vec::new(),
                        is_raw: false,
                    },
                );
            }
        }
    }
    if !after.is_empty() {
        match revision.steps.last_mut() {
            Some(last) if !last.is_raw => {
                if !after_valid {
                    last.safety = StepSafety::Destructive;
                }
                last.statements.extend(after);
            }
            _ => {
                let safety = if !after_valid {
                    StepSafety::Destructive
                } else {
                    revision
                        .steps
                        .last()
                        .map(|step| step.safety)
                        .unwrap_or(StepSafety::Safe)
                };
                revision.steps.push(PlannedStep {
                    step_index: revision.steps.len(),
                    description: "property graph synchronization (after)".to_string(),
                    safety,
                    statements: after,
                    warnings: Vec::new(),
                    unsupported: Vec::new(),
                    is_raw: false,
                });
            }
        }
    }
    for (idx, step) in revision.steps.iter_mut().enumerate() {
        step.step_index = idx;
    }
}

/// Returns the default database name used by drivers when no database is named in a URI or profile.
pub fn default_database_for_target(target: EngineTarget) -> Option<&'static str> {
    match target {
        EngineTarget::PostgresPgq | EngineTarget::Age => Some("postgres"),
        EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise => Some("neo4j"),
        EngineTarget::Memgraph => Some("memgraph"),
        EngineTarget::FalkorDb => Some(crate::DEFAULT_FALKORDB_GRAPH),
        EngineTarget::DuckPgq => None,
    }
}

/// Canonical `(graph_name, database)` target identity bound into plan compilation and hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetIdentity {
    /// Optional target graph name (used by PG19 SQL/PGQ, AGE, and FalkorDB).
    pub graph_name: Option<String>,
    /// Canonical database identity bound into `plan_hash`.
    pub database: Option<String>,
}

/// Resolves `(graph_name, database)` from engine target and explicit overrides when no URI is available.
pub fn resolve_target_identity_for_engine(
    target: EngineTarget,
    database: Option<&str>,
    graph_name: Option<&str>,
) -> TargetIdentity {
    let clean_db = database
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let clean_graph = graph_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if target == EngineTarget::FalkorDb {
        let default_fk = default_database_for_target(target);
        let non_default_db = clean_db.filter(|db| Some(db.as_str()) != default_fk);
        let effective_graph = clean_graph.or(non_default_db);
        let effective_db = effective_graph
            .clone()
            .or_else(|| default_fk.map(str::to_string));
        return TargetIdentity {
            graph_name: effective_graph,
            database: effective_db,
        };
    }
    let effective_db = clean_db.or_else(|| default_database_for_target(target).map(str::to_string));
    TargetIdentity {
        graph_name: clean_graph,
        database: effective_db,
    }
}

/// Derives the canonical hashed database identity shared by offline `plan` and online `plan`/`apply`.
pub fn resolve_plan_database(
    target: EngineTarget,
    database: Option<&str>,
    graph_name: Option<&str>,
) -> Option<String> {
    resolve_target_identity_for_engine(target, database, graph_name).database
}

/// Computes a deterministic SHA-256 digest binding direction, engine, revisions, graph, and database.
pub fn compute_plan_hash(
    direction: MigrationDirection,
    engine: EngineTarget,
    from_revision: Option<&str>,
    to_revision: Option<&str>,
    graph_name: Option<&str>,
    database: Option<&str>,
    revisions: &[PlannedRevision],
) -> String {
    let payload = serde_json::json!({
        "direction": direction.as_str(),
        "engine": engine.as_str(),
        "from_revision": from_revision,
        "to_revision": to_revision,
        "graph_name": graph_name,
        "database": database,
        "revisions": revisions.iter().map(|r| serde_json::json!({
            "id": r.id,
            "checksum": r.checksum,
            "steps": r.steps.iter().map(|s| serde_json::json!({
                "step_index": s.step_index,
                "safety": s.safety.as_str(),
                "statements": s.statements,
            })).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
    });
    let bytes = serde_json::to_vec(&payload).unwrap_or_default();
    sha256_prefixed(&bytes)
}

/// Compiles an upgrade or downgrade [`MigrationPlan`] from `from_revision` to `to_revision`.
///
/// - For `Upgrade`: `from_revision` (`None` = empty DB) advances up to `to_revision` (`None` = head).
/// - For `Downgrade`: `from_revision` (current applied head) rolls back down to `to_revision`
///   (`None` = `"base"`, rolling back all applied revisions; `Some(rev)` = roll back until `rev` is head).
pub fn compile_plan(
    chain: &MigrationChain,
    direction: MigrationDirection,
    from_revision: Option<&str>,
    to_revision: Option<&str>,
    engine: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<MigrationPlan> {
    compile_plan_with_states(chain, direction, from_revision, to_revision, engine, opts)
        .map(|(plan, _)| plan)
}

/// Compiles a plan and also returns the per-revision graph clause maps used to plan it.
#[cfg(test)]
pub(crate) fn compile_plan_with_graph_states(
    chain: &MigrationChain,
    direction: MigrationDirection,
    from_revision: Option<&str>,
    to_revision: Option<&str>,
    engine: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<(MigrationPlan, Vec<RevisionGraphState>)> {
    compile_plan_with_states(chain, direction, from_revision, to_revision, engine, opts)
}

fn compile_plan_with_states(
    chain: &MigrationChain,
    direction: MigrationDirection,
    from_revision: Option<&str>,
    to_revision: Option<&str>,
    engine: EngineTarget,
    opts: &CompileMigrationOptions,
) -> Result<(MigrationPlan, Vec<RevisionGraphState>)> {
    let _span = tracing::info_span!(
        "compile_plan",
        direction = %direction,
        engine = %engine,
        from = from_revision.unwrap_or("base"),
        to = to_revision.unwrap_or("head"),
    )
    .entered();

    let identity = resolve_target_identity_for_engine(
        engine,
        opts.database.as_deref(),
        opts.graph_name.as_deref(),
    );
    let mut effective_opts = opts.clone();
    effective_opts.graph_name = identity.graph_name.clone();
    effective_opts.database = identity.database.clone();
    let opts = &effective_opts;

    let mut state = SchemaState::default();
    let from_state: SchemaState;
    let mut planned_revisions = Vec::new();
    let mut graph_states = Vec::new();
    let resolved_to: Option<String>;

    match direction {
        MigrationDirection::Upgrade => {
            let start_idx = match from_revision {
                None => 0,
                Some(from_id) => {
                    let idx = chain.index_of(from_id).ok_or_else(|| {
                        Error::MigrationError(format!(
                            "Applied revision '{from_id}' is not present in migrations directory"
                        ))
                    })?;
                    for rev in &chain.revisions[..=idx] {
                        for step in &rev.revision.upgrade {
                            state.apply_step(step);
                        }
                    }
                    idx + 1
                }
            };

            let end_inclusive = match to_revision {
                None => {
                    if chain.revisions.is_empty() {
                        resolved_to = from_revision.map(str::to_string);
                        return finalize_plan(
                            direction,
                            engine,
                            from_revision.map(str::to_string),
                            resolved_to,
                            planned_revisions,
                            opts,
                            identity,
                        )
                        .map(|plan| (plan, Vec::new()));
                    }
                    chain.revisions.len() - 1
                }
                Some(to_id) => chain.index_of(to_id).ok_or_else(|| {
                    Error::MigrationError(format!("Target revision '{to_id}' does not exist"))
                })?,
            };

            if start_idx > end_inclusive + 1 {
                return Err(Error::MigrationError(format!(
                    "Target revision '{}' is behind current revision '{}'; use downgrade instead",
                    to_revision.unwrap_or("base"),
                    from_revision.unwrap_or("base")
                )));
            }

            from_state = state.clone();
            if start_idx <= end_inclusive {
                for rev in &chain.revisions[start_idx..=end_inclusive] {
                    planned_revisions.push(compile_revision_with_graph(
                        rev,
                        MigrationDirection::Upgrade,
                        &mut state,
                        engine,
                        opts,
                        &mut graph_states,
                    )?);
                }
                resolved_to = Some(chain.revisions[end_inclusive].revision.id.clone());
            } else {
                resolved_to = from_revision.map(str::to_string);
            }
        }
        MigrationDirection::Downgrade => {
            if let Some(to_id) = to_revision
                && !to_id.eq_ignore_ascii_case("base")
                && chain.index_of(to_id).is_none()
            {
                return Err(Error::MigrationError(format!(
                    "Target revision '{to_id}' does not exist"
                )));
            }
            let Some(from_id) = from_revision else {
                resolved_to = None;
                return finalize_plan(
                    direction,
                    engine,
                    None,
                    resolved_to,
                    Vec::new(),
                    opts,
                    identity,
                )
                .map(|plan| (plan, Vec::new()));
            };
            let current_idx = chain.index_of(from_id).ok_or_else(|| {
                Error::MigrationError(format!(
                    "Applied revision '{from_id}' is not present in migrations directory"
                ))
            })?;

            // Build cumulative state up through `current_idx`.
            for rev in &chain.revisions[..=current_idx] {
                for step in &rev.revision.upgrade {
                    state.apply_step(step);
                }
            }
            from_state = state.clone();

            let target_keep_idx: Option<usize> = match to_revision {
                None | Some("base") => None,
                Some(to_id) => {
                    let idx = chain.index_of(to_id).ok_or_else(|| {
                        Error::MigrationError(format!("Target revision '{to_id}' does not exist"))
                    })?;
                    if idx > current_idx {
                        return Err(Error::MigrationError(format!(
                            "Target revision '{to_id}' is ahead of current revision '{from_id}'; use upgrade instead"
                        )));
                    }
                    Some(idx)
                }
            };

            let stop_after = match target_keep_idx {
                None => 0,
                Some(idx) => idx + 1,
            };

            if stop_after <= current_idx {
                for rev in chain.revisions[stop_after..=current_idx].iter().rev() {
                    if !rev.revision.upgrade.is_empty() && rev.revision.downgrade.is_empty() {
                        return Err(Error::MigrationError(format!(
                            "Revision '{}' cannot be downgraded because it has no downgrade steps",
                            rev.revision.id
                        )));
                    }
                    planned_revisions.push(compile_revision_with_graph(
                        rev,
                        MigrationDirection::Downgrade,
                        &mut state,
                        engine,
                        opts,
                        &mut graph_states,
                    )?);
                }
            }
            resolved_to = target_keep_idx.map(|idx| chain.revisions[idx].revision.id.clone());
        }
    }

    apply_graph_sync(&mut planned_revisions, &graph_states, engine, opts)?;

    let mut plan = finalize_plan(
        direction,
        engine,
        from_revision.map(str::to_string),
        resolved_to,
        planned_revisions,
        opts,
        identity,
    )?;

    let has_in_place = plan
        .revisions
        .iter()
        .any(|rev| rev.graph_mode == Some(GraphSyncMode::InPlace));
    if has_in_place && let Some(graph) = plan.graph_name.as_deref() {
        let repair_clauses = graph_clauses(&from_state);
        if !repair_clauses.vertices.is_empty() {
            let vertex_clauses: Vec<String> = repair_clauses.vertices.values().cloned().collect();
            let edge_clauses: Vec<String> = repair_clauses.edges.values().cloned().collect();
            plan.graph_repair_ddl = vec![
                emit_pgq_drop_property_graph_ddl(graph)?,
                emit_pgq_property_graph_ddl_from_clauses(graph, &vertex_clauses, &edge_clauses),
            ];
            if !validate_declarative_step(
                DeclarativeStepKind::PropertyGraphSync,
                &plan.graph_repair_ddl,
                engine,
            ) {
                plan.has_destructive = true;
                plan.max_safety = StepSafety::Destructive;
            }
        }
    }

    Ok((plan, graph_states))
}

/// Re-classifies raw migration steps after learning PostgreSQL/AGE `standard_conforming_strings`.
///
/// Offline compilation uses PostgreSQL's default `standard_conforming_strings = on`.
/// When a connected PostgreSQL or Apache AGE session reports `scs = off`, backslash
/// escapes inside `'...'` literals can change quote parity; every raw step is
/// re-lexed and re-classified with `scs = false` before guardrails or execution run.
pub fn reclassify_plan_for_scs(
    plan: &mut MigrationPlan,
    chain: &MigrationChain,
    direction: MigrationDirection,
    standard_conforming_strings: bool,
    opts: &CompileMigrationOptions,
) -> Result<()> {
    if standard_conforming_strings
        || !matches!(plan.engine, EngineTarget::PostgresPgq | EngineTarget::Age)
    {
        return Ok(());
    }
    let scs_cfg = dialect_config_for_engine_target(plan.engine, false);
    let protect_empty_fallback =
        opts.protected && !opts.allow_destructive && opts.allowed_destructive_steps.is_empty();
    let mut changed = false;

    for rev in &mut plan.revisions {
        let loaded = chain.get(&rev.id);
        let orig_steps = loaded.map(|l| match direction {
            MigrationDirection::Upgrade => &l.revision.upgrade,
            MigrationDirection::Downgrade => &l.revision.downgrade,
        });
        let mut raw_iter = orig_steps
            .map(|steps| {
                steps
                    .iter()
                    .filter(|s| {
                        matches!(s, MigrationStep::Raw { .. } | MigrationStep::RawFile { .. })
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
            .into_iter();

        for step in &mut rev.steps {
            if !step.is_raw {
                continue;
            }
            let orig = raw_iter.next();
            let (label, orig_text, is_single_body) = match orig {
                Some(MigrationStep::Raw {
                    dialect,
                    statement,
                    statements: orig_stmts,
                    statements_by_dialect,
                    ..
                }) => (
                    dialect.as_deref(),
                    statement.as_deref(),
                    statement.is_some()
                        && orig_stmts.is_empty()
                        && statements_by_dialect.is_empty(),
                ),
                Some(MigrationStep::RawFile { dialect, path, .. }) => (
                    dialect.as_deref(),
                    loaded.and_then(|l| l.raw_files.get(path).map(String::as_str)),
                    true,
                ),
                _ => (None, None, false),
            };
            let mut is_destructive = step.safety == StepSafety::Destructive;
            if let Some(text) = orig_text {
                if raw_body_safety_is_destructive(text, plan.engine, label, false) {
                    is_destructive = true;
                }
                let stripped = text.strip_prefix('\u{feff}').unwrap_or(text);
                match split_raw_statements_with_config(stripped, scs_cfg) {
                    Ok(new_stmts) => {
                        if is_single_body && new_stmts != step.statements {
                            step.statements = new_stmts;
                            changed = true;
                        }
                    }
                    Err(err) => {
                        if is_destructive && protect_empty_fallback {
                            if !step.statements.is_empty() {
                                step.statements.clear();
                                changed = true;
                            }
                        } else {
                            return Err(err);
                        }
                    }
                }
            }
            if !is_destructive
                && raw_statements_look_destructive_for_target(
                    &step.statements,
                    plan.engine,
                    label,
                    false,
                )
            {
                is_destructive = true;
            }
            if is_destructive && step.safety != StepSafety::Destructive {
                step.safety = StepSafety::Destructive;
                changed = true;
            }
        }
    }

    if changed {
        let mut max_safety = StepSafety::Safe;
        let mut has_destructive = false;
        for rev in &plan.revisions {
            for step in &rev.steps {
                if step.safety > max_safety {
                    max_safety = step.safety;
                }
                if step.safety == StepSafety::Destructive {
                    has_destructive = true;
                }
            }
        }
        plan.max_safety = max_safety;
        plan.has_destructive = has_destructive;
        plan.plan_hash = compute_plan_hash(
            direction,
            plan.engine,
            plan.from_revision.as_deref(),
            plan.to_revision.as_deref(),
            plan.graph_name.as_deref(),
            plan.database.as_deref(),
            &plan.revisions,
        );
    }

    Ok(())
}

fn finalize_plan(
    direction: MigrationDirection,
    engine: EngineTarget,
    from_revision: Option<String>,
    to_revision: Option<String>,
    revisions: Vec<PlannedRevision>,
    opts: &CompileMigrationOptions,
    identity: TargetIdentity,
) -> Result<MigrationPlan> {
    let mut max_safety = StepSafety::Safe;
    let mut has_destructive = false;
    let mut has_unsupported = false;

    for rev in &revisions {
        for step in &rev.steps {
            if step.safety > max_safety {
                max_safety = step.safety;
            }
            if step.safety == StepSafety::Destructive {
                has_destructive = true;
            }
            if !step.unsupported.is_empty() {
                has_unsupported = true;
            }
        }
    }

    let plan_hash = compute_plan_hash(
        direction,
        engine,
        from_revision.as_deref(),
        to_revision.as_deref(),
        identity.graph_name.as_deref(),
        identity.database.as_deref(),
        &revisions,
    );
    tracing::debug!(
        revisions = revisions.len(),
        plan_hash = %plan_hash,
        "Compiled migration plan"
    );
    Ok(MigrationPlan {
        direction,
        engine,
        from_revision,
        to_revision,
        revisions,
        max_safety,
        has_destructive,
        has_unsupported,
        allow_destructive: opts.allow_destructive,
        allow_unsupported: opts.allow_unsupported,
        graph_name: identity.graph_name,
        database: identity.database,
        graph_repair_ddl: Vec::new(),
        plan_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::ErrorCode;
    use crate::migrations::{
        FullTextStepSpec, MigrationRevision, NodeStepSpec, PropertyStepSpec, RelationshipStepSpec,
        load_migrations_dir,
    };
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn make_tempdir() -> TestTempDir {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("voyager-compiler-test-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        TestTempDir(dir)
    }

    fn seeded_state_for_ddl() -> SchemaState {
        let mut state = SchemaState::default();
        let node = NodeStepSpec::new("Account")
            .with_labels(vec!["Account".to_string()])
            .with_primary_key(Some("id".to_string()))
            .with_properties(BTreeMap::from([
                (
                    "id".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_nullable(false)
                        .with_primary_key(true)
                        .with_unique(true),
                ),
                (
                    "email".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_nullable(false)
                        .with_unique(true)
                        .with_indexed(true)
                        .with_type_constraint(true),
                ),
                (
                    "bio".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_indexed(true)
                        .with_index_type("TEXT"),
                ),
                (
                    "loc".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("POINT")
                        .with_indexed(true)
                        .with_index_type("POINT"),
                ),
                (
                    "emb".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("LIST<FLOAT>")
                        .with_indexed(true)
                        .with_index_type("VECTOR"),
                ),
            ]))
            .with_fulltext_indexes(vec![FullTextStepSpec::new(
                "acc_bio_ft",
                vec!["bio".to_string()],
            )]);
        state.apply_step(&MigrationStep::CreateNode(node));

        let rel = RelationshipStepSpec::new("FOLLOWS")
            .with_type_name("FOLLOWS")
            .with_endpoints(vec!["Account".to_string()], vec!["Account".to_string()])
            .with_properties(BTreeMap::from([
                (
                    "weight".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("FLOAT")
                        .with_nullable(false)
                        .with_unique(true)
                        .with_indexed(true)
                        .with_type_constraint(true),
                ),
                (
                    "note".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_indexed(true)
                        .with_index_type("TEXT"),
                ),
            ]))
            .with_fulltext_indexes(vec![FullTextStepSpec::new(
                "follows_note_ft",
                vec!["note".to_string()],
            )]);
        state.apply_step(&MigrationStep::CreateRelationship(rel));
        state
    }

    #[test]
    fn declarative_emitter_kinds_are_pinned_across_all_engines() {
        let all_engines = [
            EngineTarget::Neo4jCommunity,
            EngineTarget::Neo4jEnterprise,
            EngineTarget::Memgraph,
            EngineTarget::FalkorDb,
            EngineTarget::PostgresPgq,
            EngineTarget::DuckPgq,
            EngineTarget::Age,
        ];

        let opts = CompileMigrationOptions::default()
            .with_allow_unsupported(true)
            .with_graph_name(Some("g_test".to_string()));
        let base_state = seeded_state_for_ddl();
        let empty_files = BTreeMap::new();

        let node_spec = NodeStepSpec::new("User")
            .with_labels(vec!["User".to_string()])
            .with_primary_key(Some("id".to_string()))
            .with_properties(BTreeMap::from([
                (
                    "id".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_nullable(false)
                        .with_primary_key(true)
                        .with_unique(true),
                ),
                (
                    "handle".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_nullable(false)
                        .with_unique(true)
                        .with_indexed(true)
                        .with_type_constraint(true),
                ),
                (
                    "bio".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_indexed(true)
                        .with_index_type("TEXT"),
                ),
                (
                    "emb".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("LIST<FLOAT>")
                        .with_indexed(true)
                        .with_index_type("VECTOR"),
                ),
            ]))
            .with_fulltext_indexes(vec![FullTextStepSpec::new(
                "user_bio_ft",
                vec!["bio".to_string()],
            )]);

        let rel_spec = RelationshipStepSpec::new("KNOWS")
            .with_type_name("KNOWS")
            .with_endpoints(vec!["User".to_string()], vec!["User".to_string()])
            .with_properties(BTreeMap::from([
                (
                    "since".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("INTEGER")
                        .with_nullable(false)
                        .with_unique(true)
                        .with_indexed(true)
                        .with_type_constraint(true),
                ),
                (
                    "summary".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_indexed(true)
                        .with_index_type("TEXT"),
                ),
            ]))
            .with_fulltext_indexes(vec![FullTextStepSpec::new(
                "knows_sum_ft",
                vec!["summary".to_string()],
            )]);

        let plain_sql_node = NodeStepSpec::new("PlainUser")
            .with_labels(vec!["PlainUser".to_string()])
            .with_primary_key(Some("id".to_string()))
            .with_properties(BTreeMap::from([
                (
                    "id".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_nullable(false)
                        .with_primary_key(true),
                ),
                (
                    "email".to_string(),
                    PropertyStepSpec::new()
                        .with_type_name("STRING")
                        .with_unique(true),
                ),
            ]));

        let mut representative_steps: Vec<MigrationStep> = vec![
            MigrationStep::CreateNode(plain_sql_node),
            MigrationStep::CreateNode(node_spec.clone()),
            MigrationStep::CreateRelationship(rel_spec.clone()),
            MigrationStep::DropNode(NodeStepSpec::new("Account")),
            MigrationStep::DropRelationship(RelationshipStepSpec::new("FOLLOWS")),
            MigrationStep::AddProperty {
                entity: EntityKind::Node,
                label_or_type: "Account".to_string(),
                property: "nickname".to_string(),
                spec: PropertyStepSpec::new()
                    .with_type_name("STRING")
                    .with_nullable(false)
                    .with_unique(true)
                    .with_indexed(true)
                    .with_type_constraint(true),
            },
            MigrationStep::AddProperty {
                entity: EntityKind::Node,
                label_or_type: "Account".to_string(),
                property: "ext_pk".to_string(),
                spec: PropertyStepSpec::new()
                    .with_type_name("STRING")
                    .with_primary_key(true),
            },
            MigrationStep::AddProperty {
                entity: EntityKind::Node,
                label_or_type: "Account".to_string(),
                property: "notes_fts".to_string(),
                spec: PropertyStepSpec::new()
                    .with_type_name("STRING")
                    .with_indexed(true)
                    .with_index_type("FULLTEXT"),
            },
            MigrationStep::AddProperty {
                entity: EntityKind::Relationship,
                label_or_type: "FOLLOWS".to_string(),
                property: "tag".to_string(),
                spec: PropertyStepSpec::new()
                    .with_type_name("STRING")
                    .with_nullable(false)
                    .with_unique(true)
                    .with_indexed(true)
                    .with_type_constraint(true),
            },
            MigrationStep::DropProperty {
                entity: EntityKind::Node,
                label_or_type: "Account".to_string(),
                property: "email".to_string(),
            },
            MigrationStep::DropProperty {
                entity: EntityKind::Relationship,
                label_or_type: "FOLLOWS".to_string(),
                property: "weight".to_string(),
            },
        ];

        for entity in [EntityKind::Node, EntityKind::Relationship] {
            let label = match entity {
                EntityKind::Node => "Account",
                EntityKind::Relationship => "FOLLOWS",
            };
            for constraint_kind in [
                ConstraintKind::Unique,
                ConstraintKind::Exists,
                ConstraintKind::Key,
                ConstraintKind::Type,
            ] {
                let prop = match (entity, constraint_kind) {
                    (EntityKind::Node, ConstraintKind::Unique) => "bio",
                    (EntityKind::Node, _) => "email",
                    (EntityKind::Relationship, ConstraintKind::Unique) => "note",
                    (EntityKind::Relationship, _) => "weight",
                };
                representative_steps.push(MigrationStep::AddConstraint {
                    entity,
                    label_or_type: label.to_string(),
                    properties: vec![prop.to_string()],
                    constraint_kind,
                    property_type: (constraint_kind == ConstraintKind::Type)
                        .then(|| "STRING".to_string()),
                    name: Some(format!("c_{label}_{constraint_kind:?}")),
                });
                representative_steps.push(MigrationStep::DropConstraint {
                    entity,
                    label_or_type: label.to_string(),
                    properties: vec![prop.to_string()],
                    constraint_kind,
                    name: Some(format!("c_{label}_{constraint_kind:?}")),
                });
            }
            for idx_type in ["BTREE", "TEXT", "POINT", "VECTOR", "FULLTEXT"] {
                representative_steps.push(MigrationStep::AddIndex {
                    entity,
                    labels_or_types: vec![label.to_string()],
                    properties: vec!["bio".to_string()],
                    index_type: idx_type.to_string(),
                    name: Some(format!("idx_{label}_{idx_type}")),
                    options: None,
                });
                representative_steps.push(MigrationStep::DropIndex {
                    entity,
                    labels_or_types: vec![label.to_string()],
                    properties: vec!["bio".to_string()],
                    index_type: idx_type.to_string(),
                    name: Some(format!("idx_{label}_{idx_type}")),
                });
            }
        }

        let mut observed: BTreeMap<DeclarativeStepKind, BTreeSet<DeclarativeStatementKind>> =
            BTreeMap::new();

        for &engine in &all_engines {
            for step in &representative_steps {
                let before_snapshot = EntitySnapshot::capture(&base_state, step);
                let mut state_after = base_state.clone();
                state_after.apply_step(step);
                let step_kind = DeclarativeStepKind::from_step(step).unwrap();
                let compiled = match compile_single_step(
                    0,
                    step,
                    &empty_files,
                    &before_snapshot,
                    &state_after,
                    engine,
                    &opts,
                ) {
                    Ok(compiled) => compiled,
                    Err(Error::UnsupportedFeature { .. } | Error::UnsupportedDialect { .. }) => {
                        continue;
                    }
                    Err(other) => {
                        panic!("unexpected compile error on {engine:?} / {step_kind:?}: {other}")
                    }
                };
                for stmt in &compiled.statements {
                    let classified = classify_declarative_statement(stmt, engine);
                    let stmt_kind = classified.unwrap_or_else(|| {
                        panic!(
                            "unclassified declarative statement for {engine:?} / {step_kind:?}: {stmt}"
                        )
                    });
                    observed.entry(step_kind).or_default().insert(stmt_kind);
                }
            }
        }

        // Cover PropertyGraphSync statements emitted for PostgresPgq (rebuild, alter, drop).
        let clauses = graph_clauses(&base_state);
        let v_clauses: Vec<String> = clauses.vertices.values().cloned().collect();
        let e_clauses: Vec<String> = clauses.edges.values().cloned().collect();
        let graph_sync_samples = [
            (
                EngineTarget::PostgresPgq,
                emit_pgq_property_graph_ddl_from_clauses("g_test", &v_clauses, &e_clauses),
            ),
            (
                EngineTarget::PostgresPgq,
                emit_pgq_drop_property_graph_ddl("g_test").unwrap(),
            ),
            (
                EngineTarget::PostgresPgq,
                emit_pgq_alter_add_vertex_clauses_ddl("g_test", &v_clauses),
            ),
            (
                EngineTarget::PostgresPgq,
                emit_pgq_alter_add_edge_clauses_ddl("g_test", &e_clauses),
            ),
            (
                EngineTarget::PostgresPgq,
                emit_pgq_alter_drop_vertex_tables_ddl("g_test", &["Account".to_string()]).unwrap(),
            ),
            (
                EngineTarget::PostgresPgq,
                emit_pgq_alter_drop_edge_tables_ddl("g_test", &["FOLLOWS".to_string()]).unwrap(),
            ),
        ];
        for (engine, stmt) in graph_sync_samples {
            let stmt_kind = classify_declarative_statement(&stmt, engine).unwrap_or_else(|| {
                panic!("unclassified PropertyGraphSync statement for {engine:?}: {stmt}")
            });
            observed
                .entry(DeclarativeStepKind::PropertyGraphSync)
                .or_default()
                .insert(stmt_kind);
        }

        let all_step_kinds = [
            DeclarativeStepKind::CreateNode,
            DeclarativeStepKind::DropNode,
            DeclarativeStepKind::CreateRelationship,
            DeclarativeStepKind::DropRelationship,
            DeclarativeStepKind::AddProperty,
            DeclarativeStepKind::DropProperty,
            DeclarativeStepKind::AddConstraint,
            DeclarativeStepKind::DropConstraint,
            DeclarativeStepKind::AddIndex,
            DeclarativeStepKind::DropIndex,
            DeclarativeStepKind::PropertyGraphSync,
        ];
        let mut expected: BTreeMap<DeclarativeStepKind, BTreeSet<DeclarativeStatementKind>> =
            BTreeMap::new();
        for kind in all_step_kinds {
            expected.insert(kind, allowed_kinds_for_step(kind).iter().copied().collect());
        }
        assert_eq!(
            observed, expected,
            "generated emitter statement kinds drifted from allowed_kinds_for_step table"
        );
    }

    #[test]
    fn declarative_step_validation_rejects_mismatched_and_compound_statements() {
        assert!(!validate_declarative_step(
            DeclarativeStepKind::CreateNode,
            &["DROP TABLE \"User\"".to_string()],
            EngineTarget::PostgresPgq,
        ));
        assert!(!validate_declarative_step(
            DeclarativeStepKind::CreateNode,
            &["SELECT ag_catalog.drop_graph('g', true)".to_string()],
            EngineTarget::Age,
        ));
        assert!(!validate_declarative_step(
            DeclarativeStepKind::CreateNode,
            &["CREATE TABLE \"User\" (\"id\" TEXT); DROP TABLE \"Other\"".to_string()],
            EngineTarget::PostgresPgq,
        ));
        assert!(!validate_declarative_step(
            DeclarativeStepKind::AddProperty,
            &["DROP CONSTRAINT c_old IF EXISTS".to_string()],
            EngineTarget::Neo4jEnterprise,
        ));
        assert!(validate_declarative_step(
            DeclarativeStepKind::AddIndex,
            &["PRAGMA create_fts_index('User', 'id', 'bio', overwrite=1);".to_string()],
            EngineTarget::DuckPgq,
        ));
        assert!(!validate_declarative_step(
            DeclarativeStepKind::AddConstraint,
            &["PRAGMA create_fts_index('User', 'id', 'bio', overwrite=1);".to_string()],
            EngineTarget::DuckPgq,
        ));
        assert!(!validate_declarative_step(
            DeclarativeStepKind::AddIndex,
            &["PRAGMA create_fts_index('User', 'id', 'bio')".to_string()],
            EngineTarget::DuckPgq,
        ));
    }

    #[test]
    fn raw_migration_non_destructive_admin_statements_remain_caution() {
        let sql_caution = [
            "COMMENT ON TABLE \"Users\" IS 'account table';",
            "REFRESH MATERIALIZED VIEW CONCURRENTLY user_summary;",
            "REINDEX INDEX idx_users_email;",
            "VACUUM ANALYZE \"Users\";",
            "ANALYZE \"Users\";",
            "LOCK TABLE \"Users\" IN SHARE MODE;",
            "SET search_path TO public;",
            "CALL zz_refresh_stats();",
            "UPDATE users SET active = true;",
        ];
        for stmt in sql_caution {
            assert_eq!(
                statement_safety_for_migration(stmt, EngineTarget::PostgresPgq, Some("sql"), true),
                StepSafety::Caution,
                "SQL caution statement should not escalate: {stmt}"
            );
        }

        let cypher_caution = [
            "CALL db.awaitIndexes(300);",
            "CALL apoc.periodic.iterate('MATCH (n:User) RETURN n', 'RETURN count(n)', {batchSize: 100});",
            "MATCH (n:User) SET n.flag = true",
        ];
        for stmt in cypher_caution {
            assert_eq!(
                statement_safety_for_migration(
                    stmt,
                    EngineTarget::Neo4jEnterprise,
                    Some("cypher"),
                    true
                ),
                StepSafety::Caution,
                "Cypher caution statement should not escalate: {stmt}"
            );
        }

        let must_escalate = [
            (
                EngineTarget::PostgresPgq,
                Some("sql"),
                "'DR'\n'OP' TABLE users;",
            ),
            (
                EngineTarget::PostgresPgq,
                Some("sql"),
                "DO $$ BEGIN PERFORM 1; END $$;",
            ),
            (
                EngineTarget::PostgresPgq,
                Some("sql"),
                "EXECUTE 'SELECT 1';",
            ),
            (
                EngineTarget::PostgresPgq,
                Some("sql"),
                "UPDATE users SET active = NULL;",
            ),
            (
                EngineTarget::PostgresPgq,
                Some("sql"),
                "UPDATE users SET count = count + 1;",
            ),
            (
                EngineTarget::Age,
                Some("sql"),
                "SELECT ag_catalog.drop_graph('zz_g', true);",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                Some("cypher"),
                "MATCH (n:User) SET n.flag = null",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                Some("cypher"),
                "MATCH (n:User) SET n = {}",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                Some("cypher"),
                "CALL apoc.cypher.doIt('DET' + 'ACH DELETE n', {})",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                Some("cypher"),
                "CALL apoc.periodic.iterate('MATCH (n:User) RETURN n', 'DETACH DELETE n', {batchSize: 10})",
            ),
        ];
        for (target, label, stmt) in must_escalate {
            assert_eq!(
                statement_safety_for_migration(stmt, target, label, true),
                StepSafety::Destructive,
                "expected Destructive for {target:?}: {stmt}"
            );
        }
    }

    #[test]
    fn raw_step_allow_destructive_steps_approval_handles_digest_and_formats() {
        assert_eq!(
            parse_destructive_step_approval("rev:with:colons:12:abcdef012345").unwrap(),
            ("rev:with:colons", 12, "abcdef012345")
        );

        let tmp = make_tempdir();
        let dir = tmp.path();
        let raw_sql = "SELECT 1;\nUPDATE users SET name = NULL;\n";
        let rev1 = MigrationRevision::new("0001_rev").with_upgrade(vec![
            MigrationStep::Raw {
                dialect: Some("sql".to_string()),
                statement: Some(raw_sql.to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            },
            MigrationStep::Raw {
                dialect: Some("sql".to_string()),
                statement: Some("DELETE FROM users;".to_string()),
                statements: Vec::new(),
                statements_by_dialect: BTreeMap::new(),
                safety: None,
            },
        ]);
        let path1 = dir.join("0001_rev.json");
        std::fs::write(&path1, serde_json::to_string_pretty(&rev1).unwrap()).unwrap();
        let chain = load_migrations_dir(dir).unwrap();

        let base_plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &CompileMigrationOptions::default(),
        )
        .unwrap();
        let d0 = step_statements_digest(&base_plan.revisions[0].steps[0].statements);
        let d1 = step_statements_digest(&base_plan.revisions[0].steps[1].statements);
        assert_eq!(d0.len(), 12);
        assert_ne!(d0, d1);

        // Partial approval: step 0 approved, step 1 still blocks protected run.
        let partial_opts = CompileMigrationOptions::default()
            .with_protected(true)
            .with_allowed_destructive_steps(vec![format!("0001_rev:0:{d0}")]);
        let partial_plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &partial_opts,
        )
        .unwrap();
        let partial_err = check_plan_guardrails(&partial_plan, &partial_opts).unwrap_err();
        assert_eq!(partial_err.code(), ErrorCode::MigrationGuardrailBlocked);

        // Full per-step approval allows protected run.
        let full_opts = CompileMigrationOptions::default()
            .with_protected(true)
            .with_allowed_destructive_steps(vec![
                format!("0001_rev:0:{d0}"),
                format!("0001_rev:1:{d1}"),
            ]);
        let full_plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &full_opts,
        )
        .unwrap();
        check_plan_guardrails(&full_plan, &full_opts).unwrap();

        // Digest mismatch must fail cleanly.
        let bad_digest_opts = CompileMigrationOptions::default()
            .with_protected(true)
            .with_allowed_destructive_steps(vec![
                "0001_rev:0:000000000000".to_string(),
                format!("0001_rev:1:{d1}"),
            ]);
        let bad_digest_plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &bad_digest_opts,
        )
        .unwrap();
        let mismatch_err = check_plan_guardrails(&bad_digest_plan, &bad_digest_opts).unwrap_err();
        assert_eq!(mismatch_err.code(), ErrorCode::MigrationGuardrailBlocked);
        assert!(
            mismatch_err.to_string().contains("digest mismatch"),
            "{mismatch_err}"
        );

        // Malformed format fails with MigrationGuardrailBlocked.
        for bad in ["missingcolons", "0001_rev:abc:0123456789ab"] {
            let bad_opts = CompileMigrationOptions::default()
                .with_allowed_destructive_steps(vec![bad.to_string()]);
            let bad_plan = compile_plan(
                &chain,
                MigrationDirection::Upgrade,
                None,
                None,
                EngineTarget::PostgresPgq,
                &bad_opts,
            )
            .unwrap();
            assert_eq!(
                check_plan_guardrails(&bad_plan, &bad_opts)
                    .unwrap_err()
                    .code(),
                ErrorCode::MigrationGuardrailBlocked,
                "bad approval token {bad}"
            );
        }

        // Unknown step fails with MigrationGuardrailBlocked.
        let unknown_opts = CompileMigrationOptions::default()
            .with_allowed_destructive_steps(vec!["missing:0:0123456789ab".to_string()]);
        let unknown_plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &unknown_opts,
        )
        .unwrap();
        let unknown_err = check_plan_guardrails(&unknown_plan, &unknown_opts).unwrap_err();
        assert_eq!(unknown_err.code(), ErrorCode::MigrationGuardrailBlocked);
        assert!(
            unknown_err.to_string().contains("does not match any step"),
            "{unknown_err}"
        );
    }

    #[test]
    fn scs_off_reclassification_catches_backslash_escaped_quote_raw_sql() {
        let tmp = make_tempdir();
        let dir = tmp.path();
        // With scs=on this is two string literals joined with ||;
        // with scs=off the backslash escapes the closing quote, exposing drop_graph.
        let stmt = "SELECT 'a\\' || ' , ag_catalog.drop_graph($$zz_g$$, true) -- '";
        let rev = MigrationRevision::new("0001_scs").with_upgrade(vec![MigrationStep::Raw {
            dialect: Some("age".to_string()),
            statement: Some(stmt.to_string()),
            statements: Vec::new(),
            statements_by_dialect: BTreeMap::new(),
            safety: None,
        }]);
        std::fs::write(
            dir.join("0001_scs.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(dir).unwrap();
        let opts = CompileMigrationOptions::default().with_protected(true);
        let mut plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::Age,
            &opts,
        )
        .unwrap();
        let initial_hash = plan.plan_hash.clone();
        assert_eq!(plan.revisions[0].steps[0].safety, StepSafety::Caution);

        reclassify_plan_for_scs(&mut plan, &chain, MigrationDirection::Upgrade, false, &opts)
            .unwrap();
        assert_eq!(plan.revisions[0].steps[0].safety, StepSafety::Destructive);
        assert!(plan.has_destructive);
        assert_ne!(plan.plan_hash, initial_hash);
        assert_eq!(
            check_plan_guardrails(&plan, &opts).unwrap_err().code(),
            ErrorCode::MigrationGuardrailBlocked
        );
    }

    #[test]
    fn pg_and_age_string_quoters_reject_backslashes_in_ddl() {
        let pg_err = crate::emitters::ddl::pgq_add_unique_constraint_ddl(
            "User\\x",
            "uq_user_name",
            &["name"],
        )
        .unwrap_err();
        assert_eq!(pg_err.code(), ErrorCode::InvalidInput);

        let age_node = NodeSchema::new("Doc", vec!["Doc".to_string()]).with_fulltext_index(
            crate::schema::FullTextIndexConfig::new("doc_ft", vec!["body\\k".to_string()]),
        );
        assert_eq!(
            emit_node_index_ddl_with_graph(&age_node, "age", Some("g"))
                .unwrap_err()
                .code(),
            ErrorCode::InvalidInput
        );
    }

    #[test]
    fn migration_age_scanner_pins_quoted_uescape_and_concat_bodies() {
        let src = "SELECT * FROM \"CYPHER\"('g', $$ MATCH (n) RETURN n $$ || $$ RETURN 1 $$) AS (v agtype), \
                   U&\"cyph!0065r\" UESCAPE '!' ('g', $$ DROP TABLE t $$) AS (w agtype)";
        let tokens: Vec<Token> = Lexer::new(src, DialectConfig::SQL_POSTGRES)
            .non_trivia()
            .collect();
        let spans = age_cypher_body_spans_for_safety(&tokens, src);
        assert_eq!(spans.len(), 3);
        assert!(spans.iter().all(|(_, quoted)| *quoted));
    }

    #[test]
    fn raw_migration_combined_a5_carveouts_escalate_to_destructive() {
        // apoc.periodic.iterate alone or paired with pure READ clauses stays Caution.
        let safe_iterate = [
            "CALL apoc.periodic.iterate('MATCH (n:User) RETURN n', 'RETURN count(n)', {batchSize: 100})",
            "CALL apoc.periodic.iterate('MATCH (n:User) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches RETURN batches",
            "MATCH (n:User) CALL apoc.periodic.iterate('MATCH (m:User) RETURN m', 'RETURN 1', {batchSize: 100}) YIELD batches RETURN count(n)",
            "CALL db.awaitIndexes(300) CALL apoc.periodic.iterate('MATCH (n:User) RETURN n', 'RETURN 1', {batchSize: 100})",
        ];
        for stmt in safe_iterate {
            assert!(
                !crate::governance::classify_raw_migration_statement(
                    stmt,
                    GovernanceTarget::CypherNeo4j,
                ),
                "expected Caution for read-only iterate wrapper: {stmt}"
            );
            assert_eq!(
                statement_safety_for_migration(
                    stmt,
                    EngineTarget::Neo4jEnterprise,
                    Some("cypher"),
                    true,
                ),
                StepSafety::Caution,
                "expected Caution for {stmt}"
            );
        }

        // apoc.periodic.iterate combined with any non-read or destructive clause must be Destructive.
        let destructive_iterate = [
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n = {}",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n.p = null",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n += {p: null}",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) REMOVE n.p",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DELETE n",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) DETACH DELETE n",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches DROP CONSTRAINT c_old IF EXISTS",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches CREATE (n:Tmp)",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n.flag = true",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches CALL custom.mutate()",
            r"CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) \u0053ET n = {}",
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}); MATCH (n) SET n = {}",
        ];
        for stmt in destructive_iterate {
            assert!(
                crate::governance::classify_raw_migration_statement(
                    stmt,
                    GovernanceTarget::CypherNeo4j,
                ),
                "classify_raw_migration_statement must escalate: {stmt}"
            );
            assert_eq!(
                statement_safety_for_migration(
                    stmt,
                    EngineTarget::Neo4jEnterprise,
                    Some("cypher"),
                    true,
                ),
                StepSafety::Destructive,
                "statement_safety_for_migration must escalate: {stmt}"
            );
        }
        assert!(
            crate::governance::classify_decoded_cypher_migration_statement(
                "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'RETURN 1', {batchSize: 100}) YIELD batches MATCH (n) SET n = {}",
                GovernanceTarget::CypherNeo4j,
            )
        );

        // db.awaitIndexes combined with destructive clauses.
        for stmt in [
            "CALL db.awaitIndexes(300) MATCH (n) SET n = {}",
            "CALL db.awaitIndexes(300) MATCH (n) SET n.p = null",
            "CALL db.awaitIndexes(300) MATCH (n) SET n += {p: null}",
            "CALL db.awaitIndexes(300) MATCH (n) REMOVE n.p",
            "CALL db.awaitIndexes(300) MATCH (n) DELETE n",
            "CALL db.awaitIndexes(300) MATCH (n) DETACH DELETE n",
        ] {
            assert!(
                crate::governance::classify_raw_migration_statement(
                    stmt,
                    GovernanceTarget::CypherNeo4j,
                ),
                "expected Destructive for combined db.awaitIndexes: {stmt}"
            );
        }

        // All SQL A5 carve-outs combined with destructive statements or same-statement clauses.
        let sql_combined = [
            "COMMENT ON TABLE \"Users\" IS 'ok'; DROP TABLE \"Users\";",
            "COMMENT ON TABLE \"Users\" IS 'ok' UPDATE \"Users\" SET email = NULL",
            "REFRESH MATERIALIZED VIEW user_summary; DELETE FROM \"Users\";",
            "REFRESH MATERIALIZED VIEW user_summary UPDATE \"Users\" SET email = NULL",
            "REINDEX INDEX idx_users_email; TRUNCATE \"Users\";",
            "REINDEX INDEX idx_users_email UPDATE \"Users\" SET email = NULL",
            "VACUUM \"Users\"; UPDATE \"Users\" SET email = NULL;",
            "VACUUM \"Users\" UPDATE \"Users\" SET email = NULL",
            "ANALYZE \"Users\"; DROP TABLE \"Users\";",
            "ANALYZE \"Users\" UPDATE \"Users\" SET email = NULL",
            "LOCK TABLE \"Users\" IN SHARE MODE; DELETE FROM \"Users\";",
            "LOCK TABLE \"Users\" IN SHARE MODE UPDATE \"Users\" SET email = NULL",
            "SET search_path TO public; DROP TABLE \"Users\";",
            "SET search_path TO public UPDATE \"Users\" SET email = NULL",
            "CALL zz_refresh_stats(); UPDATE \"Users\" SET email = NULL;",
            "CALL zz_refresh_stats() UPDATE \"Users\" SET email = NULL",
        ];
        for stmt in sql_combined {
            assert!(
                crate::governance::classify_raw_migration_statement(
                    stmt,
                    GovernanceTarget::PostgresPgq {
                        standard_conforming_strings: true,
                    },
                ),
                "expected Destructive for combined SQL A5 statement: {stmt}"
            );
        }
    }

    #[test]
    fn declarative_classifier_rejects_trailing_tokens_and_forbidden_idents() {
        let rejected = [
            // SqlCreatePropertyGraph trailing tokens / invalid clauses
            (
                EngineTarget::PostgresPgq,
                "CREATE PROPERTY GRAPH g VERTEX TABLES (user_tbl LABEL User) DROP TABLE user_tbl;",
            ),
            (EngineTarget::PostgresPgq, "CREATE PROPERTY GRAPH g;"),
            // SqlAlterPropertyGraph trailing tokens and DROP inside ADD
            (
                EngineTarget::PostgresPgq,
                "ALTER PROPERTY GRAPH g ADD VERTEX TABLES (user_tbl LABEL User) EXTRA;",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER PROPERTY GRAPH g ADD VERTEX TABLES (user_tbl LABEL DROP);",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER PROPERTY GRAPH g DROP VERTEX TABLES (user_tbl) EXTRA;",
            ),
            // SqlAlterTableAddColumn / DropColumn / AddConstraint / DropConstraint / AlterColumn
            (
                EngineTarget::PostgresPgq,
                "ALTER TABLE \"user\" ADD COLUMN IF NOT EXISTS \"bio\" TEXT DEFAULT (SELECT 1);",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER TABLE \"user\" DROP COLUMN IF EXISTS \"bio\" EXTRA;",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER TABLE \"user\" ADD CONSTRAINT \"uq\" UNIQUE (\"bio\") EXTRA;",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER TABLE \"user\" DROP CONSTRAINT IF EXISTS \"uq\" EXTRA;",
            ),
            (
                EngineTarget::PostgresPgq,
                "ALTER TABLE \"user\" ALTER COLUMN \"bio\" TYPE TEXT USING bio::text;",
            ),
            // SqlCreateTable / SqlCreateIndex / SqlDrop* trailing tokens
            (
                EngineTarget::PostgresPgq,
                "CREATE TABLE IF NOT EXISTS \"user\" (\"id\" BIGINT) TABLESPACE pg_default;",
            ),
            (
                EngineTarget::PostgresPgq,
                "CREATE INDEX IF NOT EXISTS idx ON \"user\" (\"id\") WHERE id > 0;",
            ),
            (
                EngineTarget::PostgresPgq,
                "DROP TABLE IF EXISTS \"user\" CASCADE EXTRA;",
            ),
            (EngineTarget::PostgresPgq, "DROP INDEX IF EXISTS idx EXTRA;"),
            (
                EngineTarget::PostgresPgq,
                "DROP PROPERTY GRAPH IF EXISTS g CASCADE EXTRA;",
            ),
            // DuckDb FTS trailing tokens
            (
                EngineTarget::DuckPgq,
                "PRAGMA create_fts_index('user', 'id', 'bio', overwrite=1) EXTRA;",
            ),
            (
                EngineTarget::DuckPgq,
                "PRAGMA drop_fts_index('user') EXTRA;",
            ),
            // CypherCreateIndex / CypherCreateConstraint / CypherDrop* trailing tokens and : / . forbidden idents
            (
                EngineTarget::Neo4jEnterprise,
                "CREATE INDEX idx_u IF NOT EXISTS FOR (n:User) ON (n.id) EXTRA",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                "CREATE INDEX idx_u IF NOT EXISTS FOR (n:Match) ON (n.id)",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                "CREATE INDEX idx_u IF NOT EXISTS FOR (n:User) ON (n.Set)",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                "CREATE CONSTRAINT c_u IF NOT EXISTS FOR (n:User) REQUIRE n.id IS UNIQUE EXTRA",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                "DROP INDEX idx_u IF EXISTS EXTRA",
            ),
            (
                EngineTarget::Neo4jEnterprise,
                "DROP CONSTRAINT c_u IF EXISTS EXTRA",
            ),
            (EngineTarget::Memgraph, "CREATE INDEX ON :User(id) EXTRA;"),
            (
                EngineTarget::Memgraph,
                "CREATE CONSTRAINT ON (n:User) ASSERT n.id IS UNIQUE EXTRA;",
            ),
            (EngineTarget::Memgraph, "DROP INDEX ON :User(id) EXTRA;"),
            (
                EngineTarget::Memgraph,
                "DROP CONSTRAINT ON (n:User) ASSERT n.id IS UNIQUE EXTRA;",
            ),
            // FalkorDB constraints with disallowed characters or forbidden idents
            (
                EngineTarget::FalkorDb,
                "GRAPH.CONSTRAINT CREATE voyager_graph UNIQUE NODE $User PROPERTIES 1 id",
            ),
            (
                EngineTarget::FalkorDb,
                "GRAPH.CONSTRAINT DROP voyager_graph UNIQUE NODE User PROPERTIES 1 prop@1",
            ),
            (
                EngineTarget::FalkorDb,
                "GRAPH.CONSTRAINT CREATE voyager_graph UNIQUE NODE User PROPERTIES 1 prop[0]",
            ),
            (
                EngineTarget::FalkorDb,
                "CREATE INDEX FOR (n:User) ON (n.id) EXTRA",
            ),
            (
                EngineTarget::FalkorDb,
                "DROP INDEX FOR (n:User) ON (n.id) EXTRA",
            ),
        ];
        for (target, stmt) in rejected {
            assert_eq!(
                classify_declarative_statement(stmt, target),
                None,
                "expected None for malformed declarative statement on {target:?}: {stmt}"
            );
        }
    }

    #[test]
    fn scs_off_reclassification_replaces_single_body_statements() {
        let tmp = make_tempdir();
        let dir = tmp.path();
        let stmt = "SELECT 'a\\' ; SELECT 1 -- '";
        let rev = MigrationRevision::new("0001_scs_split").with_upgrade(vec![MigrationStep::Raw {
            dialect: Some("sql".to_string()),
            statement: Some(stmt.to_string()),
            statements: Vec::new(),
            statements_by_dialect: BTreeMap::new(),
            safety: None,
        }]);
        std::fs::write(
            dir.join("0001_scs_split.json"),
            serde_json::to_string_pretty(&rev).unwrap(),
        )
        .unwrap();
        let chain = load_migrations_dir(dir).unwrap();
        let opts = CompileMigrationOptions::default().with_protected(true);
        let mut plan = compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            EngineTarget::PostgresPgq,
            &opts,
        )
        .unwrap();
        let initial_hash = plan.plan_hash.clone();
        assert_eq!(plan.revisions[0].steps[0].statements.len(), 2);
        assert_eq!(plan.revisions[0].steps[0].safety, StepSafety::Caution);

        reclassify_plan_for_scs(&mut plan, &chain, MigrationDirection::Upgrade, false, &opts)
            .unwrap();
        assert_eq!(
            plan.revisions[0].steps[0].statements,
            vec![stmt.to_string()]
        );
        assert_eq!(plan.revisions[0].steps[0].safety, StepSafety::Caution);
        assert_ne!(plan.plan_hash, initial_hash);
    }
}
