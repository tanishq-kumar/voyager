"""Shared pytest configuration, fixtures, and networking test utilities."""

from __future__ import annotations

import inspect
import os
import socket


def get_test_host() -> str:
    """Return the database host from ``VOYAGER_TEST_HOST`` (default ``localhost``)."""
    return os.environ.get("VOYAGER_TEST_HOST") or "localhost"


def is_port_open(host: str, port: int, timeout: float = 0.5) -> bool:
    """Fast socket probe to detect whether a database or container port is actively listening.

    Args:
        host: Hostname or IP address (e.g. 'localhost').
        port: TCP port number.
        timeout: Socket connect timeout in seconds.

    Returns:
        True if the port is open and accepting connections; False otherwise.
    """
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError:
        return False


def close_vendor_bolt_driver_without_goodbye(driver: object) -> None:
    """Closes a vendor Bolt driver without sending ``GOODBYE``.

    FalkorDB's 4.x Bolt listener stops accepting new connections after a
    ``GOODBYE`` frame, so live tests kill pooled connections before closing.
    """
    pool = getattr(driver, "_pool", None)
    connections = getattr(pool, "connections", None)
    if isinstance(connections, dict):
        for bucket in list(connections.values()):
            try:
                items = list(bucket)
            except TypeError:
                continue
            for connection in items:
                kill = getattr(connection, "kill", None)
                if callable(kill):
                    try:
                        kill()
                    except OSError:
                        continue
    close = getattr(driver, "close", None)
    if callable(close):
        close()


async def close_vendor_bolt_driver_without_goodbye_async(driver: object) -> None:
    """Asynchronously closes a vendor Bolt driver without sending ``GOODBYE``."""
    pool = getattr(driver, "_pool", None)
    connections = getattr(pool, "connections", None)
    if isinstance(connections, dict):
        for bucket in list(connections.values()):
            try:
                items = list(bucket)
            except TypeError:
                continue
            for connection in items:
                kill = getattr(connection, "kill", None)
                if callable(kill):
                    try:
                        kill()
                    except OSError:
                        continue
    close = getattr(driver, "close", None)
    if callable(close):
        close_result = close()
        if inspect.isawaitable(close_result):
            await close_result


def neo4j_edition(driver) -> str:
    """Return the edition ('community' or 'enterprise') of the Neo4j server behind a driver.

    The default dev container is Neo4j Community; Enterprise is opt-in (see containers/compose.yaml).
    """
    with driver.session() as s:
        record = s.run("CALL dbms.components() YIELD edition RETURN edition").single()
    return str(record["edition"]).lower() if record else "unknown"


def community_compatible_ddl(statements: list[str]) -> list[str]:
    """Drop property-existence constraints (``REQUIRE ... IS NOT NULL``), which Neo4j Community rejects.

    Unique constraints and indexes are kept, so the rest of a schema test still runs on Community.
    """
    return [stmt for stmt in statements if "IS NOT NULL" not in stmt.upper()]
