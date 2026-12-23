"""Basic initialization and import tests for Voyager OGM Python SDK."""

import tomllib
from importlib.metadata import version as distribution_version
from pathlib import Path

import voyager_ogm

REPO_ROOT = Path(__file__).resolve().parents[3]


def test_package_metadata():
    """The Python package reports the PEP 440 distribution version."""
    cargo = tomllib.loads((REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    expected = (
        cargo["workspace"]["package"]["version"]
        .replace("-alpha.", "a")
        .replace("-beta.", "b")
        .replace("-rc.", "rc")
    )
    assert voyager_ogm.__version__ == expected
    assert distribution_version("voyager-ogm") == expected
