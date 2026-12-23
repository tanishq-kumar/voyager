"""Native statement verdict dictionary: class, reason, copy_streaming and lexical_error."""

from __future__ import annotations

import pytest
from voyager_ogm._voyager_rs import classify_statement_verdict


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
    # The lexer error is reported through ``reason``; the field stays empty.
    assert verdict["lexical_error"] is None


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
