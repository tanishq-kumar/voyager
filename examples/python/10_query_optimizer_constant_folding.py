"""Voyager OGM: Compile-Time Constant Folding & AST Query Optimizer.

Teaches:
    - Compile-time arithmetic reduction across nested AST sub-expressions in Rust
    - Safe constant folding boundaries: untyped property expressions like `((u.age + 10) + 20)` stay intact (reassociation only runs on non-folding literal-only integer subtrees), and `+ 0` identity folding is limited to known integer subtrees so IEEE signed-zero addition stays with the engine
    - Index seek predicate pushdown hoisting: `u.age == (10 + 15)` folds to 25 and pushes into the node pattern (`u:User {age: $__v0}`)
    - Pruning redundant AST binary operators and lowering parameter counts
    - Cross-dialect emission across openCypher, ISO GQL, and SQL:2023 PGQ

Prerequisites:
    - Engine: None (runs offline / compile-only; no database needed)
    - Extras: None

Run with:
    `uv run python examples/python/10_query_optimizer_constant_folding.py`
"""

from __future__ import annotations

import sys

if hasattr(sys.stdout, "reconfigure"):
    sys.stdout.reconfigure(encoding="utf-8")

from voyager_ogm import Field, Mapped, Node, Query, Relationship, node, relationship


@node(label="User")
class User(Node):
    user_id: Mapped[str] = Field(primary_key=True)
    name: str
    age: int
    base_quota: int


@node(label="Event")
class Event(Node):
    event_id: Mapped[str] = Field(primary_key=True)
    duration_sec: int


@relationship(type_name="PERFORMED")
class Performed(Relationship):
    pass


def main():
    print("=== Voyager OGM: Compile-Time Constant Folding & Query Optimizer ===\n")

    u = User.alias("u")
    e = Event.alias("e")
    p = Performed.alias("p")

    # -------------------------------------------------------------------------
    # 1. Complex Arithmetic Subtree Folding (Retention Window Formula)
    # -------------------------------------------------------------------------
    # Formula: 7 days * 24 hrs * 60 min * 60 sec = 604,800 seconds
    q1 = (
        Query.match(u)
        .to(p)
        .node(e)
        .where(
            u.name == "Alice",
            e.duration_sec >= u.base_quota + (7 * 24 * 60 * 60),
        )
        .return_(u.name, e.duration_sec)
    )

    unopt1 = q1.compile("cypher", optimize=False)
    opt1 = q1.compile("cypher", optimize=True)

    print("[1] 7-Day Retention Window Arithmetic Folding:")
    print(f"  Unoptimized Cypher :\n    {unopt1.statement}")
    print(f"  Optimized Cypher   :\n    {opt1.statement}")
    print(f"  Optimized Params   : {opt1.parameters}")
    print("  -> (7 * 24 * 60 * 60) was pre-computed into 604,800 at compile time.\n")

    # -------------------------------------------------------------------------
    # 2. Literal-Only Associative Reassociation Boundary
    # -------------------------------------------------------------------------
    # Untyped properties like `u.age` might be strings or floats at runtime,
    # so `((u.age + 10) + 20)` is NOT reassociated. Type inference inspects only
    # literal-only numeric subtrees, so identifiers, properties, and parameters
    # keep their original runtime evaluation order.
    q2 = Query.match(u).where(((u.age + 10) + 20) > 50).return_(u.name)
    unopt2 = q2.compile("cypher", optimize=False)
    opt2 = q2.compile("cypher", optimize=True)

    print("[2] Literal-Only Associative Reassociation Boundary:")
    print(f"  Unoptimized Cypher :\n    {unopt2.statement}")
    print(f"  Optimized Cypher   :\n    {opt2.statement}")
    print(f"  Unoptimized Params : {unopt2.parameters}")
    print(f"  Optimized Params   : {opt2.parameters}")
    print("  -> Untyped property expression preserved safely (no string/float rounding change).\n")

    # -------------------------------------------------------------------------
    # 3. Predicate Pushdown Enabled via Constant Folding
    # -------------------------------------------------------------------------
    # In openCypher/GQL, inline patterns {age: $__v0} cannot contain binary operators.
    # Constant folding reduces (10 + 15) to 25, enabling Pass 2 to hoist the property!
    q3 = Query.match(u).where(u.age == (10 + 15)).return_(u.name)
    unopt3 = q3.compile("cypher", optimize=False)
    opt3 = q3.compile("cypher", optimize=True)

    print("[3] Index Seek Predicate Pushdown Hoisting:")
    print(f"  Unoptimized Cypher :\n    {unopt3.statement}")
    print(f"  Optimized Cypher   :\n    {opt3.statement}")
    print("  -> Hoisted {age: $__v0} directly into node pattern for O(1) B-tree/hash index seek.\n")

    # -------------------------------------------------------------------------
    # 4. Multi-Dialect Optimized Emission
    # -------------------------------------------------------------------------
    opt_gql = q1.compile("iso_gql", optimize=True)
    opt_pgq = q1.compile("sql_pgq", optimize=True)

    print("[4] Cross-Dialect Compilation:")
    print(f"  ISO/IEC 39075:2024 GQL :\n    {opt_gql.statement}")
    print(f"  SQL:2023 PGQ           :\n    {opt_pgq.statement}")


if __name__ == "__main__":
    main()
