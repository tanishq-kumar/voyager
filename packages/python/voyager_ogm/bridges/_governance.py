"""Shared Python bridge and session helpers backed by `_voyager_rs`."""

from __future__ import annotations

from typing import Any

from voyager_ogm._voyager_rs import (
    classify_statement_mutations,
    enforce_statement_policy,
)


def reject_bolt_read_only_mutation(
    statement: str,
    *,
    client_side_check: bool,
    product: str | None = None,
) -> None:
    """Rejects a recognized mutation when Bolt read-only enforcement is client-side."""
    if not client_side_check:
        return
    lowered = product.lower() if isinstance(product, str) else None
    if lowered == "falkordb":
        target = "cypher_falkordb"
    elif lowered == "memgraph":
        target = "cypher_memgraph"
    elif lowered == "neo4j":
        target = "cypher_neo4j"
    else:
        target = "cypher_bolt_ambiguous"
    enforce_statement_policy(
        statement,
        target,
        read_only=True,
        server_enforced_ro=False,
        engine=product,
        layer="bridge",
    )


def classify_bulk_statement(statement: str) -> dict[str, Any]:
    """Classifies a raw bulk-plan statement via the native governance binding."""
    return classify_statement_mutations(statement)
