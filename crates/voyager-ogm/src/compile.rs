//! Single typed query compilation entry point and target dialect selection.
//!
//! All query compilation callers—[`crate::QueryBuilder::compile`], Query Spec
#![cfg_attr(
    feature = "serde",
    doc = "compilation in [`crate::spec`], bulk ingestion in [`crate::bulk`], Python"
)]
#![cfg_attr(
    not(feature = "serde"),
    doc = "compilation (with the `serde` feature), bulk ingestion in [`crate::bulk`], Python"
)]
//! bindings, and the CLI—route through [`Dialect`] and [`compile`].

use std::fmt;
use std::str::FromStr;

use crate::ast::{AstNode, NodeHandle, PathMode, QueryAstArena};
use crate::builder::QueryBuilder;
use crate::emitters::{
    AgeEmitter, CypherEmitter, DEFAULT_AGE_GRAPH, IsoGqlEmitter, SqlPgqEmitter,
    unsupported_query_dialect_message,
};
use crate::error::{Error, Result};
use crate::optimizer::{AstOptimizer, OptimizationLevel, OptimizationReport, OptimizerRule};
use crate::schema_diff::EngineTarget;
use crate::visitor::{AstVisitor, CompiledQuery};

/// Default property graph name used by SQL:2023 PGQ and DuckPGQ when none is configured.
pub const DEFAULT_PGQ_GRAPH: &str = "graph_table";

/// Target query compilation dialect.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub enum Dialect {
    /// Standard openCypher (Neo4j, Memgraph).
    #[default]
    Cypher,
    /// Neo4j Cypher 25. Emitted `cypher_25` statements assume a Cypher-25-default
    /// database (Neo4j 2026.02+ new databases) and require Neo4j 2026.04 or later
    /// (`IS LABELED`). Callers targeting Cypher-5-default databases must prepend
    /// `CYPHER 25 `.
    Cypher25,
    /// FalkorDB openCypher subset (rejects `EXISTS { MATCH ... }` subqueries).
    FalkorDb,
    /// Apache AGE (PostgreSQL embedded Cypher) targeting a named graph.
    Age {
        /// Apache AGE graph name (defaults to [`DEFAULT_AGE_GRAPH`]).
        graph_name: String,
    },
    /// ISO/IEC 39075:2024 GQL.
    IsoGql,
    /// SQL:2023 Property Graph Queries (PostgreSQL).
    SqlPgq,
    /// DuckPGQ (DuckDB SQL/PGQ).
    ///
    /// Every variable-length quantifier other than `hops(1, 1)` is refused with
    /// `UNSUPPORTED_FEATURE`, including fixed-length `hops(n, n)` with `n > 1`
    /// that previously compiled: DuckPGQ's element pattern quantifiers omit the
    /// 0-hop self match and deduplicate reachable endpoints instead of
    /// returning one row per path; use explicit single-hop relationships or
    /// `hops(1, 1)`.
    DuckPgq,
}

impl Dialect {
    /// Constructs [`Dialect::Age`] targeting the given Apache AGE graph name.
    pub fn age(graph_name: impl Into<String>) -> Self {
        Self::Age {
            graph_name: graph_name.into(),
        }
    }

    /// Returns the canonical query dialect identifier used in diagnostics and APIs.
    pub fn canonical_name(&self) -> &'static str {
        match self {
            Self::Cypher => "cypher",
            Self::Cypher25 => "cypher_25",
            Self::FalkorDb => "falkordb",
            Self::Age { .. } => "age",
            Self::IsoGql => "iso_gql",
            Self::SqlPgq => "sql_pgq",
            Self::DuckPgq => "duck_pgq",
        }
    }

    /// Returns `true` when this dialect uses the openCypher emitter family
    /// (openCypher, Cypher 25 or FalkorDB).
    pub fn is_cypher_family(&self) -> bool {
        matches!(self, Self::Cypher | Self::Cypher25 | Self::FalkorDb)
    }

    /// Collects non-fatal dialect warnings for the given path search mode.
    ///
    /// Query-level warnings that also inspect the AST (a Cypher 25 unbounded
    /// `WALK`) are added by `warnings_for_query_path_modes`, which every
    /// compilation path uses.
    pub fn warnings_for_path_mode(&self, path_mode: Option<&str>) -> Vec<String> {
        let mut warnings = Vec::new();
        let Some(mode) = path_mode.filter(|m| !m.is_empty() && !m.eq_ignore_ascii_case("none"))
        else {
            return warnings;
        };
        match self {
            Self::Cypher | Self::FalkorDb => {
                warnings.push(format!(
                    "Dialect '{}' does not support explicit path search modes ('{mode}'). Cypher default traversal semantics (trail) will be used and the search mode keyword was omitted.",
                    self.canonical_name()
                ));
            }
            // Cypher 25 supports `acyclic`, `trail`, and bounded `walk`; only
            // `simple` (and unknown modes) lack a Cypher 25 keyword. Unbounded
            // `walk` is checked against the AST in `warnings_for_query_path_modes`.
            Self::Cypher25
                if !mode.eq_ignore_ascii_case("acyclic")
                    && !mode.eq_ignore_ascii_case("trail")
                    && !mode.eq_ignore_ascii_case("walk") =>
            {
                warnings.push(format!(
                    "Dialect '{}' does not support explicit path search modes ('{mode}'). Cypher default traversal semantics (trail) will be used and the search mode keyword was omitted.",
                    self.canonical_name()
                ));
            }
            _ => {}
        }
        warnings
    }
}

impl fmt::Display for Dialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.canonical_name())
    }
}

impl FromStr for Dialect {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        match trimmed.to_ascii_lowercase().as_str() {
            "cypher" | "opencypher" | "neo4j" | "memgraph" => Ok(Self::Cypher),
            "cypher_25" => Ok(Self::Cypher25),
            "falkordb" | "falkor" => Ok(Self::FalkorDb),
            "age" | "apache_age" | "postgres_age" => Ok(Self::Age {
                graph_name: DEFAULT_AGE_GRAPH.to_string(),
            }),
            "iso_gql" | "gql" => Ok(Self::IsoGql),
            "sql_pgq" | "pgq" | "sql" => Ok(Self::SqlPgq),
            "duckpgq" | "duck_pgq" => Ok(Self::DuckPgq),
            _ => Err(Error::UnsupportedDialect {
                dialect: trimmed.to_string(),
                feature: unsupported_query_dialect_message(trimmed),
            }),
        }
    }
}

/// Options controlling query compilation in [`compile`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[non_exhaustive]
pub struct CompileOptions {
    /// Optional graph name overriding the default for Apache AGE, SQL/PGQ, and DuckPGQ.
    ///
    /// When `None`, [`Dialect::Age`] uses its embedded graph name and
    /// [`Dialect::SqlPgq`] / [`Dialect::DuckPgq`] default to [`DEFAULT_PGQ_GRAPH`].
    pub graph_name: Option<String>,
    /// AST optimization level applied before emission.
    ///
    /// Defaults to [`OptimizationLevel::Standard`]. Pass [`OptimizationLevel::None`]
    /// to opt out of AST optimization.
    pub optimization_level: OptimizationLevel,
    /// Whether to build a human-readable [`OptimizationReport`] of applied rewrites.
    ///
    /// Defaults to `false` so the normal compilation path does not pay the report
    /// formatting cost; callers that need `--explain-optimizations` set it to `true`.
    pub collect_optimization_report: bool,
    /// Optimizer rules to switch off for this compilation.
    ///
    /// Defaults to an empty list. A disabled rule leaves the AST untouched and adds
    /// no [`OptimizationReport`] entry.
    #[cfg_attr(feature = "serde", serde(default))]
    pub disabled_rules: Vec<OptimizerRule>,
    /// Optional target database engine profile for engine-specific compile guards.
    ///
    /// Defaults to `None`, which keeps dialect emission byte-identical. When set to
    /// [`EngineTarget::Memgraph`] with [`Dialect::Cypher`], the compiler refuses a
    /// zoned time literal, a `localtime()` literal outside the accepted HH:MM:SS,
    /// three-fractional-digit, or six-fractional-digit shapes, and a duration outside
    /// the accepted day/hour/minute/second grammar with `UNSUPPORTED_FEATURE` because
    /// Memgraph rejects them at runtime. When set to [`EngineTarget::FalkorDb`] with
    /// a Cypher-family dialect, the compiler refuses a `UNION`/`UNION ALL` anywhere
    /// inside a `CALL { ... }` subquery with `UNSUPPORTED_FEATURE` unless
    /// `engine_version` names a fixed release (4.22.6 or later on the 4.x line, or
    /// a 6.x release, 6.0.0 <= v < 7.0.0); 5.x, 7.x or later, and an unknown or
    /// missing version fail closed. The guards walk the whole optimized AST
    /// iteratively and only refuse; they never change emitted text for a supported
    /// query.
    #[cfg_attr(feature = "serde", serde(default))]
    pub engine: Option<EngineTarget>,
    /// Server version of the target engine, when known.
    ///
    /// Used by version-gated engine guards such as [`EngineTarget::FalkorDb`].
    /// Leaving it `None` fails closed for those guards: a guarded construct is
    /// refused rather than emitted for a server whose version is unknown. Ignored
    /// by guards that do not depend on a server version.
    #[cfg_attr(feature = "serde", serde(default))]
    pub engine_version: Option<String>,
}

impl Default for CompileOptions {
    fn default() -> Self {
        Self {
            graph_name: None,
            optimization_level: OptimizationLevel::Standard,
            collect_optimization_report: false,
            disabled_rules: Vec::new(),
            engine: None,
            engine_version: None,
        }
    }
}

impl CompileOptions {
    /// Creates default compilation options (`OptimizationLevel::Standard`, no graph override).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets an explicit graph name override for Apache AGE, SQL/PGQ, and DuckPGQ.
    pub fn with_graph_name(mut self, graph_name: impl Into<String>) -> Self {
        self.graph_name = Some(graph_name.into());
        self
    }

    /// Sets the AST optimization level.
    pub fn with_optimization_level(mut self, level: OptimizationLevel) -> Self {
        self.optimization_level = level;
        self
    }

    /// Disables AST optimization (`OptimizationLevel::None`).
    pub fn without_optimization(mut self) -> Self {
        self.optimization_level = OptimizationLevel::None;
        self
    }

    /// Sets whether to build a human-readable [`OptimizationReport`] of applied rewrites.
    pub fn with_optimization_report(mut self, enabled: bool) -> Self {
        self.collect_optimization_report = enabled;
        self
    }

    /// Replaces the list of disabled optimizer rules.
    pub fn with_disabled_rules(mut self, rules: impl IntoIterator<Item = OptimizerRule>) -> Self {
        self.disabled_rules = rules.into_iter().collect();
        self
    }

    /// Disables one optimizer rule while keeping the others enabled.
    pub fn without_rule(mut self, rule: OptimizerRule) -> Self {
        if !self.disabled_rules.contains(&rule) {
            self.disabled_rules.push(rule);
        }
        self
    }

    /// Sets the target database engine profile for engine-specific compile guards.
    pub fn with_engine(mut self, engine: EngineTarget) -> Self {
        self.engine = Some(engine);
        self
    }

    /// Sets the target server version used by version-gated engine guards.
    pub fn with_engine_version(mut self, version: impl Into<String>) -> Self {
        self.engine_version = Some(version.into());
        self
    }
}

/// Query inputs accepted by [`compile`].
///
/// Implemented for [`QueryBuilder`], `&QueryBuilder`, `&mut QueryBuilder`,
/// `(QueryAstArena, NodeHandle)`, and `(&QueryAstArena, NodeHandle)`.
pub trait CompileInput {
    /// Inspects any explicit traversal path search mode before building.
    fn peek_path_mode(&self) -> Option<String>;

    /// Finalizes the query into its AST arena and root handle.
    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)>;
}

impl CompileInput for QueryBuilder {
    fn peek_path_mode(&self) -> Option<String> {
        self.get_path_mode()
    }

    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)> {
        self.try_build()
    }
}

impl CompileInput for &QueryBuilder {
    fn peek_path_mode(&self) -> Option<String> {
        self.get_path_mode()
    }

    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)> {
        self.clone().try_build()
    }
}

impl CompileInput for &mut QueryBuilder {
    fn peek_path_mode(&self) -> Option<String> {
        self.get_path_mode()
    }

    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)> {
        self.clone().try_build()
    }
}

impl CompileInput for (QueryAstArena, NodeHandle) {
    fn peek_path_mode(&self) -> Option<String> {
        extract_path_mode(&self.0, self.1)
    }

    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)> {
        Ok(self)
    }
}

impl CompileInput for (&QueryAstArena, NodeHandle) {
    fn peek_path_mode(&self) -> Option<String> {
        extract_path_mode(self.0, self.1)
    }

    fn into_arena(self) -> Result<(QueryAstArena, NodeHandle)> {
        Ok((self.0.clone(), self.1))
    }
}

pub(crate) fn extract_path_mode(arena: &QueryAstArena, root: NodeHandle) -> Option<String> {
    fn walk(arena: &QueryAstArena, root: NodeHandle, depth: usize) -> Option<String> {
        if depth > 256 {
            return None;
        }
        let root_node = arena.get(root).ok()?;
        if let AstNode::UnionStatement { queries, .. } = root_node {
            for &query in queries {
                if let Some(mode) = walk(arena, query, depth + 1) {
                    return Some(mode);
                }
            }
            return None;
        }
        for match_h in root_node.query_matches() {
            if let Ok(AstNode::MatchClause { paths, .. }) = arena.get(match_h) {
                for &path_h in paths {
                    if let Ok(AstNode::PathChain { path_mode, .. }) = arena.get(path_h)
                        && *path_mode != PathMode::None
                    {
                        return Some(path_mode.as_str().to_string());
                    }
                }
            }
        }
        None
    }
    walk(arena, root, 0)
}

fn paths_have_unbounded_quantifier(arena: &QueryAstArena, paths: &[NodeHandle]) -> bool {
    for &path_h in paths {
        if let Ok(AstNode::PathChain { edges, .. }) = arena.get(path_h) {
            for &edge_h in edges {
                if let Ok(AstNode::EdgePattern {
                    min_hops, max_hops, ..
                }) = arena.get(edge_h)
                    && min_hops.is_some()
                    && max_hops.is_none()
                {
                    return true;
                }
            }
        }
    }
    false
}

fn warnings_for_query_path_modes(
    dialect: &Dialect,
    arena: &QueryAstArena,
    root: NodeHandle,
) -> Vec<String> {
    if !matches!(dialect, Dialect::Cypher25) {
        return dialect.warnings_for_path_mode(extract_path_mode(arena, root).as_deref());
    }

    fn walk(arena: &QueryAstArena, root: NodeHandle) -> Vec<String> {
        let Ok(root_node) = arena.get(root) else {
            return Vec::new();
        };
        if let AstNode::UnionStatement { queries, .. } = root_node {
            for &query in queries {
                let warnings = walk(arena, query);
                if !warnings.is_empty() {
                    return warnings;
                }
            }
            return Vec::new();
        }
        for match_h in root_node.query_matches() {
            if let Ok(AstNode::MatchClause { paths, .. }) = arena.get(match_h) {
                let has_unbounded = paths_have_unbounded_quantifier(arena, paths);
                for &path_h in paths {
                    if let Ok(AstNode::PathChain { path_mode, .. }) = arena.get(path_h) {
                        match path_mode {
                            PathMode::Simple => {
                                return Dialect::Cypher25
                                    .warnings_for_path_mode(Some(path_mode.as_str()));
                            }
                            PathMode::Walk if has_unbounded => {
                                return vec![
                                    "Dialect 'cypher_25' does not support explicit path search modes ('WALK') on paths with unbounded variable-length quantifiers. Cypher default traversal semantics (trail) will be used and the search mode keyword was omitted."
                                        .to_string(),
                                ];
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        Vec::new()
    }
    walk(arena, root)
}

/// Compilation failure preserving any dialect warnings collected before the error.
#[derive(Debug)]
pub(crate) struct CompileFailure {
    pub error: Error,
    #[cfg(feature = "serde")]
    pub warnings: Vec<String>,
}

impl CompileFailure {
    fn new(error: Error, warnings: &[String]) -> Self {
        #[cfg(not(feature = "serde"))]
        let _ = warnings;
        Self {
            error,
            #[cfg(feature = "serde")]
            warnings: warnings.to_vec(),
        }
    }
}

fn prepare_optimized_ast(
    arena: &mut QueryAstArena,
    root: NodeHandle,
    dialect: &Dialect,
    options: &CompileOptions,
) -> Result<(NodeHandle, OptimizationReport)> {
    let (root, report) = if options.optimization_level != OptimizationLevel::None {
        let optimizer = if options.collect_optimization_report {
            AstOptimizer::new(options.optimization_level)
        } else {
            AstOptimizer::without_report(options.optimization_level)
        }
        .with_disabled_rules(options.disabled_rules.iter().copied());
        optimizer.optimize_with_report(arena, root)?
    } else {
        (
            root,
            OptimizationReport {
                level: OptimizationLevel::None,
                changes: Vec::new(),
            },
        )
    };

    if matches!(
        dialect,
        Dialect::Cypher
            | Dialect::Cypher25
            | Dialect::FalkorDb
            | Dialect::IsoGql
            | Dialect::Age { .. }
    ) {
        crate::scope::validate_aggregate_positions(arena, root)?;
    }
    Ok((root, report))
}

/// Internal compilation entry point that preserves pre-failure warnings for callers
/// such as `spec::compile` and the Python bindings, plus the applied optimizer passes.
pub(crate) fn compile_with_warnings_and_report(
    query: impl CompileInput,
    dialect: &Dialect,
    options: &CompileOptions,
) -> std::result::Result<(CompiledQuery, OptimizationReport), CompileFailure> {
    let peeked_path_mode = query.peek_path_mode();
    let (mut arena, root) = query.into_arena().map_err(|error| {
        let pre_warnings = dialect.warnings_for_path_mode(peeked_path_mode.as_deref());
        CompileFailure::new(error, &pre_warnings)
    })?;
    let warnings = warnings_for_query_path_modes(dialect, &arena, root);

    let (root, report) = prepare_optimized_ast(&mut arena, root, dialect, options)
        .map_err(|error| CompileFailure::new(error, &warnings))?;

    if let Some(engine) = options.engine {
        crate::guards::validate(
            engine,
            options.engine_version.as_deref(),
            dialect,
            &arena,
            root,
        )
        .map_err(|error| CompileFailure::new(error, &warnings))?;
    }

    let mut compiled = match dialect {
        Dialect::Cypher => {
            let mut emitter = CypherEmitter::new();
            emitter.visit_query(&arena, root)
        }
        Dialect::Cypher25 => {
            let mut emitter = CypherEmitter::new().for_cypher_25();
            emitter.visit_query(&arena, root)
        }
        Dialect::FalkorDb => {
            let mut emitter = CypherEmitter::new().for_falkordb();
            emitter.visit_query(&arena, root)
        }
        Dialect::Age { graph_name } => {
            let effective_name = options.graph_name.as_deref().unwrap_or(graph_name.as_str());
            let mut emitter = AgeEmitter::new(effective_name);
            emitter.visit_query(&arena, root)
        }
        Dialect::IsoGql => {
            let mut emitter = IsoGqlEmitter::new();
            emitter.visit_query(&arena, root)
        }
        Dialect::SqlPgq => {
            let name = options.graph_name.as_deref().unwrap_or(DEFAULT_PGQ_GRAPH);
            let mut emitter = SqlPgqEmitter::new(name);
            emitter.visit_query(&arena, root)
        }
        Dialect::DuckPgq => {
            let name = options.graph_name.as_deref().unwrap_or(DEFAULT_PGQ_GRAPH);
            let mut emitter = SqlPgqEmitter::new(name).for_duckpgq();
            emitter.visit_query(&arena, root)
        }
    }
    .map_err(|error| CompileFailure::new(error, &warnings))?;

    compiled.warnings = warnings;
    compiled.mutation_clause = arena.first_mutation_clause().map(str::to_string);
    compiled.destructive_clause = arena.first_destructive_clause().map(str::to_string);
    compiled.contains_mutation = Some(compiled.mutation_clause.is_some());
    compiled.contains_destructive_mutation = Some(compiled.destructive_clause.is_some());
    Ok((compiled, report))
}

/// Internal compilation entry point that preserves pre-failure warnings for callers
/// such as `spec::compile` and the Python bindings.
pub(crate) fn compile_with_warnings(
    query: impl CompileInput,
    dialect: &Dialect,
    options: &CompileOptions,
) -> std::result::Result<CompiledQuery, CompileFailure> {
    compile_with_warnings_and_report(query, dialect, options).map(|(compiled, _)| compiled)
}

/// Compiles a query into a target dialect [`CompiledQuery`].
///
/// This is the single typed compilation entry point for `voyager-ogm`. It
/// validates the query, runs AST optimization according to `options` (defaulting
/// to [`OptimizationLevel::Standard`]), emits dialect-specific query text and
/// parameters, and attaches any non-fatal dialect warnings to
/// [`CompiledQuery::warnings`].
///
/// # Examples
/// ```rust
/// use voyager_ogm::{CompileOptions, Dialect, QueryBuilder, compile};
///
/// let mut builder = QueryBuilder::new();
/// builder
///     .match_node(Some("p"), vec!["Person"])
///     .where_eq("p", "name", "Alice")
///     .field("p", "age", None::<String>);
///
/// let compiled = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
/// assert_eq!(
///     compiled.statement,
///     "MATCH (p:Person {name: $__v0}) RETURN p.age"
/// );
/// ```
pub fn compile(
    query: impl CompileInput,
    dialect: Dialect,
    options: &CompileOptions,
) -> Result<CompiledQuery> {
    compile_with_warnings(query, &dialect, options).map_err(|failure| failure.error)
}

/// Returns whether the engine guard for `options.engine` would refuse `query`.
///
/// Prepares and optimizes the AST with the same steps as [`compile`] and runs
/// the engine guard table, without emitting statement text or collecting dialect
/// warnings. Returns `false` when no engine is set or when preparation fails
/// before the guard stage.
pub fn engine_guard_refuses(
    query: impl CompileInput,
    dialect: &Dialect,
    options: &CompileOptions,
) -> bool {
    let Some(engine) = options.engine else {
        return false;
    };
    let Ok((mut arena, root)) = query.into_arena() else {
        return false;
    };
    let Ok((root, _)) = prepare_optimized_ast(&mut arena, root, dialect, options) else {
        return false;
    };
    crate::guards::validate(
        engine,
        options.engine_version.as_deref(),
        dialect,
        &arena,
        root,
    )
    .is_err()
}

/// Compiles a query into `dialect` and returns both the [`CompiledQuery`] and an [`OptimizationReport`].
pub fn compile_with_report(
    query: impl CompileInput,
    dialect: Dialect,
    options: &CompileOptions,
) -> Result<(CompiledQuery, OptimizationReport)> {
    compile_with_warnings_and_report(query, &dialect, options).map_err(|failure| failure.error)
}
