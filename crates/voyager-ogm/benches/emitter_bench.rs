use criterion::{Criterion, criterion_group, criterion_main};
use std::hint::black_box;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::{CypherEmitter, IsoGqlEmitter, SqlPgqEmitter};
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::{CompileOptions, Dialect, OptimizationLevel};

fn benchmark_emitters(c: &mut Criterion) {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .hops(1, 2)
        .node(Some("m"), vec!["Movie"])
        .from(vec!["DIRECTED"], Some("d_rel"))
        .node(Some("d"), vec!["Director"])
        .where_gt("p", "age", 21)
        .where_eq("m", "released", 1999)
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .field("d", "name", Some("director"))
        .order_by_asc("p", "name")
        .limit(10);

    let (arena, root) = builder.clone().build();

    let mut duck_builder = QueryBuilder::new();
    duck_builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .hops(1, 1)
        .node(Some("m"), vec!["Movie"])
        .from(vec!["DIRECTED"], Some("d_rel"))
        .node(Some("d"), vec!["Director"])
        .where_gt("p", "age", 21)
        .where_eq("m", "released", 1999)
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .field("d", "name", Some("director"))
        .order_by_asc("p", "name")
        .limit(10);
    let (duck_arena, duck_root) = duck_builder.build();

    c.bench_function("emit_cypher_traversal", |b| {
        let mut emitter = CypherEmitter::new();
        b.iter(|| {
            let res = emitter
                .visit_query(black_box(&arena), black_box(root))
                .unwrap();
            black_box(res);
        });
    });

    c.bench_function("emit_duckpgq_traversal", |b| {
        let mut emitter = SqlPgqEmitter::new("movies_graph").for_duckpgq();
        b.iter(|| {
            let res = emitter
                .visit_query(black_box(&duck_arena), black_box(duck_root))
                .unwrap();
            black_box(res);
        });
    });

    c.bench_function("emit_iso_gql_traversal", |b| {
        let mut emitter = IsoGqlEmitter::new();
        b.iter(|| {
            let res = emitter
                .visit_query(black_box(&arena), black_box(root))
                .unwrap();
            black_box(res);
        });
    });

    let standard = CompileOptions::default();
    c.bench_function("compile_cypher_standard", |b| {
        b.iter(|| {
            let res =
                voyager_ogm::compile(black_box(&builder), Dialect::Cypher, black_box(&standard))
                    .unwrap();
            black_box(res);
        });
    });

    let unoptimized = CompileOptions::default().with_optimization_level(OptimizationLevel::None);
    c.bench_function("compile_cypher_none", |b| {
        b.iter(|| {
            let res = voyager_ogm::compile(
                black_box(&builder),
                Dialect::Cypher,
                black_box(&unoptimized),
            )
            .unwrap();
            black_box(res);
        });
    });
}

criterion_group!(benches, benchmark_emitters);
criterion_main!(benches);
