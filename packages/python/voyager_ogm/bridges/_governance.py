"""Shared Python bridge and session helpers backed by `_voyager_rs`."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from voyager_ogm._voyager_rs import (
    classify_statement_mutations,
    enforce_compiled_policy,
    enforce_statement_policy,
)
from voyager_ogm.errors import VoyagerInputValueError

_DIALECT_TARGETS: dict[str, str] = {
    "cypher": "cypher_neo4j",
    "neo4j": "cypher_neo4j",
    "neo4j_community": "cypher_neo4j",
    "neo4j_enterprise": "cypher_neo4j",
    "cypher_neo4j": "cypher_neo4j",
    "cypher_25": "cypher_neo4j",
    "opencypher": "cypher_neo4j",
    "memgraph": "cypher_memgraph",
    "cypher_memgraph": "cypher_memgraph",
    "falkor": "cypher_falkordb",
    "falkordb": "cypher_falkordb",
    "cypher_falkordb": "cypher_falkordb",
    "relate": "cypher_relate",
    "cypher_relate": "cypher_relate",
    "gql": "iso_gql",
    "iso_gql": "iso_gql",
    "age": "age",
    "apache_age": "age",
    "postgres_age": "age",
    "postgres": "postgres_pgq",
    "postgresql": "postgres_pgq",
    "postgres19": "postgres_pgq",
    "pg19": "postgres_pgq",
    "postgres_pgq": "postgres_pgq",
    "sql": "postgres_pgq",
    "sql_pgq": "postgres_pgq",
    "pgq": "postgres_pgq",
    "duckdb": "duck_pgq",
    "duckpgq": "duck_pgq",
    "duck_pgq": "duck_pgq",
    "cypher_bolt_ambiguous": "cypher_bolt_ambiguous",
    "unknown": "unknown",
}


def governance_target_for_dialect(dialect: str | None) -> str | None:
    """Maps a Voyager dialect name onto its canonical governance target string."""
    if not isinstance(dialect, str):
        return None
    return _DIALECT_TARGETS.get(dialect.strip().lower())


def validate_runtime_parameter_keys(params: Mapping[str, Any] | None) -> None:
    """Refuses caller-supplied parameter keys in the reserved ``__v`` namespace."""
    if not params:
        return
    for key in params:
        if (
            isinstance(key, str)
            and len(key) >= 3
            and key[:3].isascii()
            and key[:3].lower() == "__v"
        ):
            raise VoyagerInputValueError(
                f"Runtime parameter {key!r} uses the reserved '__v' prefix for compiler-generated parameters; rename the parameter key",
                code="INVALID_INPUT",
                context={"parameter": key},
            )


def enforce_postgres_read_only(
    statement: str,
    *,
    engine: str,
    standard_conforming_strings: bool,
) -> None:
    """Enforces PostgreSQL/AGE bridge read-only policy on one statement."""
    target = "age" if engine == "age" else "postgres_pgq"
    enforce_statement_policy(
        statement,
        target,
        read_only=True,
        server_enforced_ro=True,
        standard_conforming_strings=standard_conforming_strings,
        engine=engine,
        layer="bridge",
    )


def enforce_duckdb_read_only(statement: str) -> None:
    """Enforces DuckDB client-side read-only policy on one statement."""
    enforce_statement_policy(
        statement,
        "duck_pgq",
        read_only=True,
        server_enforced_ro=False,
        engine="duckdb",
        layer="bridge",
    )


def enforce_compiled_session_policy(
    statement: str,
    parameters: Mapping[str, Any],
    *,
    target: str,
    contains_mutation: bool | None = None,
    contains_destructive_mutation: bool | None = None,
    mutation_clause: str | None = None,
    destructive_clause: str | None = None,
    read_only: bool = False,
    protected: bool = False,
    allow_destructive: bool = False,
    server_enforced_ro: bool = False,
    standard_conforming_strings: bool = True,
    engine: str | None = None,
) -> None:
    """Evaluates parameter-aware session governance via `_voyager_rs.enforce_compiled_policy`."""
    enforce_compiled_policy(
        statement,
        parameters,
        target,
        contains_mutation=contains_mutation,
        contains_destructive_mutation=contains_destructive_mutation,
        mutation_clause=mutation_clause,
        destructive_clause=destructive_clause,
        read_only=read_only,
        protected=protected,
        allow_destructive=allow_destructive,
        server_enforced_ro=server_enforced_ro,
        standard_conforming_strings=standard_conforming_strings,
        engine=engine,
        layer="client",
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
