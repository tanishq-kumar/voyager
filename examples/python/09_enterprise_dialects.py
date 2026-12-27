"""Voyager OGM: Enterprise Multi-Dialect Query Compilation & Dialect Cheat-Sheet.

Teaches:
    - Multi-label node entity definitions (`@node(label=["Person", "Engineer"])`)
    - Dialect name cheat-sheet:
        * `"cypher"`: openCypher 9 / Cypher 25 (Neo4j, Memgraph, FalkorDB)
        * `"sql_pgq"`: SQL:2023 Property Graph Queries (`GRAPH_TABLE`) (DuckDB/DuckPGQ; PostgreSQL SQL/PGQ experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)
        * `"iso_gql"`: ISO/IEC 39075:2024 Graph Query Language (ISO GQL standard)
        * `"age"`: Apache AGE Cypher-in-SQL extension for PostgreSQL
    - How multi-labels compile differently: `:Person:Engineer` (Cypher) vs `Person&Engineer` (GQL),
      and why SQL:2023 PGQ needs a single-label model (`IS "Engineer"`)
    - SQL/PGQ rejects element-pattern quantifiers, so the SQL/PGQ branch uses a
      single-hop traversal while openCypher and ISO GQL use `.hops(1, 2)`
    - Specifying graph schema names for SQL:2023 PGQ (`graph_name="infra_graph"`)

Prerequisites:
    - Engine: None (runs offline / compile-only; no database needed)
    - Extras: None

Run with:
    `uv run python examples/python/09_enterprise_dialects.py`
"""

from __future__ import annotations

from voyager_ogm import Node, Query, Relationship, node, relationship


@node(label=["Person", "Engineer"])
class Engineer(Node):
    name: str
    experience_years: int


# SQL:2023 PGQ GRAPH_TABLE element patterns select one label (or a disjunction
# of labels), not the conjunction expressed by Cypher's `:Person:Engineer`.
# The compiler rejects multi-label node patterns for `sql_pgq`, so the same
# entity is declared with a single label for that target.
@node(label="Engineer")
class SingleLabelEngineer(Node):
    name: str
    experience_years: int


@node(label="Service")
class Microservice(Node):
    name: str
    language: str


@relationship(type_name="MAINTAINS")
class Maintains(Relationship):
    on_call: bool = True


def main() -> None:
    print("=" * 65)
    print("[Level 5: Enterprise] Universal Multi-Dialect Compilation")
    print("=" * 65)

    eng = Engineer.alias("eng")
    svc = Microservice.alias("svc")
    maint = Maintains.alias("rel")

    # Build the multi-label graph query once in Python. It compiles for dialects
    # whose node patterns can require more than one label.
    query = (
        Query.match(eng)
        .to(maint)
        .hops(1, 2)
        .node(svc)
        .where(
            eng.experience_years >= 5,
            svc.language == "Rust",
        )
        .return_(eng.name, svc.name, on_call=maint.on_call)
        .order_by(eng.name)
        .limit(20)
    )

    # 1. Compile to openCypher 9 / Cypher 25
    cypher = query.compile("cypher")
    print("\n[1] openCypher 9 / Cypher 25 (for Neo4j / Memgraph):")
    print(f"    {cypher.statement}")
    print(f"    Parameters: {cypher.parameters}\n")

    # 2. Compile to SQL:2023 PGQ (DuckDB/DuckPGQ; PostgreSQL SQL/PGQ experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build).
    # The same traversal is rebuilt from the single-label model without `.hops(...)`:
    # using `query` here raises UnsupportedFeature because `:Person:Engineer` is a
    # label conjunction that a GRAPH_TABLE node pattern cannot express, and
    # `hops(1, 2)` is an element-pattern quantifier that SQL/PGQ rejects.
    pgq_eng = SingleLabelEngineer.alias("eng")
    pgq_query = (
        Query.match(pgq_eng)
        .to(maint)
        .node(svc)
        .where(
            pgq_eng.experience_years >= 5,
            svc.language == "Rust",
        )
        .return_(pgq_eng.name, svc.name, on_call=maint.on_call)
        .order_by(pgq_eng.name)
        .limit(20)
    )
    pgq = pgq_query.compile("sql_pgq", graph_name="infra_graph")
    print("[2] SQL:2023 PGQ GRAPH_TABLE (DuckDB/DuckPGQ; PostgreSQL SQL/PGQ experimental):")
    print(f"    {pgq.statement}")
    print(f"    Parameters: {pgq.parameters}\n")

    # 3. Compile to ISO/IEC 39075:2024 GQL
    gql = query.compile("iso_gql")
    print("[3] ISO/IEC 39075:2024 GQL (Official ISO Standard):")
    print(f"    {gql.statement}")
    print(f"    Parameters: {gql.parameters}\n")

    print("=" * 65)


if __name__ == "__main__":
    main()
