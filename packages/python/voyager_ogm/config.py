"""Global configuration and lifecycle settings for Voyager OGM."""

from __future__ import annotations

import json
import logging
import os
from dataclasses import dataclass
from typing import Any

_config_logger = logging.getLogger("voyager_ogm.config")


@dataclass
class VoyagerConfig:
    """Global configuration settings for Voyager OGM.

    Attributes:
        default_dialect: Default query dialect for sessions.
        optimize: Whether AST optimization is enabled by default.
        optimization_level: Default AST optimization level.
        enable_identity_map: Default for the session-scoped identity map (True). Pass
            ``enable_identity_map=False`` to ``Session``/``AsyncSession`` or set
            ``VOYAGER_IDENTITY_MAP=false`` to disable it. With the map enabled, loading
            the same node or relationship through model queries, ``session.hydrate``,
            ``session.register``, relationship navigation, or ``selectinload`` returns
            the same Python object with pending edits intact; ``session.get`` is a
            zero-I/O lookup by ``(storage_label, primary_key)``. Nodes key by native
            element identity on Neo4j, Memgraph, Apache AGE, and Relate, by
            ``(storage_label, primary_key)`` on FalkorDB models with a declared primary
            key or an ``id`` field (only models with neither fall back to raw ``id(n)``)
            and on SQL/PGQ, DuckPGQ, and ISO GQL; relationships use element identity
            where available, otherwise a declared primary key. Clean objects are held
            weakly and unflushed nodes strongly until ``flush()``/``save()``; raw
            ``execute``, streams, columnar exports, bulk writes, and ``Query`` writes do
            not hydrate or refresh the map. With ``enable_identity_map=False``, model
            queries, relationship navigation, and ``selectinload`` return attached
            instances that are not registered for flush; explicit ``register()`` and
            ``save()`` still write.
    """

    default_dialect: str = "cypher"
    optimize: bool = True
    optimization_level: str = "standard"
    enable_identity_map: bool = True

    @classmethod
    def from_env(cls) -> VoyagerConfig:
        """Initializes configuration resolving defaults from environment variables."""
        cfg = cls()

        # VOYAGER_DIALECT
        if env_dialect := os.getenv("VOYAGER_DIALECT"):
            cfg.default_dialect = env_dialect.lower()

        # VOYAGER_OPTIMIZE
        if env_opt := os.getenv("VOYAGER_OPTIMIZE"):
            opt_str = env_opt.strip().lower()
            if opt_str in ("1", "true", "yes", "on"):
                cfg.optimize = True
                cfg.optimization_level = "standard"
            elif opt_str in ("0", "false", "no", "off", "none"):
                cfg.optimize = False
                cfg.optimization_level = "none"
            elif opt_str in ("standard", "aggressive"):
                cfg.optimize = True
                cfg.optimization_level = opt_str

        # VOYAGER_IDENTITY_MAP
        if env_id_map := os.getenv("VOYAGER_IDENTITY_MAP"):
            stripped = env_id_map.strip().lower()
            if stripped:
                cfg.enable_identity_map = stripped in ("1", "true", "yes", "on")

        return cfg


_GLOBAL_CONFIG: VoyagerConfig = VoyagerConfig.from_env()


def get_config() -> VoyagerConfig:
    """Returns the active global Voyager configuration."""
    return _GLOBAL_CONFIG


def configure(
    *,
    default_dialect: str | None = None,
    optimize: bool | str | None = None,
    optimization_level: str | None = None,
    enable_identity_map: bool | None = None,
) -> VoyagerConfig:
    """Configures global Voyager OGM lifecycle settings.

    Args:
        default_dialect: Default dialect ('cypher', 'cypher_25', 'falkordb', 'age',
            'iso_gql', 'sql_pgq', 'duck_pgq').
        optimize: Enable/disable AST optimization, or specify level ('standard', 'aggressive', 'none', True, False).
        optimization_level: Explicit optimization level ('standard', 'aggressive', 'none').
        enable_identity_map: Enable/disable the global identity-map default (True by
            default). Per-session ``enable_identity_map`` overrides it; the map is scoped
            to one session and can be disabled with ``VOYAGER_IDENTITY_MAP=false``.

    Returns:
        The updated VoyagerConfig instance.
    """
    global _GLOBAL_CONFIG

    if default_dialect is not None:
        _GLOBAL_CONFIG.default_dialect = default_dialect.lower()

    if isinstance(optimize, str):
        opt_str = optimize.strip().lower()
        if opt_str in ("none", "off", "false", "0"):
            _GLOBAL_CONFIG.optimize = False
            _GLOBAL_CONFIG.optimization_level = "none"
        else:
            _GLOBAL_CONFIG.optimize = True
            _GLOBAL_CONFIG.optimization_level = opt_str
    elif isinstance(optimize, bool):
        _GLOBAL_CONFIG.optimize = optimize
        if optimization_level:
            _GLOBAL_CONFIG.optimization_level = optimization_level

    if optimization_level is not None and not isinstance(optimize, str):
        _GLOBAL_CONFIG.optimization_level = optimization_level

    if enable_identity_map is not None:
        _GLOBAL_CONFIG.enable_identity_map = enable_identity_map

    return _GLOBAL_CONFIG


def reset_config() -> VoyagerConfig:
    """Resets the global configuration to defaults (re-reading environment variables)."""
    global _GLOBAL_CONFIG
    _GLOBAL_CONFIG = VoyagerConfig.from_env()
    return _GLOBAL_CONFIG


def load_project_config(
    path: str | os.PathLike[str] | None = None,
    *,
    profile: str | None = None,
    env_file: str | os.PathLike[str] | None = None,
    redact: bool = True,
) -> dict[str, Any]:
    """Opt-in helper to discover and resolve ``voyager.toml`` / ``pyproject.toml [tool.voyager]``.

    Precedence (highest to lowest): explicit arguments / env vars (``VOYAGER_PROFILE``,
    ``VOYAGER_URI``, ``VOYAGER_DIALECT``, ``VOYAGER_OPTIMIZE``, ``NO_COLOR``) >
    ``.voyager.local.toml`` > ``voyager.toml`` (or ``pyproject.toml [tool.voyager]``) >
    ``~/.config/voyager/config.toml`` > built-in defaults.

    Args:
        path: Optional starting directory (or file inside it); defaults to current working dir.
        profile: Optional profile name override.
        env_file: Optional explicit ``.env`` file path (never auto-loaded).
        redact: When True (default), redacts URI credentials and plaintext passwords.

    Returns:
        Resolved configuration dictionary matching ``voyager config show -f json``.
    """
    from voyager_ogm._voyager_rs import load_project_config_json

    start_dir = os.fspath(path) if path is not None else None
    env_path = os.fspath(env_file) if env_file is not None else None
    data: dict[str, Any] = json.loads(
        load_project_config_json(start_dir, profile, env_path, redact)
    )
    for warning in data.get("warnings", []):
        _config_logger.warning("%s", warning)
    return data
