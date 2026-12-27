//! Shared text formatting for schema facts in `voyager introspect` and `:describe`.

use std::fmt::Write as _;

use voyager_drivers::introspect::{
    ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, PropertyEntry,
};

fn entity_name(kind: EntityKind) -> &'static str {
    match kind {
        EntityKind::Node => "node",
        EntityKind::Relationship => "relationship",
    }
}

/// Formats one property line with its type and constraint/index facts.
pub(crate) fn property_line(property: &PropertyEntry, indent: &str) -> String {
    let mut facts = vec![
        property
            .type_name
            .clone()
            .unwrap_or_else(|| "?".to_string()),
    ];
    if property.primary_key == Some(true) {
        facts.push("primary key".to_string());
    }
    if property.unique {
        facts.push("unique".to_string());
    }
    if !property.nullable {
        facts.push("not null".to_string());
    }
    if property.indexed {
        let indexed = match property
            .index_type
            .as_deref()
            .filter(|kind| !kind.is_empty())
        {
            Some(kind) => format!("indexed {kind}"),
            None => "indexed".to_string(),
        };
        facts.push(indexed);
    }
    format!("{indent}{}: {}", property.name, facts.join(", "))
}

/// Formats one constraint line.
pub(crate) fn constraint_line(constraint: &ConstraintEntry) -> String {
    let kind = match constraint.kind {
        ConstraintKind::Unique => "unique",
        ConstraintKind::Exists => "exists",
        ConstraintKind::Key => "key",
        ConstraintKind::Type => "type",
        _ => "other",
    };
    let mut line = format!(
        "  {kind} {} {}({})",
        entity_name(constraint.entity),
        constraint.label_or_type,
        constraint.properties.join(", ")
    );
    if let Some(property_type) = &constraint.property_type {
        let _ = write!(line, " :: {property_type}");
    }
    if let Some(name) = &constraint.name {
        let _ = write!(line, " [{name}]");
    }
    line
}

/// Formats one index line.
pub(crate) fn index_line(index: &IndexEntry) -> String {
    let owners = if index.labels_or_types.is_empty() {
        "*".to_string()
    } else {
        index.labels_or_types.join("|")
    };
    let mut line = format!(
        "  {} {} {owners}({})",
        index.index_type,
        entity_name(index.entity),
        index.properties.join(", ")
    );
    if let Some(name) = &index.name {
        let _ = write!(line, " [{name}]");
    }
    if let Some(owner) = &index.owning_constraint {
        let _ = write!(line, " backs {owner}");
    }
    line
}
