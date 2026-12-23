#![cfg(feature = "serde")]
//! Label-set signature resolution tests for `SchemaRegistry` and `SchemaDocument`.

use std::collections::BTreeMap;

use voyager_ogm::schema::{FieldDescriptor, FieldType, NodeSchema, SchemaRegistry};
use voyager_ogm::schema_ir::SchemaDocument;
use voyager_ogm::{Error, ErrorCode};

fn person() -> NodeSchema {
    NodeSchema::new("Person", vec!["Person".to_string()])
}

fn employee() -> NodeSchema {
    NodeSchema::new(
        "Employee",
        vec!["Person".to_string(), "Employee".to_string()],
    )
}

fn contractor() -> NodeSchema {
    NodeSchema::new(
        "Contractor",
        vec!["Person".to_string(), "Contractor".to_string()],
    )
}

fn registry_in_order(first: NodeSchema, second: NodeSchema) -> SchemaRegistry {
    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id(format!("pkg.{}", first.name), first)
        .unwrap();
    registry
        .register_node_with_id(format!("pkg.{}", second.name), second)
        .unwrap();
    registry
}

#[test]
fn resolves_largest_matching_signature() {
    for registry in [
        registry_in_order(person(), employee()),
        registry_in_order(employee(), person()),
    ] {
        let binding = registry
            .resolve_signature(&["Person", "Employee"])
            .unwrap()
            .expect("Employee matches both labels");
        assert_eq!(binding.name, "Employee");
        assert_eq!(binding.model_id.as_deref(), Some("pkg.Employee"));
        assert_eq!(binding.labels, vec!["Person", "Employee"]);
        assert_eq!(binding.storage_label(), Some("Person"));
    }
}

#[test]
fn tied_signatures_raise_typed_ambiguity_naming_candidates() {
    for registry in [
        registry_in_order(employee(), contractor()),
        registry_in_order(contractor(), employee()),
    ] {
        let error = registry
            .resolve_signature(&["Person", "Employee", "Contractor"])
            .expect_err("equal-size signatures are ambiguous");
        assert_eq!(error.code(), ErrorCode::AmbiguousModel);
        match error {
            Error::AmbiguousModel { labels, candidates } => {
                assert_eq!(labels, vec!["Contractor", "Employee", "Person"]);
                assert_eq!(candidates, vec!["pkg.Contractor", "pkg.Employee"]);
            }
            other => panic!("expected AmbiguousModel, got {other:?}"),
        }
    }
}

#[test]
fn unmapped_labels_return_none() {
    let registry = registry_in_order(person(), employee());
    assert!(registry.resolve_signature(&["Company"]).unwrap().is_none());
    assert!(registry.resolve_signature(&[]).unwrap().is_none());
}

#[test]
fn models_without_declared_labels_never_match() {
    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id("pkg.Unlabelled", NodeSchema::new("Unlabelled", vec![]))
        .unwrap();
    assert!(registry.resolve_signature(&["Person"]).unwrap().is_none());
}

#[test]
fn get_node_by_label_keeps_its_last_registered_semantics() {
    let registry = registry_in_order(person(), employee());
    let schema = registry.get_node_by_label("employee").unwrap();
    assert_eq!(schema.name, "Employee");
    let schema = registry.get_node_by_label("person").unwrap();
    assert_eq!(schema.name, "Employee");
}

#[test]
fn signature_matching_is_case_sensitive() {
    let registry = registry_in_order(person(), employee());
    assert!(registry.resolve_signature(&["person"]).unwrap().is_none());
    assert!(
        registry
            .resolve_signature(&["PERSON", "EMPLOYEE"])
            .unwrap()
            .is_none()
    );
}

#[test]
fn duplicate_declared_labels_are_deduplicated_on_registration() {
    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id(
            "pkg.Dup",
            NodeSchema::new(
                "Dup",
                vec![
                    "A".to_string(),
                    "A".to_string(),
                    "B".to_string(),
                    "A".to_string(),
                ],
            ),
        )
        .unwrap();
    let schema = registry.get_node_by_label("A").unwrap();
    assert_eq!(schema.labels, vec!["A", "B"]);
    let binding = registry.resolve_signature(&["A", "B"]).unwrap().unwrap();
    assert_eq!(binding.labels, vec!["A", "B"]);
    assert_eq!(binding.storage_label(), Some("A"));
}

#[test]
fn identical_signatures_under_different_ids_are_ambiguous() {
    let registry = SchemaRegistry::new();
    for id in ["pkg.PersonOne", "pkg.PersonTwo"] {
        registry
            .register_node_with_id(id, NodeSchema::new("Person", vec!["Dup".to_string()]))
            .unwrap();
    }
    let error = registry
        .resolve_signature(&["Dup"])
        .expect_err("two model ids tie on the same signature");
    match error {
        Error::AmbiguousModel { candidates, .. } => {
            assert_eq!(candidates, vec!["pkg.PersonOne", "pkg.PersonTwo"]);
        }
        other => panic!("expected AmbiguousModel, got {other:?}"),
    }
}

#[test]
fn model_binding_carries_the_declared_primary_key() {
    let registry = SchemaRegistry::new();
    registry
        .register_node_with_id(
            "pkg.Keyed",
            NodeSchema::new("Keyed", vec!["Keyed".to_string()])
                .with_field(FieldDescriptor::new("key", FieldType::String).primary_key()),
        )
        .unwrap();
    let binding = registry.resolve_signature(&["Keyed"]).unwrap().unwrap();
    assert_eq!(binding.primary_key.as_deref(), Some("key"));
}

#[test]
fn document_entries_are_handled_by_identity() {
    let person = person();
    let without_id = SchemaDocument::from_schemas(&[(None, &person)], &[], &BTreeMap::new());
    let binding = without_id.resolve_signature(&["Person"]).unwrap().unwrap();
    assert_eq!(binding.model_id, None);
    assert_eq!(binding.name, "Person");

    for model_ids in [[Some("pkg.Person"), Some("pkg.Person")], [None, None]] {
        let document = SchemaDocument::from_schemas(
            &[(model_ids[0], &person), (model_ids[1], &person)],
            &[],
            &BTreeMap::new(),
        );
        let binding = document
            .resolve_signature(&["Person"])
            .unwrap()
            .expect("duplicate entries should collapse to one model");
        assert_eq!(binding.model_id, model_ids[0].map(str::to_string));
    }
}

#[test]
fn schema_document_resolves_and_detects_ties() {
    let person = person();
    let employee = employee();
    let contractor = contractor();
    let document = SchemaDocument::from_schemas(
        &[
            (Some("pkg.Person"), &person),
            (Some("pkg.Employee"), &employee),
            (Some("pkg.Contractor"), &contractor),
        ],
        &[],
        &BTreeMap::new(),
    );

    let binding = document
        .resolve_signature(&["Person", "Employee"])
        .unwrap()
        .expect("Employee is the largest match");
    assert_eq!(binding.name, "Employee");
    assert_eq!(binding.model_id.as_deref(), Some("pkg.Employee"));

    let error = document
        .resolve_signature(&["Person", "Employee", "Contractor"])
        .expect_err("Employee and Contractor tie");
    match error {
        Error::AmbiguousModel { candidates, .. } => {
            assert_eq!(candidates, vec!["pkg.Contractor", "pkg.Employee"]);
        }
        other => panic!("expected AmbiguousModel, got {other:?}"),
    }
}
