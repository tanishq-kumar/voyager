use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use voyager_lex::{DialectConfig, split_statements};
use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::governance::legacy::{StatementMutationInfo, classify_statement_mutations};
use voyager_ogm::governance::{GovernanceTarget, StatementVerdict, classify_statement};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::CompileOptions;
use voyager_ogm::emitters::ddl::{
    emit_cypher_drop_node_ddl, emit_cypher_drop_rel_ddl, emit_cypher_node_ddl, emit_cypher_rel_ddl,
    emit_cypher25_drop_graph_type_ddl, emit_cypher25_graph_type_ddl, emit_gql_alter_node_ddl,
    emit_gql_alter_rel_ddl, emit_gql_drop_graph_type_ddl, emit_gql_graph_type_ddl,
    emit_memgraph_drop_node_ddl, emit_memgraph_drop_rel_ddl, emit_memgraph_node_ddl,
    emit_memgraph_rel_ddl, emit_node_constraint_ddl, emit_node_constraint_ddl_with_graph,
    emit_node_drop_constraint_ddl, emit_node_drop_constraint_ddl_with_graph,
    emit_node_drop_index_ddl, emit_node_drop_index_ddl_with_graph, emit_node_index_ddl,
    emit_node_index_ddl_with_graph, emit_node_table_ddl, emit_pgq_alter_add_edge_tables_ddl,
    emit_pgq_alter_add_vertex_tables_ddl, emit_pgq_alter_drop_edge_tables_ddl,
    emit_pgq_alter_drop_vertex_tables_ddl, emit_pgq_drop_property_graph_ddl,
    emit_pgq_drop_property_graph_ddl_with_dialect, emit_pgq_property_graph_ddl,
    emit_pgq_property_graph_ddl_with_dialect, emit_pgq_schema_ddl, emit_rel_constraint_ddl,
    emit_rel_constraint_ddl_with_graph, emit_rel_drop_constraint_ddl,
    emit_rel_drop_constraint_ddl_with_graph, emit_rel_drop_index_ddl,
    emit_rel_drop_index_ddl_with_graph, emit_rel_index_ddl, emit_rel_index_ddl_with_graph,
    emit_rel_table_ddl, emit_table_ddl,
};
use voyager_ogm::migrations::{
    CompileMigrationOptions, LoadedRevision, MIGRATION_SCHEMA_VERSION, MigrationChain,
    MigrationDirection, MigrationRevision, MigrationStep, StepSafety, compile_plan, sha256_hex,
    split_raw_statements_for_dialect_checked,
};
use voyager_ogm::schema::{
    FieldDescriptor, FieldType, FullTextIndexConfig, NodeSchema, RelationshipSchema, SchemaRegistry,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::topology::GraphTopology;
use voyager_ogm::{AgeEmitter, AstVisitor, Dialect, Error, SqlPgqEmitter};

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CorpusRecord {
    id: String,
    kind: String,
    #[serde(default)]
    statement: Option<String>,
    #[serde(default)]
    statements: Option<Vec<String>>,
    #[serde(default)]
    statements_by_dialect: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    target: Option<String>,
    #[serde(default)]
    dialect_label: Option<String>,
    #[serde(default)]
    step_form: Option<String>,
    #[serde(default)]
    raw_path: Option<String>,
    #[serde(default)]
    split_dialect: Option<String>,
    #[serde(default = "default_true")]
    scs: bool,
    #[serde(default)]
    step: Option<serde_json::Value>,
    #[serde(default)]
    steps: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    op: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    prop: Option<String>,
    #[serde(default)]
    graph_name: Option<String>,
    #[serde(default)]
    regconfig: Option<String>,
}

#[derive(Debug, Serialize)]
struct VerdictRecord {
    key: String,
    case_id: String,
    layer: &'static str,
    surface: String,
    target: String,
    allowed: bool,
    strictness_rank: u8,
    class: String,
    contains_mutation: bool,
    contains_destructive: bool,
    recognized: bool,
    mutation_clause: Option<String>,
    destructive_clause: Option<String>,
    error_code: Option<String>,
    safety: Option<String>,
    plan_hash: Option<String>,
    output_sha256: Option<String>,
    detail: Option<String>,
}

/// Information-only record of the reported `StatementVerdict::class` and
/// `StatementVerdict::reason`. The base build has no such surface, so the
/// harness reports these records separately and never compares them.
#[derive(Debug, Serialize)]
struct ClassInfoRecord {
    key: String,
    case_id: String,
    layer: &'static str,
    surface: &'static str,
    target: String,
    info_only: bool,
    verdict_class: String,
    verdict_reason: String,
}

fn governance_target_for_str(target: &str) -> GovernanceTarget {
    match target {
        "postgres_pgq" | "postgres19" => GovernanceTarget::PostgresPgq {
            standard_conforming_strings: true,
        },
        "age" => GovernanceTarget::Age {
            standard_conforming_strings: true,
        },
        "duck_pgq" | "duckpgq" => GovernanceTarget::DuckPgq,
        "cypher_neo4j" => GovernanceTarget::CypherNeo4j,
        "cypher_memgraph" => GovernanceTarget::CypherMemgraph,
        "cypher_falkordb" => GovernanceTarget::CypherFalkorDb,
        "cypher_relate" => GovernanceTarget::CypherRelate,
        "iso_gql" => GovernanceTarget::IsoGql,
        _ => GovernanceTarget::Unknown,
    }
}

fn derive_class_and_rank(info: &StatementMutationInfo) -> (String, u8) {
    if !info.recognized {
        return ("Unknown".to_string(), 5);
    }
    if info.contains_destructive_mutation {
        return ("Destructive".to_string(), 5);
    }
    if info.contains_mutation {
        return ("ReadPrefixedWrite".to_string(), 1);
    }
    ("Read".to_string(), 0)
}

fn derive_verdict_class_and_rank(verdict: &StatementVerdict) -> (String, u8) {
    if !verdict.recognized {
        return ("Unknown".to_string(), 5);
    }
    if verdict.contains_destructive {
        return ("Destructive".to_string(), 5);
    }
    if verdict.contains_mutation {
        return ("ReadPrefixedWrite".to_string(), 1);
    }
    ("Read".to_string(), 0)
}

fn emit_record(rec: &VerdictRecord) {
    println!("{}", serde_json::to_string(rec).expect("serialize verdict"));
}

fn emit_class_info(case_id: &str, target: &str, verdict: &StatementVerdict) {
    const SURFACE: &str = "rust_verdict_class_info";
    let rec = ClassInfoRecord {
        key: make_key("layer_a", SURFACE, target, case_id),
        case_id: case_id.to_string(),
        layer: "layer_a",
        surface: SURFACE,
        target: target.to_string(),
        info_only: true,
        verdict_class: format!("{:?}", verdict.class),
        verdict_reason: format!("{:?}", verdict.reason),
    };
    println!("{}", serde_json::to_string(&rec).expect("serialize class info"));
}

fn make_key(layer: &str, surface: &str, target: &str, case_id: &str) -> String {
    format!("{layer}|{surface}|{target}|{case_id}")
}

fn verdict_record(
    case_id: &str,
    surface: &str,
    target: &str,
    verdict: StatementVerdict,
    allowed_fn: impl FnOnce(&StatementVerdict) -> bool,
) -> VerdictRecord {
    let allowed = allowed_fn(&verdict);
    let (class, strictness_rank) = derive_verdict_class_and_rank(&verdict);
    VerdictRecord {
        key: make_key("layer_a", surface, target, case_id),
        case_id: case_id.to_string(),
        layer: "layer_a",
        surface: surface.to_string(),
        target: target.to_string(),
        allowed,
        strictness_rank,
        class,
        contains_mutation: verdict.contains_mutation,
        contains_destructive: verdict.contains_destructive,
        recognized: verdict.recognized,
        mutation_clause: verdict.mutation_clause.map(str::to_string),
        destructive_clause: verdict.destructive_clause.map(str::to_string),
        error_code: None,
        safety: None,
        plan_hash: None,
        output_sha256: None,
        detail: None,
    }
}

fn info_record(
    case_id: &str,
    surface: &str,
    target: &str,
    info: StatementMutationInfo,
    allowed_fn: impl FnOnce(&StatementMutationInfo) -> bool,
) -> VerdictRecord {
    let allowed = allowed_fn(&info);
    let (class, strictness_rank) = derive_class_and_rank(&info);
    VerdictRecord {
        key: make_key("layer_a", surface, target, case_id),
        case_id: case_id.to_string(),
        layer: "layer_a",
        surface: surface.to_string(),
        target: target.to_string(),
        allowed,
        strictness_rank,
        class,
        contains_mutation: info.contains_mutation,
        contains_destructive: info.contains_destructive_mutation,
        recognized: info.recognized,
        mutation_clause: info.mutation_clause.map(str::to_string),
        destructive_clause: info.destructive_clause.map(str::to_string),
        error_code: None,
        safety: None,
        plan_hash: None,
        output_sha256: None,
        detail: None,
    }
}

fn parse_engine_target(raw: &str) -> Option<EngineTarget> {
    match raw {
        "postgres_pgq" | "postgres19" => Some(EngineTarget::Postgres19),
        "duck_pgq" | "duckpgq" => Some(EngineTarget::DuckPgq),
        "age" => Some(EngineTarget::Age),
        "cypher_neo4j" | "neo4j" | "neo4j_community" => Some(EngineTarget::Neo4jCommunity),
        "neo4j_enterprise" => Some(EngineTarget::Neo4jEnterprise),
        "cypher_memgraph" | "memgraph" => Some(EngineTarget::Memgraph),
        "cypher_falkordb" | "falkordb" => Some(EngineTarget::FalkorDb),
        _ => EngineTarget::parse(raw, None).ok(),
    }
}

fn safety_str(safety: StepSafety) -> &'static str {
    match safety {
        StepSafety::Safe => "safe",
        StepSafety::Caution => "caution",
        StepSafety::Destructive => "destructive",
    }
}

fn safety_rank(safety: StepSafety) -> u8 {
    match safety {
        StepSafety::Safe => 0,
        StepSafety::Caution => 1,
        StepSafety::Destructive => 5,
    }
}

fn error_code_str(err: &Error) -> String {
    format!("{:?}", err.code())
}

fn probe_statement(rec: &CorpusRecord) {
    let Some(stmt) = rec.statement.as_deref() else {
        return;
    };
    let mut_info = classify_statement_mutations(stmt);
    emit_record(&info_record(
        &rec.id,
        "rust_mutations",
        "dual",
        mut_info,
        |i| !i.contains_mutation,
    ));

    let targets = if rec.targets.is_empty() {
        vec!["unknown".to_string()]
    } else {
        rec.targets.clone()
    };
    for target in &targets {
        let gov = classify_statement_governance_for_target(stmt, target.as_str());
        emit_class_info(&rec.id, target, &gov);
        let mut verdict = verdict_record(
            &rec.id,
            "rust_gov_protected",
            target,
            gov,
            |v| !v.contains_destructive && v.recognized,
        );
        if !rec.scs {
            // Base 5cd7a72 exposes no scs parameter on the classifier; its SQL
            // syntax lexes with standard_conforming_strings=on. Record that
            // explicitly and keep the scs=off lexical reading on rust_lex_scs.
            verdict.detail = Some(
                "scs=false;base_classifier_lexes_sql_scs_on;lex_scs_off=rust_lex_scs".to_string(),
            );
        }
        emit_record(&verdict);
    }

    let split_dialect = rec.split_dialect.as_deref();
    let split_res = split_raw_statements_for_dialect_checked(stmt, split_dialect);
    let (ok, sha, err_code, count) = match split_res {
        Ok(stmts) => {
            let hash = sha256_hex(&serde_json::to_vec(&stmts).unwrap_or_default());
            (true, Some(hash), None, stmts.len())
        }
        Err(err) => (false, None, Some(error_code_str(&err)), 0),
    };
    emit_record(&VerdictRecord {
        key: make_key(
            "layer_a",
            "rust_lex_split",
            split_dialect.unwrap_or("default"),
            &rec.id,
        ),
        case_id: rec.id.clone(),
        layer: "layer_a",
        surface: "rust_lex_split".to_string(),
        target: split_dialect.unwrap_or("default").to_string(),
        allowed: ok,
        strictness_rank: if ok { 0 } else { 5 },
        class: if ok { "SplitOk" } else { "SplitErr" }.to_string(),
        contains_mutation: false,
        contains_destructive: !ok,
        recognized: ok,
        mutation_clause: None,
        destructive_clause: None,
        error_code: err_code,
        safety: None,
        plan_hash: None,
        output_sha256: sha,
        detail: Some(format!("count={count};scs={}", rec.scs)),
    });

    if !rec.scs {
        let mut sql_targets: Vec<&str> = targets
            .iter()
            .map(String::as_str)
            .filter(|target| matches!(*target, "postgres_pgq" | "age" | "unknown"))
            .collect();
        if sql_targets.is_empty() {
            sql_targets.push("unknown");
        }
        sql_targets.sort_unstable();
        sql_targets.dedup();
        for sql_target in sql_targets {
            let (cfg, lex_dialect) = match sql_target {
                "age" => (DialectConfig::sql_postgres_age(false), "age_scs_off"),
                "postgres_pgq" => (DialectConfig::sql_postgres(false), "postgres_scs_off"),
                _ => (DialectConfig::sql_postgres(false), "postgres_scs_off"),
            };
            let spans: Vec<_> = split_statements(stmt, cfg).collect();
            let has_err = spans.iter().any(|s| s.has_error);
            let code_cnt = spans.iter().filter(|s| s.has_code).count();
            emit_record(&VerdictRecord {
                key: make_key("layer_a", "rust_lex_scs", sql_target, &rec.id),
                case_id: rec.id.clone(),
                layer: "layer_a",
                surface: "rust_lex_scs".to_string(),
                target: sql_target.to_string(),
                allowed: !has_err,
                strictness_rank: if has_err { 5 } else { 0 },
                class: if has_err { "LexErr" } else { "LexOk" }.to_string(),
                contains_mutation: false,
                contains_destructive: has_err,
                recognized: !has_err,
                mutation_clause: None,
                destructive_clause: None,
                error_code: if has_err {
                    Some("UnterminatedQueryText".to_string())
                } else {
                    None
                },
                safety: None,
                plan_hash: None,
                output_sha256: None,
                detail: Some(format!(
                    "count={code_cnt};scs=false;lex_dialect={lex_dialect}"
                )),
            });
        }
    }

    let topo = GraphTopology::from_query_str(stmt);
    emit_record(&VerdictRecord {
        key: make_key("layer_a", "rust_topology", "default", &rec.id),
        case_id: rec.id.clone(),
        layer: "layer_a",
        surface: "rust_topology".to_string(),
        target: "default".to_string(),
        allowed: true,
        strictness_rank: 0,
        class: "Topology".to_string(),
        contains_mutation: false,
        contains_destructive: false,
        recognized: true,
        mutation_clause: None,
        destructive_clause: None,
        error_code: None,
        safety: None,
        plan_hash: None,
        output_sha256: None,
        detail: Some(format!("{}:{}", topo.nodes.len(), topo.edges.len())),
    });
}

fn probe_ast_query(rec: &CorpusRecord) {
    let op = rec.op.as_deref().unwrap_or("");
    let mut qb = QueryBuilder::new();
    match op {
        "ast_set_literal" => {
            qb.r#match()
                .node(Some("n"), vec!["ZzGov0"])
                .set_property("n", "p", "keep")
                .r#return()
                .field("n", "p", None::<&str>);
        }
        "ast_set_null" => {
            qb.r#match()
                .node(Some("n"), vec!["ZzGov0"])
                .set_property("n", "p", LiteralValue::Null)
                .r#return()
                .field("n", "p", None::<&str>);
        }
        "ast_delete" => {
            qb.r#match()
                .node(Some("n"), vec!["ZzGov0"])
                .detach_delete(vec!["n"]);
        }
        "ast_create_node" => {
            qb.create()
                .node(Some("n"), vec!["ZzGov0"])
                .r#return()
                .field("n", "p", None::<&str>);
        }
        "ast_set_map_merge_null" => {
            qb.r#match()
                .node(Some("n"), vec!["ZzGov0"])
                .set_merge(
                    "n",
                    LiteralValue::Map(vec![("p".to_string(), LiteralValue::Null)]),
                )
                .r#return()
                .field("n", "p", None::<&str>);
        }
        "ast_set_non_literal_expr" => {
            let n_views = qb.prop("n", "views");
            let one = qb.literal(1i64);
            let add = qb.math_expr(n_views, BinaryOp::Add, one);
            qb.r#match()
                .node(Some("n"), vec!["ZzGov0"])
                .set_property_expr("n", "views", add)
                .r#return()
                .field("n", "views", None::<&str>);
        }
        _ => return,
    }
    let compiled = qb
        .compile(Dialect::Cypher, &CompileOptions::default())
        .expect("compile ast_query");
    let has_mut = compiled.contains_mutation.unwrap_or(false);
    let has_dest = compiled.contains_destructive_mutation.unwrap_or(false);
    let allowed = !has_dest;
    emit_record(&VerdictRecord {
        key: make_key("layer_a", "rust_ast_protected", "cypher_neo4j", &rec.id),
        case_id: rec.id.clone(),
        layer: "layer_a",
        surface: "rust_ast_protected".to_string(),
        target: "cypher_neo4j".to_string(),
        allowed,
        strictness_rank: if has_dest {
            5
        } else if has_mut {
            2
        } else {
            0
        },
        class: if has_dest {
            "Destructive"
        } else if has_mut {
            "GraphPatternWrite"
        } else {
            "Read"
        }
        .to_string(),
        contains_mutation: has_mut,
        contains_destructive: has_dest,
        recognized: true,
        mutation_clause: compiled.mutation_clause,
        destructive_clause: compiled.destructive_clause,
        error_code: None,
        safety: None,
        plan_hash: None,
        output_sha256: Some(sha256_hex(compiled.statement.as_bytes())),
        detail: Some(compiled.statement),
    });
}

fn probe_migration_raw(rec: &CorpusRecord) {
    let Some(target_raw) = rec.target.as_deref() else {
        return;
    };
    let Some(engine) = parse_engine_target(target_raw) else {
        return;
    };
    let form = rec.step_form.as_deref().unwrap_or("statement");
    let mut raw_files = BTreeMap::new();
    let step = if form == "raw_file" {
        let rel = rec
            .raw_path
            .clone()
            .unwrap_or_else(|| "0001_raw.sql".to_string());
        raw_files.insert(rel.clone(), rec.statement.clone().unwrap_or_default());
        MigrationStep::RawFile {
            dialect: rec.dialect_label.clone(),
            path: rel,
            safety: None,
        }
    } else {
        MigrationStep::Raw {
            dialect: rec.dialect_label.clone(),
            statement: if form == "statement" {
                rec.statement.clone()
            } else {
                None
            },
            statements: if form == "statements" {
                rec.statements.clone().unwrap_or_default()
            } else {
                Vec::new()
            },
            statements_by_dialect: if form == "statements_by_dialect" {
                rec.statements_by_dialect.clone().unwrap_or_default()
            } else {
                BTreeMap::new()
            },
            safety: None,
        }
    };

    let chain = MigrationChain {
        revisions: vec![LoadedRevision {
            revision: MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_corpus".to_string(),
                parent: None,
                description: None,
                upgrade: vec![step],
                downgrade: Vec::new(),
            },
            checksum: "sha256:corpus".to_string(),
            source_path: PathBuf::from("0001_corpus.json"),
            raw_files,
        }],
    };

    let opts = CompileMigrationOptions {
        graph_name: rec.graph_name.clone(),
        protected: true,
        allow_destructive: false,
        ..Default::default()
    };
    // CompileMigrationOptions has no scs field in base 5cd7a72; compile_plan
    // classifies with the base default (SQL scs=on). The scs=off lexical
    // reading is recorded separately on rust_migrate_scs below.
    match compile_plan(
        &chain,
        MigrationDirection::Upgrade,
        None,
        None,
        engine,
        &opts,
    ) {
        Ok(plan) => {
            let step_plan = &plan.revisions[0].steps[0];
            let allowed = step_plan.safety != StepSafety::Destructive;
            let stmts_sha =
                sha256_hex(&serde_json::to_vec(&step_plan.statements).unwrap_or_default());
            emit_record(&VerdictRecord {
                key: make_key("layer_a", "rust_migrate_protected", target_raw, &rec.id),
                case_id: rec.id.clone(),
                layer: "layer_a",
                surface: "rust_migrate_protected".to_string(),
                target: target_raw.to_string(),
                allowed,
                strictness_rank: safety_rank(step_plan.safety),
                class: format!("Step({})", safety_str(step_plan.safety)),
                contains_mutation: true,
                contains_destructive: step_plan.safety == StepSafety::Destructive,
                recognized: true,
                mutation_clause: None,
                destructive_clause: None,
                error_code: None,
                safety: Some(safety_str(step_plan.safety).to_string()),
                plan_hash: Some(plan.plan_hash),
                output_sha256: Some(stmts_sha),
                detail: Some(format!(
                    "scs={};classifier=base_scs_on",
                    rec.scs
                )),
            });
        }
        Err(err) => {
            emit_record(&VerdictRecord {
                key: make_key("layer_a", "rust_migrate_protected", target_raw, &rec.id),
                case_id: rec.id.clone(),
                layer: "layer_a",
                surface: "rust_migrate_protected".to_string(),
                target: target_raw.to_string(),
                allowed: false,
                strictness_rank: 5,
                class: "Error".to_string(),
                contains_mutation: false,
                contains_destructive: true,
                recognized: false,
                mutation_clause: None,
                destructive_clause: None,
                error_code: Some(error_code_str(&err)),
                safety: Some("error".to_string()),
                plan_hash: None,
                output_sha256: None,
                detail: Some(err.to_string()),
            });
        }
    }
    if !rec.scs {
        let raw_text = rec
            .statement
            .clone()
            .or_else(|| rec.statements.as_ref().map(|v| v.join(";\n")))
            .unwrap_or_default();
        let cfg = if target_raw == "age" {
            DialectConfig::sql_postgres_age(false)
        } else {
            DialectConfig::sql_postgres(false)
        };
        let spans: Vec<_> = split_statements(&raw_text, cfg).collect();
        let has_err = spans.iter().any(|s| s.has_error);
        let code_cnt = spans.iter().filter(|s| s.has_code).count();
        emit_record(&VerdictRecord {
            key: make_key("layer_a", "rust_migrate_scs", target_raw, &rec.id),
            case_id: rec.id.clone(),
            layer: "layer_a",
            surface: "rust_migrate_scs".to_string(),
            target: target_raw.to_string(),
            allowed: !has_err,
            strictness_rank: if has_err { 5 } else { 0 },
            class: if has_err { "LexErr" } else { "LexOk" }.to_string(),
            contains_mutation: false,
            contains_destructive: has_err,
            recognized: !has_err,
            mutation_clause: None,
            destructive_clause: None,
            error_code: if has_err {
                Some("UnterminatedQueryText".to_string())
            } else {
                None
            },
            safety: None,
            plan_hash: None,
            output_sha256: None,
            detail: Some(format!(
                "count={code_cnt};scs=false;lex_only=true;classifier=base_scs_on"
            )),
        });
    }
}

fn classify_statement_governance_for_target(stmt: &str, target: &str) -> StatementVerdict {
    // SQL targets keep lexing with standard_conforming_strings=on, as the base does.
    classify_statement(stmt, governance_target_for_str(target))
}

fn probe_migration_declarative(rec: &CorpusRecord) {
    let mut revisions = Vec::new();
    if let Some(steps_val) = rec.steps.as_ref() {
        let mut prev_id: Option<String> = None;
        for (idx, step_val) in steps_val.iter().enumerate() {
            let step: MigrationStep = match serde_json::from_value(step_val.clone()) {
                Ok(step) => step,
                Err(err) => panic!("invalid MigrationStep in {}[{idx}]: {err}", rec.id),
            };
            let rev_id = format!("{:04}_decl", idx + 1);
            revisions.push(LoadedRevision {
                revision: MigrationRevision {
                    schema_version: MIGRATION_SCHEMA_VERSION,
                    id: rev_id.clone(),
                    parent: prev_id,
                    description: None,
                    upgrade: vec![step],
                    downgrade: Vec::new(),
                },
                checksum: format!("sha256:decl_{idx}"),
                source_path: PathBuf::from(format!("{rev_id}.json")),
                raw_files: BTreeMap::new(),
            });
            prev_id = Some(rev_id);
        }
    } else if let Some(step_val) = rec.step.as_ref() {
        let step: MigrationStep = match serde_json::from_value(step_val.clone()) {
            Ok(step) => step,
            Err(err) => panic!("invalid MigrationStep in {}: {err}", rec.id),
        };
        revisions.push(LoadedRevision {
            revision: MigrationRevision {
                schema_version: MIGRATION_SCHEMA_VERSION,
                id: "0001_decl".to_string(),
                parent: None,
                description: None,
                upgrade: vec![step],
                downgrade: Vec::new(),
            },
            checksum: "sha256:decl".to_string(),
            source_path: PathBuf::from("0001_decl.json"),
            raw_files: BTreeMap::new(),
        });
    } else {
        return;
    }

    let chain = MigrationChain { revisions };
    let opts = CompileMigrationOptions {
        graph_name: rec.graph_name.clone(),
        protected: true,
        allow_destructive: false,
        ..Default::default()
    };
    for target_raw in &rec.targets {
        let Some(engine) = parse_engine_target(target_raw) else {
            continue;
        };
        match compile_plan(
            &chain,
            MigrationDirection::Upgrade,
            None,
            None,
            engine,
            &opts,
        ) {
            Ok(plan) => {
                let last_rev = plan.revisions.last().expect("at least one revision");
                let step_plan = &last_rev.steps[0];
                let mut worst = StepSafety::Safe;
                let mut all_stmts = Vec::new();
                for rev in &plan.revisions {
                    for sp in &rev.steps {
                        all_stmts.extend(sp.statements.clone());
                        if safety_rank(sp.safety) > safety_rank(worst) {
                            worst = sp.safety;
                        }
                    }
                }
                let allowed = worst != StepSafety::Destructive;
                let stmts_sha = sha256_hex(&serde_json::to_vec(&all_stmts).unwrap_or_default());
                let _ = step_plan;
                emit_record(&VerdictRecord {
                    key: make_key("layer_a", "rust_migrate_decl", target_raw, &rec.id),
                    case_id: rec.id.clone(),
                    layer: "layer_a",
                    surface: "rust_migrate_decl".to_string(),
                    target: target_raw.clone(),
                    allowed,
                    strictness_rank: safety_rank(worst),
                    class: format!("Step({})", safety_str(worst)),
                    contains_mutation: true,
                    contains_destructive: worst == StepSafety::Destructive,
                    recognized: true,
                    mutation_clause: None,
                    destructive_clause: None,
                    error_code: None,
                    safety: Some(safety_str(worst).to_string()),
                    plan_hash: Some(plan.plan_hash),
                    output_sha256: Some(stmts_sha),
                    detail: None,
                });
            }
            Err(err) => {
                emit_record(&VerdictRecord {
                    key: make_key("layer_a", "rust_migrate_decl", target_raw, &rec.id),
                    case_id: rec.id.clone(),
                    layer: "layer_a",
                    surface: "rust_migrate_decl".to_string(),
                    target: target_raw.clone(),
                    allowed: false,
                    strictness_rank: 5,
                    class: "Error".to_string(),
                    contains_mutation: false,
                    contains_destructive: true,
                    recognized: false,
                    mutation_clause: None,
                    destructive_clause: None,
                    error_code: Some(error_code_str(&err)),
                    safety: Some("error".to_string()),
                    plan_hash: None,
                    output_sha256: None,
                    detail: Some(err.to_string()),
                });
            }
        }
    }
}

fn emit_ddl_result_record(case_id: &str, surface: &str, target: &str, res: Result<String, Error>) {
    let (ok, err_code, sha) = match res {
        Ok(text) => (true, None, Some(sha256_hex(text.as_bytes()))),
        Err(err) => (false, Some(error_code_str(&err)), None),
    };
    emit_record(&VerdictRecord {
        key: make_key("layer_a", surface, target, case_id),
        case_id: case_id.to_string(),
        layer: "layer_a",
        surface: surface.to_string(),
        target: target.to_string(),
        allowed: ok,
        strictness_rank: if ok { 0 } else { 5 },
        class: if ok { "DdlOk" } else { "DdlErr" }.to_string(),
        contains_mutation: false,
        contains_destructive: false,
        recognized: ok,
        mutation_clause: None,
        destructive_clause: None,
        error_code: err_code,
        safety: None,
        plan_hash: None,
        output_sha256: sha,
        detail: None,
    });
}

fn probe_emit_ddl_all(rec: &CorpusRecord) {
    let label = rec.label.as_deref().unwrap_or("ZzGov0Person");
    let prop = rec.prop.as_deref().unwrap_or("email");
    let graph = rec.graph_name.as_deref().unwrap_or("zz_gov0_graph");
    let regconfig = rec.regconfig.as_deref().unwrap_or("simple");
    let rel_name = format!("{label}_REL");

    let node = NodeSchema::new(label, vec![label.to_string()])
        .with_field(FieldDescriptor::new("id", FieldType::Int64).primary_key())
        .with_field(
            FieldDescriptor::new(prop, FieldType::String)
                .unique()
                .indexed(),
        )
        .with_fulltext_index(
            FullTextIndexConfig::new("ft_idx", vec![prop.to_string()]).with_analyzer(regconfig),
        );
    let rel = RelationshipSchema::new(&rel_name, &rel_name)
        .with_endpoints(vec![label.to_string()], vec![label.to_string()])
        .with_field(
            FieldDescriptor::new(prop, FieldType::String)
                .unique()
                .indexed(),
        )
        .with_fulltext_index(
            FullTextIndexConfig::new("rel_ft_idx", vec![prop.to_string()]).with_analyzer(regconfig),
        );

    let reg = SchemaRegistry::new();
    reg.register_node(node.clone()).expect("register node");
    reg.register_relationship(rel.clone())
        .expect("register rel");

    let nodes = [&node];
    let rels = [&rel];
    let model_names = [label, rel_name.as_str()];
    let table_names = [label.to_ascii_lowercase()];

    let emitters_res: Result<Vec<String>, Error> = (|| {
        let mut all = Vec::new();
        // 42 emit_*_ddl* functions
        all.extend(emit_cypher_node_ddl(&node, false));
        all.extend(emit_cypher_rel_ddl(&rel, false));
        all.extend(emit_cypher_drop_node_ddl(&node, false));
        all.extend(emit_cypher_drop_rel_ddl(&rel, false));
        all.extend(emit_memgraph_node_ddl(&node));
        all.extend(emit_memgraph_drop_node_ddl(&node));
        all.extend(emit_memgraph_rel_ddl(&rel));
        all.extend(emit_memgraph_drop_rel_ddl(&rel));
        all.push(emit_cypher25_graph_type_ddl(&nodes, &rels));
        all.push(emit_cypher25_drop_graph_type_ddl());
        all.push(emit_gql_graph_type_ddl(graph, &nodes, &rels));
        all.push(emit_gql_alter_node_ddl(&node));
        all.push(emit_gql_alter_rel_ddl(&rel, Some(label), Some(label)));
        all.push(emit_gql_drop_graph_type_ddl(graph));
        all.push(emit_node_table_ddl(&node, "postgres")?);
        all.push(emit_rel_table_ddl(&rel, &nodes, "postgres")?);
        all.extend(emit_table_ddl(&nodes, &rels, "duckdb")?);
        all.push(emit_pgq_property_graph_ddl(graph, &nodes, &rels)?);
        all.push(emit_pgq_property_graph_ddl_with_dialect(
            graph, &nodes, &rels, "duckdb",
        )?);
        all.push(emit_pgq_alter_add_vertex_tables_ddl(
            graph, &nodes, "postgres",
        )?);
        all.push(emit_pgq_alter_add_edge_tables_ddl(
            graph, &nodes, &rels, "postgres",
        )?);
        all.push(emit_pgq_alter_drop_vertex_tables_ddl(graph, &table_names));
        all.push(emit_pgq_alter_drop_edge_tables_ddl(graph, &table_names));
        all.extend(emit_pgq_schema_ddl(graph, &nodes, &rels, "postgres")?);
        all.push(emit_pgq_drop_property_graph_ddl(graph));
        all.push(emit_pgq_drop_property_graph_ddl_with_dialect(
            graph, "duckdb",
        )?);
        all.extend(emit_node_index_ddl(&node, "cypher")?);
        all.extend(emit_node_index_ddl_with_graph(&node, "age", Some(graph))?);
        all.extend(emit_rel_index_ddl(&rel, "cypher")?);
        all.extend(emit_rel_index_ddl_with_graph(
            &rel,
            "postgres",
            Some(graph),
        )?);
        all.extend(emit_node_constraint_ddl(&node, "cypher", false)?);
        all.extend(emit_node_constraint_ddl_with_graph(
            &node,
            "falkordb",
            false,
            Some(graph),
        )?);
        all.extend(emit_rel_constraint_ddl(&rel, "cypher", false)?);
        all.extend(emit_rel_constraint_ddl_with_graph(
            &rel,
            "postgres",
            false,
            Some(graph),
        )?);
        all.extend(emit_node_drop_index_ddl(&node, "cypher")?);
        all.extend(emit_node_drop_index_ddl_with_graph(
            &node,
            "age",
            Some(graph),
        )?);
        all.extend(emit_rel_drop_index_ddl(&rel, "cypher")?);
        all.extend(emit_rel_drop_index_ddl_with_graph(
            &rel,
            "postgres",
            Some(graph),
        )?);
        all.extend(emit_node_drop_constraint_ddl(&node, "cypher", false)?);
        all.extend(emit_node_drop_constraint_ddl_with_graph(
            &node,
            "falkordb",
            false,
            Some(graph),
        )?);
        all.extend(emit_rel_drop_constraint_ddl(&rel, "cypher", false)?);
        all.extend(emit_rel_drop_constraint_ddl_with_graph(
            &rel,
            "postgres",
            false,
            Some(graph),
        )?);

        // 38 SchemaRegistry::generate_*_ddl* methods
        all.extend(reg.generate_cypher_ddl(false));
        all.extend(
            reg.generate_node_cypher_ddl(label, false)
                .unwrap_or_default(),
        );
        all.extend(
            reg.generate_rel_cypher_ddl(&rel_name, false)
                .unwrap_or_default(),
        );
        all.extend(reg.generate_cypher_drop_ddl(false));
        all.extend(
            reg.generate_node_cypher_drop_ddl(label, false)
                .unwrap_or_default(),
        );
        all.extend(
            reg.generate_rel_cypher_drop_ddl(&rel_name, false)
                .unwrap_or_default(),
        );
        all.extend(reg.generate_memgraph_ddl());
        all.extend(reg.generate_node_memgraph_ddl(label).unwrap_or_default());
        all.extend(reg.generate_rel_memgraph_ddl(&rel_name).unwrap_or_default());
        all.extend(reg.generate_memgraph_drop_ddl());
        all.extend(
            reg.generate_node_memgraph_drop_ddl(label)
                .unwrap_or_default(),
        );
        all.extend(
            reg.generate_rel_memgraph_drop_ddl(&rel_name)
                .unwrap_or_default(),
        );
        all.push(reg.generate_gql_graph_type_ddl(graph));
        all.push(reg.generate_gql_graph_type_ddl_for(graph, &model_names));
        all.extend(reg.generate_gql_alter_node_ddl(label));
        all.extend(reg.generate_gql_alter_rel_ddl(&rel_name, Some(label), Some(label)));
        all.push(reg.generate_gql_drop_graph_type_ddl(graph));
        all.push(reg.generate_cypher25_graph_type_ddl());
        all.push(reg.generate_cypher25_graph_type_ddl_for(&model_names));
        all.push(reg.generate_cypher25_drop_graph_type_ddl());
        all.push(reg.generate_pgq_ddl(graph)?);
        all.push(reg.generate_pgq_ddl_with_dialect(graph, "duckdb")?);
        all.push(reg.generate_pgq_ddl_for(graph, &model_names)?);
        all.push(reg.generate_pgq_ddl_for_with_dialect(graph, &model_names, "duckdb")?);
        all.extend(reg.generate_table_ddl("postgres")?);
        all.extend(reg.generate_table_ddl_for(&model_names, "duckdb")?);
        all.extend(reg.generate_pgq_schema_ddl(graph, "postgres")?);
        all.extend(reg.generate_pgq_schema_ddl_for(graph, &model_names, "postgres")?);
        all.push(reg.generate_pgq_drop_ddl(graph));
        all.push(reg.generate_pgq_drop_ddl_with_dialect(graph, "duckdb")?);
        all.extend(reg.generate_index_ddl("postgres", Some(&model_names))?);
        all.extend(reg.generate_index_ddl_with_graph("age", Some(&[label]), Some(graph))?);
        all.extend(reg.generate_constraint_ddl("cypher", Some(&model_names), false)?);
        all.extend(reg.generate_constraint_ddl_with_graph(
            "falkordb",
            Some(&model_names),
            false,
            Some(graph),
        )?);
        all.extend(reg.generate_drop_index_ddl("postgres", Some(&model_names))?);
        all.extend(reg.generate_drop_index_ddl_with_graph("age", Some(&[label]), Some(graph))?);
        all.extend(reg.generate_drop_constraint_ddl("cypher", Some(&model_names), false)?);
        all.extend(reg.generate_drop_constraint_ddl_with_graph(
            "falkordb",
            Some(&model_names),
            false,
            Some(graph),
        )?);
        Ok(all)
    })();

    emit_ddl_result_record(
        &rec.id,
        "rust_ddl_emit_all",
        "all_80",
        emitters_res.map(|v| v.join("\n")),
    );
}

fn probe_ddl_identifier(rec: &CorpusRecord) {
    let op = rec.op.as_deref().unwrap_or("");
    match op {
        "validate_graph_name" => {
            let name = rec.name.as_deref().unwrap_or("");
            for target in &rec.targets {
                let res: Result<String, Error> = match target.as_str() {
                    "age" => {
                        let mut emitter = AgeEmitter::new(name);
                        let mut qb = QueryBuilder::new();
                        qb.r#match()
                            .node(Some("n"), vec!["Person"])
                            .r#return()
                            .field("n", "id", None::<&str>);
                        let (arena, root) = qb.try_build().expect("build");
                        emitter.visit_query(&arena, root).map(|c| c.statement)
                    }
                    "postgres_pgq" => {
                        let mut emitter = SqlPgqEmitter::new(name);
                        let mut qb = QueryBuilder::new();
                        qb.r#match()
                            .node(Some("n"), vec!["Person"])
                            .r#return()
                            .field("n", "id", None::<&str>);
                        let (arena, root) = qb.try_build().expect("build");
                        emitter.visit_query(&arena, root).map(|c| c.statement)
                    }
                    "duck_pgq" => {
                        let node = NodeSchema::new("Person", vec!["Person".to_string()])
                            .with_field(FieldDescriptor::new("id", FieldType::Int64).primary_key());
                        emit_pgq_property_graph_ddl_with_dialect(name, &[&node], &[], "duckdb")
                    }
                    "falkordb" => {
                        let node = NodeSchema::new("Person", vec!["Person".to_string()])
                            .with_field(FieldDescriptor::new("id", FieldType::Int64).unique());
                        emit_node_constraint_ddl_with_graph(&node, "falkordb", false, Some(name))
                            .map(|v| v.join("\n"))
                    }
                    _ => continue,
                };
                let (ok, err_code, sha) = match res {
                    Ok(text) => (true, None, Some(sha256_hex(text.as_bytes()))),
                    Err(err) => (false, Some(error_code_str(&err)), None),
                };
                emit_record(&VerdictRecord {
                    key: make_key("layer_a", "rust_ddl_graph_name", target, &rec.id),
                    case_id: rec.id.clone(),
                    layer: "layer_a",
                    surface: "rust_ddl_graph_name".to_string(),
                    target: target.clone(),
                    allowed: ok,
                    strictness_rank: if ok { 0 } else { 5 },
                    class: if ok { "ValidIdent" } else { "RejectedIdent" }.to_string(),
                    contains_mutation: false,
                    contains_destructive: false,
                    recognized: ok,
                    mutation_clause: None,
                    destructive_clause: None,
                    error_code: err_code,
                    safety: None,
                    plan_hash: None,
                    output_sha256: sha,
                    detail: None,
                });
            }
        }
        "emit_ddl" => {
            let label = rec.label.as_deref().unwrap_or("Person");
            let prop = rec.prop.as_deref().unwrap_or("name");
            let regconfig = rec.regconfig.as_deref().unwrap_or("simple");
            for target in &rec.targets {
                let mut node = NodeSchema::new(label, vec![label.to_string()])
                    .with_field(FieldDescriptor::new("id", FieldType::Int64).primary_key())
                    .with_field(FieldDescriptor::new(prop, FieldType::String).indexed());
                node = node.with_fulltext_index(
                    FullTextIndexConfig::new("ft_idx", vec![prop.to_string()])
                        .with_analyzer(regconfig),
                );
                let res: Result<String, Error> = match target.as_str() {
                    "age" => emit_node_index_ddl_with_graph(&node, "age", Some("zz_gov0_graph"))
                        .map(|v| v.join("\n")),
                    "postgres_pgq" => emit_node_index_ddl_with_graph(&node, "postgres", None)
                        .map(|v| v.join("\n")),
                    "cypher_neo4j" => Ok(emit_cypher_node_ddl(&node, false).join("\n")),
                    _ => continue,
                };
                emit_ddl_result_record(&rec.id, "rust_ddl_emit", target, res);
            }
        }
        "emit_ddl_all" => probe_emit_ddl_all(rec),
        "compile_plan_ident" => {
            let label = rec.label.as_deref().unwrap_or("ZzGov0Person");
            let prop = rec.prop.as_deref().unwrap_or("email");
            let step_val = serde_json::json!({
                "kind": "create_node",
                "name": label,
                "labels": [label],
                "primary_key": "id",
                "properties": {
                    "id": {"type": "INTEGER", "nullable": false, "primary_key": true},
                    prop: {"type": "STRING", "nullable": false, "unique": true}
                }
            });
            let step: MigrationStep = serde_json::from_value(step_val).expect("valid step");
            let chain = MigrationChain {
                revisions: vec![LoadedRevision {
                    revision: MigrationRevision {
                        schema_version: MIGRATION_SCHEMA_VERSION,
                        id: "0001_ident".to_string(),
                        parent: None,
                        description: None,
                        upgrade: vec![step],
                        downgrade: Vec::new(),
                    },
                    checksum: "sha256:ident".to_string(),
                    source_path: PathBuf::from("0001_ident.json"),
                    raw_files: BTreeMap::new(),
                }],
            };
            let opts = CompileMigrationOptions {
                graph_name: rec.graph_name.clone(),
                protected: true,
                allow_destructive: false,
                ..Default::default()
            };
            for target_raw in &rec.targets {
                let Some(engine) = parse_engine_target(target_raw) else {
                    continue;
                };
                match compile_plan(
                    &chain,
                    MigrationDirection::Upgrade,
                    None,
                    None,
                    engine,
                    &opts,
                ) {
                    Ok(plan) => {
                        let step_plan = &plan.revisions[0].steps[0];
                        let allowed = step_plan.safety != StepSafety::Destructive;
                        let stmts_sha = sha256_hex(
                            &serde_json::to_vec(&step_plan.statements).unwrap_or_default(),
                        );
                        emit_record(&VerdictRecord {
                            key: make_key("layer_a", "rust_ddl_compile_plan", target_raw, &rec.id),
                            case_id: rec.id.clone(),
                            layer: "layer_a",
                            surface: "rust_ddl_compile_plan".to_string(),
                            target: target_raw.clone(),
                            allowed,
                            strictness_rank: safety_rank(step_plan.safety),
                            class: format!("Step({})", safety_str(step_plan.safety)),
                            contains_mutation: true,
                            contains_destructive: step_plan.safety == StepSafety::Destructive,
                            recognized: true,
                            mutation_clause: None,
                            destructive_clause: None,
                            error_code: None,
                            safety: Some(safety_str(step_plan.safety).to_string()),
                            plan_hash: Some(plan.plan_hash),
                            output_sha256: Some(stmts_sha),
                            detail: None,
                        });
                    }
                    Err(err) => {
                        emit_record(&VerdictRecord {
                            key: make_key("layer_a", "rust_ddl_compile_plan", target_raw, &rec.id),
                            case_id: rec.id.clone(),
                            layer: "layer_a",
                            surface: "rust_ddl_compile_plan".to_string(),
                            target: target_raw.clone(),
                            allowed: false,
                            strictness_rank: 5,
                            class: "Error".to_string(),
                            contains_mutation: false,
                            contains_destructive: true,
                            recognized: false,
                            mutation_clause: None,
                            destructive_clause: None,
                            error_code: Some(error_code_str(&err)),
                            safety: Some("error".to_string()),
                            plan_hash: None,
                            output_sha256: None,
                            detail: Some(err.to_string()),
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

fn main() {
    for arg in env::args().skip(1) {
        let content = fs::read_to_string(&arg)
            .unwrap_or_else(|err| panic!("failed to read corpus file {arg}: {err}"));
        for (line_no, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let rec: CorpusRecord = serde_json::from_str(trimmed).unwrap_or_else(|err| {
                panic!(
                    "failed to parse {arg}:{} as CorpusRecord: {err}",
                    line_no + 1
                )
            });
            match rec.kind.as_str() {
                "statement" => probe_statement(&rec),
                "ast_query" => probe_ast_query(&rec),
                "migration_raw" => probe_migration_raw(&rec),
                "migration_declarative" => probe_migration_declarative(&rec),
                "ddl_identifier" => probe_ddl_identifier(&rec),
                _ => {}
            }
        }
    }
}
