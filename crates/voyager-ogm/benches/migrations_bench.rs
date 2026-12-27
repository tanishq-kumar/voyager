//! Offline migration plan compilation benchmarks for long table-changing chains.

use std::collections::BTreeMap;
use std::path::PathBuf;

use criterion::{Criterion, criterion_group, criterion_main};
use voyager_ogm::migrations::{
    CompileMigrationOptions, LoadedRevision, MigrationChain, MigrationDirection, MigrationRevision,
    MigrationStep, NodeStepSpec, PropertyStepSpec, compile_plan,
};
use voyager_ogm::schema_diff::EngineTarget;

fn node_revision(index: usize, parent: Option<&str>) -> LoadedRevision {
    let id = format!("{index:04}_node");
    let label = format!("ZzBenchNode{index}");
    let mut prop_spec = PropertyStepSpec::new();
    prop_spec.type_name = Some("INTEGER".to_string());
    prop_spec.nullable = false;
    prop_spec.primary_key = true;
    let node = NodeStepSpec::new(label.clone())
        .with_labels(vec![label])
        .with_primary_key(Some("id".to_string()))
        .with_properties(BTreeMap::from([("id".to_string(), prop_spec)]));
    let revision = MigrationRevision::new(id.clone())
        .with_parent(parent.map(str::to_string))
        .with_upgrade(vec![MigrationStep::CreateNode(node.clone())])
        .with_downgrade(vec![MigrationStep::DropNode(node)]);
    LoadedRevision::new(
        revision,
        format!("sha256:{id}"),
        PathBuf::from(format!("{id}.json")),
    )
}

fn chain(len: usize) -> MigrationChain {
    let mut revisions = Vec::with_capacity(len);
    let mut parent: Option<String> = None;
    for index in 0..len {
        let revision = node_revision(index, parent.as_deref());
        parent = Some(revision.revision.id.clone());
        revisions.push(revision);
    }
    MigrationChain { revisions }
}

fn benchmark_plan_compilation(c: &mut Criterion) {
    let opts = CompileMigrationOptions::new().with_graph_name(Some("zz_pgq531_bench".to_string()));
    let chain_1 = chain(1);
    let chain_100 = chain(100);

    for (name, chain) in [("single", &chain_1), ("100_revisions", &chain_100)] {
        c.bench_function(&format!("migrations_plan_pg19_{name}"), |b| {
            b.iter(|| {
                let plan = compile_plan(
                    chain,
                    MigrationDirection::Upgrade,
                    None,
                    None,
                    EngineTarget::PostgresPgq,
                    &opts,
                )
                .expect("compile plan");
                std::hint::black_box(plan);
            });
        });
    }
}

criterion_group!(benches, benchmark_plan_compilation);
criterion_main!(benches);
