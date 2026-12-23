"""Comprehensive tests for native AST topology extraction and ColumnMeta.

Verifies:
1. Native AST topology extraction on Query builder instances (zero regex).
2. Raw query string topology extraction across openCypher, ISO GQL, and SQL:2023 PGQ.
3. Resilience to comments (//, --, /* ... */), variable-length hops, and multi-hop paths.
4. CompiledQuery.columns with ColumnMeta(name, alias).
"""

from __future__ import annotations

from voyager_ogm import (
    CompiledQuery,
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    node,
    relationship,
)
from voyager_ogm._voyager_rs import extract_topology_from_query
from voyager_ogm.query import ColumnMeta
from voyager_ogm.viewer.extractor import (
    extract_graph_pattern_from_cypher,
    extract_path_topology_from_query,
)


@node(label="Person")
class Person(Node):
    name: Mapped[str] = Field(primary_key=True)
    age: Mapped[int] = Field(default=30)


@node(label="Movie")
class Movie(Node):
    title: Mapped[str] = Field(primary_key=True)
    released: Mapped[int] = Field(default=2000)


@relationship(type_name="ACTED_IN")
class ActedIn(Relationship):
    role: Mapped[str] = Field(default="Actor")


@relationship(type_name="DIRECTED")
class Directed(Relationship):
    pass


class TestNativeAstTopologyExtraction:
    def test_query_extract_topology_multi_hop(self):
        """Verifies direct Query.extract_topology() extraction from the native AST arena."""
        p = Person.alias("p")
        m = Movie.alias("m")
        act = ActedIn.alias("a")

        q = (
            Query.match(p)
            .where(p.name == "Keanu")
            .to(act)
            .node(m)
            .where(m.released == 1999)
            .return_(actor=p.name, movie=m.title)
        )

        topo = q.extract_topology()
        assert "nodes" in topo
        assert "edges" in topo

        nodes = topo["nodes"]
        edges = topo["edges"]

        assert len(nodes) == 2
        p_node = next(n for n in nodes if n["id"] == "p")
        m_node = next(n for n in nodes if n["id"] == "m")

        assert p_node["label"] == "Person"
        assert p_node["group"] == "Person"
        assert p_node["properties"].get("name") == "Keanu"

        assert m_node["label"] == "Movie"
        assert m_node["group"] == "Movie"
        assert m_node["properties"].get("released") == 1999

        assert len(edges) == 1
        edge = edges[0]
        assert edge["id"] == "a"
        assert edge["source"] == "p"
        assert edge["target"] == "m"
        assert edge["label"] == "ACTED_IN"
        assert edge["direction"] == "outgoing"

    def test_branching_and_reused_node_topology(self):
        """Verifies deduplication of node instances when patterns branch or traverse."""
        p = Person.alias("p")
        m1 = Movie.alias("m1")
        m2 = Movie.alias("m2")
        a1 = ActedIn.alias("a1")
        a2 = ActedIn.alias("a2")

        q = Query.match(p).to(a1).node(m1).match(p).to(a2).node(m2).return_(p.name)

        topo = q.extract_topology()
        assert len(topo["nodes"]) == 3  # p, m1, m2
        assert len(topo["edges"]) == 2  # a1, a2

        edge_sources = [e["source"] for e in topo["edges"]]
        assert edge_sources == ["p", "p"]


class TestRawQueryTopologyExtraction:
    def test_opencypher_with_comments_and_hops(self):
        """Verifies extraction of raw openCypher queries containing comments and hops."""
        query_text = """
        // Primary user lookup
        /* Multi-line
           block comment */
        MATCH (u:User {active: true})-[r:KNOWS*1..3]->(f:Friend)
        -- Trailing comment
        RETURN u, f
        """
        topo = extract_topology_from_query(query_text)
        assert len(topo["nodes"]) == 2
        assert len(topo["edges"]) == 1

        u_node = topo["nodes"][0]
        f_node = topo["nodes"][1]
        assert u_node["id"] == "u"
        assert u_node["label"] == "User"
        assert f_node["id"] == "f"
        assert f_node["label"] == "Friend"

        rel = topo["edges"][0]
        assert rel["source"] == "u"
        assert rel["target"] == "f"
        assert rel["label"] == "KNOWS"
        assert rel["min_hops"] == 1
        assert rel["max_hops"] == 3

    def test_iso_gql_syntax_topology(self):
        """Verifies extraction of ISO GQL style match path statements."""
        gql_text = "MATCH (a:Account) -[t:TRANSFERRED]-> (b:Account) RETURN a, b"
        nodes, edges = extract_path_topology_from_query(gql_text)
        assert len(nodes) == 2
        assert len(edges) == 1
        assert edges[0]["label"] == "TRANSFERRED"
        assert edges[0]["source"] == "a"
        assert edges[0]["target"] == "b"

    def test_sql_pgq_syntax_topology(self):
        """Verifies extraction of SQL:2023 PGQ MATCH path statements."""
        pgq_text = "SELECT * FROM GRAPH_TABLE (my_graph MATCH (x:Item)-[e:LINKS_TO]->(y:Item) COLUMNS (x.id, y.id))"
        nodes, edges = extract_graph_pattern_from_cypher(pgq_text)
        assert len(nodes) == 2
        assert len(edges) == 1
        assert edges[0]["label"] == "LINKS_TO"


class TestColumnMetaIntegration:
    def test_compiled_query_columns_metadata(self):
        """Verifies that Query.compile() populates ColumnMeta on CompiledQuery."""
        p = Person.alias("p")
        m = Movie.alias("m")
        act = ActedIn.alias("a")

        q = Query.match(p).to(act).node(m).return_(p.name, p.age, title_alias=m.title)

        compiled = q.compile("cypher")
        assert isinstance(compiled, CompiledQuery)
        assert hasattr(compiled, "columns")
        assert len(compiled.columns) == 3

        # First col: p.name (unaliased)
        assert compiled.columns[0].name == "p.name"
        assert compiled.columns[0].alias is None

        # Second col: p.age (unaliased)
        assert compiled.columns[1].name == "p.age"
        assert compiled.columns[1].alias is None

        # Third col: title_alias (aliased)
        assert compiled.columns[2].name == "title_alias"
        assert compiled.columns[2].alias == "title_alias"

    def test_compiled_query_multi_dialect_columns(self):
        """Verifies columns populated across Cypher, GQL, and SQL:PGQ emitters."""
        p = Person.alias("p")
        q = Query.match(p).return_(user_name=p.name)

        c_cypher = q.compile("cypher")
        c_gql = q.compile("iso_gql")
        c_pgq = q.compile("sql_pgq", graph_name="test_graph")

        assert len(c_cypher.columns) == 1
        assert c_cypher.columns[0] == ColumnMeta(name="user_name", alias="user_name")

        assert len(c_gql.columns) == 1
        assert c_gql.columns[0] == ColumnMeta(name="user_name", alias="user_name")

        assert len(c_pgq.columns) == 1
        assert c_pgq.columns[0] == ColumnMeta(name="user_name", alias="user_name")


def _assert_topology_parity(topo_ast: dict, topo_str: dict) -> None:
    assert topo_ast.get("version") == topo_str.get("version") == 1
    assert len(topo_ast["nodes"]) == len(topo_str["nodes"]), (
        f"Node count mismatch: {topo_ast['nodes']} vs {topo_str['nodes']}"
    )
    assert len(topo_ast["edges"]) == len(topo_str["edges"]), (
        f"Edge count mismatch: {topo_ast['edges']} vs {topo_str['edges']}"
    )

    nodes_ast = {n["id"]: n for n in topo_ast["nodes"]}
    nodes_str = {n["id"]: n for n in topo_str["nodes"]}
    assert set(nodes_ast.keys()) == set(nodes_str.keys())

    for nid, an in nodes_ast.items():
        sn = nodes_str[nid]
        assert an["label"] == sn["label"], (
            f"Node {nid} label mismatch: {an['label']} vs {sn['label']}"
        )
        assert an["properties"] == sn["properties"], (
            f"Node {nid} props mismatch: {an['properties']} vs {sn['properties']}"
        )

    edges_ast_sig = sorted(
        (e["source"], e["target"], e["label"], e.get("direction", "outgoing"))
        for e in topo_ast["edges"]
    )
    edges_str_sig = sorted(
        (e["source"], e["target"], e["label"], e.get("direction", "outgoing"))
        for e in topo_str["edges"]
    )
    assert edges_ast_sig == edges_str_sig


class TestTopologyAstStringParityCorpus:
    """Verifies that native AST arena extraction and raw string parsing maintain strict parity across query archetypes."""

    def test_version_field_presence(self):
        """Verifies that GraphTopology dictionary representation includes 'version': 1."""
        topo_str = extract_topology_from_query("MATCH (p:Person) RETURN p")
        assert topo_str["version"] == 1

        p = Person.alias("p")
        topo_ast = Query.match(p).return_(p.name).extract_topology()
        assert topo_ast["version"] == 1

    def test_parity_archetype_1_outgoing_with_where(self):
        p = Person.alias("p")
        m = Movie.alias("m")
        act = ActedIn.alias("a")
        q = (
            Query.match(p)
            .where(p.name == "Keanu")
            .to(act)
            .node(m)
            .where(m.released == 1999)
            .return_(p.name, m.title)
        )
        topo_ast = q.extract_topology()
        query_str = "MATCH (p:Person)-[a:ACTED_IN]->(m:Movie) WHERE p.name = 'Keanu' AND m.released = 1999 RETURN p.name, m.title"
        topo_str = extract_topology_from_query(query_str)
        _assert_topology_parity(topo_ast, topo_str)

    def test_parity_archetype_2_incoming(self):
        p = Person.alias("p")
        m = Movie.alias("m")
        act = ActedIn.alias("a")
        q = Query.match(m).from_(act).node(p).return_(m.title, p.name)
        topo_ast = q.extract_topology()
        compiled = q.compile("cypher")
        topo_str = extract_topology_from_query(compiled.statement)
        _assert_topology_parity(topo_ast, topo_str)

    def test_parity_archetype_3_two_hop_traversal(self):
        p1 = Person.alias("p1")
        m = Movie.alias("m")
        p2 = Person.alias("p2")
        a1 = ActedIn.alias("a1")
        d = Directed.alias("d")
        q = Query.match(p1).to(a1).node(m).from_(d).node(p2).return_(p1.name, p2.name)
        topo_ast = q.extract_topology()
        compiled = q.compile("cypher")
        topo_str = extract_topology_from_query(compiled.statement)
        _assert_topology_parity(topo_ast, topo_str)

    def test_parity_archetype_4_branching_paths(self):
        p = Person.alias("p")
        m1 = Movie.alias("m1")
        m2 = Movie.alias("m2")
        a1 = ActedIn.alias("a1")
        a2 = ActedIn.alias("a2")
        q = Query.match(p).to(a1).node(m1).match(p).to(a2).node(m2).return_(p.name)
        topo_ast = q.extract_topology()
        compiled = q.compile("cypher")
        topo_str = extract_topology_from_query(compiled.statement)
        _assert_topology_parity(topo_ast, topo_str)

    def test_parity_archetype_5_standalone_node_with_predicates(self):
        p = Person.alias("p")
        q = Query.match(p).where(p.name == "Alice").return_(p.name)
        topo_ast = q.extract_topology()
        query_str = "MATCH (p:Person) WHERE p.name = 'Alice' RETURN p.name"
        topo_str = extract_topology_from_query(query_str)
        _assert_topology_parity(topo_ast, topo_str)

    def test_unclosed_delimiters_and_unicode_no_panic(self):
        """Verifies that unclosed delimiters and Unicode edge cases never panic the Python extension."""
        cases = [
            "MATCH (",
            "MATCH (n)-[",
            "MATCH (n)-[r]->(",
            "MATCH (n)-[r",
            "MATCH (n {",
            "MATCH",
            "",
            "MATCH (e:Employee WHERE e.name = 'ﬀ')",
            "MATCH (p:Person WHERE p.name = 'Renée')",
            'MATCH (n) WHERE n.val = " WHERE " AND n.y = 1',
        ]
        for query in cases:
            topo = extract_topology_from_query(query)
            assert topo.get("version") == 1

    def test_extract_topology_and_validate_dialect_override(self):
        """Verifies default SQL/PGQ/GQL `--` comment stripping and explicit dialect overrides."""
        import pytest
        from voyager_ogm import VoyagerError, validate_query

        # Default `extract_topology_from_query` strips `--` comments for SQL/PGQ and ISO GQL text.
        commented = "MATCH (a:Person) -- comment with (c:Dummy)\n-[:KNOWS]->(b:Person) RETURN a, b"
        topo_default = extract_topology_from_query(commented)
        assert len(topo_default["nodes"]) == 2
        assert len(topo_default["edges"]) == 1

        where_commented = (
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.id = 1 -- c\n AND b.x = 2 RETURN a, b"
        )
        topo_where = extract_topology_from_query(where_commented)
        props_by_id = {n["id"]: n["properties"] for n in topo_where["nodes"]}
        assert props_by_id["a"].get("id") == 1
        assert props_by_id["b"].get("x") == 2

        # Explicit Cypher dialect preserves `(a)--(b)` undirected syntax.
        undirected = "MATCH (a:Person)--(b:Person) RETURN a, b"
        topo_cypher = extract_topology_from_query(undirected, dialect="cypher")
        assert len(topo_cypher["nodes"]) == 2
        assert len(topo_cypher["edges"]) == 1

        # Explicit AGE dialect lexes outer SQL with SQL_POSTGRES and cypher() body with CYPHER_AGE_BODY.
        age_query = (
            "SELECT * FROM ag_catalog.cypher('g', $$ "
            "MATCH (a:Person)--(b:Person) // comment\n"
            "WHERE a.note = 'a\\' AND a.z = 9' AND a.id = 1 RETURN a, b "
            "$$) AS (a agtype, b agtype) -- outer comment"
        )
        topo_age = extract_topology_from_query(age_query, dialect="age")
        assert len(topo_age["nodes"]) == 2
        assert len(topo_age["edges"]) == 1
        age_props = {n["id"]: n["properties"] for n in topo_age["nodes"]}
        assert age_props["a"].get("id") == 1
        assert "z" not in age_props["a"]

        # `validate_query` forwards the dialect override and rejects unknown dialects.
        report = validate_query(undirected, dialect="cypher")
        assert hasattr(report, "is_valid")
        with pytest.raises(VoyagerError) as exc_info:
            extract_topology_from_query(undirected, dialect="not_a_dialect")
        assert exc_info.value.code == "UNSUPPORTED_DIALECT"

    def test_unicode_keyword_identifiers_and_bulk_governance(self):
        """Verifies valid Unicode identifiers never consume clauses or trip read-only checks."""
        import pytest
        from voyager_ogm import Session, VoyagerError
        from voyager_ogm._voyager_rs import classify_statement_mutations
        from voyager_ogm.bridge import MockBridge
        from voyager_ogm.ingestion import BulkIngestionPlan

        call_set = "MATCH (n:ZzRevlex21 {id: 1}) WITH n AS CALLé SET CALLé.p = null RETURN CALLé.p"
        mut_set = classify_statement_mutations(call_set)
        assert mut_set["recognized"] is True
        assert mut_set["contains_mutation"] is True
        assert mut_set["contains_destructive_mutation"] is True
        assert mut_set["destructive_clause"] == "SET"

        call_proc = (
            "MATCH (n) WITH n AS CALLé "
            "CALL apoc.periodic.iterate('MATCH (n) RETURN n','CREATE (m) RETURN m',{})"
        )
        mut_proc = classify_statement_mutations(call_proc)
        assert mut_proc["recognized"] is True
        assert mut_proc["contains_mutation"] is True
        assert mut_proc["contains_destructive_mutation"] is True
        assert mut_proc["mutation_clause"] == "CALL"

        for safe_stmt in [
            "MATCH (n:Setúbal) RETURN n",
            "SELECT Setúbal FROM t",
            "MATCH (n:Setu\u0301bal) RETURN n",
            "SELECT Setu\u0301bal FROM t",
            "MATCH (n:`DROPé`) RETURN n",
            "SELECT `DROPé` FROM t",
        ]:
            info = classify_statement_mutations(safe_stmt)
            assert info["recognized"] is True
            assert info["contains_mutation"] is False
            assert info["contains_destructive_mutation"] is False

        drop_nfd = classify_statement_mutations("DROP\u0300 TABLE t")
        assert drop_nfd["recognized"] is True
        assert drop_nfd["contains_mutation"] is True
        assert drop_nfd["contains_destructive_mutation"] is True
        assert drop_nfd["destructive_clause"] == "DROP"

        detach_nfd = classify_statement_mutations("MATCH (n) DETACH\u0301DELETE n")
        assert detach_nfd["recognized"] is True
        assert detach_nfd["contains_mutation"] is True
        assert detach_nfd["contains_destructive_mutation"] is True
        assert detach_nfd["destructive_clause"] == "DETACH DELETE"

        call_nfd_set = (
            "MATCH (n:ZzLexNfd {id: 1}) WITH n AS CALLe\u0301 "
            "SET CALLe\u0301.p = null RETURN CALLe\u0301.p"
        )
        mut_nfd_set = classify_statement_mutations(call_nfd_set)
        assert mut_nfd_set["recognized"] is True
        assert mut_nfd_set["contains_mutation"] is True
        assert mut_nfd_set["contains_destructive_mutation"] is True
        assert mut_nfd_set["destructive_clause"] == "SET"

        nbsp_read = "MATCH\u00a0(n)\u00a0RETURN\u00a0n"
        nbsp_read_info = classify_statement_mutations(nbsp_read)
        assert nbsp_read_info["recognized"] is True
        assert nbsp_read_info["contains_mutation"] is False
        assert nbsp_read_info["contains_destructive_mutation"] is False

        nbsp_drop_info = classify_statement_mutations("DROP\u00a0TABLE t")
        assert nbsp_drop_info["contains_mutation"] is True
        assert nbsp_drop_info["contains_destructive_mutation"] is True
        assert nbsp_drop_info["destructive_clause"] == "DROP"

        session = Session(bridge=MockBridge(), protected=True)
        try:
            session._check_bulk_governance(
                BulkIngestionPlan(
                    statement=nbsp_read,
                    total_records=0,
                    batch_size=1,
                    dialect="cypher",
                    batches_data=[],
                )
            )
            for blocked_stmt in [
                call_set,
                call_proc,
                call_nfd_set,
                "DROP\u0300 TABLE t",
                "MATCH (n) DETACH\u0301DELETE n",
                "DROP\u00a0TABLE t",
                "MATCH (n) RETURN n\u200b",
            ]:
                plan = BulkIngestionPlan(
                    statement=blocked_stmt,
                    total_records=0,
                    batch_size=1,
                    dialect="cypher",
                    batches_data=[],
                )
                with pytest.raises(VoyagerError) as exc_info:
                    session._check_bulk_governance(plan)
                assert exc_info.value.code == "DESTRUCTIVE_OPERATION_BLOCKED"
        finally:
            session.close()

    def test_dollar_suffixed_identifiers_named_like_clause_keywords(self) -> None:
        """Identifiers such as `call$` are one word, not a clause boundary."""
        from voyager_ogm._voyager_rs import classify_statement_mutations

        for statement in [
            "MATCH (call$:ZzLedLm1) SET call$ = {id: 1}",
            "MATCH (call$foo:ZzLedLm1) SET call$foo = {id: 1}",
            "MATCH (n:ZzLedLm1) SET call$.p = null",
            "MATCH (n:ZzLedLm1) SET call$ += {p: null}",
            "MATCH (n:ZzLedLm1) SET match$ = {id: 1}",
            "MATCH (n:ZzLedLm1) SET merge$ = {id: 1}",
            "MATCH (n:ZzLedLm1) SET delete$x = 1",
            "MATCH (n:ZzLedLm1) SET x$delete = 1",
        ]:
            info = classify_statement_mutations(statement)
            assert info["contains_mutation"] is True, statement
            assert info["contains_destructive_mutation"] is True, statement
            assert info["mutation_clause"] == "SET", statement

        for statement in [
            "RETURN $p",
            "MATCH (n) WHERE n.x=$p RETURN n",
            "RETURN {id:$id}",
        ]:
            info = classify_statement_mutations(statement)
            assert info["recognized"] is True, statement
            assert info["contains_mutation"] is False, statement
            assert info["contains_destructive_mutation"] is False, statement

        for statement in [
            "CALL apoc.periodic.commit''('x')",
            "CALL apoc.periodic.commit\"\"('x')",
            "CALL apoc.periodic.commit``('x')",
            "CALL apoc.periodic.commit.$('x')",
        ]:
            info = classify_statement_mutations(statement)
            assert info["contains_mutation"] is True, statement
            assert info["contains_destructive_mutation"] is True, statement
            assert info["mutation_clause"] == "CALL", statement
