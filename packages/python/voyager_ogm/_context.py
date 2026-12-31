"""Shared immutable session context passed across migrations, introspection, and schema DDL."""

from __future__ import annotations

from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True, slots=True)
class SessionContext:
    """Immutable session configuration snapshot created by ``Session`` / ``AsyncSession``.

    Carries resolved query dialect, database/graph target, read-only and protected
    guardrail flags, and connection URI so ``MigrationRunner``, ``drift_report``,
    ``validate_migrations``, ``introspect_schema``, and ``SchemaManager`` share one
    source of truth without hand-copying attributes.
    """

    dialect: str = "cypher"
    database: str | None = None
    graph_name: str | None = None
    read_only: bool = False
    protected: bool = False
    allow_destructive: bool = False
    uri: str | None = None

    def __repr__(self) -> str:
        """Returns a representation with any embedded URI credentials redacted."""
        from voyager_ogm._voyager_rs import mask_uri_password

        redacted_uri = mask_uri_password(self.uri) if self.uri is not None else None
        return (
            f"SessionContext(dialect={self.dialect!r}, database={self.database!r}, "
            f"graph_name={self.graph_name!r}, read_only={self.read_only!r}, "
            f"protected={self.protected!r}, allow_destructive={self.allow_destructive!r}, "
            f"uri={redacted_uri!r})"
        )


def resolve_session_context(source: Any) -> SessionContext | None:
    """Returns the ``SessionContext`` for a ``Session``, ``AsyncSession``, or ``SessionContext``."""
    if isinstance(source, SessionContext):
        return source
    ctx = getattr(source, "context", None)
    if isinstance(ctx, SessionContext):
        return ctx
    return None
