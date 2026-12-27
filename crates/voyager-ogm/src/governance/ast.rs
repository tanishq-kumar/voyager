//! AST-based statement classification for built [`QueryAstArena`] pipelines.

use super::cypher::{procedure_is_destructive, procedure_is_mutating};
use super::{StatementClass, StatementVerdict, VerdictReason};
use crate::ast::{AstNode, LiteralValue, NodeHandle, QueryAstArena};

/// Returns the canonical clause keyword if `node` represents a mutation.
pub(crate) fn node_mutation_clause_name(node: &AstNode) -> Option<&'static str> {
    match node {
        AstNode::CreateClause { .. } => Some("CREATE"),
        AstNode::MergeClause { .. } => Some("MERGE"),
        AstNode::SetClause { .. } | AstNode::SetItem { .. } | AstNode::SetLabels { .. } => {
            Some("SET")
        }
        AstNode::DeleteClause { detach: true, .. } => Some("DETACH DELETE"),
        AstNode::DeleteClause { detach: false, .. } => Some("DELETE"),
        AstNode::RemoveClause { .. } => Some("REMOVE"),
        AstNode::ProcedureCall {
            namespace,
            procedure,
            ..
        } if procedure_is_mutating(namespace.as_deref(), procedure) => Some("CALL"),
        _ => None,
    }
}

/// Returns `true` if `node` represents an inherently destructive mutation clause.
pub(crate) fn node_is_destructive_mutation(node: &AstNode) -> bool {
    matches!(
        node,
        AstNode::DeleteClause { .. } | AstNode::RemoveClause { .. }
    ) || matches!(
        node,
        AstNode::ProcedureCall {
            namespace,
            procedure,
            ..
        } if procedure_is_destructive(namespace.as_deref(), procedure)
    )
}

/// Returns the canonical keyword of the first mutation clause in `arena`, if any.
pub(crate) fn first_mutation_clause(arena: &QueryAstArena) -> Option<&'static str> {
    arena.nodes().iter().find_map(node_mutation_clause_name)
}

/// Returns the canonical keyword of the first destructive mutation clause in `arena`, if any.
pub(crate) fn first_destructive_clause(arena: &QueryAstArena) -> Option<&'static str> {
    arena.nodes().iter().find_map(|node| {
        if node_is_destructive_mutation(node) {
            return node_mutation_clause_name(node);
        }
        if let AstNode::SetItem {
            target,
            value,
            is_merge,
        } = node
            && set_item_erases(arena, *target, *value, *is_merge)
        {
            return Some("SET");
        }
        None
    })
}

fn literal_value_is_non_null(value: &LiteralValue) -> bool {
    match value {
        LiteralValue::Null | LiteralValue::ParameterRef(_) => false,
        LiteralValue::List(items) => items.iter().all(literal_value_is_non_null),
        LiteralValue::Map(entries) => entries
            .iter()
            .all(|(_, item)| literal_value_is_non_null(item)),
        _ => true,
    }
}

fn ast_node_is_non_null_literal(arena: &QueryAstArena, handle: NodeHandle) -> bool {
    match arena.get(handle) {
        Ok(AstNode::Literal(value)) => literal_value_is_non_null(value),
        Ok(AstNode::ListLiteral(items)) => items
            .iter()
            .all(|item| ast_node_is_non_null_literal(arena, *item)),
        Ok(AstNode::MapLiteral(entries)) => entries
            .iter()
            .all(|(_, value)| ast_node_is_non_null_literal(arena, *value)),
        _ => false,
    }
}

fn set_item_erases(
    arena: &QueryAstArena,
    target: NodeHandle,
    value: NodeHandle,
    is_merge: bool,
) -> bool {
    if is_merge {
        return match arena.get(value) {
            Ok(AstNode::MapLiteral(entries)) => entries
                .iter()
                .any(|(_, item)| !ast_node_is_non_null_literal(arena, *item)),
            Ok(AstNode::Literal(LiteralValue::Map(entries))) => entries
                .iter()
                .any(|(_, item)| !literal_value_is_non_null(item)),
            _ => true,
        };
    }
    match arena.get(target) {
        Ok(AstNode::Identifier(_)) => true,
        Ok(AstNode::PropertyAccess { .. }) => !ast_node_is_non_null_literal(arena, value),
        _ => true,
    }
}

/// Returns the full name of the first procedure call in `arena` matching `pred`.
fn first_procedure_name(
    arena: &QueryAstArena,
    pred: impl Fn(Option<&str>, &str) -> bool,
) -> Option<String> {
    arena.nodes().iter().find_map(|node| match node {
        AstNode::ProcedureCall {
            namespace,
            procedure,
            ..
        } if pred(namespace.as_deref(), procedure) => Some(match namespace.as_deref() {
            Some(ns) if !ns.is_empty() => format!("{ns}.{procedure}"),
            _ => procedure.clone(),
        }),
        _ => None,
    })
}

/// Classifies a built [`QueryAstArena`] pipeline into a [`StatementVerdict`].
///
/// [`StatementVerdict::class`] and [`StatementVerdict::reason`] are reporting
/// only: a mutating procedure call reports [`StatementClass::Procedure`], while
/// [`super::evaluate_policy`] keeps deciding it as a read-prefixed write.
pub fn classify_ast(arena: &QueryAstArena) -> StatementVerdict {
    let mutation_clause = first_mutation_clause(arena);
    let destructive_clause = first_destructive_clause(arena);
    let contains_mutation = mutation_clause.is_some();
    let contains_destructive = destructive_clause.is_some();

    let (decision_class, class, reason) = if contains_destructive {
        let clause = destructive_clause.unwrap_or("destructive clause");
        let reason = match clause {
            "SET" => VerdictReason::DestructiveSetErasure,
            "CALL" => first_procedure_name(arena, procedure_is_destructive).map_or(
                VerdictReason::DestructiveClause(clause),
                VerdictReason::DestructiveProcedure,
            ),
            _ => VerdictReason::DestructiveClause(clause),
        };
        (
            StatementClass::Destructive,
            StatementClass::Destructive,
            reason,
        )
    } else if let Some(clause) = mutation_clause {
        if matches!(clause, "CREATE" | "MERGE") {
            (
                StatementClass::GraphPatternWrite,
                StatementClass::GraphPatternWrite,
                VerdictReason::GraphPatternMutation(clause),
            )
        } else if clause == "CALL" {
            (
                StatementClass::ReadPrefixedWrite,
                StatementClass::Procedure,
                VerdictReason::MutatingProcedure(
                    first_procedure_name(arena, procedure_is_mutating).unwrap_or_default(),
                ),
            )
        } else {
            (
                StatementClass::ReadPrefixedWrite,
                StatementClass::ReadPrefixedWrite,
                VerdictReason::ReadPrefixedMutation(clause),
            )
        }
    } else {
        (
            StatementClass::Read,
            StatementClass::Read,
            VerdictReason::KnownReadKeyword("AST"),
        )
    };

    let mut verdict = StatementVerdict::new(decision_class, reason);
    verdict.class = class;
    verdict.contains_mutation = contains_mutation;
    verdict.contains_destructive = contains_destructive;
    verdict.recognized = true;
    verdict.mutation_clause = mutation_clause;
    verdict.destructive_clause = destructive_clause;
    verdict
}
