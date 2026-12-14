//! Integration tests for `Dialect`, `compile`, `DdlDialect` conversion,
//! and default `OptimizationLevel::Standard` behavior (#401, #403).

use voyager_ogm::ast::{BinaryOp, PathMode};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::{
    CompileOptions, DdlDialect, Dialect, ErrorCode, compile, unsupported_query_dialect_message,
};

#[test]
fn dialect_from_str_accepts_all_canonical_and_alias_spellings() {
    for raw in [
        "cypher",
        "opencypher",
        "neo4j",
        "memgraph",
        "CYPHER",
        "  Neo4j  ",
    ] {
        assert_eq!(raw.parse::<Dialect>().unwrap(), Dialect::Cypher, "{raw}");
    }
    for raw in ["falkordb", "falkor", "FalkorDB"] {
        assert_eq!(raw.parse::<Dialect>().unwrap(), Dialect::FalkorDb, "{raw}");
    }
    for raw in ["age", "apache_age", "postgres_age"] {
        assert_eq!(
            raw.parse::<Dialect>().unwrap(),
            Dialect::age(voyager_ogm::DEFAULT_AGE_GRAPH),
            "{raw}"
        );
    }
    for raw in ["iso_gql", "gql", "GQL"] {
        assert_eq!(raw.parse::<Dialect>().unwrap(), Dialect::IsoGql, "{raw}");
    }
    for raw in ["sql_pgq", "pgq", "sql"] {
        assert_eq!(raw.parse::<Dialect>().unwrap(), Dialect::SqlPgq, "{raw}");
    }
    for raw in ["duckpgq", "duck_pgq", "DUCK_PGQ"] {
        assert_eq!(raw.parse::<Dialect>().unwrap(), Dialect::DuckPgq, "{raw}");
    }
}

#[test]
fn dialect_from_str_rejects_unknown_with_coded_error() {
    let err = "mongodb"
        .parse::<Dialect>()
        .expect_err("unknown dialect must fail");
    assert_eq!(err.code(), ErrorCode::UnsupportedDialect);
    assert_eq!(
        err.to_string(),
        unsupported_query_dialect_message("mongodb")
    );
}

#[test]
fn ddl_dialect_and_query_dialect_conversions_match() {
    assert_eq!(Dialect::from(DdlDialect::Cypher), Dialect::Cypher);
    assert_eq!(Dialect::from(DdlDialect::Memgraph), Dialect::Cypher);
    assert_eq!(Dialect::from(DdlDialect::FalkorDb), Dialect::FalkorDb);
    assert_eq!(
        Dialect::from(DdlDialect::Age),
        Dialect::age(voyager_ogm::DEFAULT_AGE_GRAPH)
    );
    assert_eq!(Dialect::from(DdlDialect::Sql), Dialect::SqlPgq);
    assert_eq!(Dialect::from(DdlDialect::DuckDb), Dialect::DuckPgq);

    assert_eq!(
        DdlDialect::try_from(Dialect::Cypher).unwrap(),
        DdlDialect::Cypher
    );
    assert_eq!(
        DdlDialect::try_from(Dialect::FalkorDb).unwrap(),
        DdlDialect::FalkorDb
    );
    assert_eq!(
        DdlDialect::try_from(Dialect::age("custom_age")).unwrap(),
        DdlDialect::Age
    );
    assert_eq!(
        DdlDialect::try_from(Dialect::SqlPgq).unwrap(),
        DdlDialect::Sql
    );
    assert_eq!(
        DdlDialect::try_from(Dialect::DuckPgq).unwrap(),
        DdlDialect::DuckDb
    );
    let err = DdlDialect::try_from(Dialect::IsoGql).expect_err("ISO GQL has no DDL");
    assert_eq!(err.code(), ErrorCode::UnsupportedDialect);
}

#[test]
fn compile_entry_point_defaults_to_standard_optimization_with_opt_out() {
    let mut builder = QueryBuilder::new();
    let age_prop = builder.prop("p", "age");
    let c10 = builder.literal(10i64);
    let c20 = builder.literal(20i64);
    let sum = builder.binary_expr(c10, BinaryOp::Add, c20);
    let age_eq = builder.binary_expr(age_prop, BinaryOp::Eq, sum);
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_eq("p", "city", "Berlin")
        .where_expr(age_eq)
        .field("p", "name", None::<String>);

    // Default CompileOptions enables OptimizationLevel::Standard
    let std_cypher = builder
        .compile(Dialect::Cypher, &CompileOptions::default())
        .unwrap();
    assert!(
        std_cypher.statement.contains("(p:Person {"),
        "{}",
        std_cypher.statement
    );
    assert!(
        !std_cypher.statement.contains("WHERE"),
        "{}",
        std_cypher.statement
    );
    assert!(
        std_cypher
            .parameters
            .values()
            .any(|v| v == &voyager_ogm::LiteralValue::Int64(30)),
        "{:?}",
        std_cypher.parameters
    );

    // Explicit opt-out via without_optimization() / OptimizationLevel::None
    let unopt_cypher = compile(
        &builder,
        Dialect::Cypher,
        &CompileOptions::default().without_optimization(),
    )
    .unwrap();
    assert!(
        unopt_cypher.statement.contains("WHERE"),
        "{}",
        unopt_cypher.statement
    );
    assert!(
        !unopt_cypher.statement.contains("{city:"),
        "{}",
        unopt_cypher.statement
    );

    // Dialect::Age carries graph_name and CompileOptions::graph_name can override
    let age_embedded = compile(
        &builder,
        Dialect::age("zz_age_embedded"),
        &CompileOptions::default(),
    )
    .unwrap();
    assert!(
        age_embedded
            .statement
            .starts_with("SELECT * FROM cypher('zz_age_embedded',"),
        "{}",
        age_embedded.statement
    );
    let age_override = compile(
        builder,
        Dialect::age("zz_age_embedded"),
        &CompileOptions::default().with_graph_name("zz_age_override"),
    )
    .unwrap();
    assert!(
        age_override
            .statement
            .starts_with("SELECT * FROM cypher('zz_age_override',"),
        "{}",
        age_override.statement
    );
}

#[test]
fn compile_attaches_single_source_path_mode_warnings_and_falkordb_checks() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .path_mode(PathMode::Trail)
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("b", "name", None::<String>);

    let cypher = compile(&builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(cypher.warnings.len(), 1);
    assert!(
        cypher.warnings[0].contains("does not support explicit path search modes"),
        "{:?}",
        cypher.warnings
    );

    let gql = compile(&builder, Dialect::IsoGql, &CompileOptions::default()).unwrap();
    assert!(gql.warnings.is_empty(), "{:?}", gql.warnings);

    // Arena input also preserves path mode warning
    let (arena, root) = builder.build();
    let from_arena = compile(
        (&arena, root),
        Dialect::FalkorDb,
        &CompileOptions::default(),
    )
    .unwrap();
    assert_eq!(from_arena.warnings.len(), 1);
    assert!(from_arena.warnings[0].contains("Dialect 'falkordb'"));
}

fn compile_hops(dialect: Dialect, min_hops: u32, max_hops: u32) -> voyager_ogm::CompiledQuery {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("k"))
        .hops(min_hops, max_hops)
        .node(Some("b"), vec!["Person"])
        .r#return()
        .field("a", "name", Some("a_name"));
    compile(&builder, dialect, &CompileOptions::default()).unwrap()
}

#[test]
fn duck_pgq_multi_hop_paths_warn_about_the_table_change_crash() {
    for (min_hops, max_hops, quantifier) in [(1u32, 3u32, "{1,3}"), (2u32, 2u32, "{2,2}")] {
        let compiled = compile_hops(Dialect::DuckPgq, min_hops, max_hops);
        assert_eq!(
            compiled.warnings.len(),
            1,
            "expected exactly one DuckPGQ warning: {:?}",
            compiled.warnings
        );
        let warning = &compiled.warnings[0];
        for expected in [
            "duck_pgq",
            quantifier,
            "crash",
            "Recreate the property graph",
            "fresh connection",
            "{1,1}",
        ] {
            assert!(
                warning.contains(expected),
                "warning must mention {expected:?}: {warning}"
            );
        }
        assert!(
            compiled.statement.contains(&format!("]->{quantifier} ")),
            "the warning must not change the emitted quantifier: {}",
            compiled.statement
        );
    }
}

#[test]
fn duck_pgq_single_hop_and_other_dialects_do_not_warn_on_multi_hop_paths() {
    let single_hop = compile_hops(Dialect::DuckPgq, 1, 1);
    assert!(single_hop.warnings.is_empty(), "{:?}", single_hop.warnings);
    assert!(
        single_hop.statement.contains("]->{1,1} "),
        "{}",
        single_hop.statement
    );

    let zero_to_one = compile_hops(Dialect::DuckPgq, 0, 1);
    assert!(
        zero_to_one.warnings.is_empty(),
        "a {{0,1}} quantifier cannot take more than one hop: {:?}",
        zero_to_one.warnings
    );

    let cypher = compile_hops(Dialect::Cypher, 1, 3);
    assert!(
        cypher.warnings.is_empty(),
        "the DuckPGQ warning must stay on duck_pgq: {:?}",
        cypher.warnings
    );
    assert!(cypher.statement.contains("*1..3"), "{}", cypher.statement);
}
