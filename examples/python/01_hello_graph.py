"""Voyager OGM: Hello Graph!

Teaches:
    - Defining graph node entities using `@node`
    - Automatic alias generation (`_person_0`) for conflict-free queries
    - Constructing fluent pattern match queries with standard comparison operators
    - Compiling queries offline to parameterized openCypher statements

Prerequisites:
    - Engine: None (runs offline / compile-only; no database needed)
    - Extras: None

Run with:
    `uv run python examples/python/01_hello_graph.py`
"""

from __future__ import annotations

from voyager_ogm import Node, Query, node


# Step 1: Define your graph node using standard Python type annotations.
# Voyager generates property descriptors and a typed alias entry point.
@node
class Person(Node):
    name: str
    age: int
    city: str = "New York"


def main() -> None:
    print("=" * 65)
    print("[Level 1: Beginner] Hello Graph!")
    print("=" * 65)

    # Step 2: Create a query alias for a Person node.
    # It automatically gets a conflict-free alias: `_person_0`.
    p = Person.alias()
    print(f"1. Created Person query alias: '{p.alias}'\n")

    # Step 3: Write a natural, readable query.
    # You can use standard Python operators like >, <, ==, and .contains()!
    query = Query.match(p).where(p.age >= 21, p.city == "London").return_(p.name, p.age).limit(5)

    # Step 4: Compile to standard openCypher for Neo4j / Memgraph.
    compiled = query.compile("cypher")

    print("2. Generated Parameterized Cypher Query:")
    print(f"   Statement:  {compiled.statement}")
    print(f"   Parameters: {compiled.parameters}\n")
    print("   Graph Pattern Explored:")
    print("   (:Person {city: 'London', age >= 21}) -> returns name, age")
    print("=" * 65)


if __name__ == "__main__":
    main()
