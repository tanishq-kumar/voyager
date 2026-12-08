//! Unit tests for bulk ingestion query generation and UNWIND clause handling.

use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::bulk::{
    BulkMergeConfig, compile_bulk_create, compile_bulk_create_rel, compile_bulk_merge,
    compile_bulk_merge_split,
};
use voyager_ogm::emitters::CypherEmitter;
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::{Error, ErrorCode};

#[test]
fn test_unwind_param_fluent_builder() {
    let mut builder = QueryBuilder::new();
    let row_name = builder.prop("row", "name");
    let row_age = builder.prop("row", "age");

    builder
        .unwind_param("batch", "row")
        .create()
        .node(Some("p"), vec!["Person"])
        .set_property_expr("p", "name", row_name)
        .set_property_expr("p", "age", row_age);

    let (arena, root) = builder.build();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();
    assert_eq!(
        res.statement,
        "UNWIND $batch AS row CREATE (p:Person) SET p.name = row.name, p.age = row.age"
    );
}

#[test]
fn test_compile_bulk_create_cypher_and_gql() {
    let props = ["name", "age", "email", "active"];
    let cypher_query = compile_bulk_create(&["User"], &props, "batch", "row", "cypher").unwrap();
    assert_eq!(
        cypher_query.statement,
        "UNWIND $batch AS row CREATE (_user_0:User) SET _user_0.name = row.name, _user_0.age = row.age, _user_0.email = row.email, _user_0.active = row.active"
    );

    let gql_query = compile_bulk_create(&["User"], &props, "batch", "row", "iso_gql").unwrap();
    assert_eq!(
        gql_query.statement,
        "UNWIND $batch AS row INSERT (_user_0:User) SET _user_0.name = row.name, _user_0.age = row.age, _user_0.email = row.email, _user_0.active = row.active"
    );
}

#[test]
fn test_compile_bulk_merge_cypher_and_gql() {
    let props = ["name", "age", "updated_at"];
    let cypher_query =
        compile_bulk_merge("Person", "id", &props, "batch", "row", "cypher").unwrap();
    assert_eq!(
        cypher_query.statement,
        "UNWIND $batch AS row MERGE (_person_0:Person {id: row.id}) ON CREATE SET _person_0.name = row.name, _person_0.age = row.age, _person_0.updated_at = row.updated_at ON MATCH SET _person_0.name = row.name, _person_0.age = row.age, _person_0.updated_at = row.updated_at"
    );

    let gql_query = compile_bulk_merge("Person", "id", &props, "batch", "row", "iso_gql").unwrap();
    assert_eq!(
        gql_query.statement,
        "UNWIND $batch AS row UPSERT (_person_0:Person {id: row.id}) SET _person_0.name = row.name, _person_0.age = row.age, _person_0.updated_at = row.updated_at"
    );
}

#[test]
fn test_compile_bulk_create_writes_every_declared_label() {
    let query =
        compile_bulk_create(&["Person", "Employee"], &["name"], "batch", "row", "cypher").unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row CREATE (_person_0:Person:Employee) SET _person_0.name = row.name"
    );

    let gql = compile_bulk_create(
        &["Person", "Employee"],
        &["name"],
        "batch",
        "row",
        "iso_gql",
    )
    .unwrap();
    assert_eq!(
        gql.statement,
        "UNWIND $batch AS row INSERT (_person_0:Person&Employee) SET _person_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_merge_adds_extra_labels_on_create_only() {
    let query = compile_bulk_merge_split(&BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &["name"],
        create_only_properties: &[],
        extra_labels: &["Employee"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "cypher",
        graph_name: None,
    })
    .unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row MERGE (_person_0:Person {id: row.id}) ON CREATE SET _person_0:Employee, _person_0.name = row.name ON MATCH SET _person_0.name = row.name"
    );
}

#[test]
fn test_multi_label_writes_reject_age_and_iso_gql_merge() {
    let age_create = compile_bulk_create(&["Person", "Employee"], &["name"], "batch", "row", "age")
        .expect_err("Apache AGE has one label per vertex");
    assert_eq!(age_create.code(), ErrorCode::UnsupportedFeature);

    let age_merge = compile_bulk_merge_split(&BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &["name"],
        create_only_properties: &[],
        extra_labels: &["Employee"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "age",
        graph_name: None,
    })
    .expect_err("Apache AGE has one label per vertex");
    assert_eq!(age_merge.code(), ErrorCode::UnsupportedFeature);
    assert!(matches!(
        age_merge,
        Error::UnsupportedFeature { feature, .. } if feature.contains("Apache AGE")
    ));

    let gql_merge = compile_bulk_merge_split(&BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &["name"],
        create_only_properties: &[],
        extra_labels: &["Employee"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "iso_gql",
        graph_name: None,
    })
    .expect_err("ISO GQL UPSERT has no create-only branch");
    assert_eq!(gql_merge.code(), ErrorCode::UnsupportedFeature);
}

#[test]
fn test_compile_bulk_create_writes_three_labels() {
    let query = compile_bulk_create(
        &["Person", "Employee", "Manager"],
        &["name"],
        "batch",
        "row",
        "cypher",
    )
    .unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row CREATE (_person_0:Person:Employee:Manager) SET _person_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_create_deduplicates_declared_labels() {
    let query =
        compile_bulk_create(&["A", "A", "B", "A"], &["name"], "batch", "row", "cypher").unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row CREATE (_a_0:A:B) SET _a_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_create_requires_a_label() {
    let error = compile_bulk_create(&[], &["name"], "batch", "row", "cypher")
        .expect_err("an empty label list cannot be written");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("at least one declared label"));
}

#[test]
fn test_compile_bulk_create_rejects_an_invalid_label_before_the_node_variable() {
    let error = compile_bulk_create(&["zz-bad"], &["name"], "batch", "row", "cypher")
        .expect_err("a hyphenated label is not a plain identifier");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    let message = error.to_string();
    assert!(message.contains("label"), "{message}");
    assert!(message.contains("zz-bad"), "{message}");
    assert!(!message.contains("_zz-bad_0"), "{message}");
}

#[test]
fn test_compile_bulk_merge_adds_multiple_extra_labels_on_create() {
    let query = compile_bulk_merge_split(&BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &["name"],
        create_only_properties: &[],
        extra_labels: &["Employee", "Manager"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "cypher",
        graph_name: None,
    })
    .unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row MERGE (_person_0:Person {id: row.id}) ON CREATE SET _person_0:Employee:Manager, _person_0.name = row.name ON MATCH SET _person_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_merge_deduplicates_extra_labels_and_drops_the_storage_label() {
    let query = compile_bulk_merge_split(&BulkMergeConfig {
        label: "A",
        key_property: "id",
        properties: &["name"],
        create_only_properties: &[],
        extra_labels: &["A", "B", "B"],
        batch_param: "batch",
        row_alias: "row",
        dialect: "cypher",
        graph_name: None,
    })
    .unwrap();
    assert_eq!(
        query.statement,
        "UNWIND $batch AS row MERGE (_a_0:A {id: row.id}) ON CREATE SET _a_0:B, _a_0.name = row.name ON MATCH SET _a_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_merge_create_only_properties() {
    let props = ["name"];
    let create_only = ["status"];
    let query = compile_bulk_merge_split(&BulkMergeConfig {
        label: "Person",
        key_property: "id",
        properties: &props,
        create_only_properties: &create_only,
        extra_labels: &[],
        batch_param: "batch",
        row_alias: "row",
        dialect: "cypher",
        graph_name: None,
    })
    .unwrap();

    assert_eq!(
        query.statement,
        "UNWIND $batch AS row MERGE (_person_0:Person {id: row.id}) ON CREATE SET _person_0.name = row.name, _person_0.status = row.status ON MATCH SET _person_0.name = row.name"
    );
}

#[test]
fn test_compile_bulk_create_relationships() {
    let props = ["since", "weight"];
    let query = compile_bulk_create_rel(
        "KNOWS", &props, "Person", "user_id", "Person", "user_id", "batch", "row", "cypher",
    )
    .unwrap();

    assert_eq!(
        query.statement,
        "UNWIND $batch AS row MATCH (_from_person_0:Person {user_id: row.from_user_id}), (_to_person_0:Person {user_id: row.to_user_id}) CREATE (_from_person_0)-[_knows_0:KNOWS]->(_to_person_0) SET _knows_0.since = row.since, _knows_0.weight = row.weight"
    );
}
