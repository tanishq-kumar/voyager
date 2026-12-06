"""Query Spec v1 schema and reference-vector conformance (issue #188).

The JSON Schema must be a valid draft 2020-12 document, every valid vector must
pass it and compile to the recorded statement and parameters in every dialect,
and every invalid vector must match its recorded schema result and raise the
consumer's ``INVALID_SPEC`` error at the recorded JSON Pointer.
"""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from jsonschema import Draft202012Validator
from voyager_ogm import VoyagerError
from voyager_ogm._voyager_rs import compile_query_from_spec

REPO_ROOT = Path(__file__).resolve().parents[3]
VECTORS = REPO_ROOT / "spec" / "vectors"
SCHEMA_PATH = REPO_ROOT / "spec" / "query_spec.v1.schema.json"

# Vector dialect key -> the dialect alias accepted by the consumer.
DIALECTS = {
    "cypher": "cypher",
    "age": "age",
    "iso_gql": "iso_gql",
    "sql_pgq": "sql_pgq",
    "duck_pgq": "duckpgq",
}

# Cypher 25 output equals openCypher except for constructs with a dedicated
# Cypher 25 spelling; a vector records ``expected.cypher_25`` in that case.
CYPHER_25 = "cypher_25"


def load_json(path: Path) -> dict[str, Any]:
    """Load one schema or vector JSON document."""
    return json.loads(path.read_text(encoding="utf-8"))


SCHEMA = load_json(SCHEMA_PATH)
VALID_VECTORS = sorted((VECTORS / "valid").glob("*.json"))
INVALID_VECTORS = sorted((VECTORS / "invalid").glob("*.json"))


def test_schema_is_valid_draft_2020_12() -> None:
    """The schema itself must be a valid JSON Schema 2020-12 document."""
    Draft202012Validator.check_schema(SCHEMA)


def test_vectors_are_present() -> None:
    """Both vector directories must carry files, so a glob mistake cannot pass."""
    assert VALID_VECTORS
    assert INVALID_VECTORS


@pytest.mark.parametrize("path", VALID_VECTORS, ids=lambda path: path.stem)
def test_valid_vector(path: Path) -> None:
    """A valid vector passes the schema and compiles as recorded in every dialect."""
    document = load_json(path)
    Draft202012Validator(SCHEMA).validate(document["spec"])

    expected_dialects = set(document["expected"])
    assert set(DIALECTS) <= expected_dialects <= set(DIALECTS) | {CYPHER_25}, path.name
    for key, dialect in DIALECTS.items():
        expected = document["expected"][key]
        if "error" in expected:
            with pytest.raises(VoyagerError) as exc_info:
                compile_query_from_spec(document["spec"], dialect)
            assert exc_info.value.code == expected["error"], (path.name, key)
            continue

        compiled = compile_query_from_spec(document["spec"], dialect)
        assert compiled["statement"] == expected["statement"], (path.name, key)
        assert compiled["parameters"] == expected["parameters"], (path.name, key)

    # The Cypher 25 consumer accepts every valid vector. Unless the vector
    # records a Cypher-25-specific form, its output matches openCypher.
    expected_25 = document["expected"].get(CYPHER_25, document["expected"]["cypher"])
    if "error" in expected_25:
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(document["spec"], CYPHER_25)
        assert exc_info.value.code == expected_25["error"], (path.name, CYPHER_25)
    else:
        compiled_25 = compile_query_from_spec(document["spec"], CYPHER_25)
        assert compiled_25["statement"] == expected_25["statement"], (path.name, CYPHER_25)
        assert compiled_25["parameters"] == expected_25["parameters"], (path.name, CYPHER_25)


@pytest.mark.parametrize("path", INVALID_VECTORS, ids=lambda path: path.stem)
def test_invalid_vector(path: Path) -> None:
    """An invalid vector matches its schema result and raises the recorded error."""
    document = load_json(path)
    schema_valid = Draft202012Validator(SCHEMA).is_valid(document["spec"])
    assert schema_valid is document["schema_valid"], path.name

    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(document["spec"], "cypher")

    error = exc_info.value
    assert error.code == document["expected"]["error"], path.name
    assert error.code == "INVALID_SPEC", path.name
    assert error.path == document["expected"]["path"], path.name
