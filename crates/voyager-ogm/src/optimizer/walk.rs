//! Exhaustive AST traversal primitives.
//!
//! Every [`AstNode`] variant is matched explicitly in [`rewrite_expression`], and
//! every handle-carrying field of a matched variant is named, so adding a variant or
//! a handle field is a compile error until the walker decides what to do with it.
//! Constant folding traverses expressions through this walker; variable analysis
//! ([`super::analysis`]) has its own exhaustive expression walk instead, so a child
//! this walker learns about must be added to that walk by hand.
//!
//! The compile-time contract has limits. Adding an [`AstNode`] or
//! [`crate::ast::QueryClause`] variant fails to compile at every exhaustive match
//! site in the optimizer: this walker, [`super::analysis`] and the rule dispatches.
//! Adding a handle field is compile-forced here because every field is named, but
//! other sites narrow leaf variants with `..`, so a new handle field is not forced
//! there; revisit [`super::analysis`] and the rule files whenever this walker changes.
//!
//! Every expression child is rewritten, including the `CASE` operand, branches and
//! else arm, the target of a property access, and the arguments of a procedure call.
//! Clause and pattern nodes stay leaves here: the rule files traverse their children
//! so a pattern is folded or analysed once, not once per expression walk.

use crate::ast::{AstNode, MapProjectionElement, NodeHandle, QueryAstArena};
use crate::error::Result;

/// Callbacks used while [`rewrite_expression`] walks an expression tree bottom-up.
///
/// `rewrite_node` is invoked for the node itself after its children have been
/// rewritten. A rewriter returns the original handle when it does not apply a rule,
/// which lets the walker keep the original arena node instead of allocating a copy.
pub(crate) trait ExpressionRewriter {
    /// Applies a rule to one node whose children are already rewritten.
    fn rewrite_node(&mut self, arena: &mut QueryAstArena, handle: NodeHandle)
    -> Result<NodeHandle>;

    /// Applies rules to a `CASE` expression.
    ///
    /// The walker passes the original children so an implementation can decide a
    /// constant `WHEN` hit before touching the branches and else arm it discards. An
    /// implementation that does not need that control can rewrite every child with
    /// [`rewrite_expression`] and then call [`Self::rewrite_node`].
    fn rewrite_case(
        &mut self,
        arena: &mut QueryAstArena,
        handle: NodeHandle,
        operand: Option<NodeHandle>,
        when_then_branches: Vec<(NodeHandle, NodeHandle)>,
        else_branch: Option<NodeHandle>,
    ) -> Result<NodeHandle>;

    /// Applies rules to the pattern path of a pattern comprehension.
    fn rewrite_pattern(&mut self, arena: &mut QueryAstArena, path: NodeHandle) -> Result<()> {
        let _ = (arena, path);
        Ok(())
    }

    /// Applies rules to the body of an `EXISTS` or `COUNT` subquery.
    fn rewrite_subquery(&mut self, arena: &mut QueryAstArena, subquery: NodeHandle) -> Result<()> {
        let _ = (arena, subquery);
        Ok(())
    }
}

/// Rewrites an expression tree bottom-up and returns the resulting handle.
///
/// Child handles are compared before and after recursion: when no child changed and
/// the rewriter returned the same node, the original handle is returned without an
/// `arena.alloc`. A null handle stays null.
pub(crate) fn rewrite_expression(
    arena: &mut QueryAstArena,
    handle: NodeHandle,
    rewriter: &mut impl ExpressionRewriter,
) -> Result<NodeHandle> {
    if handle.is_null() {
        return Ok(handle);
    }

    let node = arena.get(handle)?.clone();
    match node {
        AstNode::BinaryExpression {
            left: original_left,
            op,
            right: original_right,
        } => {
            let left = rewrite_expression(arena, original_left, rewriter)?;
            let right = rewrite_expression(arena, original_right, rewriter)?;
            let rebuilt = if left == original_left && right == original_right {
                handle
            } else {
                arena.alloc(AstNode::BinaryExpression { left, op, right })
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::UnaryExpression { op, operand } => {
            let new_operand = rewrite_expression(arena, operand, rewriter)?;
            let rebuilt = if new_operand == operand {
                handle
            } else {
                arena.alloc(AstNode::UnaryExpression {
                    op,
                    operand: new_operand,
                })
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::FunctionCall { name, arguments } => {
            let mut changed = false;
            let mut rewritten = Vec::with_capacity(arguments.len());
            for argument in arguments {
                let new_argument = rewrite_expression(arena, argument, rewriter)?;
                changed |= new_argument != argument;
                rewritten.push(new_argument);
            }
            let rebuilt = if changed {
                let new_handle = arena.alloc(AstNode::FunctionCall {
                    name,
                    arguments: rewritten,
                });
                if let Some(kind) = arena.selectin_metadata_kind(handle) {
                    arena.mark_selectin_metadata(new_handle, kind);
                }
                new_handle
            } else {
                handle
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::CaseExpression {
            operand,
            when_then_branches,
            else_branch,
        } => rewriter.rewrite_case(arena, handle, operand, when_then_branches, else_branch),
        AstNode::PropertyAccess { target, property } => {
            let new_target = rewrite_expression(arena, target, rewriter)?;
            let rebuilt = if new_target == target {
                handle
            } else {
                arena.alloc(AstNode::PropertyAccess {
                    target: new_target,
                    property,
                })
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::ProcedureCall {
            execution_mode,
            namespace,
            procedure,
            arguments,
            yield_items,
        } => {
            let mut changed = false;
            let mut rewritten = Vec::with_capacity(arguments.len());
            for argument in arguments {
                let new_argument = rewrite_expression(arena, argument, rewriter)?;
                changed |= new_argument != argument;
                rewritten.push(new_argument);
            }
            let rebuilt = if changed {
                arena.alloc(AstNode::ProcedureCall {
                    execution_mode,
                    namespace,
                    procedure,
                    arguments: rewritten,
                    yield_items,
                })
            } else {
                handle
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::ListComprehension {
            variable,
            list_expression,
            where_filter,
            map_expression,
        } => {
            let new_list = rewrite_expression(arena, list_expression, rewriter)?;
            let new_filter = where_filter
                .map(|filter| rewrite_expression(arena, filter, rewriter))
                .transpose()?;
            let new_map = map_expression
                .map(|map| rewrite_expression(arena, map, rewriter))
                .transpose()?;
            let rebuilt = if new_list == list_expression
                && new_filter == where_filter
                && new_map == map_expression
            {
                handle
            } else {
                arena.alloc(AstNode::ListComprehension {
                    variable,
                    list_expression: new_list,
                    where_filter: new_filter,
                    map_expression: new_map,
                })
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::PatternComprehension {
            path,
            where_filter,
            projection,
        } => {
            rewriter.rewrite_pattern(arena, path)?;
            let new_filter = where_filter
                .map(|filter| rewrite_expression(arena, filter, rewriter))
                .transpose()?;
            let new_projection = rewrite_expression(arena, projection, rewriter)?;
            let rebuilt = if new_filter == where_filter && new_projection == projection {
                handle
            } else {
                arena.alloc(AstNode::PatternComprehension {
                    path,
                    where_filter: new_filter,
                    projection: new_projection,
                })
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::ExistsSubquery { subquery } => {
            rewriter.rewrite_subquery(arena, subquery)?;
            rewriter.rewrite_node(arena, handle)
        }
        AstNode::CollectSubquery { subquery } => {
            rewriter.rewrite_subquery(arena, subquery)?;
            rewriter.rewrite_node(arena, handle)
        }
        AstNode::CountSubquery { subquery } => {
            rewriter.rewrite_subquery(arena, subquery)?;
            rewriter.rewrite_node(arena, handle)
        }
        AstNode::ListLiteral(items) => {
            let mut changed = false;
            let mut rewritten = Vec::with_capacity(items.len());
            for item in items {
                let new_item = rewrite_expression(arena, item, rewriter)?;
                changed |= new_item != item;
                rewritten.push(new_item);
            }
            let rebuilt = if changed {
                arena.alloc(AstNode::ListLiteral(rewritten))
            } else {
                handle
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::MapLiteral(entries) => {
            let mut changed = false;
            let mut rewritten = Vec::with_capacity(entries.len());
            for (key, value) in entries {
                let new_value = rewrite_expression(arena, value, rewriter)?;
                changed |= new_value != value;
                rewritten.push((key, new_value));
            }
            let rebuilt = if changed {
                arena.alloc(AstNode::MapLiteral(rewritten))
            } else {
                handle
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::MapProjection { target, elements } => {
            let new_target = rewrite_expression(arena, target, rewriter)?;
            let mut changed = new_target != target;
            let mut rewritten = Vec::with_capacity(elements.len());
            for element in elements {
                match element {
                    MapProjectionElement::Entry { key, expression } => {
                        let new_expression = rewrite_expression(arena, expression, rewriter)?;
                        changed |= new_expression != expression;
                        rewritten.push(MapProjectionElement::Entry {
                            key,
                            expression: new_expression,
                        });
                    }
                    other => rewritten.push(other),
                }
            }
            let rebuilt = if changed {
                arena.alloc(AstNode::MapProjection {
                    target: new_target,
                    elements: rewritten,
                })
            } else {
                handle
            };
            rewriter.rewrite_node(arena, rebuilt)
        }
        AstNode::NodePattern {
            variable: _,
            label_expression: _,
            predicates: _,
        }
        | AstNode::EdgePattern {
            variable: _,
            label_expression: _,
            direction: _,
            min_hops: _,
            max_hops: _,
            predicates: _,
            target_node: _,
        }
        | AstNode::PathChain {
            path_variable: _,
            path_mode: _,
            start_node: _,
            edges: _,
        }
        | AstNode::LabelPredicate {
            variable: _,
            labels: _,
        }
        | AstNode::Literal(_)
        | AstNode::Identifier(_)
        | AstNode::Parameter(_)
        | AstNode::CallSubquery {
            subquery: _,
            import_variables: _,
            in_transactions: _,
            batch_size: _,
        }
        | AstNode::UnwindClause {
            expression: _,
            alias: _,
        }
        | AstNode::WhereClause { root_predicate: _ }
        | AstNode::MatchClause {
            optional: _,
            paths: _,
            where_clause: _,
        }
        | AstNode::ReturnClause {
            distinct: _,
            projections: _,
            order_by: _,
            skip: _,
            limit: _,
        }
        | AstNode::CreateClause { paths: _ }
        | AstNode::MergeClause {
            path: _,
            on_create_set: _,
            on_match_set: _,
        }
        | AstNode::SetClause { items: _ }
        | AstNode::SetItem {
            target: _,
            value: _,
            is_merge: _,
        }
        | AstNode::SetLabels {
            variable: _,
            labels: _,
        }
        | AstNode::DeleteClause {
            detach: _,
            targets: _,
        }
        | AstNode::RemoveClause { items: _ }
        | AstNode::LoadCsvClause {
            url: _,
            with_headers: _,
            alias: _,
        }
        | AstNode::WithClause {
            distinct: _,
            projections: _,
            order_by: _,
            skip: _,
            limit: _,
            where_clause: _,
        }
        | AstNode::LetClause {
            variable: _,
            expression: _,
        }
        | AstNode::FilterClause { predicate: _ }
        | AstNode::QueryStatement {
            execution_mode: _,
            clauses: _,
        }
        | AstNode::UnionStatement {
            execution_mode: _,
            queries: _,
            all: _,
            order_by: _,
            skip: _,
            limit: _,
        } => rewriter.rewrite_node(arena, handle),
    }
}
