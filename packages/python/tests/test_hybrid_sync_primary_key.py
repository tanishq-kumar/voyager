"""HybridSession.sync_table_to_graph resolves Field(primary_key=True) without an id field."""

from __future__ import annotations

import pytest
from voyager_ogm import Field, HybridSession, Mapped, MockBridge, Node, Session, node
from voyager_ogm.models import reset_alias_counters

pytest.importorskip("sqlalchemy")

from sqlalchemy import Column, Integer, String, create_engine, select
from sqlalchemy.orm import DeclarativeBase, sessionmaker


@node("ZzHybridKeyAccount")
class HybridKeyAccount(Node):
    display_name: Mapped[str] = Field()
    account_code: Mapped[str] = Field(primary_key=True)


class Base(DeclarativeBase):
    pass


class RelAccount(Base):
    __tablename__ = "zz_hybrid_key_accounts"

    row_id = Column(Integer, primary_key=True, autoincrement=True)
    account_code = Column(String(32), nullable=False)
    display_name = Column(String(64), nullable=False)


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def test_sync_table_to_graph_uses_declared_primary_key() -> None:
    """The model's primary key, not the first declared field, is the MERGE key."""
    engine = create_engine("sqlite:///:memory:")
    Base.metadata.create_all(engine)
    with sessionmaker(bind=engine)() as sa_session:
        sa_session.add_all(
            [
                RelAccount(account_code="A1", display_name="Ada"),
                RelAccount(account_code="A2", display_name="Grace"),
            ]
        )
        sa_session.commit()

        bridge = MockBridge()
        graph_session = Session(bridge=bridge, dialect="cypher")
        hybrid = HybridSession(sa_session, graph_session)
        count = hybrid.sync_table_to_graph(
            select(RelAccount.account_code, RelAccount.display_name),
            node_model=HybridKeyAccount,
        )

        assert count == 2
        statement, params = bridge.executed_queries[-1]
        assert (
            "MERGE (_zzhybridkeyaccount_0:ZzHybridKeyAccount {account_code: row.account_code})"
            in statement
        )
        assert "ON MATCH SET _zzhybridkeyaccount_0.display_name = row.display_name" in statement
        assert params["batch"] == [
            {"account_code": "A1", "display_name": "Ada"},
            {"account_code": "A2", "display_name": "Grace"},
        ]
