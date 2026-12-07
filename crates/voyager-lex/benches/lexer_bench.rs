use criterion::{BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use std::hint::black_box;
use voyager_lex::{DialectConfig, Lexer, split_statements};

fn bench_lexer(c: &mut Criterion) {
    // 1. ~90-byte parameterized SQL SELECT
    let short_sql =
        "SELECT u.id, u.email FROM users u WHERE u.org_id = $1 AND u.role = 'admin' LIMIT 25;";

    // 2. ~500-byte Apache AGE cypher($$...$$) query
    let age_sql = concat!(
        "SELECT * FROM ag_catalog.cypher('social_graph', $$ ",
        "MATCH (p:Person {active: true})-[r:KNOWS*1..3]->(f:Person) ",
        "WHERE p.name = 'Alice''s' AND f.age >= $min_age AND r.weight > 0.5 ",
        "/* non-nested cypher comment */ ",
        "RETURN p.id AS source_id, f.name AS friend_name, count(r) AS hops ",
        "ORDER BY hops DESC LIMIT 50 ",
        "$$) AS (source_id agtype, friend_name agtype, hops agtype) ",
        "WHERE source_id IS NOT NULL;"
    );

    // 3. ~10 KB multi-statement migration script with nested comments and dollar quotes
    let migration_stmt = concat!(
        "-- Migration step\n",
        "/* outer /* inner */ comment */\n",
        "CREATE TABLE IF NOT EXISTS zz_events (id BIGINT PRIMARY KEY, body TEXT DEFAULT $tag$hello;world$tag$);\n",
        "INSERT INTO zz_events (id, body) VALUES (1, E'line1\\nline2'), (2, U&'caf\\00e9');\n"
    );
    let migration_10kb = migration_stmt.repeat(48);

    // 4. ~1 KB Cypher 25 query with Unicode identifiers and backticks
    let cypher25_unit = concat!(
        "CYPHER 25 MATCH (p:`Person``Node`)-[:KNOWS*1..4]->(q) ",
        "WHERE p.café =~ $pattern AND p.naïve <> \"test\\\"val\" ",
        "RETURN p.café AS café_name, q.`metric``id` AS metric;\n"
    );
    let cypher25_1kb = cypher25_unit.repeat(6);

    let mut group = c.benchmark_group("lexer_throughput");

    let fixtures: &[(&str, &str, DialectConfig)] = &[
        ("sql_90b", short_sql, DialectConfig::SQL_POSTGRES),
        ("age_500b", age_sql, DialectConfig::SQL_POSTGRES),
        (
            "migration_10kb",
            &migration_10kb,
            DialectConfig::SQL_POSTGRES,
        ),
        ("cypher25_1kb", &cypher25_1kb, DialectConfig::CYPHER_25),
    ];

    for &(name, src, dialect) in fixtures {
        group.throughput(Throughput::Bytes(src.len() as u64));
        group.bench_with_input(BenchmarkId::new("all_tokens", name), src, |b, input| {
            b.iter(|| {
                let mut count = 0usize;
                for tok in Lexer::new(black_box(input), dialect) {
                    black_box(tok);
                    count += 1;
                }
                count
            });
        });
        group.bench_with_input(BenchmarkId::new("non_trivia", name), src, |b, input| {
            b.iter(|| {
                let mut count = 0usize;
                for tok in Lexer::new(black_box(input), dialect).non_trivia() {
                    black_box(tok);
                    count += 1;
                }
                count
            });
        });
    }

    group.throughput(Throughput::Bytes(migration_10kb.len() as u64));
    group.bench_with_input(
        BenchmarkId::new("split_statements", "migration_10kb"),
        &migration_10kb,
        |b, input| {
            b.iter(|| {
                let mut count = 0usize;
                for stmt in split_statements(black_box(input), DialectConfig::SQL_POSTGRES) {
                    black_box(stmt);
                    count += 1;
                }
                count
            });
        },
    );

    group.finish();
}

criterion_group!(benches, bench_lexer);
criterion_main!(benches);
