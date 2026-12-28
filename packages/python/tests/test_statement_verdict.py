"""Native statement verdict dictionary: class, reason, copy_streaming and lexical_error."""

from __future__ import annotations

import pytest
from voyager_ogm import VoyagerError
from voyager_ogm._voyager_rs import classify_statement_verdict, enforce_statement_policy


@pytest.mark.parametrize(
    ("statement", "target", "cls", "kind", "detail"),
    [
        ("MATCH (n) RETURN n", "cypher_neo4j", "Read", "KnownReadKeyword", "MATCH"),
        ("SELECT 1", "postgres_pgq", "Read", "KnownReadKeyword", "SELECT"),
        ("EXPLAIN SELECT 1", "postgres_pgq", "Read", "PlanOnlyExplain", None),
        ("CALL db.labels()", "cypher_neo4j", "Read", "KnownReadProcedure", "db.labels"),
        (
            "MATCH (n) CREATE (m)",
            "cypher_neo4j",
            "ReadPrefixedWrite",
            "ReadPrefixedMutation",
            "CREATE",
        ),
        (
            "CREATE (n:Person)",
            "cypher_neo4j",
            "GraphPatternWrite",
            "GraphPatternMutation",
            "CREATE",
        ),
        ("UPDATE t SET c = 1", "postgres_pgq", "StandaloneWrite", "StandaloneMutation", "UPDATE"),
        ("CREATE TABLE t (id int)", "postgres_pgq", "Schema", "SchemaClause", "CREATE"),
        (
            "CALL apoc.create.node(['Person'], {})",
            "cypher_neo4j",
            "Procedure",
            "MutatingProcedure",
            "apoc.create.node",
        ),
        ("CALL custom.lookup()", "cypher_neo4j", "Procedure", "UnknownProcedure", "custom.lookup"),
        ("DROP TABLE t", "postgres_pgq", "Destructive", "DestructiveClause", "DROP"),
        (
            "MATCH (n) SET n.name = null",
            "cypher_neo4j",
            "Destructive",
            "DestructiveSetErasure",
            None,
        ),
        ("FOO BAR", "cypher_neo4j", "Unknown", "UnrecognizedLeadingToken", None),
    ],
)
def test_class_and_reason(statement: str, target: str, cls: str, kind: str, detail: str | None):
    verdict = classify_statement_verdict(statement, target)
    assert verdict["class"] == cls
    assert verdict["reason"] == {"kind": kind, "detail": detail, "offset": None}


def test_lexer_error_reason_carries_error_name_and_offset():
    verdict = classify_statement_verdict("SELECT 'abc", "postgres_pgq")
    assert verdict["class"] == "Unknown"
    assert verdict["reason"] == {
        "kind": "LexicalError",
        "detail": "unterminated_string",
        "offset": 7,
    }
    assert verdict["recognized"] is False
    assert verdict["lexical_error"] == ("unterminated_string", 7)


def test_verdict_dict_keys_and_unset_optional_fields():
    verdict = classify_statement_verdict("MATCH (n) RETURN n")
    assert set(verdict) == {
        "class",
        "reason",
        "contains_mutation",
        "contains_destructive",
        "contains_schema",
        "recognized",
        "mutation_clause",
        "destructive_clause",
        "copy_streaming",
        "read_only_disallowed",
        "lexical_error",
        "metadata_unknown_mutation",
        "metadata_unknown_destructive",
    }
    assert verdict["copy_streaming"] is None
    assert verdict["lexical_error"] is None


def test_flags_match_the_existing_classification():
    # ``CREATE (n)`` does not start with a read keyword: it stays unrecognized
    # even though its reported class is a graph pattern write.
    verdict = classify_statement_verdict("CREATE (n)", "cypher_neo4j")
    assert verdict["class"] == "GraphPatternWrite"
    assert verdict["recognized"] is False
    assert verdict["contains_mutation"] is True
    assert verdict["mutation_clause"] == "CREATE"


def test_server_enforced_read_only_prechecks_lexical_copy_and_do() -> None:
    refused = {
        "SELECT 'unterminated": "UNTERMINATED_QUERY_TEXT",
        "COPY t TO STDOUT": "UNSUPPORTED_FEATURE",
        "DO $$ BEGIN NULL; END $$": "READ_ONLY_VIOLATION",
    }
    for statement, code in refused.items():
        for server_enforced in (True, False):
            with pytest.raises(VoyagerError) as exc_info:
                enforce_statement_policy(
                    statement,
                    "postgres_pgq",
                    read_only=True,
                    server_enforced_ro=server_enforced,
                )
            assert exc_info.value.code == code, (statement, server_enforced)


def test_server_enforced_read_only_leaves_ordinary_classes_to_the_server() -> None:
    for statement in [
        "DELETE FROM t",
        "CREATE TABLE t(i int)",
        "INSERT INTO t VALUES (1)",
    ]:
        enforce_statement_policy(statement, "postgres_pgq", read_only=True, server_enforced_ro=True)
        with pytest.raises(VoyagerError) as exc_info:
            enforce_statement_policy(
                statement, "postgres_pgq", read_only=True, server_enforced_ro=False
            )
        assert exc_info.value.code == "READ_ONLY_VIOLATION", statement
    enforce_statement_policy("SELECT 1", "postgres_pgq", read_only=True, server_enforced_ro=True)


def test_call_keyword_procedure_names_and_map_projections() -> None:
    refused = [
        "CALL PLAN.foo()",
        "CALL WINDOW.write()",
        "USE db CALL WINDOW.write()",
        "MATCH (n) WHERE EXISTS { CALL PLAN.foo() } RETURN n",
        "CALL { MATCH (n) CALL PLAN.foo() RETURN n }",
        "MATCH (n) RETURN 1 AS batches UNION ALL CALL PLAN.foo() YIELD batches RETURN batches",
    ]
    for target in [
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_bolt_ambiguous",
        "unknown",
    ]:
        for statement in refused:
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] != "Read", (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement, target, read_only=True, server_enforced_ro=False
                )
    reads = [
        "MATCH (call) RETURN call { .name }",
        "MATCH (call) RETURN call { .* }",
        "MATCH (call) RETURN call {}",
        "MATCH (call) RETURN call { x: 1 }",
        "MATCH (call) WHERE call IN [1] RETURN call",
        "MATCH (call) RETURN call AS x",
        "MATCH (call) WHERE call IS NULL RETURN call",
        "SELECT * FROM t WHERE call IN (1, 2)",
    ]
    for statement in reads:
        target = "postgres_pgq" if statement.startswith("SELECT") else "cypher_neo4j"
        assert classify_statement_verdict(statement, target)["class"] == "Read", statement
        enforce_statement_policy(statement, target, protected=True)
        enforce_statement_policy(statement, target, read_only=True, server_enforced_ro=False)


def test_age_cypher_body_verdict_takes_the_strictest_class() -> None:
    for body in [
        "MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n",
        "MATCH (n) CALL custom.write() RETURN n",
        "MATCH (n) CALL db.createLabel('X') YIELD label RETURN label",
    ]:
        single = body.replace("'", "''")
        for statement in [
            f"SELECT * FROM cypher('zz_g', $${body}$$) AS (v agtype)",
            f"SELECT * FROM cypher('zz_g', '{single}') AS (v agtype)",
        ]:
            verdict = classify_statement_verdict(statement, "age")
            assert verdict["class"] == "Procedure", statement
            assert verdict["contains_mutation"] is True, statement
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, "age", protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    "age",
                    read_only=True,
                    server_enforced_ro=False,
                )


def test_cypher_call_identifier_contexts_and_union_call_shapes() -> None:
    targets = [
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
        "unknown",
    ]
    for statement in [
        "MATCH (n) WHERE n:Call RETURN n",
        "MATCH (n) WHERE n:call RETURN n",
        "MATCH (call) WITH call MATCH (m) RETURN m",
        "RETURN call",
        "MATCH (n) RETURN 1 AS call ORDER BY call",
    ]:
        for target in targets:
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Read", (statement, target)
            enforce_statement_policy(statement, target, protected=True)
            enforce_statement_policy(statement, target, read_only=True, server_enforced_ro=False)
    for statement in [
        "UNION ALL CALL x.write()",
        "UNION CALL x.write()",
        "CALL { CALL x.write() }",
        "} CALL x.write()",
    ]:
        for target in targets:
            assert classify_statement_verdict(statement, target)["class"] != "Read"
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement, target, read_only=True, server_enforced_ro=False
                )


def test_cypher_call_keyword_names_followed_by_paren_are_refused() -> None:
    keywords = [
        "AND",
        "OR",
        "XOR",
        "NOT",
        "IN",
        "IS",
        "AS",
        "STARTS",
        "ENDS",
        "CONTAINS",
        "ASC",
        "DESC",
        "ASCENDING",
        "DESCENDING",
    ]
    targets = [
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
        "unknown",
    ]
    for keyword in keywords:
        for statement in [
            f"CALL {keyword}()",
            f"MATCH (n) CALL {keyword}() RETURN n",
            f"MATCH (n) CALL {keyword}.write() RETURN n",
        ]:
            for target in targets:
                assert classify_statement_verdict(statement, target)["class"] != "Read"
                with pytest.raises(VoyagerError):
                    enforce_statement_policy(statement, target, protected=True)
                with pytest.raises(VoyagerError):
                    enforce_statement_policy(
                        statement, target, read_only=True, server_enforced_ro=False
                    )
    for target in ["postgres_pgq", "age", "duck_pgq", "unknown"]:
        statement = "SELECT * FROM t WHERE call IN (1, 2)"
        assert classify_statement_verdict(statement, target)["class"] == "Read"
        enforce_statement_policy(statement, target, protected=True)
        enforce_statement_policy(statement, target, read_only=True, server_enforced_ro=False)


@pytest.mark.parametrize("target", ["postgres_pgq", "age", "duck_pgq", "unknown"])
def test_sql_multi_statement_takes_the_strictest_segment(target: str) -> None:
    second_segments = [
        "CREATE TABLE z(i int)",
        "GRANT ALL ON t TO PUBLIC",
        "DO $$ BEGIN NULL; END $$",
        "CALL custom.proc()",
        "COPY t TO STDOUT",
        "ATTACH ':memory:' AS rw",
    ]
    for second in second_segments:
        for statement in [
            f"INSERT INTO t VALUES (1); {second}",
            f"WITH x AS (SELECT 1) INSERT INTO t VALUES (1); {second}",
            f"SELECT 1; {second}",
        ]:
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            if "COPY t TO STDOUT" in statement:
                for server_enforced in (True, False):
                    with pytest.raises(VoyagerError) as exc_info:
                        enforce_statement_policy(
                            statement,
                            target,
                            read_only=True,
                            server_enforced_ro=server_enforced,
                        )
                    assert exc_info.value.code == "UNSUPPORTED_FEATURE"
            if "DO $$ BEGIN NULL; END $$" in statement:
                for server_enforced in (True, False):
                    with pytest.raises(VoyagerError) as exc_info:
                        enforce_statement_policy(
                            statement,
                            target,
                            read_only=True,
                            server_enforced_ro=server_enforced,
                        )
                    assert exc_info.value.code == "READ_ONLY_VIOLATION"


@pytest.mark.parametrize("target", ["age", "postgres_pgq", "unknown"])
def test_age_cypher_body_all_postgres_string_literal_forms(target: str) -> None:
    for literal in [
        "$tag$MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n$tag$",
        "'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'",
        "E'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'",
        "U&'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n' UESCAPE '!'",
        "N'MATCH (n) CALL apoc.schema.assert({}, {}) RETURN n'",
        "'MATCH (n) DELETE n RETURN n'",
        "E'MATCH (n) DELETE n RETURN n'",
        "U&'MATCH (n) \\0044ELETE n RETURN n'",
        "U&'MATCH (n) !0044ELETE n RETURN n' UESCAPE '!'",
        "N'MATCH (n) DELETE n RETURN n'",
    ]:
        statement = f"SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)"
        verdict = classify_statement_verdict(statement, target)
        assert verdict["class"] != "Read", (statement, target)
        assert verdict["contains_mutation"] is True, (statement, target)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, target, protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                target,
                read_only=True,
                server_enforced_ro=False,
            )
    for literal in [
        "$tag$MATCH (n) RETURN n$tag$",
        "'MATCH (n) RETURN n'",
        "E'MATCH (n) RETURN n'",
        "U&'MATCH (n) RETURN n'",
        "N'MATCH (n) RETURN n'",
    ]:
        statement = f"SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)"
        verdict = classify_statement_verdict(statement, target)
        assert verdict["class"] == "Read", (statement, target)
        assert verdict["contains_mutation"] is False, (statement, target)
        enforce_statement_policy(statement, target, protected=True)


def test_age_cypher_nested_dollar_body_is_not_a_read() -> None:
    statements = [
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $$DELETE n$$ RETURN n$outer$) AS (v agtype)",
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $q$DELETE n$q$RETURN n$outer$) AS (v agtype)",
        "SELECT * FROM cypher('zz_g', $outer$MATCH (n) $q$DELETE n$q$ RETURN n$outer$) AS (v agtype)",
    ]
    for statement in statements:
        for target in ("age", "postgres_pgq", "unknown"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] != "Read", (statement, target)
            assert verdict["contains_mutation"] is True, (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )


def test_call_chains_after_read_procedure_require_known_reads() -> None:
    refused = [
        "CALL db.labels() YIELD label CALL db.createLabel('X')",
        "CALL db.labels() YIELD label CALL x.write()",
        "CALL db.labels() YIELD label CALL apoc.schema.assert({}, {})",
        "PROFILE CALL db.labels() YIELD label CALL x.write()",
    ]
    targets = [
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
        "unknown",
        "age",
        "postgres_pgq",
    ]
    for statement in refused:
        for target in targets:
            assert classify_statement_verdict(statement, target)["class"] != "Read", (
                statement,
                target,
            )
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )
    bodies = [
        "CALL db.labels() YIELD label CALL db.createLabel('X')",
        "CALL db.labels() YIELD label CALL x.write()",
        "CALL db.labels() YIELD label CALL apoc.schema.assert({}, {})",
    ]
    for body in bodies:
        single = body.replace("'", "''")
        escaped = body.replace("\\", "\\\\").replace("'", "\\'")
        for literal in (f"$${body}$$", f"'{single}'", f"E'{escaped}'"):
            statement = f"SELECT * FROM cypher('zz_g', {literal}) AS (v agtype)"
            for target in ("age", "postgres_pgq", "unknown"):
                assert classify_statement_verdict(statement, target)["class"] != "Read", (
                    statement,
                    target,
                )
                with pytest.raises(VoyagerError):
                    enforce_statement_policy(statement, target, protected=True)
                with pytest.raises(VoyagerError):
                    enforce_statement_policy(
                        statement,
                        target,
                        read_only=True,
                        server_enforced_ro=False,
                    )
    allowed = "CALL db.labels() YIELD label CALL db.propertyKeys() YIELD propertyKey RETURN *"
    cypher_targets = (
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
    )
    for target in cypher_targets:
        verdict = classify_statement_verdict(allowed, target)
        assert verdict["class"] == "Read", (allowed, target)
        assert verdict["recognized"] is True, (allowed, target)
        enforce_statement_policy(allowed, target, protected=True)
        enforce_statement_policy(allowed, target, read_only=True, server_enforced_ro=False)
    for target in ("unknown", "age", "postgres_pgq", "duck_pgq"):
        assert classify_statement_verdict(allowed, target)["class"] != "Read", (allowed, target)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(allowed, target, protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(allowed, target, read_only=True, server_enforced_ro=False)


def test_known_read_call_followed_by_write_is_not_read() -> None:
    cypher_targets = (
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
    )
    read_prefixed = (
        "CALL db.labels() YIELD label CREATE (n)",
        "CALL db.labels() YIELD label MERGE (n:Zz {id: 1})",
        "CALL db.labels() YIELD label SET n.x = 1",
        "CALL db.labels() YIELD label FOREACH (x IN [1] | CREATE (:Zz))",
        "CALL db.labels() YIELD label CALL { MATCH (n) CREATE (m) } RETURN label",
        "CALL db.labels() YIELD label CALL { CREATE (n) } IN TRANSACTIONS",
        "CALL db.labels() YIELD label WHERE label = 'x' CREATE (n)",
        "CALL { MATCH (n) CREATE (m) }",
    )
    for statement in read_prefixed:
        for target in cypher_targets:
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "ReadPrefixedWrite", (statement, target, verdict)
            assert verdict["contains_mutation"] is True, (statement, target)
            assert verdict["contains_destructive"] is False, (statement, target)
            enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )
    destructive = (
        "CALL db.labels() YIELD label REMOVE label",
        "CALL db.labels() YIELD label DELETE label",
        "CALL db.labels() YIELD label DETACH DELETE label",
        "CALL db.labels() YIELD label SET n.x = null",
    )
    for statement in destructive:
        for target in cypher_targets:
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Destructive", (statement, target, verdict)
            assert verdict["contains_destructive"] is True, (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )
    for statement in (
        "CALL db.labels() YIELD label CREATE (n)",
        "CALL db.labels() YIELD label RETURN label; CREATE (n)",
    ):
        for target in ("age", "postgres_pgq", "duck_pgq", "unknown"):
            assert classify_statement_verdict(statement, target)["class"] != "Read", (
                statement,
                target,
            )
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )


@pytest.mark.parametrize("target", ["postgres_pgq", "age", "duck_pgq", "unknown"])
def test_known_read_procedures_apply_only_to_cypher_targets(target: str) -> None:
    for statement in (
        "CALL db.labels()",
        "CALL db.propertyKeys()",
        "CALL db.info()",
        "CALL db.schema.visualization()",
        "CALL db.awaitIndexes()",
        "CALL dbms.components()",
        "CALL vector_search.search('x', 1, [1.0])",
    ):
        verdict = classify_statement_verdict(statement, target)
        assert verdict["class"] != "Read", (statement, target, verdict)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, target, protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                target,
                read_only=True,
                server_enforced_ro=False,
            )
    for cypher_target in (
        "cypher_neo4j",
        "cypher_memgraph",
        "cypher_falkordb",
        "cypher_relate",
        "iso_gql",
        "cypher_bolt_ambiguous",
    ):
        verdict = classify_statement_verdict("CALL db.labels()", cypher_target)
        assert verdict["class"] == "Read", cypher_target
        enforce_statement_policy("CALL db.labels()", cypher_target, protected=True)
        enforce_statement_policy(
            "CALL db.labels()",
            cypher_target,
            read_only=True,
            server_enforced_ro=False,
        )


@pytest.mark.parametrize("target", ["postgres_pgq", "age"])
def test_sql_generic_anomaly_fails_closed_and_upgrades_procedures(target: str) -> None:
    for statement in (
        "CALL db.labels() YIELD label CALL `x.write`()",
        "SELECT 1 `x`",
    ):
        verdict = classify_statement_verdict(statement, target)
        assert verdict["class"] != "Read", (statement, target, verdict)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, target, protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                target,
                read_only=True,
                server_enforced_ro=False,
            )


def test_sql_select_into_creates_schema_classification() -> None:
    for statement in [
        "SELECT 1 INTO zz_govpr2_t",
        "SELECT * INTO zz_govpr2_t FROM zz_govpr2_s",
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
    ]:
        for target in ("postgres_pgq", "age", "duck_pgq"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Schema", (statement, target)
            assert verdict["contains_mutation"] is True, (statement, target)
            assert verdict["contains_schema"] is True, (statement, target)
            assert verdict["recognized"] is False, (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )
            # A server-enforced read-only connection lets the server reject the
            # ordinary Schema class itself; DuckDB sets its own read-only mode.
    for statement in (
        "SELECT 1 INTO zz_govpr2_t",
        "SELECT * INTO zz_govpr2_t FROM zz_govpr2_s",
    ):
        verdict = classify_statement_verdict(statement, "unknown")
        assert verdict["class"] != "Read", statement
        assert verdict["contains_mutation"] is True, statement
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", read_only=True, server_enforced_ro=False)
    for statement in (
        "SELECT 1 AS into_x FROM zz_govpr2_t",
        "SELECT 1 AS into FROM zz_govpr2_t",
        "SELECT 1 AS into FROM (SELECT 1) zz_govpr2_t",
        "SELECT zz_govpr2_t.into FROM zz_govpr2_t",
        "SELECT * FROM (SELECT 1 AS into) zz_govpr2_s",
        "SELECT 'SELECT 1 INTO zz_govpr2_t'",
    ):
        for target in ("postgres_pgq", "age", "duck_pgq", "unknown"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Read", (statement, target)
            assert verdict["contains_mutation"] is False, (statement, target)
            assert verdict["contains_schema"] is False, (statement, target)
            enforce_statement_policy(statement, target, protected=True)
            enforce_statement_policy(statement, target, read_only=True, server_enforced_ro=False)
    for target in ("postgres_pgq", "age", "duck_pgq"):
        insert = classify_statement_verdict("INSERT INTO zz_govpr2_t VALUES (1)", target)
        assert insert["class"] == "ReadPrefixedWrite", target
        assert insert["contains_schema"] is False, target
        do_block = classify_statement_verdict("DO $$ SELECT 1 INTO zz_govpr2_t; $$", target)
        assert do_block["class"] == "Procedure", target
        assert do_block["contains_schema"] is False, target


def test_sql_select_into_any_top_level_into_after_select_list_is_schema() -> None:
    schema_statements = [
        "SELECT 1 IS DISTINCT FROM 2 INTO zz_govpr2_t",
        "SELECT 1 IS NOT DISTINCT FROM 2 INTO zz_govpr2_t",
        "SELECT CASE WHEN 1 IS DISTINCT FROM 2 THEN 1 ELSE 0 END INTO zz_govpr2_t",
        "SELECT 1 AS from INTO zz_govpr2_t",
        "SELECT s.from INTO zz_govpr2_t FROM (SELECT 1 AS from) s",
        "WITH x AS (SELECT 1 AS from) SELECT x.from INTO zz_govpr2_t FROM x",
        "WITH x AS (SELECT 1 INTO zz_govpr2_t) SELECT * FROM x",
        "SELECT * FROM zz_govpr2_t INTO zz_govpr2_x",
        "SELECT 1 INTO zz_govpr2_t",
    ]
    for keyword in (
        "from",
        "where",
        "group",
        "having",
        "window",
        "order",
        "limit",
        "offset",
        "fetch",
        "for",
    ):
        schema_statements.append(f"SELECT 1 AS {keyword} INTO zz_govpr2_t")
    for statement in schema_statements:
        for target in ("postgres_pgq", "age", "duck_pgq"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Schema", (statement, target)
            assert verdict["contains_mutation"] is True, (statement, target)
            assert verdict["contains_schema"] is True, (statement, target)
            assert verdict["recognized"] is False, (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )
        verdict = classify_statement_verdict(statement, "unknown")
        assert verdict["class"] != "Read", statement
        assert verdict["contains_mutation"] is True, statement
        assert verdict["contains_schema"] is True, statement
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", read_only=True, server_enforced_ro=False)
    for target in ("postgres_pgq", "age", "duck_pgq", "unknown"):
        statement = "SELECT\u00a01 INTO zz_govpr2_t"
        assert classify_statement_verdict(statement, target)["class"] != "Read", target
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, target, protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                target,
                read_only=True,
                server_enforced_ro=False,
            )
    for statement in (
        "SELECT 1 AS into",
        "SELECT 1 AS into_x FROM zz_govpr2_t",
        "SELECT 1 AS into FROM zz_govpr2_t",
        "SELECT 1 AS into FROM (SELECT 1) zz_govpr2_t",
        "SELECT zz_govpr2_t.into FROM zz_govpr2_t",
        "SELECT * FROM (SELECT 1 AS into) zz_govpr2_s",
        "SELECT 'INTO' FROM zz_govpr2_t",
        "SELECT 'SELECT 1 INTO zz_govpr2_t'",
    ):
        for target in ("postgres_pgq", "age", "duck_pgq", "unknown"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] == "Read", (statement, target)
            assert verdict["contains_mutation"] is False, (statement, target)
            assert verdict["contains_schema"] is False, (statement, target)
            enforce_statement_policy(statement, target, protected=True)
            enforce_statement_policy(statement, target, read_only=True, server_enforced_ro=False)


def test_unknown_target_takes_strictest_sql_and_cypher_reading() -> None:
    for statement in (
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN (FORMAT JSON) SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CREATE INDEX zz_idx FOR (n:N) ON (n.x)') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CALL x.write()') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'CALL db.labels()') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', 'FOOBAR') AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', $a$MATCH (n) $q$DELETE n$q$ RETURN n$a$) AS (v agtype)",
        "EXPLAIN SELECT * FROM cypher('zz_g', $$ MATCH (n) $q$DELETE n$q$ RETURN n $$) AS (v agtype)",
        "EXPLAIN SELECT 1; CREATE TABLE zz_govpr2_t(i int)",
        "EXPLAIN SELECT 1; GRANT ALL ON TABLE zz_govpr2_t TO public",
        "EXPLAIN SELECT 1; CALL x.write()",
        "EXPLAIN SELECT 1; DO $$ BEGIN END $$",
        "CYPHER 5 CALL db.labels()",
        "CYPHER 5 MATCH (n) CALL db.labels() RETURN n",
        "EXPLAIN MATCH (n) CALL db.labels() RETURN n",
        "MATCH (n)\u00a0CALL db.labels() RETURN n",
        "MATCH (n) CALL db.labels()\u00a0YIELD label RETURN label",
        "SELECT\u00a01 INTO zz_govpr2_t",
        "CALL { MATCH (n) CREATE (m) } IN TRANSACTIONS",
    ):
        verdict = classify_statement_verdict(statement, "unknown")
        assert verdict["class"] != "Read", statement
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                "unknown",
                read_only=True,
                server_enforced_ro=False,
            )
    for statement in (
        "SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN SELECT 1 INTO zz_govpr2_t",
        "EXPLAIN WITH x AS (SELECT 1) SELECT * INTO zz_govpr2_t FROM x",
    ):
        verdict = classify_statement_verdict(statement, "unknown")
        assert verdict["contains_mutation"] is True, statement
        assert verdict["contains_schema"] is True, statement


def test_duckdb_allowlist_head_is_read_and_tail_is_classified() -> None:
    for statement in (
        "FROM (DELETE FROM zz_t RETURNING *)",
        "FROM zz_t CALL x.write()",
        "CALL duckdb_tables() DROP TABLE zz_t",
        "CALL duckdb_tables() `x`",
        "PRAGMA version DROP TABLE zz_t",
        "PRAGMA version `x`",
        "SET threads = 4 DROP TABLE zz_t",
        "SET threads = 4 `x`",
        "SET threads = (SELECT 1)",
        "PRAGMA threads = (SELECT 1)",
        "FROM zz_t `x`",
        "DESCRIBE zz_t `x`",
        "SUMMARIZE zz_t `x`",
        "PIVOT zz_t ON a USING count(*) `x`",
        "DESCRIBE (DROP TABLE zz_t)",
        "SUMMARIZE (DROP TABLE zz_t)",
        "FROM zz_t; DROP TABLE zz_t",
        "CALL duckdb_tables(); DROP TABLE zz_t",
    ):
        verdict = classify_statement_verdict(statement, "duck_pgq")
        assert verdict["class"] != "Read", statement
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "duck_pgq", protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                "duck_pgq",
                read_only=True,
                server_enforced_ro=False,
            )
    for statement in (
        "CALL duckdb_tables()",
        "CALL main.duckdb_tables()",
        "CALL system.duckdb_tables()",
        "PRAGMA version",
        "SET threads = 4",
        "DESCRIBE zz_t",
        'DESCRIBE "drop"',
        "SUMMARIZE zz_t",
        "SHOW TABLES",
        "LOAD duckpgq",
        "FROM zz_t",
        "PIVOT zz_t ON k USING sum(v)",
        "UNPIVOT zz_t ON a, b",
    ):
        verdict = classify_statement_verdict(statement, "duck_pgq")
        assert verdict["class"] == "Read", statement
        enforce_statement_policy(statement, "duck_pgq", protected=True)
        enforce_statement_policy(
            statement,
            "duck_pgq",
            read_only=True,
            server_enforced_ro=False,
        )
    for statement in (
        "FROM zz_t",
        "PIVOT zz_t ON k USING sum(v)",
        "UNPIVOT zz_t ON a, b",
    ):
        verdict = classify_statement_verdict(statement, "unknown")
        assert verdict["class"] != "Read", (statement, "unknown")
        with pytest.raises(VoyagerError):
            enforce_statement_policy(statement, "unknown", protected=True)
        with pytest.raises(VoyagerError):
            enforce_statement_policy(
                statement,
                "unknown",
                read_only=True,
                server_enforced_ro=False,
            )
    for statement in (
        "DESCRIBE DROP TABLE zz_t",
        "DESC DROP TABLE zz_t",
        "SUMMARIZE DELETE FROM zz_t",
        "SHOW DROP",
        "RESET DROP",
        "SELECT `drop_graph`('g')",
        "FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        "FROM main.U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        "FROM U&\"qu!0065ry_table\" UESCAPE '!' ('t')",
        "EXPLAIN FROM U&\"qu!0065ry\" UESCAPE '!' ('DROP TABLE t')",
        'FROM "checkpoint"()',
        "FROM `checkpoint`()",
        "FROM checkpoint()",
        "FROM force_checkpoint()",
        "FROM truncate_duckdb_logs()",
        "FROM enable_logging('QueryLog')",
        "FROM disable_logging()",
        "FROM create_external_resource('x')",
        "FROM json_execute_serialized_sql('{\"statements\":[]}')",
        "PIVOT zz_t ON k USING json_execute_serialized_sql('{}')",
        "FROM \"read_parquet\"('x')",
        "FROM main.read_parquet('x')",
        'FROM U&"t"',
        "FROM t UESCAPE '!'",
        "FROM query('DROP TABLE t')",
    ):
        for target in ("duck_pgq", "unknown"):
            verdict = classify_statement_verdict(statement, target)
            assert verdict["class"] != "Read", (statement, target)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(statement, target, protected=True)
            with pytest.raises(VoyagerError):
                enforce_statement_policy(
                    statement,
                    target,
                    read_only=True,
                    server_enforced_ro=False,
                )

    for allowed_from in (
        "FROM t",
        "FROM s.t",
        'FROM "My Table"',
        "FROM read_parquet('x.parquet')",
        "FROM read_csv('a.csv', header := true)",
        "FROM range(10)",
    ):
        assert classify_statement_verdict(allowed_from, "duck_pgq")["class"] == "Read", allowed_from
        enforce_statement_policy(allowed_from, "duck_pgq", protected=True)
        enforce_statement_policy(
            allowed_from,
            "duck_pgq",
            read_only=True,
            server_enforced_ro=False,
        )


def test_compiled_mapping_and_sequence_param_safety() -> None:
    from collections import UserList
    from types import MappingProxyType

    from voyager_ogm._voyager_rs import enforce_compiled_policy

    enforce_compiled_policy(
        "MATCH (n) SET n += $m",
        {"m": MappingProxyType({"k": "ok"})},
        "cypher_neo4j",
        contains_mutation=True,
        contains_destructive_mutation=False,
        protected=True,
    )
    enforce_compiled_policy(
        "MATCH (n) SET n.p = $xs",
        {"xs": UserList([1, 2])},
        "cypher_neo4j",
        contains_mutation=True,
        contains_destructive_mutation=False,
        protected=True,
    )
    for bad_params in (
        {"m": MappingProxyType({"k": None})},
        {"m": MappingProxyType({"nested": UserList([1, None])})},
    ):
        with pytest.raises(VoyagerError):
            enforce_compiled_policy(
                "MATCH (n) SET n.p = $m",
                bad_params,
                "cypher_neo4j",
                contains_mutation=True,
                contains_destructive_mutation=False,
                protected=True,
            )
        with pytest.raises(VoyagerError):
            enforce_compiled_policy(
                "MATCH (n) SET n += $m",
                bad_params,
                "cypher_neo4j",
                contains_mutation=True,
                contains_destructive_mutation=False,
                protected=True,
            )
    with pytest.raises(VoyagerError):
        enforce_compiled_policy(
            "MATCH (n) SET n.p = $xs",
            {"xs": UserList([1, None])},
            "cypher_neo4j",
            contains_mutation=True,
            contains_destructive_mutation=False,
            protected=True,
        )
