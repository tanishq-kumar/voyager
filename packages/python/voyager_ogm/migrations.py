"""Versioned schema migrations runner, guardrails, validation, and drift reporting."""

from __future__ import annotations

import json
import logging
import os
from collections.abc import Sequence
from typing import Any

from voyager_ogm._context import SessionContext, resolve_session_context
from voyager_ogm._voyager_rs import (
    VoyagerError,
    migrate_apply_json,
    migrate_drift_json,
    migrate_lint_json,
    migrate_plan_json,
    migrate_plan_offline_json,
    migrate_status_json,
    migrate_validate_json,
    resolve_project_connection_json,
)
from voyager_ogm._voyager_rs import (
    enable_migration_logging as _enable_migration_logging,
)
from voyager_ogm.errors import ReadOnlyViolation, VoyagerMigrationWarning, emit_warning
from voyager_ogm.schema_export import DEFAULT_SAMPLE_SIZE, _introspection_uri, export_schema

logging.getLogger("voyager_ogm.migrations").addHandler(logging.NullHandler())

_MIN_LOCK_TTL_SECONDS = 2


def enable_migration_logging() -> bool:
    """Explicitly enables the Rust migration tracing bridge into ``voyager_ogm.migrations``."""
    return _enable_migration_logging()


def _emit_plan_step_warnings(plan: dict[str, Any]) -> None:
    for rev in plan.get("revisions", []):
        rev_id = rev.get("id", "<unknown>")
        for step in rev.get("steps", []):
            step_idx = step.get("step_index", 0)
            seen: set[str] = set()
            for msg in step.get("warnings", []):
                seen.add(msg)
                warning_code = "MIGRATION_STEP_WARNING"
                warning_text = msg
                if msg.startswith("DUCKPGQ_DDL_NOT_TRANSACTIONAL: "):
                    warning_code = "DUCKPGQ_DDL_NOT_TRANSACTIONAL"
                    warning_text = msg.removeprefix("DUCKPGQ_DDL_NOT_TRANSACTIONAL: ")
                emit_warning(
                    warning_code,
                    f"Revision {rev_id} step {step_idx}: {warning_text}",
                    category=VoyagerMigrationWarning,
                    area="schema",
                    stacklevel=None,
                )
            for unsup in step.get("unsupported", []):
                if unsup in seen:
                    continue
                emit_warning(
                    "MIGRATION_STEP_WARNING",
                    f"Revision {rev_id} step {step_idx} unsupported construct skipped: {unsup}",
                    category=VoyagerMigrationWarning,
                    area="schema",
                    stacklevel=None,
                )


def _resolve_graph_name(source: Any, graph_name: str | None) -> str | None:
    if graph_name is not None:
        return graph_name
    ctx = resolve_session_context(source)
    if ctx is not None and isinstance(ctx.graph_name, str) and ctx.graph_name:
        return ctx.graph_name
    for attr in ("_graph_name", "graph_name"):
        candidate = getattr(source, attr, None)
        if isinstance(candidate, str) and candidate:
            return candidate
    return None


def _resolve_declared_schema_json(models_or_schema: Any) -> str:
    if isinstance(models_or_schema, dict):
        return json.dumps(models_or_schema)
    return json.dumps(export_schema(models_or_schema))


def _validate_sample_size(sample_size: int) -> None:
    if isinstance(sample_size, bool) or not isinstance(sample_size, int) or sample_size < 0:
        raise ValueError(f"sample_size must be a non-negative integer, got {sample_size!r}")


def plan_migrations_offline(
    migrations_dir: str | os.PathLike[str],
    engine: str,
    *,
    edition: str | None = None,
    direction: str = "upgrade",
    from_revision: str | None = None,
    to: str | None = None,
    protected: bool = False,
    allow_destructive: bool = False,
    allow_unsupported: bool = False,
    graph_name: str | None = None,
    database: str | None = None,
) -> dict[str, Any]:
    """Compiles a deterministic migration plan offline for a target engine.

    Args:
        migrations_dir: Directory containing revision files and optional ``voyager.sum``.
        engine: Target database engine name (e.g. ``"neo4j"``, ``"memgraph"``, ``"falkordb"``,
            ``"postgres_pgq"``, ``"duck_pgq"``, ``"age"``; legacy aliases such as
            ``"postgresql"``, ``"postgres19"``, and ``"duckpgq"`` are also accepted).
        edition: Optional engine edition (e.g. ``"community"`` or ``"enterprise"``).
        direction: ``"upgrade"`` or ``"downgrade"``.
        from_revision: Assumed currently-applied head revision id.
        to: Optional target revision id.
        protected: Reject destructive steps unless ``allow_destructive`` is true.
        allow_destructive: Allow destructive steps when ``protected`` is true.
        allow_unsupported: Skip engine-unsupported constructs with warnings instead of failing.
        graph_name: Optional graph name for PostgreSQL SQL/PGQ or FalkorDB.
        database: Optional target database name bound into ``plan_hash``.

    Returns:
        Compiled ``MigrationPlan`` dictionary containing ``plan_hash`` and per-step DDL.
    """
    options = {
        "edition": edition,
        "direction": direction,
        "from_revision": from_revision,
        "to": to,
        "protected": protected,
        "allow_destructive": allow_destructive,
        "allow_unsupported": allow_unsupported,
        "graph_name": graph_name,
        "database": database,
    }
    result: dict[str, Any] = json.loads(
        migrate_plan_offline_json(os.fspath(migrations_dir), engine, json.dumps(options))
    )
    _emit_plan_step_warnings(result)
    return result


def lint_migrations(
    migrations_dir: str | os.PathLike[str] = "migrations",
    *,
    engine: str | None = None,
    edition: str | None = None,
    sum_file: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """Validates revision chain links, checksums, safety classifications, and reversibility.

    Args:
        migrations_dir: Directory containing revision files.
        engine: Optional target engine to test DDL compilation against.
        edition: Optional engine edition (when ``engine`` is provided).
        sum_file: Optional custom checksum manifest path (defaults to ``voyager.sum``).

    Returns:
        ``LintReport`` dictionary with ``valid``, ``revisions``, and ``issues``.
    """
    sum_arg = os.fspath(sum_file) if sum_file is not None else None
    result: dict[str, Any] = json.loads(
        migrate_lint_json(os.fspath(migrations_dir), engine, edition, sum_arg)
    )
    return result


def validate_migrations(
    migrations_dir: str | os.PathLike[str] = "migrations",
    *,
    source: Any | None = None,
    write_sum: bool = False,
    allow_missing_sum: bool = False,
    graph_name: str | None = None,
    sum_file: str | os.PathLike[str] | None = None,
    database: str | None = None,
    dialect: str | None = None,
) -> dict[str, Any]:
    """Validates ``voyager.sum`` manifest checksums and optional database revision records.

    Args:
        migrations_dir: Directory containing revision files.
        source: Optional connection URI, ``NativeClient``, or native ``Session``/``AsyncSession``.
        write_sum: Write/refresh ``voyager.sum`` before verifying.
        allow_missing_sum: When ``True``, allows a missing ``voyager.sum`` without failing validation.
        graph_name: Optional graph name override when ``source`` is provided.
        sum_file: Optional custom checksum manifest path (defaults to ``voyager.sum``).
        database: Optional target database override when ``source`` is provided.
        dialect: Optional dialect override (e.g. ``"age"``) when ``source`` is provided.

    Returns:
        Validation dictionary containing ``valid``, ``revisions``, ``head``,
        ``checksum_manifest_present``, ``wrote_sum``, and ``errors``.
    """
    uri = _introspection_uri(source) if source is not None else None
    ctx = resolve_session_context(source) if source is not None else None
    resolved_graph = _resolve_graph_name(source, graph_name) if source is not None else graph_name
    eff_database = (
        database
        if database is not None
        else (
            ctx.database
            if ctx is not None
            else getattr(source, "database", None)
            if source is not None
            else None
        )
    )
    eff_dialect = (
        dialect
        if dialect is not None
        else (
            ctx.dialect
            if ctx is not None
            else getattr(source, "dialect", None)
            if source is not None
            else None
        )
    )
    sum_arg = os.fspath(sum_file) if sum_file is not None else None
    options = {
        "allow_missing_sum": allow_missing_sum,
        "database": eff_database,
        "dialect": eff_dialect,
    }
    result: dict[str, Any] = json.loads(
        migrate_validate_json(
            os.fspath(migrations_dir),
            uri,
            write_sum,
            resolved_graph,
            sum_arg,
            json.dumps(options),
        )
    )
    return result


def drift_report(
    source: Any,
    models_or_schema: Any,
    *,
    sample_size: int = DEFAULT_SAMPLE_SIZE,
    label_prefix: str | None = None,
    graph_name: str | None = None,
    database: str | None = None,
    dialect: str | None = None,
) -> dict[str, Any]:
    """Computes a read-only drift report comparing declared models against the live DB schema.

    Args:
        source: Connection URI, ``NativeClient``, or native ``Session``/``AsyncSession``.
        models_or_schema: Declared ``Node``/``Relationship`` model sequence (passed to
            ``export_schema``) or an already-exported Schema Spec v1 dictionary.
        sample_size: Maximum sampled entities per label/relationship type (``0`` disables).
        label_prefix: Optional label/type prefix filter for shared test/staging databases.
        graph_name: Optional graph name override.
        database: Optional target database override.
        dialect: Optional target dialect override (e.g. ``"age"``).

    Returns:
        ``DriftReport`` dictionary with ``engine_target``, ``has_drift``, ``diff``, and grouped
        missing/extra/changed constraints and indexes. Bookkeeping migration entities are hidden.
    """
    _validate_sample_size(sample_size)
    uri = _introspection_uri(source)
    ctx = resolve_session_context(source)
    resolved_graph = _resolve_graph_name(source, graph_name)
    declared_json = _resolve_declared_schema_json(models_or_schema)
    eff_database = (
        database
        if database is not None
        else (ctx.database if ctx is not None else getattr(source, "database", None))
    )
    eff_dialect = (
        dialect
        if dialect is not None
        else (ctx.dialect if ctx is not None else getattr(source, "dialect", None))
    )
    options = {
        "database": eff_database,
        "dialect": eff_dialect,
    }
    result: dict[str, Any] = json.loads(
        migrate_drift_json(
            uri,
            declared_json,
            sample_size,
            label_prefix,
            resolved_graph,
            json.dumps(options),
        )
    )
    return result


class MigrationRunner:
    """Executes versioned schema migrations against a Voyager-supported database."""

    def __init__(
        self,
        source: Any,
        migrations_dir: str | os.PathLike[str] = "migrations",
        *,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool = False,
        allow_unsupported: bool = False,
        graph_name: str | None = None,
        lock_ttl_seconds: int = 300,
        owner_id: str | None = None,
        sum_file: str | os.PathLike[str] | None = None,
        default_target: str | None = None,
        database: str | None = None,
        dialect: str | None = None,
    ) -> None:
        if isinstance(lock_ttl_seconds, bool) or lock_ttl_seconds < _MIN_LOCK_TTL_SECONDS:
            raise ValueError(
                f"lock_ttl_seconds must be at least {_MIN_LOCK_TTL_SECONDS}, got {lock_ttl_seconds!r}"
            )
        self._uri = _introspection_uri(source)
        self._context: SessionContext | None = resolve_session_context(source)
        ctx = self._context
        self._migrations_dir = os.fspath(migrations_dir)
        # A read-only or protected source (Session / NativeClient) keeps its
        # guardrails: never silently loosen them when constructing a runner.
        self._source_read_only = (
            ctx.read_only if ctx is not None else bool(getattr(source, "read_only", False))
        )
        if self._source_read_only and read_only is False:
            raise ReadOnlyViolation(
                "Cannot construct MigrationRunner with read_only=False from a read-only source",
                code="READ_ONLY_VIOLATION",
                context={"layer": "migration"},
            )
        self._read_only = (
            self._source_read_only
            if read_only is None
            else (bool(read_only) or self._source_read_only)
        )
        self._source_protected = (
            ctx.protected if ctx is not None else bool(getattr(source, "protected", False))
        )
        if self._source_protected and protected is False and not allow_destructive:
            raise VoyagerError(
                "Cannot construct MigrationRunner with protected=False from a protected source without allow_destructive=True",
                code="MIGRATION_GUARDRAIL_BLOCKED",
                context={"layer": "migration"},
            )
        self._protected = (
            self._source_protected
            if protected is None
            else (bool(protected) or self._source_protected)
        )
        self._allow_destructive = allow_destructive
        self._allow_unsupported = allow_unsupported
        self._graph_name = _resolve_graph_name(source, graph_name)
        self._lock_ttl_seconds = lock_ttl_seconds
        self._owner_id = owner_id
        self._sum_file = os.fspath(sum_file) if sum_file is not None else None
        self._default_target = (
            None if default_target is None or default_target.lower() == "head" else default_target
        )
        resolved_database = database
        if resolved_database is None:
            source_database = ctx.database if ctx is not None else getattr(source, "database", None)
            if isinstance(source_database, str) and source_database:
                resolved_database = source_database
        resolved_dialect = dialect
        if resolved_dialect is None:
            source_dialect = ctx.dialect if ctx is not None else getattr(source, "dialect", None)
            if isinstance(source_dialect, str) and source_dialect:
                resolved_dialect = source_dialect
        self._database = resolved_database
        self._dialect = resolved_dialect

    @classmethod
    def from_profile(
        cls,
        profile: str | None = None,
        *,
        path: str | os.PathLike[str] | None = None,
        env_file: str | os.PathLike[str] | None = None,
        source: Any | None = None,
        migrations_dir: str | os.PathLike[str] | None = None,
        sum_file: str | os.PathLike[str] | None = None,
        default_target: str | None = None,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
        allow_unsupported: bool | None = None,
        graph_name: str | None = None,
        lock_ttl_seconds: int | None = None,
        owner_id: str | None = None,
        database: str | None = None,
        dialect: str | None = None,
    ) -> MigrationRunner:
        """Constructs a ``MigrationRunner`` from a named profile in ``voyager.toml`` / ``pyproject.toml [tool.voyager]``.

        The signature matches ``Session.from_profile`` and ``AsyncSession.from_profile``:
        the optional positional argument is the profile name and ``path`` is keyword-only.
        Explicit keyword arguments override non-guardrail values from the project config or
        profile; ``read_only`` and ``protected`` may tighten guardrails from the profile or
        ``source``, but never loosen them (``protected=False`` requires
        ``allow_destructive=True``).
        """
        start_dir = os.fspath(path) if path is not None else None
        env_path = os.fspath(env_file) if env_file is not None else None
        resolved = json.loads(
            resolve_project_connection_json(start_dir, profile, env_path, source is None)
        )

        effective = resolved["effective"]
        mig = resolved["migrations"]
        target_source = source if source is not None else resolved.get("connection_uri")
        if target_source is None:
            raise VoyagerError(
                "No connection URI resolved from project config or profile; "
                "configure [profiles.<name>].uri, set VOYAGER_URI, or pass source=",
                code="CONFIG_ERROR",
            )
        explicit_dialect = (
            effective.get("dialect")
            if dialect is None
            and (resolved.get("active_profile") is not None or effective.get("dialect") == "age")
            else dialect
        )

        profile_ro = bool(effective["read_only"])
        source_ro = bool(getattr(source, "read_only", False)) if source is not None else False
        if (profile_ro or source_ro) and read_only is False:
            raise ReadOnlyViolation(
                "Cannot loosen read_only=True from profile or source with read_only=False",
                code="READ_ONLY_VIOLATION",
                context={"layer": "migration"},
            )
        profile_protected = bool(effective["protected"])
        source_protected = (
            bool(getattr(source, "protected", False)) if source is not None else False
        )
        effective_allow_destructive = (
            bool(effective["allow_destructive"])
            if allow_destructive is None
            else bool(allow_destructive)
        )
        if (
            (profile_protected or source_protected)
            and protected is False
            and not effective_allow_destructive
        ):
            raise VoyagerError(
                "Cannot loosen protected=True from profile or source with protected=False without allow_destructive=True",
                code="MIGRATION_GUARDRAIL_BLOCKED",
                context={"layer": "migration"},
            )

        return cls(
            target_source,
            migrations_dir=mig["directory"] if migrations_dir is None else migrations_dir,
            sum_file=mig.get("sum_file") if sum_file is None else sum_file,
            default_target=(
                mig.get("default_target") if default_target is None else default_target
            ),
            read_only=(profile_ro or source_ro)
            if read_only is None
            else (bool(read_only) or profile_ro or source_ro),
            protected=(
                (profile_protected or source_protected)
                if protected is None
                else (bool(protected) or profile_protected or source_protected)
            ),
            allow_destructive=effective_allow_destructive,
            allow_unsupported=(
                bool(effective["allow_unsupported"])
                if allow_unsupported is None
                else allow_unsupported
            ),
            graph_name=effective.get("graph_name") if graph_name is None else graph_name,
            lock_ttl_seconds=(
                int(mig.get("lock_ttl_seconds", 300))
                if lock_ttl_seconds is None
                else lock_ttl_seconds
            ),
            owner_id=owner_id,
            database=effective.get("database") if database is None else database,
            dialect=explicit_dialect,
        )

    @property
    def migrations_dir(self) -> str:
        """Path to the migrations directory configured on this runner."""
        return self._migrations_dir

    def status(
        self,
        models: Any | None = None,
        *,
        sample_size: int = DEFAULT_SAMPLE_SIZE,
        label_prefix: str | None = None,
    ) -> dict[str, Any]:
        """Inspects applied revisions, pending revisions, checksum errors, lock/progress state, and optional drift."""
        _validate_sample_size(sample_size)
        declared_json = _resolve_declared_schema_json(models) if models is not None else None
        options = {
            "sample_size": sample_size,
            "label_prefix": label_prefix,
            "graph_name": self._graph_name,
            "database": self._database,
            "dialect": self._dialect,
            "sum_file": self._sum_file,
        }
        result: dict[str, Any] = json.loads(
            migrate_status_json(self._uri, self._migrations_dir, declared_json, json.dumps(options))
        )
        return result

    def plan(
        self,
        to: str | None = None,
        *,
        direction: str = "upgrade",
        protected: bool | None = None,
        allow_destructive: bool | None = None,
        allow_unsupported: bool | None = None,
    ) -> dict[str, Any]:
        """Builds a dry-run migration plan and ``plan_hash`` without executing or acquiring a lock."""
        effective_to = (
            self._default_target
            if to is None and direction.strip().lower() in ("upgrade", "up")
            else to
        )
        effective_allow_destructive = (
            self._allow_destructive if allow_destructive is None else bool(allow_destructive)
        )
        if self._protected and protected is False and not effective_allow_destructive:
            raise VoyagerError(
                "Cannot loosen protected=True runner guardrail in plan(protected=False) without allow_destructive=True",
                code="MIGRATION_GUARDRAIL_BLOCKED",
                context={"direction": direction, "layer": "migration"},
            )
        effective_protected = (
            self._protected if protected is None else (bool(protected) or self._protected)
        )
        options = {
            "direction": direction,
            "to": effective_to,
            "dry_run": True,
            "protected": effective_protected,
            "allow_destructive": effective_allow_destructive,
            "allow_unsupported": (
                self._allow_unsupported if allow_unsupported is None else allow_unsupported
            ),
            "graph_name": self._graph_name,
            "database": self._database,
            "dialect": self._dialect,
            "sum_file": self._sum_file,
        }
        result: dict[str, Any] = json.loads(
            migrate_plan_json(self._uri, self._migrations_dir, json.dumps(options))
        )
        _emit_plan_step_warnings(result)
        return result

    def _run_direction(
        self,
        direction: str,
        *,
        to: str | None,
        dry_run: bool,
        plan_hash: str | None,
        resume: bool,
        read_only: bool | None,
        protected: bool | None,
        allow_destructive: bool | None,
        allow_destructive_steps: Sequence[str] | None,
        allow_unsupported: bool | None,
        owner_id: str | None,
    ) -> dict[str, Any]:
        effective_to = self._default_target if to is None and direction == "upgrade" else to
        if self._read_only and read_only is False:
            raise ReadOnlyViolation(
                f"Cannot loosen read_only=True runner guardrail in {direction}(read_only=False)",
                code="READ_ONLY_VIOLATION",
                context={"direction": direction, "layer": "migration"},
            )
        effective_read_only = (
            self._read_only if read_only is None else (bool(read_only) or self._read_only)
        )
        if self._source_read_only and not dry_run:
            raise ReadOnlyViolation(
                f"Cannot {direction} migrations with a read-only source",
                code="READ_ONLY_VIOLATION",
                context={"direction": direction, "layer": "migration"},
            )
        effective_allow_destructive = (
            self._allow_destructive if allow_destructive is None else bool(allow_destructive)
        )
        if self._protected and protected is False and not effective_allow_destructive:
            raise VoyagerError(
                f"Cannot loosen protected=True runner guardrail in {direction}(protected=False) without allow_destructive=True",
                code="MIGRATION_GUARDRAIL_BLOCKED",
                context={"direction": direction, "layer": "migration"},
            )
        effective_protected = (
            self._protected if protected is None else (bool(protected) or self._protected)
        )
        approved_steps: list[str] = []
        if allow_destructive_steps is not None:
            for item in allow_destructive_steps:
                if not isinstance(item, str) or len(item.rsplit(":", 2)) != 3:
                    raise VoyagerError(
                        f"Invalid allow_destructive_steps entry {item!r}: expected '<rev>:<idx>:<digest12>'",
                        code="MIGRATION_GUARDRAIL_BLOCKED",
                        context={"direction": direction, "layer": "migration"},
                    )
                approved_steps.append(item)
        options = {
            "direction": direction,
            "to": effective_to,
            "dry_run": dry_run,
            "plan_hash": plan_hash,
            "resume": resume,
            "read_only": effective_read_only,
            "protected": effective_protected,
            "allow_destructive": effective_allow_destructive,
            "allow_destructive_steps": approved_steps,
            "allow_unsupported": (
                self._allow_unsupported if allow_unsupported is None else allow_unsupported
            ),
            "graph_name": self._graph_name,
            "database": self._database,
            "dialect": self._dialect,
            "lock_ttl_seconds": self._lock_ttl_seconds,
            "owner_id": self._owner_id if owner_id is None else owner_id,
            "sum_file": self._sum_file,
        }
        result: dict[str, Any] = json.loads(
            migrate_apply_json(self._uri, self._migrations_dir, json.dumps(options))
        )
        plan = result.get("plan")
        if isinstance(plan, dict):
            _emit_plan_step_warnings(plan)
        return result

    def upgrade(
        self,
        to: str | None = None,
        *,
        dry_run: bool = False,
        plan_hash: str | None = None,
        resume: bool = False,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
        allow_destructive_steps: Sequence[str] | None = None,
        allow_unsupported: bool | None = None,
        owner_id: str | None = None,
    ) -> dict[str, Any]:
        """Applies pending revisions forward (idempotently), or returns dry-run plan."""
        return self._run_direction(
            "upgrade",
            to=to,
            dry_run=dry_run,
            plan_hash=plan_hash,
            resume=resume,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
            allow_destructive_steps=allow_destructive_steps,
            allow_unsupported=allow_unsupported,
            owner_id=owner_id,
        )

    def downgrade(
        self,
        to: str | None = None,
        *,
        dry_run: bool = False,
        plan_hash: str | None = None,
        resume: bool = False,
        read_only: bool | None = None,
        protected: bool | None = None,
        allow_destructive: bool | None = None,
        allow_destructive_steps: Sequence[str] | None = None,
        allow_unsupported: bool | None = None,
        owner_id: str | None = None,
    ) -> dict[str, Any]:
        """Rolls back applied revisions backward to ``to`` (or one revision when ``to=None``)."""
        return self._run_direction(
            "downgrade",
            to=to,
            dry_run=dry_run,
            plan_hash=plan_hash,
            resume=resume,
            read_only=read_only,
            protected=protected,
            allow_destructive=allow_destructive,
            allow_destructive_steps=allow_destructive_steps,
            allow_unsupported=allow_unsupported,
            owner_id=owner_id,
        )

    def lint(self, *, engine: str | None = None, edition: str | None = None) -> dict[str, Any]:
        """Lints the runner's migrations directory."""
        return lint_migrations(
            self._migrations_dir, engine=engine, edition=edition, sum_file=self._sum_file
        )

    def validate(
        self,
        *,
        write_sum: bool = False,
        check_db: bool = True,
        allow_missing_sum: bool = False,
    ) -> dict[str, Any]:
        """Validates ``voyager.sum`` and optionally verifies recorded DB checksums."""
        uri = self._uri if check_db else None
        options = {
            "allow_missing_sum": allow_missing_sum,
            "database": self._database,
            "dialect": self._dialect,
        }
        return json.loads(
            migrate_validate_json(
                self._migrations_dir,
                uri,
                write_sum,
                self._graph_name,
                self._sum_file,
                json.dumps(options),
            )
        )

    def drift(
        self,
        models_or_schema: Any,
        *,
        sample_size: int = DEFAULT_SAMPLE_SIZE,
        label_prefix: str | None = None,
    ) -> dict[str, Any]:
        """Computes a schema drift report against this runner's database."""
        return drift_report(
            self._uri,
            models_or_schema,
            sample_size=sample_size,
            label_prefix=label_prefix,
            graph_name=self._graph_name,
            database=self._database,
            dialect=self._dialect,
        )
