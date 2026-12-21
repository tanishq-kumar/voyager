#!/usr/bin/env python3
"""Seed and clean the GIF gallery demo fixtures without touching foreign data.

Usage: gallery_fixtures.py seed|cleanup
"""

from __future__ import annotations

import json
import os
import pathlib
import socket
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parents[4]
os.chdir(ROOT)

TAPES = pathlib.Path(__file__).resolve().parent
STATE = pathlib.Path("target/gifs/state/fixture-ownership.json")
VOYAGER = os.environ.get("VOYAGER_BIN", "target/debug/voyager")
os.environ.setdefault("VOYAGER_PW", "voyagerpass123")

CONNECTIONS = {
    "neo4j": [
        "--uri",
        "bolt://127.0.0.1:7687",
        "--username",
        "neo4j",
        "--password-env",
        "VOYAGER_PW",
    ],
    "memgraph": ["--uri", "bolt://127.0.0.1:7688"],
    "falkordb": ["--uri", "redis://127.0.0.1:6379", "--graph-name", "demo"],
    "age": [
        "--uri",
        "postgresql://postgres@127.0.0.1:5455/voyager_graph?dialect=age",
        "--password-env",
        "VOYAGER_PW",
    ],
    "postgres": [
        "--uri",
        "postgresql://postgres@127.0.0.1:5456/voyager_graph",
        "--password-env",
        "VOYAGER_PW",
    ],
}

FALKOR_URI = "redis://127.0.0.1:6379"
FALKOR_GRAPH = "demo"
AGE_GRAPH = "demo"
PG_TABLES = ["person", "company", "knows"]
PG_GRAPH = "demo"

NEO4J_PERSONS = [
    {
        "name": "Ada Lovelace",
        "email": "ada@example.com",
        "age": 36,
        "active": True,
        "score": 98.5,
        "role": "engineer",
        "bio": "Writes the first algorithm intended for a machine and documents every step for others to reproduce.",
        "joined": "2021-03-15",
        "tags": ["graph", "rust", "cypher"],
        "location": {"srid": 4326, "x": 13.404954, "y": 52.520008},
    },
    {
        "name": "Grace Hopper",
        "email": "grace@example.com",
        "age": 45,
        "active": True,
        "score": 91.2,
        "role": "lead",
        "bio": "Leads the compiler group and keeps the toolchain small, fast and easy to inspect.",
        "joined": "2019-07-01",
        "tags": ["compilers", "navy"],
        "location": {"srid": 4326, "x": -74.006, "y": 40.7128},
    },
    {
        "name": "Linus Torvalds",
        "email": "linus@example.com",
        "age": 34,
        "active": False,
        "score": 76.8,
        "role": "maintainer",
        "bio": "Maintains the kernel and reviews every patch before it reaches the release branch.",
        "joined": "2022-01-10",
        "tags": ["kernel", "git"],
        "location": {"srid": 4326, "x": 24.9384, "y": 60.1699},
    },
    {
        "name": "Margaret Hamilton",
        "email": "margaret@example.com",
        "age": 41,
        "active": True,
        "score": 88.0,
        "role": "engineer",
        "bio": "Builds the guidance computer software and tests every branch before flight.",
        "joined": "2020-11-05",
        "tags": ["apollo", "reliability"],
        "location": {"srid": 4326, "x": -71.0589, "y": 42.3601},
    },
    {
        "name": "Alan Turing",
        "email": "alan@example.com",
        "age": 37,
        "active": False,
        "score": 84.3,
        "role": "researcher",
        "bio": "Designs the test for machine intelligence and writes the first specification.",
        "joined": "2018-06-20",
        "tags": ["theory", "machines"],
        "location": {"srid": 4326, "x": -0.1276, "y": 51.5072},
    },
]

NEO4J_COMPANIES = [
    {
        "name": "Analytical Engine Labs",
        "industry": "computing",
        "founded": 1843,
    },
    {
        "name": "Compiler Works",
        "industry": "software",
        "founded": 1952,
    },
]

MEMGRAPH_PERSONS = [
    {
        "name": "Ada Lovelace",
        "age": 36,
        "active": True,
        "score": 98.5,
        "email": "ada@example.com",
        "bio": "Writes the first algorithm intended for a machine and documents every step for others to reproduce.",
    },
    {
        "name": "Grace Hopper",
        "age": 45,
        "active": True,
        "score": 91.2,
        "email": "grace@example.com",
        "bio": "Leads the compiler group and keeps the toolchain small, fast and easy to inspect.",
    },
    {
        "name": "Linus Torvalds",
        "age": 34,
        "active": False,
        "score": 76.8,
        "email": "linus@example.com",
        "bio": "Maintains the kernel and reviews every patch before it reaches the release branch.",
    },
    {
        "name": "Margaret Hamilton",
        "age": 41,
        "active": True,
        "score": 88.0,
        "email": "margaret@example.com",
        "bio": "Builds the guidance computer software and tests every branch before flight.",
    },
]

FALKOR_PERSONS = MEMGRAPH_PERSONS[:3]

COMPANY_COMPILER = [{"name": "Compiler Works", "industry": "software", "founded": 1952}]

AGE_PERSONS = [
    {
        "name": "Ada Lovelace",
        "age": 36,
        "bio": "Writes the first algorithm intended for a machine.",
    },
    {
        "name": "Grace Hopper",
        "age": 45,
        "bio": "Leads the compiler group and keeps the toolchain small.",
    },
    {
        "name": "Linus Torvalds",
        "age": 34,
        "bio": "Maintains the kernel and reviews every patch.",
    },
]


def _person(props, key):
    """Return the demo Person record with the given key."""
    return next(item for item in props if item.get("email") == key or item.get("name") == key)


def _rels(persons, companies, knows, works_at):
    """Build the demo relationship list from people, companies and links."""
    rels = []
    for source, target, since in knows:
        rels.append(
            (
                "Person",
                _person(persons, source),
                "KNOWS",
                {"since": since},
                "Person",
                _person(persons, target),
            )
        )
    for source, target, since in works_at:
        rels.append(
            (
                "Person",
                _person(persons, source),
                "WORKS_AT",
                {"since": since},
                "Company",
                _person(companies, target),
            )
        )
    return rels


NEO4J_RELS = _rels(
    NEO4J_PERSONS,
    NEO4J_COMPANIES,
    [
        ("ada@example.com", "grace@example.com", 2020),
        ("grace@example.com", "linus@example.com", 2021),
        ("linus@example.com", "margaret@example.com", 2022),
        ("margaret@example.com", "alan@example.com", 2023),
    ],
    [
        ("ada@example.com", "Compiler Works", 2019),
        ("grace@example.com", "Compiler Works", 2018),
        ("linus@example.com", "Analytical Engine Labs", 2021),
        ("margaret@example.com", "Analytical Engine Labs", 2020),
    ],
)

MEMGRAPH_RELS = _rels(
    MEMGRAPH_PERSONS,
    COMPANY_COMPILER,
    [
        ("ada@example.com", "grace@example.com", 2020),
        ("grace@example.com", "linus@example.com", 2021),
    ],
    [("ada@example.com", "Compiler Works", 2019)],
)

FALKOR_RELS = _rels(
    FALKOR_PERSONS,
    COMPANY_COMPILER,
    [
        ("ada@example.com", "grace@example.com", 2020),
        ("grace@example.com", "linus@example.com", 2021),
    ],
    [("ada@example.com", "Compiler Works", 2019)],
)

AGE_RELS = [
    (
        "Person",
        AGE_PERSONS[0],
        "KNOWS",
        {"since": 2020},
        "Person",
        AGE_PERSONS[1],
    )
]

PG_ROWS = {
    "person": [
        {
            "id": 1,
            "name": "Ada Lovelace",
            "age": 36,
            "bio": "Writes the first algorithm intended for a machine.",
        },
        {
            "id": 2,
            "name": "Grace Hopper",
            "age": 45,
            "bio": "Leads the compiler group and keeps the toolchain small.",
        },
        {
            "id": 3,
            "name": "Linus Torvalds",
            "age": 34,
            "bio": "Maintains the kernel and reviews every patch.",
        },
        {
            "id": 4,
            "name": "Margaret Hamilton",
            "age": 41,
            "bio": "Builds the guidance computer software and tests every branch.",
        },
    ],
    "company": [
        {"id": 1, "name": "Compiler Works", "industry": "software"},
        {"id": 2, "name": "Analytical Engine Labs", "industry": "computing"},
    ],
    "knows": [
        {"id": 1, "source_id": 1, "target_id": 2, "since": 2020},
        {"id": 2, "source_id": 2, "target_id": 3, "since": 2021},
        {"id": 3, "source_id": 3, "target_id": 4, "since": 2022},
    ],
}

PG_COLUMNS = {
    "person": [
        ("id", "integer", "NO"),
        ("name", "text", "YES"),
        ("age", "integer", "YES"),
        ("bio", "text", "YES"),
    ],
    "company": [
        ("id", "integer", "NO"),
        ("name", "text", "YES"),
        ("industry", "text", "YES"),
    ],
    "knows": [
        ("id", "integer", "NO"),
        ("source_id", "integer", "YES"),
        ("target_id", "integer", "YES"),
        ("since", "integer", "YES"),
    ],
}

NEO4J_DEMO_LABELS = {
    "Person": NEO4J_PERSONS,
    "Company": NEO4J_COMPANIES,
    "Path": [{}],
    "TempNote": [{"note": "hi"}],
    "TempTx": [{"name": "Temp Tx", "age": 99}],
    "Blocked": [{"x": 1}],
}

MEMGRAPH_DEMO_LABELS = {"Person": MEMGRAPH_PERSONS, "Company": COMPANY_COMPILER}
FALKOR_DEMO_LABELS = {"Person": FALKOR_PERSONS, "Company": COMPANY_COMPILER}

AGE_EXPECTED_LABELS = {
    "_ag_label_vertex": "v",
    "_ag_label_edge": "e",
    "Person": "v",
    "KNOWS": "e",
}


class FixtureError(RuntimeError):
    """Raised when seeding or cleanup cannot proceed safely."""

    pass


def run_voyager(args, *, allow_error=False):
    """Run the voyager binary and return its completed process."""
    proc = subprocess.run(
        [VOYAGER, *args],
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode != 0 and not allow_error:
        detail = (proc.stderr or proc.stdout).strip()
        raise FixtureError(f"voyager {' '.join(args[:4])} failed (rc={proc.returncode}): {detail}")
    return proc


def exec_query(engine, query, *, limit_zero=True):
    """Run a read query on an engine and return the parsed JSON result."""
    args = ["--non-interactive", "exec", "-f", "json"]
    if limit_zero:
        args += ["--limit", "0"]
    args += [query, *CONNECTIONS[engine]]
    proc = run_voyager(args)
    try:
        data = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        raise FixtureError(f"{engine}: invalid JSON from voyager: {proc.stdout!r}: {exc}") from exc
    if data.get("truncated"):
        raise FixtureError(f"{engine}: query result was truncated: {query}")
    return data


def exec_mutate(engine, query):
    """Run a write statement on an engine."""
    args = ["--non-interactive", "exec", "-f", "json", query, *CONNECTIONS[engine]]
    run_voyager(args)


def run_file(engine, name):
    """Run a fixture SQL or Cypher file on an engine."""
    path = TAPES / name
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if not line or line.startswith("//") or line.startswith("--"):
            continue
        exec_mutate(engine, line)


def state_exists():
    """Report whether a seed ownership file is present."""
    return STATE.exists()


def load_ownership():
    """Load the record of objects this script created."""
    if not STATE.exists():
        return {}
    try:
        return json.loads(STATE.read_text(encoding="utf-8"))
    except json.JSONDecodeError:
        return {}


def save_ownership(ownership):
    """Persist the record of objects this script created."""
    STATE.parent.mkdir(parents=True, exist_ok=True)
    STATE.write_text(json.dumps(ownership, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def matches_expected_nodes(engine, label, expected):
    """Check that a label holds exactly the expected demo nodes."""
    rows = exec_query(
        engine,
        f"MATCH (n:{label}) RETURN labels(n) AS labels, properties(n) AS props",
    )["rows"]
    errors = []
    for row in rows:
        if row.get("labels") != [label] or not any(row.get("props") == item for item in expected):
            errors.append(f"{engine}: foreign {label} node: {row}")
    return rows, errors


def matches_expected_rels(engine, labels, rel_types, expected_rels, ignore_types=frozenset()):
    """Check that relationships between demo labels are exactly the expected ones."""
    label_clause = " OR ".join(f"a:{label} OR b:{label}" for label in sorted(labels))
    type_clause = " OR ".join(f"type(r) = '{rel}'" for rel in sorted(rel_types))
    where = (
        f"({label_clause} OR {type_clause})"
        if label_clause and type_clause
        else (label_clause or type_clause)
    )
    rows = exec_query(
        engine,
        "MATCH (a)-[r]->(b) "
        f"WHERE {where} "
        "RETURN labels(a) AS al, properties(a) AS ap, type(r) AS t, properties(r) AS rp, "
        "labels(b) AS bl, properties(b) AS bp",
    )["rows"]
    errors = []
    for row in rows:
        if row.get("t") in ignore_types:
            continue
        matched = False
        for src_label, src_props, rel_type, rel_props, dst_label, dst_props in expected_rels:
            if (
                row.get("al") == [src_label]
                and row.get("ap") == src_props
                and row.get("t") == rel_type
                and row.get("rp") == rel_props
                and row.get("bl") == [dst_label]
                and row.get("bp") == dst_props
            ):
                matched = True
                break
        if not matched:
            errors.append(f"{engine}: foreign relationship: {row}")
    return rows, errors


def check_neo4j():
    """Return problems that make seeding Neo4j unsafe."""
    errors = []
    counts = {}
    for label, expected in NEO4J_DEMO_LABELS.items():
        rows, node_errors = matches_expected_nodes("neo4j", label, expected)
        counts[label] = rows
        errors.extend(node_errors)
    rel_rows, rel_errors = matches_expected_rels(
        "neo4j",
        set(NEO4J_DEMO_LABELS),
        {"KNOWS", "WORKS_AT", "STEP"},
        NEO4J_RELS,
        ignore_types=frozenset({"STEP"}),
    )
    errors.extend(rel_errors)
    step_rows = [row for row in rel_rows if row.get("t") == "STEP"]
    for row in step_rows:
        if not (
            row.get("al") == ["Path"]
            and row.get("bl") == ["Path"]
            and row.get("ap") == {}
            and row.get("bp") == {}
            and row.get("rp") == {}
        ):
            errors.append(f"neo4j: foreign STEP relationship: {row}")
    path_count = len(counts["Path"])
    step_count = len(step_rows)
    if path_count == 0 and step_count != 0:
        errors.append(f"neo4j: STEP relationships exist without the demo Path chain: {step_count}")
    elif path_count != 0:
        if path_count != 4 or step_count != 3:
            errors.append(
                f"neo4j: Path label is not the exact 4-node/3-edge demo chain "
                f"(nodes={path_count}, STEP={step_count})"
            )
        else:
            chain = exec_query(
                "neo4j",
                "MATCH (a:Path)-[r1:STEP]->(b:Path)-[r2:STEP]->(c:Path)-[r3:STEP]->(d:Path) "
                "WHERE labels(a) = ['Path'] AND labels(b) = ['Path'] AND labels(c) = ['Path'] AND labels(d) = ['Path'] "
                "AND properties(a) = {} AND properties(b) = {} AND properties(c) = {} AND properties(d) = {} "
                "AND properties(r1) = {} AND properties(r2) = {} AND properties(r3) = {} "
                "RETURN count(*) AS c",
            )["rows"][0]["c"]
            if chain != 1:
                errors.append(
                    f"neo4j: Path nodes do not form the exact demo chain (matches={chain})"
                )
    index_rows = exec_query(
        "neo4j",
        "SHOW INDEXES YIELD name, labelsOrTypes, properties, type "
        "RETURN name, labelsOrTypes, properties, type",
    )["rows"]
    for row in index_rows:
        if row.get("name") == "person_name":
            if row.get("labelsOrTypes") != ["Person"] or row.get("properties") != ["name"]:
                errors.append(f"neo4j: foreign index named person_name: {row}")
    return errors


def check_memgraph():
    """Return problems that make seeding Memgraph unsafe."""
    errors = []
    for label, expected in MEMGRAPH_DEMO_LABELS.items():
        _, node_errors = matches_expected_nodes("memgraph", label, expected)
        errors.extend(node_errors)
    _, rel_errors = matches_expected_rels(
        "memgraph",
        set(MEMGRAPH_DEMO_LABELS),
        {"KNOWS", "WORKS_AT"},
        MEMGRAPH_RELS,
    )
    errors.extend(rel_errors)
    return errors


def falkor_introspect():
    """Return the labels and relationship types of the FalkorDB demo graph."""
    proc = subprocess.run(
        [
            VOYAGER,
            "--non-interactive",
            "introspect",
            "--uri",
            FALKOR_URI,
            "--graph-name",
            FALKOR_GRAPH,
            "-f",
            "json",
        ],
        text=True,
        capture_output=True,
        check=False,
    )
    if proc.returncode == 0:
        try:
            return json.loads(proc.stdout)
        except json.JSONDecodeError as exc:
            raise FixtureError(f"falkordb: invalid introspect JSON: {proc.stdout!r}") from exc
    combined = proc.stdout + proc.stderr
    if "Invalid graph operation on empty key" in combined:
        return None
    raise FixtureError(f"falkordb: introspect failed (rc={proc.returncode}): {combined.strip()}")


def check_falkor():
    """Return problems that make seeding FalkorDB unsafe."""
    schema = falkor_introspect()
    if schema is None:
        return []
    errors = []
    if schema.get("indexes") or schema.get("constraints"):
        errors.append(f"falkordb: graph {FALKOR_GRAPH} has foreign schema metadata: {schema}")
    for label, expected in FALKOR_DEMO_LABELS.items():
        _, node_errors = matches_expected_nodes("falkordb", label, expected)
        errors.extend(node_errors)
    _, rel_errors = matches_expected_rels(
        "falkordb",
        set(FALKOR_DEMO_LABELS),
        {"KNOWS", "WORKS_AT"},
        FALKOR_RELS,
    )
    errors.extend(rel_errors)
    return errors


def age_graph_exists():
    """Report whether the Apache AGE demo graph exists."""
    rows = exec_query(
        "age",
        f"SELECT count(*) AS c FROM ag_catalog.ag_graph WHERE name = '{AGE_GRAPH}'",
    )["rows"]
    return rows[0]["c"] != 0


def age_labels():
    """Return the vertex and edge labels of the AGE demo graph."""
    rows = exec_query(
        "age",
        f"SELECT name, kind FROM ag_catalog.ag_label "
        f"WHERE graph = (SELECT graphid FROM ag_catalog.ag_graph WHERE name = '{AGE_GRAPH}') "
        f"ORDER BY name",
    )["rows"]
    return {row["name"]: row["kind"] for row in rows}


def check_age():
    """Return problems that make seeding Apache AGE unsafe."""
    if not age_graph_exists():
        return []
    errors = []
    labels = age_labels()
    for name, kind in labels.items():
        if name not in AGE_EXPECTED_LABELS:
            errors.append(f"age: foreign label {name!r} in graph {AGE_GRAPH}")
        elif AGE_EXPECTED_LABELS[name] != kind:
            errors.append(
                f"age: label {name!r} has kind {kind!r}, expected {AGE_EXPECTED_LABELS[name]!r}"
            )
    for label, expected in (("Person", AGE_PERSONS),):
        if label not in labels:
            continue
        rows = exec_query(
            "age",
            f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH (n:{label}) "
            f"RETURN labels(n) AS labels, properties(n) AS props $$) AS (labels agtype, props agtype)",
        )["rows"]
        for row in rows:
            if row.get("labels") != [label] or not any(
                row.get("props") == item for item in expected
            ):
                errors.append(f"age: foreign {label} node: {row}")
    rows = exec_query(
        "age",
        f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH (a)-[r]->(b) "
        f"RETURN labels(a) AS al, properties(a) AS ap, type(r) AS t, properties(r) AS rp, "
        f"labels(b) AS bl, properties(b) AS bp $$) AS "
        f"(al agtype, ap agtype, t agtype, rp agtype, bl agtype, bp agtype)",
    )["rows"]
    for row in rows:
        matched = False
        for src_label, src_props, rel_type, rel_props, dst_label, dst_props in AGE_RELS:
            if (
                row.get("al") == [src_label]
                and row.get("ap") == src_props
                and row.get("t") == rel_type
                and row.get("rp") == rel_props
                and row.get("bl") == [dst_label]
                and row.get("bp") == dst_props
            ):
                matched = True
                break
        if not matched:
            errors.append(f"age: foreign relationship: {row}")
    return errors


def pg_table_exists(table):
    """Report whether a PostgreSQL demo table exists."""
    rows = exec_query(
        "postgres",
        f"SELECT count(*) AS c FROM information_schema.tables "
        f"WHERE table_schema = 'public' AND table_name = '{table}'",
    )["rows"]
    return rows[0]["c"] != 0


def pg_table_columns(table):
    """Return the column names and types of a PostgreSQL table."""
    rows = exec_query(
        "postgres",
        f"SELECT column_name, data_type, is_nullable FROM information_schema.columns "
        f"WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY ordinal_position",
    )["rows"]
    return [(row["column_name"], row["data_type"], row["is_nullable"]) for row in rows]


def pg_table_primary_key(table):
    """Return the primary key columns of a PostgreSQL table."""
    rows = exec_query(
        "postgres",
        f"SELECT kcu.column_name AS column_name FROM information_schema.table_constraints tc "
        f"JOIN information_schema.key_column_usage kcu "
        f"ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema "
        f"WHERE tc.table_schema = 'public' AND tc.table_name = '{table}' "
        f"AND tc.constraint_type = 'PRIMARY KEY' ORDER BY kcu.ordinal_position",
    )["rows"]
    return [row["column_name"] for row in rows]


def pg_table_extra_constraints(table):
    """Return constraints on a PostgreSQL table beyond the expected ones."""
    rows = exec_query(
        "postgres",
        f"SELECT constraint_name, constraint_type FROM information_schema.table_constraints "
        f"WHERE table_schema = 'public' AND table_name = '{table}' ORDER BY constraint_name",
    )["rows"]
    return rows


def pg_table_matches_schema(table):
    """Check that a PostgreSQL table has exactly the demo schema."""
    if pg_table_columns(table) != PG_COLUMNS[table]:
        return False
    if pg_table_primary_key(table) != ["id"]:
        return False
    constraints = pg_table_extra_constraints(table)
    actual = {(row["constraint_name"], row["constraint_type"]) for row in constraints}
    expected = {
        (f"{table}_pkey", "PRIMARY KEY"),
        (f"{table}_id_not_null", "CHECK"),
    }
    return actual == expected


def pg_property_graph_def():
    """Return the definition of the PostgreSQL demo property graph."""
    rows = exec_query(
        "postgres",
        "SELECT n.nspname AS schema, pg_get_propgraphdef(c.oid) AS def FROM pg_class c "
        "JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'g' AND c.relname = 'demo'",
    )["rows"]
    return rows


def normalise_sql(text):
    """Collapse whitespace and case so SQL definitions can be compared."""
    return " ".join(text.split())


def pg_expected_graph_def():
    """Return the property graph definition the seed creates."""
    return normalise_sql(
        "CREATE PROPERTY GRAPH public.demo "
        "VERTEX TABLES ( "
        'company KEY (id) LABEL "Company" PROPERTIES (id, industry, name), '
        'person KEY (id) LABEL "Person" PROPERTIES (age, bio, id, name) '
        ") EDGE TABLES ( "
        "knows KEY (id) SOURCE KEY (source_id) REFERENCES person (id) "
        "DESTINATION KEY (target_id) REFERENCES person (id) "
        'LABEL "KNOWS" PROPERTIES (since) '
        ")"
    )


def check_postgres():
    """Return problems that make seeding PostgreSQL unsafe."""
    errors = []
    for table in PG_TABLES:
        if not pg_table_exists(table):
            continue
        if not pg_table_matches_schema(table):
            errors.append(
                f"postgres: foreign table public.{table} schema: {pg_table_columns(table)}"
            )
            continue
        rows = exec_query("postgres", f"SELECT * FROM public.{table} ORDER BY id")["rows"]
        expected = PG_ROWS[table]
        for row in rows:
            if row not in expected:
                errors.append(f"postgres: foreign row in public.{table}: {row}")
    graphs = pg_property_graph_def()
    for graph in graphs:
        if graph["schema"] != "public":
            errors.append(f"postgres: foreign property graph demo in schema {graph['schema']}")
        elif normalise_sql(graph["def"]) != pg_expected_graph_def():
            errors.append(f"postgres: foreign property graph definition: {graph['def']}")
    return errors


def check_all():
    """Check every engine and return all problems found."""
    errors = []
    errors.extend(check_neo4j())
    errors.extend(check_memgraph())
    errors.extend(check_falkor())
    errors.extend(check_age())
    errors.extend(check_postgres())
    return errors


def drop_neo4j_index_exact():
    """Drop the demo Neo4j index only if it matches the seeded definition."""
    rows = exec_query(
        "neo4j",
        "SHOW INDEXES YIELD name, labelsOrTypes, properties RETURN name, labelsOrTypes, properties",
    )["rows"]
    for row in rows:
        if (
            row.get("name") == "person_name"
            and row.get("labelsOrTypes") == ["Person"]
            and row.get("properties") == ["name"]
        ):
            exec_mutate("neo4j", "DROP INDEX person_name IF EXISTS")


def falkor_delete_graph():
    """Delete the FalkorDB demo graph."""
    payload = (
        f"*2\r\n$12\r\nGRAPH.DELETE\r\n${len(FALKOR_GRAPH.encode())}\r\n{FALKOR_GRAPH}\r\n"
    ).encode()
    with socket.create_connection(("127.0.0.1", 6379), timeout=5) as sock:
        sock.sendall(payload)
        reply = sock.recv(4096)
    if not (reply.startswith(b"+") or reply.startswith(b":")):
        raise FixtureError(f"falkordb: GRAPH.DELETE failed: {reply!r}")


def write_ownership_entry(ownership, engine, entry):
    """Record one created object in the ownership file."""
    ownership[engine] = entry
    save_ownership(ownership)


def seed():
    """Seed demo data on every engine after the safety checks pass."""
    errors = check_all()
    if errors:
        for error in errors:
            print(f"seed aborted: {error}", file=sys.stderr)
        print("seed aborted: no databases were modified", file=sys.stderr)
        return 1
    ownership = load_ownership()

    run_file("neo4j", "cleanup.cypher")
    drop_neo4j_index_exact()
    run_file("neo4j", "fixtures.cypher")
    write_ownership_entry(ownership, "neo4j", {"index": "person_name"})

    run_file("memgraph", "cleanup-memgraph.cypher")
    run_file("memgraph", "fixtures-memgraph.cypher")
    write_ownership_entry(ownership, "memgraph", {})

    if falkor_introspect() is not None:
        falkor_delete_graph()
    run_file("falkordb", "fixtures-falkordb.cypher")
    write_ownership_entry(ownership, "falkordb", {"graph": FALKOR_GRAPH})

    if age_graph_exists():
        exec_mutate("age", f"SELECT ag_catalog.drop_graph('{AGE_GRAPH}', true)")
    run_file("age", "fixtures-age.sql")
    write_ownership_entry(ownership, "age", {"graph": AGE_GRAPH})

    if pg_property_graph_def():
        exec_mutate("postgres", f"DROP PROPERTY GRAPH {PG_GRAPH}")
    for table in ["knows", "company", "person"]:
        exec_mutate("postgres", f"DROP TABLE IF EXISTS public.{table}")
    run_file("postgres", "fixtures-postgres.sql")
    write_ownership_entry(
        ownership,
        "postgres",
        {"tables": PG_TABLES, "property_graph": PG_GRAPH},
    )
    return 0


def verify_no_demo_records():
    """Return demo records still present on any engine."""
    errors = []
    for label, expected in NEO4J_DEMO_LABELS.items():
        keyed = [item for item in expected if item]
        if not keyed:
            continue
        if label == "Person":
            cond = " OR ".join(
                f"(n.name = '{item['name']}' AND n.email = '{item['email']}')" for item in expected
            )
            rows = exec_query("neo4j", f"MATCH (n:Person) WHERE {cond} RETURN count(n) AS c")[
                "rows"
            ]
            if rows[0]["c"]:
                errors.append(f"neo4j: {rows[0]['c']} demo Person nodes remain")
        elif label == "Company":
            cond = " OR ".join(
                f"(n.name = '{item['name']}' AND n.industry = '{item['industry']}')"
                for item in expected
            )
            rows = exec_query("neo4j", f"MATCH (n:Company) WHERE {cond} RETURN count(n) AS c")[
                "rows"
            ]
            if rows[0]["c"]:
                errors.append(f"neo4j: {rows[0]['c']} demo Company nodes remain")
        else:
            rows = exec_query(
                "neo4j",
                f"MATCH (n:{label}) RETURN properties(n) AS props",
            )["rows"]
            remaining = [row for row in rows if any(row["props"] == item for item in expected)]
            if remaining:
                errors.append(f"neo4j: {len(remaining)} demo {label} nodes remain")
    step = exec_query(
        "neo4j",
        "MATCH (a:Path)-[r1:STEP]->(b:Path)-[r2:STEP]->(c:Path)-[r3:STEP]->(d:Path) "
        "RETURN count(*) AS c",
    )["rows"][0]["c"]
    if step:
        errors.append(f"neo4j: {step} demo Path chains remain")
    return errors


def verify_cleanup():
    """Confirm that cleanup removed every demo object."""
    errors = []
    # Neo4j
    errors.extend(verify_no_demo_records())
    # Memgraph
    for label, expected in (("Person", MEMGRAPH_PERSONS), ("Company", COMPANY_COMPILER)):
        if label == "Person":
            cond = " OR ".join(
                f"(n.name = '{item['name']}' AND n.email = '{item['email']}')" for item in expected
            )
        else:
            cond = " OR ".join(
                f"(n.name = '{item['name']}' AND n.industry = '{item['industry']}')"
                for item in expected
            )
        rows = exec_query("memgraph", f"MATCH (n:{label}) WHERE {cond} RETURN count(n) AS c")[
            "rows"
        ]
        if rows[0]["c"]:
            errors.append(f"memgraph: {rows[0]['c']} demo {label} nodes remain")
    knows = exec_query(
        "memgraph",
        "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.since IN [2020, 2021] "
        "AND a.email IN ['ada@example.com', 'grace@example.com'] RETURN count(r) AS c",
    )["rows"][0]["c"]
    if knows:
        errors.append(f"memgraph: {knows} demo KNOWS relationships remain")
    works = exec_query(
        "memgraph",
        "MATCH (a:Person)-[r:WORKS_AT]->(c:Company) WHERE a.email = 'ada@example.com' "
        "AND c.name = 'Compiler Works' AND r.since = 2019 RETURN count(r) AS c",
    )["rows"][0]["c"]
    if works:
        errors.append(f"memgraph: {works} demo WORKS_AT relationships remain")
    # FalkorDB
    schema = falkor_introspect()
    if schema is not None:
        for label, expected in (("Person", FALKOR_PERSONS), ("Company", COMPANY_COMPILER)):
            if label == "Person":
                cond = " OR ".join(
                    f"(n.name = '{item['name']}' AND n.email = '{item['email']}')"
                    for item in expected
                )
            else:
                cond = " OR ".join(
                    f"(n.name = '{item['name']}' AND n.industry = '{item['industry']}')"
                    for item in expected
                )
            rows = exec_query("falkordb", f"MATCH (n:{label}) WHERE {cond} RETURN count(n) AS c")[
                "rows"
            ]
            if rows[0]["c"]:
                errors.append(f"falkordb: {rows[0]['c']} demo {label} nodes remain")
        knows = exec_query(
            "falkordb",
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE r.since IN [2020, 2021] "
            "AND a.email IN ['ada@example.com', 'grace@example.com'] RETURN count(r) AS c",
        )["rows"][0]["c"]
        if knows:
            errors.append(f"falkordb: {knows} demo KNOWS relationships remain")
        works = exec_query(
            "falkordb",
            "MATCH (a:Person)-[r:WORKS_AT]->(c:Company) WHERE a.email = 'ada@example.com' "
            "AND c.name = 'Compiler Works' AND r.since = 2019 RETURN count(r) AS c",
        )["rows"][0]["c"]
        if works:
            errors.append(f"falkordb: {works} demo WORKS_AT relationships remain")
    # AGE
    if age_graph_exists():
        labels = age_labels()
        if "Person" in labels:
            rows = exec_query(
                "age",
                f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH (n:Person) RETURN properties(n) AS props $$) "
                f"AS (props agtype)",
            )["rows"]
            remaining = [row for row in rows if any(row["props"] == item for item in AGE_PERSONS)]
            if remaining:
                errors.append(f"age: {len(remaining)} demo Person nodes remain")
        if "KNOWS" in labels:
            rows = exec_query(
                "age",
                f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH (a:Person)-[r:KNOWS]->(b:Person) "
                f"RETURN properties(r) AS props $$) AS (props agtype)",
            )["rows"]
            remaining = [row for row in rows if row["props"] in [item[3] for item in AGE_RELS]]
            if remaining:
                errors.append(f"age: {len(remaining)} demo KNOWS relationships remain")
    # PostgreSQL
    for table in PG_TABLES:
        if not pg_table_exists(table):
            continue
        if not pg_table_matches_schema(table):
            continue
        rows = exec_query("postgres", f"SELECT * FROM public.{table}")["rows"]
        remaining = [row for row in rows if row in PG_ROWS[table]]
        if remaining:
            errors.append(f"postgres: {len(remaining)} demo rows remain in public.{table}")
    return errors


def cleanup():
    """Remove exactly the demo records and objects this script created."""
    ownership = load_ownership()
    errors = []

    run_file("neo4j", "cleanup.cypher")
    if ownership.get("neo4j", {}).get("index") == "person_name":
        drop_neo4j_index_exact()

    run_file("memgraph", "cleanup-memgraph.cypher")

    schema = falkor_introspect()
    if schema is not None:
        run_file("falkordb", "cleanup-falkordb.cypher")
        node_count = exec_query("falkordb", "MATCH (n) RETURN count(n) AS c")["rows"][0]["c"]
        rel_count = exec_query("falkordb", "MATCH ()-[r]->() RETURN count(r) AS c")["rows"][0]["c"]
        schema = falkor_introspect()
        no_schema = not schema.get("indexes") and not schema.get("constraints")
        if (
            ownership.get("falkordb", {}).get("graph") == FALKOR_GRAPH
            and node_count == 0
            and rel_count == 0
            and no_schema
        ):
            falkor_delete_graph()

    if age_graph_exists():
        labels = age_labels()
        for raw in (TAPES / "cleanup-age.sql").read_text(encoding="utf-8").splitlines():
            line = raw.strip()
            if not line or line.startswith("--"):
                continue
            if "KNOWS" in line and "KNOWS" not in labels:
                continue
            if "Person" in line and "Person" not in labels:
                continue
            exec_mutate("age", line)
        node_count = exec_query(
            "age",
            f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH (n) RETURN count(n) AS c $$) AS (c agtype)",
        )["rows"][0]["c"]
        rel_count = exec_query(
            "age",
            f"SELECT * FROM cypher('{AGE_GRAPH}', $$ MATCH ()-[r]->() RETURN count(r) AS c $$) AS (c agtype)",
        )["rows"][0]["c"]
        labels = age_labels()
        only_expected = all(
            name in AGE_EXPECTED_LABELS and AGE_EXPECTED_LABELS[name] == kind
            for name, kind in labels.items()
        )
        if (
            ownership.get("age", {}).get("graph") == AGE_GRAPH
            and node_count == 0
            and rel_count == 0
            and only_expected
        ):
            exec_mutate("age", f"SELECT ag_catalog.drop_graph('{AGE_GRAPH}', true)")

    pg_cleanup_lines = {}
    for raw in (TAPES / "cleanup-postgres.sql").read_text(encoding="utf-8").splitlines():
        line = raw.strip()
        if line.startswith("DELETE FROM "):
            table = line.split()[2].split()[0]
            pg_cleanup_lines[table] = line
    for table in PG_TABLES:
        if not pg_table_exists(table) or not pg_table_matches_schema(table):
            continue
        exec_mutate("postgres", pg_cleanup_lines[table])
    pg_exact = True
    for graph in pg_property_graph_def():
        if graph["schema"] != "public" or normalise_sql(graph["def"]) != pg_expected_graph_def():
            pg_exact = False
    if pg_exact and ownership.get("postgres", {}).get("property_graph") == PG_GRAPH:
        if any(graph["schema"] == "public" for graph in pg_property_graph_def()):
            exec_mutate("postgres", f"DROP PROPERTY GRAPH {PG_GRAPH}")
    for table in PG_TABLES:
        if not pg_table_exists(table) or not pg_table_matches_schema(table):
            continue
        rows = exec_query("postgres", f"SELECT count(*) AS c FROM public.{table}")["rows"]
        if rows[0]["c"] == 0 and table in ownership.get("postgres", {}).get("tables", []):
            exec_mutate("postgres", f"DROP TABLE public.{table}")

    errors.extend(verify_cleanup())
    if errors:
        for error in errors:
            print(f"cleanup failed: {error}", file=sys.stderr)
        return 1
    return 0


def main(argv):
    """Parse the command line and run seed, cleanup or check."""
    if len(argv) != 2 or argv[1] not in {"seed", "cleanup", "check"}:
        print("usage: gallery_fixtures.py seed|cleanup|check", file=sys.stderr)
        return 2
    try:
        if argv[1] == "seed":
            return seed()
        if argv[1] == "cleanup":
            return cleanup()
        errors = check_all()
        if errors:
            for error in errors:
                print(error, file=sys.stderr)
            return 1
        print("fixtures OK")
        return 0
    except FixtureError as exc:
        print(f"gallery fixtures: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main(sys.argv))
