"""Shared lexical cases for the PostgreSQL multi-statement guard.

Both the bridge's read-only guard tests and the shared-lexer tests parametrize
over these pairs, so a case added for one path is exercised by the other.
"""

from __future__ import annotations

# (statement, expected) pairs with the server's default
# ``standard_conforming_strings = on``.
MULTI_STATEMENT_CASES: list[tuple[str, bool]] = [
    ("SELECT 1", False),
    ("SELECT ';' AS s", False),
    ("SELECT $$a; b$$ AS s", False),
    ("SELECT $tag$a; b$tag$ AS s", False),
    ("SELECT $é$ a;b $é$ AS s", False),
    ('SELECT "a;b" FROM t', False),
    ("SELECT 1 /* ; */", False),
    ("SELECT 1 -- ;", False),
    ("SELECT 1;", False),
    ("SELECT 1; -- trailing comment", False),
    ("SELECT 1; SELECT 2", True),
    ("COMMIT; INSERT INTO t VALUES (1)", True),
    ("COMMIT; SET default_transaction_read_only = off; INSERT INTO t VALUES (1)", True),
    # Standard-conforming strings: backslash is ordinary outside E'...'.
    (r"SELECT '\'; INSERT INTO t VALUES (1); --'", True),
    (r"SELECT E'\''; INSERT INTO t VALUES (1); --'", True),
    (r"SELECT e'\''; SELECT 2", True),
    (r"SELECT E'\'' AS s", False),
    (r"SELECT '\' AS s", False),
    (r"SELECT somee'\'; INSERT INTO t VALUES (1); --'", True),
    (r"SELECT namee FROM t WHERE name = 'x; y'", False),
    (r"SELECT U&'\0041;0042' AS s", False),
    (r"SELECT U&'\'; INSERT INTO t VALUES (1); --'", True),
    (r'SELECT "a\"; INSERT INTO t VALUES (1); --"', True),
    (r"SELECT $tag$a; b$tag$ AS s", False),
    (r"SELECT $tag$a; b$tag$; SELECT 2", True),
    (r"SELECT 1 /* outer /* inner ; */ still outer ; */", False),
    (r"SELECT 1 /* outer /* inner ; */ still outer */; SELECT 2", True),
    ("SELECT 1;   \n\t-- only comments\n/* and a block */  \n", False),
    # PostgreSQL line comments end at CR as well as LF.
    ("SELECT 1; -- x\rCOMMIT; INSERT INTO t VALUES (1)", True),
    ("SELECT 1; -- x\r\nCOMMIT; INSERT INTO t VALUES (1)", True),
    ("SELECT 1; -- x\r", False),
    ("SELECT 1 -- x\rSELECT 2", False),
    ("SELECT 1 AS x$$; SELECT 2", True),
]

# (statement, expected) pairs with ``standard_conforming_strings = off``.
MULTI_STATEMENT_CASES_SCS_OFF: list[tuple[str, bool]] = [
    (r"SELECT '\'; INSERT INTO t VALUES (1); --'", False),
    (r"SELECT '\''; INSERT INTO t VALUES (1); --'", True),
    (r"SELECT 'a\';b' AS s", False),
    (r'SELECT "a\"; INSERT INTO t VALUES (1); --"', True),
    (r"SELECT E'\''; INSERT INTO t VALUES (1); --'", True),
]
