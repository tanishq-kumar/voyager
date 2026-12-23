#![cfg(feature = "serde")]
//! Cypher 25 target coverage for the shared query dialect.

use serde_json::json;
use voyager_ogm::ast::{BinaryOp, LiteralValue, PathMode};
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
    let compiled =
        compile_bulk_create(&["Person"], &["name"], "batch", "row", "cypher_25").unwrap();
    assert_eq!(
        compiled.statement,
        "UNWIND $batch AS row CREATE (_person_0:Person) SET _person_0.name = row.name"
    );
}

#[test]
fn cypher_25_rewrites_cardinality_and_keeps_accepted_gql_spellings() {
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
         character_length(p.path) AS character_length, lower(p.name) AS lower, upper(p.tags) AS upper"
    );
}

#[test]
fn cypher_and_cypher_25_function_alias_table_is_symmetric() {
    enum Expected {
        Unsupported,
        Emitted(&'static str),
    }

    struct Case {
        alias: &'static str,
        has_arg: bool,
        cypher: Expected,
        cypher_25: Expected,
    }

    let cases = [
        Case {
            alias: "ceiling",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("ceiling"),
        },
        Case {
            alias: "ln",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("ln"),
        },
        Case {
            alias: "duration_between",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("duration_between"),
        },
        Case {
            alias: "collect_list",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("collect_list"),
        },
        Case {
            alias: "percentile_cont",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("percentile_cont"),
        },
        Case {
            alias: "percentile_disc",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("percentile_disc"),
        },
        Case {
            alias: "stdev_samp",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("stdev_samp"),
        },
        Case {
            alias: "stdev_pop",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("stdev_pop"),
        },
        Case {
            alias: "local_datetime",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("local_datetime"),
        },
        Case {
            alias: "local_datetime",
            has_arg: false,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("localdatetime"),
        },
        Case {
            alias: "local_time",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("local_time"),
        },
        Case {
            alias: "local_time",
            has_arg: false,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("localtime"),
        },
        Case {
            alias: "zoned_datetime",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("zoned_datetime"),
        },
        Case {
            alias: "zoned_datetime",
            has_arg: false,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("datetime"),
        },
        Case {
            alias: "zoned_time",
            has_arg: true,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("zoned_time"),
        },
        Case {
            alias: "zoned_time",
            has_arg: false,
            cypher: Expected::Unsupported,
            cypher_25: Expected::Emitted("time"),
        },
        Case {
            alias: "char_length",
            has_arg: true,
            cypher: Expected::Emitted("size"),
            cypher_25: Expected::Emitted("char_length"),
        },
        Case {
            alias: "character_length",
            has_arg: true,
            cypher: Expected::Emitted("size"),
            cypher_25: Expected::Emitted("character_length"),
        },
        Case {
            alias: "lower",
            has_arg: true,
            cypher: Expected::Emitted("toLower"),
            cypher_25: Expected::Emitted("lower"),
        },
        Case {
            alias: "upper",
            has_arg: true,
            cypher: Expected::Emitted("toUpper"),
            cypher_25: Expected::Emitted("upper"),
        },
        Case {
            alias: "path_length",
            has_arg: true,
            cypher: Expected::Emitted("length"),
            cypher_25: Expected::Emitted("path_length"),
        },
        Case {
            alias: "cardinality",
            has_arg: true,
            cypher: Expected::Emitted("size"),
            cypher_25: Expected::Emitted("size"),
        },
        Case {
            alias: "distance",
            has_arg: true,
            cypher: Expected::Emitted("point.distance"),
            cypher_25: Expected::Emitted("point.distance"),
        },
        Case {
            alias: "point.distance",
            has_arg: true,
            cypher: Expected::Emitted("point.distance"),
            cypher_25: Expected::Emitted("point.distance"),
        },
        Case {
            alias: "point_distance",
            has_arg: true,
            cypher: Expected::Emitted("point.distance"),
            cypher_25: Expected::Emitted("point.distance"),
        },
    ];

    for case in cases {
        for (dialect, expected) in [
            (Dialect::Cypher, &case.cypher),
            (Dialect::Cypher25, &case.cypher_25),
        ] {
            let mut builder = QueryBuilder::new();
            builder.match_node(Some("p"), vec!["Person"]);
            let args = if case.has_arg {
                vec![builder.prop("p", "name")]
            } else {
                Vec::new()
            };
            let call = builder.function(case.alias, args);
            builder.select_expr(call, Some("value"));

            match expected {
                Expected::Unsupported => {
                    let error = compile(&builder, dialect.clone(), &options())
                        .expect_err("expected UnsupportedFeature");
                    assert_eq!(
                        error.code(),
                        ErrorCode::UnsupportedFeature,
                        "{} on {dialect}",
                        case.alias
                    );
                    let message = error.to_string();
                    assert!(message.contains(case.alias), "{message}");
                    assert!(message.contains("cypher_25"), "{message}");
                }
                Expected::Emitted(emitted) => {
                    let compiled = compile(&builder, dialect.clone(), &options())
                        .unwrap_or_else(|e| panic!("{} on {dialect}: {e}", case.alias));
                    let expected_call = if case.has_arg {
                        format!("{emitted}(p.name)")
                    } else {
                        format!("{emitted}()")
                    };
                    assert!(
                        compiled.statement.contains(&expected_call),
                        "{} (has_arg={}) on {dialect}: got {}",
                        case.alias,
                        case.has_arg,
                        compiled.statement
                    );
                }
            }
        }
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

#[test]
fn cypher_25_emits_native_let_and_filter_and_cypher_avoids_double_where() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let active_prop = builder.prop("p", "active");
    let true_lit = builder.literal(true);
    let where_pred = builder.binary_expr(active_prop, BinaryOp::Eq, true_lit);
    builder.where_predicate(where_pred);

    let age_prop = builder.prop("p", "age");
    let one = builder.literal(1i64);
    let next_age_expr = builder.binary_expr(age_prop, BinaryOp::Add, one);
    builder.let_("next_age", next_age_expr);

    let next_age_ident = builder.ident("next_age");
    let thirty = builder.literal(30i64);
    let filter_pred = builder.binary_expr(next_age_ident, BinaryOp::Gt, thirty);
    builder.filter_(filter_pred);
    builder.field("p", "name", None::<String>);

    let cypher_25 = compile(&builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        cypher_25.statement,
        "MATCH (p:Person {active: $__v0}) LET next_age = p.age + $__v1 FILTER next_age > $__v2 RETURN p.name"
    );

    // MATCH ... WHERE ... + FilterClause without intervening LET must never emit double WHERE.
    let mut filter_after_where = QueryBuilder::new();
    filter_after_where.match_node(Some("p"), vec!["Person"]);
    let p_age = filter_after_where.prop("p", "age");
    let min_age = filter_after_where.literal(18i64);
    let gt_pred = filter_after_where.binary_expr(p_age, BinaryOp::Gt, min_age);
    filter_after_where.where_predicate(gt_pred);

    let p_score = filter_after_where.prop("p", "score");
    let min_score = filter_after_where.literal(50i64);
    let score_pred = filter_after_where.binary_expr(p_score, BinaryOp::Gt, min_score);
    filter_after_where.filter_(score_pred);

    let p_rank = filter_after_where.prop("p", "rank");
    let max_rank = filter_after_where.literal(10i64);
    let rank_pred = filter_after_where.binary_expr(p_rank, BinaryOp::Lt, max_rank);
    filter_after_where.filter_(rank_pred);
    filter_after_where.field("p", "name", None::<String>);

    let c25_multi = compile(&filter_after_where, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        c25_multi.statement,
        "MATCH (p:Person) WHERE p.age > $__v0 FILTER p.score > $__v1 FILTER p.rank < $__v2 RETURN p.name"
    );

    for dialect in [Dialect::Cypher, Dialect::FalkorDb] {
        let compiled = compile(&filter_after_where, dialect.clone(), &options()).unwrap();
        assert_eq!(
            compiled.statement,
            "MATCH (p:Person) WHERE p.age > $__v0 WITH * WHERE p.score > $__v1 WITH * WHERE p.rank < $__v2 RETURN p.name",
            "{dialect}"
        );
    }

    let age_compiled = compile(&filter_after_where, Dialect::age("age_graph"), &options()).unwrap();
    assert!(
        age_compiled.statement.contains(
            "WHERE p.age > $__v0 WITH * WHERE p.score > $__v1 WITH * WHERE p.rank < $__v2"
        ),
        "{}",
        age_compiled.statement
    );

    // UNWIND + FilterClause also lowers to WITH * WHERE on openCypher and FILTER on cypher_25.
    let mut unwind_filter = QueryBuilder::new();
    let list = unwind_filter.literal(LiteralValue::List(vec![
        1i64.into(),
        2i64.into(),
        3i64.into(),
    ]));
    unwind_filter.unwind(list, "x");
    let x = unwind_filter.ident("x");
    let one = unwind_filter.literal(1i64);
    let x_gt = unwind_filter.binary_expr(x, BinaryOp::Gt, one);
    unwind_filter.filter_(x_gt);
    let x_ret = unwind_filter.ident("x");
    unwind_filter.select_expr(x_ret, None::<String>);

    let c25_unwind = compile(&unwind_filter, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        c25_unwind.statement,
        "UNWIND $__v0 AS x FILTER x > $__v1 RETURN x"
    );
    let c5_unwind = compile(&unwind_filter, Dialect::Cypher, &options()).unwrap();
    assert_eq!(
        c5_unwind.statement,
        "UNWIND $__v0 AS x WITH * WHERE x > $__v1 RETURN x"
    );
}

#[test]
fn cypher_25_emits_supported_path_modes_and_warns_only_when_unsupported() {
    // Trail -> DIFFERENT RELATIONSHIPS (no warning)
    let mut trail_builder = QueryBuilder::new();
    trail_builder
        .r#match()
        .path_mode(PathMode::Trail)
        .path_variable("p")
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .hops(1, 3)
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);
    let trail = compile(&trail_builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        trail.statement,
        "MATCH DIFFERENT RELATIONSHIPS p = (a:Person)-[r:KNOWS*1..3]->(b:Person) RETURN b.name"
    );
    assert!(trail.warnings.is_empty(), "{:?}", trail.warnings);

    // Bounded Walk -> REPEATABLE ELEMENTS (no warning)
    let mut walk_bounded = QueryBuilder::new();
    walk_bounded
        .r#match()
        .path_mode(PathMode::Walk)
        .path_variable("p")
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .hops(1, 3)
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);
    let walk = compile(&walk_bounded, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        walk.statement,
        "MATCH REPEATABLE ELEMENTS p = (a:Person)-[r:KNOWS*1..3]->(b:Person) RETURN b.name"
    );
    assert!(walk.warnings.is_empty(), "{:?}", walk.warnings);

    // Unbounded Walk -> omitted + warning
    let mut walk_unbounded = QueryBuilder::new();
    walk_unbounded
        .r#match()
        .path_mode(PathMode::Walk)
        .path_variable("p")
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .hops_opt(Some(1), None)
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);
    let walk_unb = compile(&walk_unbounded, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        walk_unb.statement,
        "MATCH p = (a:Person)-[r:KNOWS*1..]->(b:Person) RETURN b.name"
    );
    assert_eq!(walk_unb.warnings.len(), 1, "{:?}", walk_unb.warnings);

    // Acyclic -> ACYCLIC with quantified relationship syntax for var-length (no warning)
    let mut acyclic_var = QueryBuilder::new();
    acyclic_var
        .r#match()
        .path_mode(PathMode::Acyclic)
        .path_variable("p")
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .hops(1, 3)
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);
    let acyclic = compile(&acyclic_var, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        acyclic.statement,
        "MATCH p = ACYCLIC (a:Person)-[r:KNOWS]->{1,3}(b:Person) RETURN b.name"
    );
    assert!(acyclic.warnings.is_empty(), "{:?}", acyclic.warnings);

    // Simple -> omitted + warning
    let mut simple_builder = QueryBuilder::new();
    simple_builder
        .r#match()
        .path_mode(PathMode::Simple)
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);
    let simple = compile(&simple_builder, Dialect::Cypher25, &options()).unwrap();
    assert_eq!(
        simple.statement,
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN b.name"
    );
    assert_eq!(simple.warnings.len(), 1, "{:?}", simple.warnings);

    // warnings_for_path_mode unit checks
    assert!(
        Dialect::Cypher25
            .warnings_for_path_mode(Some("acyclic"))
            .is_empty()
    );
    assert!(
        Dialect::Cypher25
            .warnings_for_path_mode(Some("trail"))
            .is_empty()
    );
    assert!(
        Dialect::Cypher25
            .warnings_for_path_mode(Some("walk"))
            .is_empty()
    );
    assert_eq!(
        Dialect::Cypher25
            .warnings_for_path_mode(Some("simple"))
            .len(),
        1
    );
    for mode in ["acyclic", "trail", "walk", "simple"] {
        assert_eq!(
            Dialect::Cypher.warnings_for_path_mode(Some(mode)).len(),
            1,
            "{mode}"
        );
        assert_eq!(
            Dialect::FalkorDb.warnings_for_path_mode(Some(mode)).len(),
            1,
            "{mode}"
        );
    }
}
