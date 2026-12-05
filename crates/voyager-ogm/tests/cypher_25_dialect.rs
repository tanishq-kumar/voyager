//! Cypher 25 target coverage for the shared query dialect.

use serde_json::json;
use voyager_ogm::emitters::CypherEmitter;
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::{
    CompileOptions, DdlDialect, Dialect, ErrorCode, QueryBuilder, SUPPORTED_QUERY_DIALECTS,
    bulk::compile_bulk_create, compile, spec,
};

fn options() -> CompileOptions {
    CompileOptions::default()
}

#[test]
fn cypher_25_is_a_canonical_dialect_name_without_aliases() {
    assert_eq!("cypher_25".parse::<Dialect>().unwrap(), Dialect::Cypher25);
    assert_eq!(
        "  CYPHER_25 ".parse::<Dialect>().unwrap(),
        Dialect::Cypher25
    );
    assert_eq!(Dialect::Cypher25.canonical_name(), "cypher_25");
    assert_eq!(Dialect::Cypher25.to_string(), "cypher_25");
    assert!(Dialect::Cypher25.is_cypher_family());
    assert!(SUPPORTED_QUERY_DIALECTS.contains(&"cypher_25"));

    for alias in ["cypher25", "cypher-25", "cypher v25"] {
        let error = alias
            .parse::<Dialect>()
            .expect_err("Cypher 25 must not accept aliases");
        assert_eq!(error.code(), ErrorCode::UnsupportedDialect, "{alias}");
    }
}

#[test]
fn cypher_25_keeps_default_and_ddl_families() {
    assert_eq!(Dialect::default(), Dialect::Cypher);
    assert_eq!(
        DdlDialect::try_from(Dialect::Cypher25).unwrap(),
        DdlDialect::Cypher
    );
    assert_eq!(DdlDialect::parse_str("cypher_25"), Some(DdlDialect::Cypher));
}

fn label_predicate_query() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("i"), vec!["Node"]);
    let predicate = builder.label_predicate("i", vec!["A".to_string(), "B".to_string()]);
    builder
        .where_predicate(predicate)
        .field("i", "name", None::<String>);
    builder
}

#[test]
fn cypher_25_emits_is_labeled_and_cypher_is_byte_identical() {
    let builder = label_predicate_query();
    let cypher = compile(&builder, Dialect::Cypher, &options()).unwrap();
    assert_eq!(cypher.statement, "MATCH (i:Node) WHERE i:A:B RETURN i.name");

    let cypher_25 = compile(&builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        cypher_25.statement,
        "MATCH (i:Node) WHERE i IS LABELED A&B RETURN i.name"
    );
}

fn collect_list_query() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let name = builder.prop("p", "name");
    let call = builder.function("collect_list", vec![name]);
    builder.select_expr(call, Some("names"));
    builder
}

#[test]
fn cypher_25_accepts_collect_list_and_cypher_rejects_it() {
    let builder = collect_list_query();
    let cypher_25 = compile(&builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        cypher_25.statement,
        "MATCH (p:Person) RETURN collect_list(p.name) AS names"
    );

    let error = compile(&builder, Dialect::Cypher, &options())
        .expect_err("openCypher has no collect_list alias");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    let message = error.to_string();
    assert!(message.contains("collect_list"), "{message}");
    assert!(message.contains("cypher_25"), "{message}");
}

#[test]
fn cypher_25_keeps_the_gql_path_length_alias() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let path = builder.ident("p");
    let call = builder.function("path_length", vec![path]);
    builder.select_expr(call, Some("len"));

    let cypher = compile(&builder, Dialect::Cypher, &options()).unwrap();
    assert_eq!(cypher.statement, "MATCH (p:Person) RETURN length(p) AS len");

    let cypher_25 = compile(&builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        cypher_25.statement,
        "MATCH (p:Person) RETURN path_length(p) AS len"
    );
}

#[test]
fn query_spec_compiles_on_cypher_25() {
    let spec_doc = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "i", ["Node"]]]],
                     "where": ["label", "i", ["A"]]}],
        "projections": [["field", "i", "name", null]]
    });
    let spec_options = spec::SpecCompileOptions {
        use_cache: false,
        ..spec::SpecCompileOptions::default()
    };
    let compiled = spec::compile(&spec_doc, "cypher_25", &spec_options).unwrap();
    assert_eq!(
        compiled.compiled.statement,
        "MATCH (i:Node) WHERE i IS LABELED A RETURN i.name"
    );

    let cypher = spec::compile(&spec_doc, "cypher", &spec_options).unwrap();
    assert_eq!(
        cypher.compiled.statement,
        "MATCH (i:Node) WHERE i:A RETURN i.name"
    );
}

#[test]
fn bulk_compile_accepts_cypher_25() {
    let compiled = compile_bulk_create("Person", &["name"], "batch", "row", "cypher_25").unwrap();
    assert_eq!(
        compiled.statement,
        "UNWIND $batch AS row CREATE (_person_0:Person) SET _person_0.name = row.name"
    );
}

#[test]
fn cypher_25_rewrites_rejected_aliases_and_keeps_accepted_gql_spellings() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let args = [
        builder.prop("p", "name"),
        builder.prop("p", "tags"),
        builder.prop("p", "path"),
    ];
    for (index, name) in [
        "cardinality",
        "char_length",
        "character_length",
        "lower",
        "upper",
    ]
    .into_iter()
    .enumerate()
    {
        let call = builder.function(name, vec![args[index % args.len()]]);
        builder.select_expr(call, Some(name));
    }

    let cypher = compile(&builder, Dialect::Cypher, &options()).unwrap();
    assert_eq!(
        cypher.statement,
        "MATCH (p:Person) RETURN size(p.name) AS cardinality, size(p.tags) AS char_length, \
         size(p.path) AS character_length, toLower(p.name) AS lower, toUpper(p.tags) AS upper"
    );

    let cypher_25 = compile(&builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        cypher_25.statement,
        "MATCH (p:Person) RETURN size(p.name) AS cardinality, char_length(p.tags) AS char_length, \
         size(p.path) AS character_length, lower(p.name) AS lower, toUpper(p.tags) AS upper"
    );
}

#[test]
fn cypher_rejects_every_cypher_25_only_function_alias() {
    for name in [
        "ceiling",
        "ln",
        "local_time",
        "local_datetime",
        "zoned_time",
        "zoned_datetime",
        "duration_between",
        "collect_list",
        "percentile_cont",
        "percentile_disc",
        "stdev_samp",
        "stdev_pop",
    ] {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        let value = builder.prop("p", "name");
        let call = builder.function(name, vec![value]);
        builder.select_expr(call, Some("value"));

        let error = compile(&builder, Dialect::Cypher, &options())
            .expect_err("openCypher has no Cypher 25 GQL function alias");
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{name}");
        let message = error.to_string();
        assert!(message.contains(name), "{name}: {message}");
        assert!(message.contains("cypher_25"), "{name}: {message}");

        let compiled = compile(&builder, Dialect::Cypher25, &options()).unwrap();
        let emitted = match name {
            "local_datetime" => "localdatetime",
            "local_time" => "localtime",
            "zoned_datetime" => "datetime",
            "zoned_time" => "time",
            other => other,
        };
        assert!(
            compiled.statement.contains(&format!("{emitted}(p.name)")),
            "{name}: {}",
            compiled.statement
        );
    }
}

#[test]
fn default_cypher_emitter_matches_new() {
    let builder = collect_list_query();
    let (arena, root) = builder.build();

    let error = CypherEmitter::default()
        .visit_query(&arena, root)
        .expect_err("collect_list needs cypher_25");
    assert_eq!(error.code(), ErrorCode::UnsupportedFeature);
    let message = error.to_string();
    assert!(message.contains("Dialect 'cypher'"), "{message}");
    assert!(!message.contains("Dialect ''"), "{message}");
}

#[test]
fn cypher_25_is_a_neo4j_engine_alias() {
    use voyager_ogm::schema_diff::EngineTarget;

    assert_eq!(
        EngineTarget::parse("cypher_25", None).unwrap(),
        EngineTarget::Neo4jCommunity
    );
    assert_eq!(
        EngineTarget::parse("cypher_25", Some("enterprise")).unwrap(),
        EngineTarget::Neo4jEnterprise
    );
}

#[test]
fn cypher_25_subqueries_keep_the_dialect() {
    let spec_doc = json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr",
            ["exists", {"matches": [{
                "paths": [[["node", "f", ["Person"]]]],
                "where": ["label", "f", ["Employee"]]
            }]}],
            "has_friend"]
        ]
    });
    let spec_options = spec::SpecCompileOptions {
        use_cache: false,
        ..spec::SpecCompileOptions::default()
    };
    let compiled = spec::compile(&spec_doc, "cypher_25", &spec_options).unwrap();
    assert_eq!(
        compiled.compiled.statement,
        "MATCH (p:Person) RETURN EXISTS { MATCH (f:Person) WHERE f IS LABELED Employee } AS has_friend"
    );
}
