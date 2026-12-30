"""initial schema: orders, trades, account_snapshots, config

Revision ID: 0001
Revises:
Create Date: 2026-12-22
"""
from __future__ import annotations

from collections.abc import Sequence

import sqlalchemy as sa
from alembic import op

revision: str = "0001"
down_revision: str | None = None
branch_labels: Sequence[str] | str | None = None
depends_on: Sequence[str] | str | None = None


def upgrade() -> None:
    op.create_table(
        "orders",
        sa.Column("id", sa.Integer(), primary_key=True, autoincrement=True),
        sa.Column("client_order_id", sa.String(64), nullable=False, unique=True),
        sa.Column("exchange_order_id", sa.String(64), nullable=True),
        sa.Column("exchange", sa.String(32), nullable=False),
        sa.Column("symbol_canonical", sa.String(128), nullable=False),
        sa.Column("side", sa.String(8), nullable=False),
        sa.Column("order_type", sa.String(16), nullable=False),
        sa.Column("status", sa.String(24), nullable=False),
        sa.Column("quantity", sa.Numeric(38, 18), nullable=False),
        sa.Column("price", sa.Numeric(38, 18), nullable=True),
        sa.Column("filled_quantity", sa.Numeric(38, 18), nullable=False, server_default="0"),
        sa.Column("average_fill_price", sa.Numeric(38, 18), nullable=True),
        sa.Column("reduce_only", sa.Boolean(), nullable=False, server_default=sa.false()),
        sa.Column("created_at_ms", sa.BigInteger(), nullable=False),
        sa.Column("updated_at_ms", sa.BigInteger(), nullable=False),
        sa.Column("rejection_reason", sa.String(256), nullable=True),
    )
    op.create_index("ix_orders_exchange_order_id", "orders", ["exchange_order_id"])
    op.create_index("ix_orders_symbol_canonical", "orders", ["symbol_canonical"])
    op.create_index("ix_orders_status", "orders", ["status"])

    op.create_table(
        "trades",
        sa.Column("id", sa.Integer(), primary_key=True, autoincrement=True),
        sa.Column("trade_id", sa.String(64), nullable=False, unique=True),
        sa.Column("client_order_id", sa.String(64), nullable=False),
        sa.Column("exchange_order_id", sa.String(64), nullable=True),
        sa.Column("exchange", sa.String(32), nullable=False),
        sa.Column("symbol_canonical", sa.String(128), nullable=False),
        sa.Column("side", sa.String(8), nullable=False),
        sa.Column("price", sa.Numeric(38, 18), nullable=False),
        sa.Column("quantity", sa.Numeric(38, 18), nullable=False),
        sa.Column("fee", sa.Numeric(38, 18), nullable=False),
        sa.Column("fee_asset", sa.String(16), nullable=False),
        sa.Column("is_maker", sa.Boolean(), nullable=False),
        sa.Column("timestamp_ms", sa.BigInteger(), nullable=False),
    )
    op.create_index("ix_trades_client_order_id", "trades", ["client_order_id"])
    op.create_index("ix_trades_symbol_canonical", "trades", ["symbol_canonical"])
    op.create_index("ix_trades_timestamp_ms", "trades", ["timestamp_ms"])

    op.create_table(
        "account_snapshots",
        sa.Column("id", sa.Integer(), primary_key=True, autoincrement=True),
        sa.Column("exchange", sa.String(32), nullable=False),
        sa.Column("snapshot_at_ms", sa.BigInteger(), nullable=False),
        sa.Column("balances_json", sa.JSON(), nullable=False),
        sa.Column("positions_json", sa.JSON(), nullable=False),
        sa.UniqueConstraint("exchange", "snapshot_at_ms", name="uq_account_snapshot_time"),
    )
    op.create_index("ix_account_snapshots_exchange", "account_snapshots", ["exchange"])

    op.create_table(
        "config",
        sa.Column("key", sa.String(128), primary_key=True),
        sa.Column("value_json", sa.JSON(), nullable=False),
    )


def downgrade() -> None:
    op.drop_table("config")
    op.drop_table("account_snapshots")
    op.drop_table("trades")
    op.drop_table("orders")
