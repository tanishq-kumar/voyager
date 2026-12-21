#!/usr/bin/env python3
"""Live safety test for the gallery fixture seed and cleanup scripts.

Skips when any test engine is unreachable. Proves that a foreign Person node
aborts seeding without modifying any database, that seed and cleanup work on
all five engines, and that foreign fixtures are untouched.
"""

from __future__ import annotations

import json
import socket
import subprocess
import sys
from pathlib import Path

TAPES = Path(__file__).resolve().parent
sys.path.insert(0, str(TAPES))
import gallery_fixtures as g  # noqa: E402

FOREIGN_LABEL = "ZzFeat705Foreign"
FOREIGN_FALKOR_GRAPH = "zz_feat705_foreign_test"
FOREIGN_AGE_GRAPH = "zz_feat705_foreign_test"
FOREIGN_PG_TABLE = "zz_feat705_foreign"


def run_voyager(args):
    """Run the voyager binary and return its completed process."""
    return subprocess.run(
        [g.VOYAGER, "--non-interactive", *args],
        text=True,
        capture_output=True,
        check=False,
    )


def falkor_exec(graph, query):
    """Run a query on a FalkorDB graph."""
    proc = run_voyager(
        [
            "exec",
            "-f",
            "json",
            query,
            "--uri",
            g.FALKOR_URI,
            "--graph-name",
            graph,
        ]
    )
    if proc.returncode != 0:
        raise g.FixtureError(f"falkordb {graph}: {(proc.stderr or proc.stdout).strip()}")
    return json.loads(proc.stdout)


def falkor_delete(graph):
    """Delete a FalkorDB graph."""
    payload = (f"*2\r\n$12\r\nGRAPH.DELETE\r\n${len(graph.encode())}\r\n{graph}\r\n").encode()
    with socket.create_connection(("127.0.0.1", 6379), timeout=5) as sock:
        sock.sendall(payload)
        sock.recv(4096)


def run_fixture_script(command):
    """Run the gallery fixture script with a command."""
    return subprocess.run(
        [sys.executable, str(TAPES / "gallery_fixtures.py"), command],
        cwd=g.ROOT,
        text=True,
        capture_output=True,
        check=False,
    )


def connectivity_errors():
    """Return engines that cannot be reached."""
    errors = []
    for engine, query in (
        ("neo4j", "RETURN 1 AS n"),
        ("memgraph", "RETURN 1 AS n"),
        ("falkordb", None),
        ("age", "SELECT 1 AS n"),
        ("postgres", "SELECT 1 AS n"),
    ):
        try:
            if engine == "falkordb":
                g.falkor_introspect()
            else:
                g.exec_query(engine, query)
        except Exception as exc:  # connection failure skips the live test
            errors.append(f"{engine}: {exc}")
    return errors


def count_nodes(engine, label):
    """Count nodes with a label on an engine."""
    return g.exec_query(engine, f"MATCH (n:{label}) RETURN count(n) AS c")["rows"][0]["c"]


def foreign_counts():
    """Count the non-demo fixture records on every engine."""
    age_graphs = g.exec_query(
        "age",
        f"SELECT count(*) AS c FROM ag_catalog.ag_graph WHERE name = '{FOREIGN_AGE_GRAPH}'",
    )["rows"][0]["c"]
    return {
        "neo4j": count_nodes("neo4j", "zz_shell_Person"),
        "memgraph": count_nodes("memgraph", FOREIGN_LABEL),
        "falkordb": falkor_exec(FOREIGN_FALKOR_GRAPH, "MATCH (n) RETURN count(n) AS c")["rows"][0][
            "c"
        ],
        "age": age_graphs,
        "postgres": g.exec_query(
            "postgres", f"SELECT count(*) AS c FROM public.{FOREIGN_PG_TABLE}"
        )["rows"][0]["c"],
    }


def demo_absent():
    """Return demo records that should be absent but are present."""
    errors = list(g.verify_cleanup())
    if g.falkor_introspect() is not None:
        errors.append("falkordb: demo graph remains")
    if g.age_graph_exists():
        errors.append("age: demo graph remains")
    if g.pg_table_exists("person") or g.pg_table_exists("company") or g.pg_table_exists("knows"):
        errors.append("postgres: demo tables remain")
    if g.pg_property_graph_def():
        errors.append("postgres: demo property graph remains")
    index_rows = g.exec_query(
        "neo4j",
        "SHOW INDEXES YIELD name RETURN name",
    )["rows"]
    if any(row.get("name") == "person_name" for row in index_rows):
        errors.append("neo4j: person_name index remains")
    return errors


def demo_present():
    """Return demo records that should be present but are missing."""
    errors = []
    if count_nodes("neo4j", "Person") != 5:
        errors.append("neo4j: Person demo nodes missing")
    if count_nodes("neo4j", "Company") != 2:
        errors.append("neo4j: Company demo nodes missing")
    if count_nodes("memgraph", "Person") != 4:
        errors.append("memgraph: Person demo nodes missing")
    if count_nodes("memgraph", "Company") != 1:
        errors.append("memgraph: Company demo nodes missing")
    schema = g.falkor_introspect()
    if schema is None:
        errors.append("falkordb: demo graph missing")
    else:
        if count_nodes("falkordb", "Person") != 3:
            errors.append("falkordb: Person demo nodes missing")
        if count_nodes("falkordb", "Company") != 1:
            errors.append("falkordb: Company demo nodes missing")
    if not g.age_graph_exists():
        errors.append("age: demo graph missing")
    else:
        rows = g.exec_query(
            "age",
            f"SELECT * FROM cypher('{g.AGE_GRAPH}', $$ MATCH (n:Person) RETURN count(n) AS c $$) "
            f"AS (c agtype)",
        )["rows"]
        if rows[0]["c"] != 3:
            errors.append("age: Person demo nodes missing")
    for table, expected in (("person", 4), ("company", 2), ("knows", 3)):
        if not g.pg_table_exists(table):
            errors.append(f"postgres: public.{table} missing")
            continue
        count = g.exec_query("postgres", f"SELECT count(*) AS c FROM public.{table}")["rows"][0][
            "c"
        ]
        if count != expected:
            errors.append(f"postgres: public.{table} has {count} rows, expected {expected}")
    if not g.pg_property_graph_def():
        errors.append("postgres: demo property graph missing")
    return errors


def cleanup_foreign_markers(created):
    """Remove the foreign marker nodes this test created."""
    if created.get("neo4j"):
        g.exec_mutate("neo4j", "MATCH (n:Person {name: 'zz_foreign'}) DELETE n")
    if created.get("memgraph"):
        g.exec_mutate(
            "memgraph",
            f"MATCH (n:{FOREIGN_LABEL}) WHERE labels(n) = ['{FOREIGN_LABEL}'] DELETE n",
        )
    if created.get("falkordb"):
        try:
            falkor_delete(FOREIGN_FALKOR_GRAPH)
        except OSError:
            pass
    if created.get("age"):
        try:
            g.exec_mutate(
                "age",
                f"SELECT ag_catalog.drop_graph('{FOREIGN_AGE_GRAPH}', true)",
            )
        except g.FixtureError:
            pass
    if created.get("postgres"):
        try:
            g.exec_mutate("postgres", f"DROP TABLE IF EXISTS public.{FOREIGN_PG_TABLE}")
        except g.FixtureError:
            pass


def main():
    """Run the fixture safety checks and report the result."""
    errors = connectivity_errors()
    if errors:
        print("[SKIP] live databases unavailable: " + "; ".join(errors))
        return 0

    created = {}
    try:
        start_cleanup = run_fixture_script("cleanup")
        if start_cleanup.returncode != 0:
            print(start_cleanup.stderr or start_cleanup.stdout, file=sys.stderr)
            print("[FAIL] initial cleanup failed")
            return 1
        if demo_absent():
            print("[FAIL] demo fixtures present before test: " + "; ".join(demo_absent()))
            return 1

        g.exec_mutate("memgraph", f"CREATE (:{FOREIGN_LABEL} {{name: 'zz_feat705'}})")
        created["memgraph"] = True
        falkor_exec(FOREIGN_FALKOR_GRAPH, "CREATE (:Keep {name: 'zz_feat705'})")
        created["falkordb"] = True
        g.exec_mutate("age", f"SELECT ag_catalog.create_graph('{FOREIGN_AGE_GRAPH}')")
        created["age"] = True
        g.exec_mutate(
            "postgres",
            f"CREATE TABLE public.{FOREIGN_PG_TABLE} (id int primary key)",
        )
        g.exec_mutate("postgres", f"INSERT INTO public.{FOREIGN_PG_TABLE} VALUES (1)")
        created["postgres"] = True
        before = foreign_counts()

        g.exec_mutate("neo4j", "CREATE (:Person {name: 'zz_foreign'})")
        created["neo4j"] = True
        aborted = run_fixture_script("seed")
        output = aborted.stdout + aborted.stderr
        if aborted.returncode == 0:
            print("[FAIL] seed did not abort with foreign Person present")
            return 1
        for needle in ("foreign Person", "no databases were modified"):
            if needle not in output:
                print(f"[FAIL] seed abort message missing {needle!r}: {output}")
                return 1
        if count_nodes("neo4j", "Person") != 1:
            print("[FAIL] seed touched the foreign Person node")
            return 1
        if demo_absent():
            print("[FAIL] aborted seed touched demo state: " + "; ".join(demo_absent()))
            return 1
        if foreign_counts() != before:
            print(f"[FAIL] aborted seed changed foreign fixtures: {before} -> {foreign_counts()}")
            return 1

        g.exec_mutate("neo4j", "MATCH (n:Person {name: 'zz_foreign'}) DELETE n")
        created["neo4j"] = False
        if count_nodes("neo4j", "Person") != 0:
            print("[FAIL] foreign Person node was not removed")
            return 1

        seeded = run_fixture_script("seed")
        if seeded.returncode != 0:
            print(seeded.stderr or seeded.stdout, file=sys.stderr)
            print("[FAIL] seed failed after removing the foreign Person node")
            return 1
        present = demo_present()
        if present:
            print("[FAIL] seeded demo data incomplete: " + "; ".join(present))
            return 1
        if foreign_counts() != before:
            print(f"[FAIL] seed changed foreign fixtures: {before} -> {foreign_counts()}")
            return 1

        cleaned = run_fixture_script("cleanup")
        if cleaned.returncode != 0:
            print(cleaned.stderr or cleaned.stdout, file=sys.stderr)
            print("[FAIL] cleanup failed")
            return 1
        absent = demo_absent()
        if absent:
            print("[FAIL] cleanup left demo fixtures: " + "; ".join(absent))
            return 1
        if foreign_counts() != before:
            print(f"[FAIL] cleanup changed foreign fixtures: {before} -> {foreign_counts()}")
            return 1

        print(
            "[PASS] seed aborts on foreign Person data without touching any database; "
            f"seed and cleanup complete on all 5 engines; foreign fixtures unchanged {before}"
        )
        return 0
    finally:
        cleanup_foreign_markers(created)


if __name__ == "__main__":
    sys.exit(main())
