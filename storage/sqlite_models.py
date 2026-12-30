"""SQLAlchemy models for the SQLite operational store: orders, trades, account snapshots, config.

This is the transactional/operational store (current order book state,
fill history, periodic account snapshots, adapter configuration) — it is
deliberately separate from the Parquet/DuckDB analytical store, which
holds high-volume market data. Alembic migrations for this schema live
in ``storage/alembic/``.
"""
from __future__ import annotations

from sqlalchemy import JSON, BigInteger, Boolean, Numeric, String, UniqueConstraint
from sqlalchemy.orm import DeclarativeBase, Mapped, mapped_column


class Base(DeclarativeBase):
    pass


class OrderRecord(Base):
    """Durable record of an order, mirroring core.order.Order for persistence."""

    __tablename__ = "orders"

    id: Mapped[int] = mapped_column(primary_key=True, autoincrement=True)
    client_order_id: Mapped[str] = mapped_column(String(64), unique=True, nullable=False, index=True)
    exchange_order_id: Mapped[str | None] = mapped_column(String(64), nullable=True, index=True)
    exchange: Mapped[str] = mapped_column(String(32), nullable=False)
    symbol_canonical: Mapped[str] = mapped_column(String(128), nullable=False, index=True)
    side: Mapped[str] = mapped_column(String(8), nullable=False)
    order_type: Mapped[str] = mapped_column(String(16), nullable=False)
    status: Mapped[str] = mapped_column(String(24), nullable=False, index=True)
    quantity: Mapped[str] = mapped_column(Numeric(38, 18), nullable=False)
    price: Mapped[str | None] = mapped_column(Numeric(38, 18), nullable=True)
    filled_quantity: Mapped[str] = mapped_column(Numeric(38, 18), nullable=False, default="0")
    average_fill_price: Mapped[str | None] = mapped_column(Numeric(38, 18), nullable=True)
    reduce_only: Mapped[bool] = mapped_column(Boolean, nullable=False, default=False)
    created_at_ms: Mapped[int] = mapped_column(BigInteger, nullable=False)
    updated_at_ms: Mapped[int] = mapped_column(BigInteger, nullable=False)
    rejection_reason: Mapped[str | None] = mapped_column(String(256), nullable=True)


class TradeRecord(Base):
    """Durable record of one fill."""

    __tablename__ = "trades"

    id: Mapped[int] = mapped_column(primary_key=True, autoincrement=True)
    trade_id: Mapped[str] = mapped_column(String(64), unique=True, nullable=False, index=True)
    client_order_id: Mapped[str] = mapped_column(String(64), nullable=False, index=True)
    exchange_order_id: Mapped[str | None] = mapped_column(String(64), nullable=True)
    exchange: Mapped[str] = mapped_column(String(32), nullable=False)
    symbol_canonical: Mapped[str] = mapped_column(String(128), nullable=False, index=True)
    side: Mapped[str] = mapped_column(String(8), nullable=False)
    price: Mapped[str] = mapped_column(Numeric(38, 18), nullable=False)
    quantity: Mapped[str] = mapped_column(Numeric(38, 18), nullable=False)
    fee: Mapped[str] = mapped_column(Numeric(38, 18), nullable=False)
    fee_asset: Mapped[str] = mapped_column(String(16), nullable=False)
    is_maker: Mapped[bool] = mapped_column(Boolean, nullable=False)
    timestamp_ms: Mapped[int] = mapped_column(BigInteger, nullable=False, index=True)


class AccountSnapshotRecord(Base):
    """Periodic snapshot of balances/positions for a given exchange account, as JSON payloads."""

    __tablename__ = "account_snapshots"
    __table_args__ = (UniqueConstraint("exchange", "snapshot_at_ms", name="uq_account_snapshot_time"),)

    id: Mapped[int] = mapped_column(primary_key=True, autoincrement=True)
    exchange: Mapped[str] = mapped_column(String(32), nullable=False, index=True)
    snapshot_at_ms: Mapped[int] = mapped_column(BigInteger, nullable=False)
    balances_json: Mapped[dict] = mapped_column(JSON, nullable=False)
    positions_json: Mapped[dict] = mapped_column(JSON, nullable=False)


class ConfigRecord(Base):
    """Generic key/value configuration store (adapter settings, feature flags, etc.)."""

    __tablename__ = "config"

    key: Mapped[str] = mapped_column(String(128), primary_key=True)
    value_json: Mapped[dict] = mapped_column(JSON, nullable=False)


class WebDashboardAuditLogRecord(Base):
    """Append-only audit trail for every write the web dashboard (``web_dashboard/``) performs.

    One row per step of a write operation, not one row per operation --
    ``request_id`` groups the steps of a single rebalance/param-change
    together (request -> risk check -> execution), per the product
    requirement that "请求发起、风控审批结果、订单提交结果" are each
    individually recorded. Rows are never updated or deleted by the
    dashboard; this table is write-once/read-many by design so it stays a
    trustworthy record even if application code has a bug elsewhere.
    """

    __tablename__ = "web_dashboard_audit_log"

    id: Mapped[int] = mapped_column(primary_key=True, autoincrement=True)
    timestamp_ms: Mapped[int] = mapped_column(BigInteger, nullable=False, index=True)
    request_id: Mapped[str] = mapped_column(String(64), nullable=False, index=True)
    actor: Mapped[str] = mapped_column(String(128), nullable=False)
    """Operator identity. In this skeleton, a caller-supplied label (no auth system exists yet) --
    see web_dashboard/README.md "已知限制"."""

    action_type: Mapped[str] = mapped_column(String(32), nullable=False, index=True)
    """One of: rebalance_preview, rebalance_confirm, params_preview, params_confirm."""

    step: Mapped[str] = mapped_column(String(32), nullable=False)
    """One of: request, risk_check, execution."""

    request_json: Mapped[dict] = mapped_column(JSON, nullable=False)
    risk_result_json: Mapped[dict | None] = mapped_column(JSON, nullable=True)
    execution_result_json: Mapped[dict | None] = mapped_column(JSON, nullable=True)
