"""Voyager OGM: Multi-Dialect Query Compilation.

Teaches:
    - Compiling a single graph AST into multiple target graph query languages
    - openCypher 9 / Cypher 25 for Neo4j and Memgraph
    - SQL:2023 PGQ (`GRAPH_TABLE`) for DuckDB/DuckPGQ (and experimental PostgreSQL SQL/PGQ; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)
    - ISO/IEC 39075:2024 GQL standard syntax
    - Parameter mapping across dialects and variable-length traversal on openCypher/ISO GQL
    - SQL/PGQ rejects element-pattern quantifiers, so the SQL/PGQ branch compiles a
      single-hop version of the same pattern (DuckPGQ also only accepts `hops(1, 1)`)

Prerequisites:
    - Engine: None (runs offline / compile-only; no database needed)
    - Extras: None

Run with:
    `uv run python examples/python/08_multi_dialect_compilation.py`
"""

from __future__ import annotations

from voyager_ogm import Node, Query, Relationship, node, relationship


@node("Person")
class Person(Node):
    name: str
    age: int


@node("Movie")
class Movie(Node):
    title: str
    released: int


@relationship("ACTED_IN")
class ActedIn(Relationship):
    pass


def main() -> None:
    print("=== Voyager OGM (Python) - Approach 4: Multi-Dialect Compilation ===\n")

    p = Person.alias("p")
    m = Movie.alias("m")
    r = ActedIn.alias("r")

    query = (
        Query.match(p)
        .to(r)
        .hops(1, 3)
        .node(m)
        .where(
            p.age > 21,
            m.released >= 2000,
        )
        .return_(p.name, m.title)
        .order_by(p.name)
        .limit(10)
    )

    # 1. openCypher (Neo4j, Memgraph)
    cypher = query.compile("cypher")
    print("[1] openCypher 9 / Cypher 25:")
    print(f"    {cypher.statement}")
    print(f"    Params: {cypher.parameters}\n")

    # 2. SQL:2023 PGQ (DuckDB/DuckPGQ; PostgreSQL SQL/PGQ experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build)
    # SQL/PGQ rejects element-pattern quantifiers, so compile a single-hop query
    # for this target (the Cypher and ISO GQL branches above show .hops(1, 3)).
    pgq_query = (
        Query.match(p)
        .to(r)
        .node(m)
        .where(
            p.age > 21,
            m.released >= 2000,
        )
        .return_(p.name, m.title)
        .order_by(p.name)
        .limit(10)
    )
    pgq = pgq_query.compile("sql_pgq", graph_name="movie_network")
    print("[2] SQL:2023 PGQ (GRAPH_TABLE):")
    print(f"    {pgq.statement}")
    print(f"    Params: {pgq.parameters}\n")

    # 3. ISO/IEC 39075:2024 GQL Standard
    gql = query.compile("iso_gql")
    print("[3] ISO/IEC 39075:2024 GQL:")
    print(f"    {gql.statement}")
    print(f"    Params: {gql.parameters}\n")


if __name__ == "__main__":
    main()
