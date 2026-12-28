//! Unified statement classification and guardrail evaluation for Voyager OGM.

pub(crate) mod ast;
mod cypher;
pub(crate) mod dialect;
mod report;
pub(crate) mod safety_net;
mod sql;

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
use voyager_lex::LexErrorKind;

use crate::ast::LiteralValue;
use crate::error::{Error, ErrorCode};
use crate::schema_diff::EngineTarget;

pub use ast::classify_ast;

/// Returns the sorted upper-cased union of keyword and identifier names checked
/// by the statement classifier (workspace-internal test helper).
#[doc(hidden)]
#[must_use]
pub fn duckdb_head_disallowed_keywords() -> Vec<String> {
    report::duckdb_head_disallowed_keywords()
}

#[cfg(feature = "migrations")]
pub(crate) fn classify_raw_migration_statement(statement: &str, target: GovernanceTarget) -> bool {
    report::classify_raw_migration_statement(statement, target)
}

#[cfg(feature = "migrations")]
pub(crate) fn classify_decoded_cypher_migration_statement(
    decoded: &str,
    target: GovernanceTarget,
) -> bool {
    report::classify_decoded_cypher_migration_statement(decoded, target)
}

/// Target engine lexical and semantic ruleset for statement classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum GovernanceTarget {
    /// Neo4j 5 and Cypher 25 (`CYPHER_NEO4J`).
    CypherNeo4j,
    /// Memgraph openCypher.
    CypherMemgraph,
    /// FalkorDB over Bolt or RESP.
    CypherFalkorDb,
    /// Relate embedded openCypher.
    CypherRelate,
    /// ISO GQL.
    IsoGql,
    /// PostgreSQL and PostgreSQL SQL/PGQ.
    PostgresPgq {
        /// Whether PostgreSQL `standard_conforming_strings` is enabled.
        standard_conforming_strings: bool,
    },
    /// PostgreSQL with Apache AGE.
    Age {
        /// Whether PostgreSQL `standard_conforming_strings` is enabled.
        standard_conforming_strings: bool,
    },
    /// DuckDB and DuckPGQ.
    DuckPgq,
    /// Pre-connect Bolt where the server product is not yet confirmed.
    ///
    /// This target classifies with the Neo4j Cypher reading as the primary
    /// verdict and applies a flag-only FalkorDB reading (which treats a bare
    /// carriage return inside `//` comments as comment text and keeps
    /// FalkorDB backtick rules) so flags seen only there still surface. It does
    /// not combine the SQL reading: `MATCH (n) RETURN n // DROP TABLE t` is a
    /// read here, matching [`GovernanceTarget::CypherNeo4j`].
    CypherBoltAmbiguous,
    /// Target engine unknown: evaluates both SQL and Cypher readings.
    Unknown,
}

impl GovernanceTarget {
    /// Canonical lowercase identifier for this governance target.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::CypherNeo4j => "cypher_neo4j",
            Self::CypherMemgraph => "cypher_memgraph",
            Self::CypherFalkorDb => "cypher_falkordb",
            Self::CypherRelate => "cypher_relate",
            Self::IsoGql => "iso_gql",
            Self::PostgresPgq { .. } => "postgres_pgq",
            Self::Age { .. } => "age",
            Self::DuckPgq => "duck_pgq",
            Self::CypherBoltAmbiguous => "cypher_bolt_ambiguous",
            Self::Unknown => "unknown",
        }
    }

    /// Maps an [`EngineTarget`] and `standard_conforming_strings` flag to a [`GovernanceTarget`].
    #[must_use]
    pub const fn from_engine_target(
        target: EngineTarget,
        standard_conforming_strings: bool,
    ) -> Self {
        match target {
            EngineTarget::PostgresPgq => Self::PostgresPgq {
                standard_conforming_strings,
            },
            EngineTarget::DuckPgq => Self::DuckPgq,
            EngineTarget::Age => Self::Age {
                standard_conforming_strings,
            },
            EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise => Self::CypherNeo4j,
            EngineTarget::Memgraph => Self::CypherMemgraph,
            EngineTarget::FalkorDb => Self::CypherFalkorDb,
        }
    }
}

impl fmt::Display for GovernanceTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for GovernanceTarget {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let norm = s.trim().to_ascii_lowercase();
        match norm.as_str() {
            "cypher_neo4j" | "neo4j" | "neo4j_community" | "neo4j_enterprise" | "cypher"
            | "cypher_25" | "opencypher" => Ok(Self::CypherNeo4j),
            "cypher_memgraph" | "memgraph" => Ok(Self::CypherMemgraph),
            "cypher_falkordb" | "falkordb" | "falkor" => Ok(Self::CypherFalkorDb),
            "cypher_relate" | "relate" => Ok(Self::CypherRelate),
            "iso_gql" | "gql" => Ok(Self::IsoGql),
            "postgres_pgq" | "postgres19" | "postgres" | "postgresql" | "pg19" | "sql"
            | "sql_pgq" | "pgq" => Ok(Self::PostgresPgq {
                standard_conforming_strings: true,
            }),
            "age" | "apache_age" | "postgres_age" => Ok(Self::Age {
                standard_conforming_strings: true,
            }),
            "duck_pgq" | "duckpgq" | "duckdb" => Ok(Self::DuckPgq),
            "cypher_bolt_ambiguous" => Ok(Self::CypherBoltAmbiguous),
            "unknown" | "" => Ok(Self::Unknown),
            _ => Err(Error::InvalidInput(format!(
                "unknown governance target {s:?}"
            ))),
        }
    }
}

/// Primary semantic classification of a statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum StatementClass {
    /// Proven read-only query.
    Read,
    /// Read-prefixed non-destructive write (`MATCH ... CREATE`, `INSERT INTO ... VALUES`, etc.).
    ReadPrefixedWrite,
    /// Non-destructive compiled graph pattern write (`CREATE (...)`, `MERGE (...)`).
    GraphPatternWrite,
    /// Non-destructive standalone write (`UPDATE ... SET c = 'lit'`, `MERGE INTO`, etc.).
    StandaloneWrite,
    /// Schema, DDL, admin, or session-config statement.
    Schema,
    /// Non-allowlisted procedure call or dynamic execution block.
    Procedure,
    /// Data- or schema-destroying operation.
    Destructive,
    /// Unclassifiable statement (lexical error, anomaly, unrecognized leading token, etc.).
    Unknown,
}

/// Structured explanation for a [`StatementVerdict`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum VerdictReason {
    /// Statement leads with a known read keyword.
    KnownReadKeyword(&'static str),
    /// Statement calls an allowlisted read-only procedure.
    KnownReadProcedure(String),
    /// Statement is allowlisted on read-only DuckDB.
    DuckDbAllowedStatement(&'static str),
    /// Plan-only `EXPLAIN` wrapper.
    PlanOnlyExplain,
    /// Mutation inside a read-prefixed statement.
    ReadPrefixedMutation(&'static str),
    /// Graph pattern write (`CREATE (...)` / `MERGE (...)`).
    GraphPatternMutation(&'static str),
    /// Standalone non-destructive write.
    StandaloneMutation(&'static str),
    /// Schema or administrative clause.
    SchemaClause(&'static str),
    /// Destructive clause keyword.
    DestructiveClause(&'static str),
    /// Destructive `SET` erasure or entity replacement.
    DestructiveSetErasure,
    /// Destructive SQL CTE or main statement verb.
    DestructiveCteOrMainVerb(&'static str),
    /// Known destructive procedure call.
    DestructiveProcedure(String),
    /// Known non-destructive mutating procedure call.
    MutatingProcedure(String),
    /// Unrecognized procedure call.
    UnknownProcedure(String),
    /// Destructive PostgreSQL or Apache AGE catalog function call.
    DestructiveCatalogFunction(String),
    /// `EXPLAIN ANALYZE` wrapping a mutating statement.
    ExplainAnalyzeMutation(&'static str),
    /// Statement disallowed on a read-only connection.
    ReadOnlyDisallowedStatement(&'static str),
    /// Unsupported `COPY ... FROM STDIN` or `COPY ... TO STDOUT` streaming.
    UnsupportedCopyStreaming(CopyStreamingKind),
    /// Dynamic execution block (`DO` or `EXECUTE`).
    DynamicExecutionBlock(&'static str),
    /// Malformed `EXPLAIN` or `CYPHER` prefix options.
    MalformedExplainOptions,
    /// Lexer error encountered while scanning the statement.
    LexicalError {
        /// Lexer error kind.
        kind: LexErrorKind,
        /// Byte offset where the error started.
        offset: u32,
    },
    /// Lexical anomaly encountered in unquoted tokens.
    LexicalAnomaly(&'static str),
    /// Statement did not start with a recognized read keyword or procedure.
    UnrecognizedLeadingToken,
    /// Recursive `cypher()` governance inspection exceeded the depth cap.
    RecursionLimitExceeded,
}

/// PostgreSQL `COPY` streaming direction unsupported by the driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum CopyStreamingKind {
    /// `COPY ... FROM STDIN`.
    FromStdin,
    /// `COPY ... TO STDOUT`.
    ToStdout,
}

/// Safety classification of a bound query parameter for `SET` right-hand sides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum BoundParamSafety {
    /// Bound to a non-null scalar or list whose elements are all provably non-null.
    NonNullScalarOrList,
    /// Bound to a map whose values recursively contain no nulls.
    NonNullMap,
    /// Bound to null, a map containing null, or missing/unknown.
    NullableOrUnknown,
}

/// Lookup interface for resolving parameter safety in [`classify_compiled`].
pub trait ParamSafetyLookup {
    /// Returns the safety classification for parameter `name` (without leading `$`).
    fn lookup(&self, name: &str) -> BoundParamSafety;
}

/// Empty [`ParamSafetyLookup`] treating every parameter as [`BoundParamSafety::NullableOrUnknown`].
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct NoopParamSafetyLookup;

impl NoopParamSafetyLookup {
    /// Creates a [`NoopParamSafetyLookup`].
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ParamSafetyLookup for NoopParamSafetyLookup {
    fn lookup(&self, _name: &str) -> BoundParamSafety {
        BoundParamSafety::NullableOrUnknown
    }
}

fn literal_value_safety(value: &LiteralValue) -> BoundParamSafety {
    match value {
        LiteralValue::Null => BoundParamSafety::NullableOrUnknown,
        LiteralValue::List(items) => {
            if items.iter().all(|item| {
                !matches!(
                    literal_value_safety(item),
                    BoundParamSafety::NullableOrUnknown
                )
            }) {
                BoundParamSafety::NonNullScalarOrList
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        LiteralValue::Map(entries) => {
            if entries.iter().all(|(_, val)| {
                !matches!(
                    literal_value_safety(val),
                    BoundParamSafety::NullableOrUnknown
                )
            }) {
                BoundParamSafety::NonNullMap
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        _ => BoundParamSafety::NonNullScalarOrList,
    }
}

impl ParamSafetyLookup for HashMap<String, LiteralValue> {
    fn lookup(&self, name: &str) -> BoundParamSafety {
        self.get(name)
            .map_or(BoundParamSafety::NullableOrUnknown, literal_value_safety)
    }
}

#[cfg(feature = "serde")]
fn json_value_safety(value: &serde_json::Value) -> BoundParamSafety {
    match value {
        serde_json::Value::Null => BoundParamSafety::NullableOrUnknown,
        serde_json::Value::Array(items) => {
            if items
                .iter()
                .all(|item| !matches!(json_value_safety(item), BoundParamSafety::NullableOrUnknown))
            {
                BoundParamSafety::NonNullScalarOrList
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        serde_json::Value::Object(entries) => {
            if entries
                .values()
                .all(|val| !matches!(json_value_safety(val), BoundParamSafety::NullableOrUnknown))
            {
                BoundParamSafety::NonNullMap
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        _ => BoundParamSafety::NonNullScalarOrList,
    }
}

#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
impl ParamSafetyLookup for HashMap<String, serde_json::Value> {
    fn lookup(&self, name: &str) -> BoundParamSafety {
        self.get(name)
            .map_or(BoundParamSafety::NullableOrUnknown, json_value_safety)
    }
}

/// Metadata carried alongside a compiled query document.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CompiledMetadata<'a> {
    /// Declared mutation flag from compilation metadata, if known.
    pub contains_mutation: Option<bool>,
    /// Declared destructive-mutation flag from compilation metadata, if known.
    pub contains_destructive_mutation: Option<bool>,
    /// Declared first mutating clause from compilation metadata.
    pub mutation_clause: Option<&'a str>,
    /// Declared first destructive clause from compilation metadata.
    pub destructive_clause: Option<&'a str>,
}

impl<'a> CompiledMetadata<'a> {
    /// Creates an empty [`CompiledMetadata`] with unknown flags.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            contains_mutation: None,
            contains_destructive_mutation: None,
            mutation_clause: None,
            destructive_clause: None,
        }
    }

    /// Sets [`Self::contains_mutation`].
    #[must_use]
    pub const fn with_contains_mutation(mut self, value: Option<bool>) -> Self {
        self.contains_mutation = value;
        self
    }

    /// Sets [`Self::contains_destructive_mutation`].
    #[must_use]
    pub const fn with_contains_destructive_mutation(mut self, value: Option<bool>) -> Self {
        self.contains_destructive_mutation = value;
        self
    }

    /// Sets [`Self::mutation_clause`].
    #[must_use]
    pub const fn with_mutation_clause(mut self, clause: Option<&'a str>) -> Self {
        self.mutation_clause = clause;
        self
    }

    /// Sets [`Self::destructive_clause`].
    #[must_use]
    pub const fn with_destructive_clause(mut self, clause: Option<&'a str>) -> Self {
        self.destructive_clause = clause;
        self
    }
}

/// Unified verdict returned by statement, AST, and compiled classifiers.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct StatementVerdict {
    /// Primary semantic class.
    pub class: StatementClass,
    /// Structured reason for [`Self::class`].
    pub reason: VerdictReason,
    /// `true` if any mutating clause, procedure, or metadata flag was detected.
    pub contains_mutation: bool,
    /// `true` if any destructive clause, procedure, or metadata flag was detected.
    pub contains_destructive: bool,
    /// `true` if schema/DDL changes were detected.
    pub contains_schema: bool,
    /// `true` if the statement was positively recognized by the classifier.
    pub recognized: bool,
    /// Canonical keyword of the first mutating clause, if any.
    pub mutation_clause: Option<&'static str>,
    /// Canonical keyword of the first destructive clause, if any.
    pub destructive_clause: Option<&'static str>,
    /// `COPY` streaming direction when detected.
    pub copy_streaming: Option<CopyStreamingKind>,
    /// Statement keyword disallowed under read-only enforcement.
    pub read_only_disallowed: Option<&'static str>,
    /// Lexical error kind and byte offset when lexing failed.
    ///
    /// Set together with [`VerdictReason::LexicalError`], and every strictness
    /// level except [`Strictness::ReportOnly`] refuses the verdict.
    pub lexical_error: Option<(LexErrorKind, u32)>,
    /// `true` when compiled metadata omitted `contains_mutation`.
    pub metadata_unknown_mutation: bool,
    /// `true` when compiled metadata omitted `contains_destructive_mutation`.
    pub metadata_unknown_destructive: bool,
    /// Coarse class [`evaluate_policy`] decides from: `Read`, `ReadPrefixedWrite`,
    /// `GraphPatternWrite`, `StandaloneWrite`, `Schema`, `Procedure`,
    /// `Destructive` or `Unknown`, exactly as the statement classification
    /// computes it.
    decision_class: StatementClass,
}

impl StatementVerdict {
    /// Creates a [`StatementVerdict`] with `class` and `reason` and default flags.
    ///
    /// [`evaluate_policy`] decides a verdict built here from `class` as given.
    #[must_use]
    pub fn new(class: StatementClass, reason: VerdictReason) -> Self {
        Self {
            class,
            decision_class: class,
            reason,
            contains_mutation: false,
            contains_destructive: false,
            contains_schema: false,
            recognized: false,
            mutation_clause: None,
            destructive_clause: None,
            copy_streaming: None,
            read_only_disallowed: None,
            lexical_error: None,
            metadata_unknown_mutation: false,
            metadata_unknown_destructive: false,
        }
    }

    /// Merges the mutation and destructive flags of a secondary flag-only
    /// reading, escalating this verdict to destructive or read-prefixed write
    /// when the secondary reading reports a stricter result.
    pub fn merge_flag_only_verdict(&mut self, secondary: &Self) {
        if secondary.contains_mutation {
            self.contains_mutation = true;
        }
        if secondary.contains_destructive {
            self.contains_destructive = true;
        }
        if self.mutation_clause.is_none() {
            self.mutation_clause = secondary.mutation_clause;
        }
        if self.destructive_clause.is_none() {
            self.destructive_clause = secondary.destructive_clause;
        }
        if secondary.class == StatementClass::Destructive {
            self.class = StatementClass::Destructive;
            self.decision_class = StatementClass::Destructive;
            self.reason = secondary.reason.clone();
        } else if secondary.contains_mutation
            && matches!(
                self.class,
                StatementClass::Read | StatementClass::ReadPrefixedWrite
            )
        {
            self.class = StatementClass::ReadPrefixedWrite;
            if matches!(
                self.decision_class,
                StatementClass::Read | StatementClass::ReadPrefixedWrite
            ) {
                self.decision_class = StatementClass::ReadPrefixedWrite;
            }
            if matches!(
                self.reason,
                VerdictReason::KnownReadKeyword(_)
                    | VerdictReason::KnownReadProcedure(_)
                    | VerdictReason::PlanOnlyExplain
            ) {
                self.reason =
                    VerdictReason::ReadPrefixedMutation(self.mutation_clause.unwrap_or("mutation"));
            }
        }
        if secondary.contains_schema {
            self.contains_schema = true;
        }
    }
}

/// Guardrail enforcement level passed to [`evaluate_policy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum Strictness {
    /// Reporting only; never refuses.
    ReportOnly,
    /// Read-only guardrail.
    ReadOnly {
        /// Whether the database connection positively enforces read-only server-side.
        server_enforced: bool,
    },
    /// Raw protected profile/session (allows `Read` and `ReadPrefixedWrite`).
    ProtectedRaw,
    /// Compiled/AST protected profile/session (allows `Read`, `ReadPrefixedWrite`, and `GraphPatternWrite`).
    ProtectedCompiled {
        /// Whether omitted `contains_destructive_mutation` metadata fails closed.
        require_known_metadata: bool,
    },
    /// Raw migration step safety (`--protected` without `--allow-destructive`).
    MigrationRawProtected,
}

/// Policy refusal returned by [`evaluate_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PolicyRefusal {
    /// Diagnostic error code for the refusal.
    pub code: ErrorCode,
    /// Offending clause or statement label, if known.
    pub clause: Option<&'static str>,
    /// Underlying verdict reason.
    pub reason: VerdictReason,
}

impl PolicyRefusal {
    /// Creates a [`PolicyRefusal`].
    #[must_use]
    pub fn new(code: ErrorCode, clause: Option<&'static str>, reason: VerdictReason) -> Self {
        Self {
            code,
            clause,
            reason,
        }
    }
}

/// Classifies a raw statement under `target` into a [`StatementVerdict`].
///
/// The statement is lexed and classified with the target engine's lexical and
/// clause rules. `recognized` is true for statements that start with a known
/// read keyword or allowlisted read-only procedure (or one of the plan-only
/// `EXPLAIN` forms kept from the branch base); other classes report their
/// specific [`StatementClass`] and [`VerdictReason`]. [`evaluate_policy`]
/// decides from the class and flags.
#[must_use]
pub fn classify_statement(statement: &str, target: GovernanceTarget) -> StatementVerdict {
    report::classify_statement_verdict(statement, target)
}

/// Classifies a compiled statement using `target`, bound parameter safety, and compilation metadata.
#[must_use]
pub fn classify_compiled<P: ParamSafetyLookup + ?Sized>(
    statement: &str,
    target: GovernanceTarget,
    params: &P,
    metadata: CompiledMetadata<'_>,
) -> StatementVerdict {
    struct LookupAdapter<'a, P: ParamSafetyLookup + ?Sized>(&'a P);
    impl<P: ParamSafetyLookup + ?Sized> ParamSafetyLookup for LookupAdapter<'_, P> {
        fn lookup(&self, name: &str) -> BoundParamSafety {
            self.0.lookup(name)
        }
    }
    let adapter = LookupAdapter(params);
    let mut verdict = report::classify_statement_verdict_with_params(
        statement,
        target,
        Some(&adapter as &dyn ParamSafetyLookup),
    );
    verdict.metadata_unknown_mutation = metadata.contains_mutation.is_none();
    verdict.metadata_unknown_destructive = metadata.contains_destructive_mutation.is_none();
    if metadata.contains_mutation == Some(true) {
        verdict.contains_mutation = true;
        if verdict.class == StatementClass::Read {
            verdict.class = StatementClass::ReadPrefixedWrite;
            if verdict.decision_class == StatementClass::Read {
                verdict.decision_class = StatementClass::ReadPrefixedWrite;
            }
            verdict.reason =
                VerdictReason::ReadPrefixedMutation(verdict.mutation_clause.unwrap_or("mutation"));
        }
    }
    if metadata.contains_destructive_mutation == Some(true) {
        verdict.contains_mutation = true;
        verdict.contains_destructive = true;
        if verdict.class != StatementClass::Destructive {
            verdict.reason = VerdictReason::DestructiveClause(
                verdict
                    .destructive_clause
                    .or(verdict.mutation_clause)
                    .unwrap_or("destructive clause"),
            );
        }
        verdict.class = StatementClass::Destructive;
        verdict.decision_class = StatementClass::Destructive;
    }
    verdict
}

/// Evaluates `verdict` against `strictness`, returning `Err(PolicyRefusal)` if blocked.
///
/// The decision uses the coarse class the classifier computed alongside
/// [`StatementVerdict::class`] (`Read`, `ReadPrefixedWrite`,
/// `GraphPatternWrite`, `StandaloneWrite`, `Schema`, `Procedure`,
/// `Destructive` or `Unknown`), so the finer reported class and reason do not
/// change which statements are allowed. Reassigning `class` on a classified
/// verdict does not change the decision.
pub fn evaluate_policy(
    verdict: &StatementVerdict,
    strictness: Strictness,
) -> std::result::Result<(), PolicyRefusal> {
    if matches!(strictness, Strictness::ReportOnly) {
        return Ok(());
    }
    if verdict.lexical_error.is_some() {
        let code = match strictness {
            Strictness::ReadOnly { .. } => ErrorCode::UnterminatedQueryText,
            Strictness::MigrationRawProtected => ErrorCode::MigrationError,
            _ => ErrorCode::DestructiveOperationBlocked,
        };
        return Err(PolicyRefusal::new(
            code,
            verdict.destructive_clause.or(verdict.mutation_clause),
            verdict.reason.clone(),
        ));
    }
    if verdict.copy_streaming.is_some() {
        return Err(PolicyRefusal::new(
            ErrorCode::UnsupportedFeature,
            Some("COPY"),
            verdict.reason.clone(),
        ));
    }
    if matches!(strictness, Strictness::ReadOnly { .. })
        && let Some(disallowed) = verdict.read_only_disallowed
    {
        return Err(PolicyRefusal::new(
            ErrorCode::ReadOnlyViolation,
            Some(disallowed),
            verdict.reason.clone(),
        ));
    }

    let clause = verdict.destructive_clause.or(verdict.mutation_clause);

    match strictness {
        Strictness::ReportOnly => Ok(()),
        Strictness::ReadOnly { server_enforced } => match verdict.decision_class {
            StatementClass::Read => Ok(()),
            StatementClass::ReadPrefixedWrite
            | StatementClass::GraphPatternWrite
            | StatementClass::StandaloneWrite
            | StatementClass::Schema
            | StatementClass::Destructive => Err(PolicyRefusal::new(
                ErrorCode::ReadOnlyViolation,
                clause,
                verdict.reason.clone(),
            )),
            StatementClass::Procedure | StatementClass::Unknown => {
                if verdict.contains_mutation || !server_enforced {
                    Err(PolicyRefusal::new(
                        ErrorCode::ReadOnlyViolation,
                        clause,
                        verdict.reason.clone(),
                    ))
                } else {
                    Ok(())
                }
            }
        },
        Strictness::ProtectedRaw => match verdict.decision_class {
            StatementClass::Read | StatementClass::ReadPrefixedWrite => Ok(()),
            _ => Err(PolicyRefusal::new(
                ErrorCode::DestructiveOperationBlocked,
                clause,
                verdict.reason.clone(),
            )),
        },
        Strictness::ProtectedCompiled {
            require_known_metadata,
        } => match verdict.decision_class {
            StatementClass::Read
            | StatementClass::ReadPrefixedWrite
            | StatementClass::GraphPatternWrite => {
                if require_known_metadata && verdict.metadata_unknown_destructive {
                    Err(PolicyRefusal::new(
                        ErrorCode::DestructiveOperationBlocked,
                        clause,
                        verdict.reason.clone(),
                    ))
                } else {
                    Ok(())
                }
            }
            _ => Err(PolicyRefusal::new(
                ErrorCode::DestructiveOperationBlocked,
                clause,
                verdict.reason.clone(),
            )),
        },
        Strictness::MigrationRawProtected => match verdict.decision_class {
            StatementClass::Read
            | StatementClass::ReadPrefixedWrite
            | StatementClass::GraphPatternWrite
            | StatementClass::StandaloneWrite => Ok(()),
            StatementClass::Schema
            | StatementClass::Procedure
            | StatementClass::Destructive
            | StatementClass::Unknown => Err(PolicyRefusal::new(
                ErrorCode::DestructiveOperationBlocked,
                clause,
                verdict.reason.clone(),
            )),
        },
    }
}
