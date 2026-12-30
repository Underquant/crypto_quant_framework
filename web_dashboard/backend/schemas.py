"""Pydantic request/response schemas for the dashboard API.

These are wire-format (JSON in/out) shapes only -- every field here is a
plain, JSON-safe re-expression of fields already defined on
``core.order.Order`` / ``core.position.Position`` / ``core.balance.Balance``
/ ``strategy.interfaces.StrategyParamSpec`` / ``risk.interfaces.RiskCheckResult``.
This file does not invent a parallel domain model: it exists because an
HTTP API needs JSON-serializable types (``Decimal``/``Enum`` need explicit
handling) and because request validation (required fields, basic type
checks) has to live somewhere -- every value placed into one of these
schemas is read from, or will be converted into, the corresponding `core`/
`strategy`/`risk` object before any business logic runs.
"""
from __future__ import annotations

from typing import Any, Literal

from pydantic import BaseModel, Field


class PositionOut(BaseModel):
    exchange: str
    symbol_canonical: str
    side: str
    quantity: str
    entry_price: str
    unrealized_pnl: str
    realized_pnl: str


class BalanceOut(BaseModel):
    asset: str
    free: str
    locked: str
    total: str


class OrderOut(BaseModel):
    client_order_id: str
    exchange_order_id: str | None
    exchange: str
    symbol_canonical: str
    side: str
    order_type: str
    status: str
    quantity: str
    price: str | None
    filled_quantity: str
    average_fill_price: str | None
    created_at_ms: int
    updated_at_ms: int
    rejection_reason: str | None


class TradeOut(BaseModel):
    trade_id: str
    client_order_id: str
    exchange: str
    symbol_canonical: str
    side: str
    price: str
    quantity: str
    fee: str
    fee_asset: str
    is_maker: bool
    timestamp_ms: int


class EquityPointOut(BaseModel):
    snapshot_at_ms: int
    exchange: str
    equity: str
    """Approximate total account value at this snapshot; see
    web_dashboard/README.md "已知限制" for exactly how this is computed and
    what it ignores (cross-asset pricing, funding, fees)."""
    positions_value: str | None = None
    unrealized_pnl: str | None = None
    position_count: int | None = None


class PerformanceOut(BaseModel):
    exchange: str
    points: list[EquityPointOut]
    note: str


class TargetVsActualRow(BaseModel):
    exchange: str
    symbol_canonical: str
    current_quantity: str
    target_quantity: str
    delta_quantity: str
    reference_price: str | None
    reference_price_source: str
    within_threshold: bool


class RiskStatusOut(BaseModel):
    trading_halted: bool
    realized_pnl_today: str
    unrealized_pnl_today: str
    daily_loss_limit: str
    last_rejection_reason: str | None
    last_rejection_at_ms: int | None
    rejection_count_today: int
    limits: dict[str, str | int | bool]


class StrategyParamOut(BaseModel):
    name: str
    value_type: str
    current_value: str
    default_value: str
    description: str
    min_value: str | None
    max_value: str | None


class StrategyParamsOut(BaseModel):
    strategy_name: str
    params: list[StrategyParamOut]


# --------------------------------------------------------------------
# Rebalance preview / confirm
# --------------------------------------------------------------------


class RebalancePreviewRequest(BaseModel):
    actor: str = Field(..., min_length=1, description="操作人标识（用户名/邮箱等），写入审计日志。")


class PlannedOrderOut(BaseModel):
    exchange: str
    symbol_canonical: str
    side: Literal["BUY", "SELL"]
    quantity: str
    reference_price: str
    estimated_notional: str


class RebalancePreviewResponse(BaseModel):
    request_id: str
    token: str
    expires_at_ms: int
    planned_orders: list[PlannedOrderOut]
    risk_result: dict[str, Any]
    """Risk evaluation run at preview time already, so the UI can show *why* a
    confirm would be rejected before the user even clicks confirm -- but
    confirm re-runs the same check against live state, never trusts this
    cached result (risk conditions, e.g. the daily loss limit, can change
    between preview and confirm)."""


class RebalanceConfirmRequest(BaseModel):
    request_id: str
    token: str
    actor: str = Field(..., min_length=1)


class RebalanceConfirmResponse(BaseModel):
    request_id: str
    accepted: bool
    risk_result: dict[str, Any]
    orders: list[OrderOut]
    error: str | None = None


# --------------------------------------------------------------------
# Strategy params preview / confirm
# --------------------------------------------------------------------


class ParamsPreviewRequest(BaseModel):
    actor: str = Field(..., min_length=1)
    new_values: dict[str, str] = Field(
        ..., description="参数名 -> 新值（字符串形式，后端按参数 schema 的 value_type 转换并校验范围）。"
    )


class ParamsPreviewResponse(BaseModel):
    request_id: str
    token: str
    expires_at_ms: int
    strategy_name: str
    changes: list[dict[str, Any]]
    risk_result: dict[str, Any]


class ParamsConfirmRequest(BaseModel):
    request_id: str
    token: str
    actor: str = Field(..., min_length=1)
    new_values: dict[str, str] = Field(..., description="与 preview 时提交的新参数值完全一致，用于重新核验 token 绑定的内容。")


class ParamsConfirmResponse(BaseModel):
    request_id: str
    accepted: bool
    risk_result: dict[str, Any]
    applied_params: dict[str, str] | None = None
    error: str | None = None


# --------------------------------------------------------------------
# Manual kill switch (stop / resume trading)
# --------------------------------------------------------------------


class KillSwitchRequest(BaseModel):
    halted: bool = Field(..., description="True \u4e3a\u505c\u6b62\u4ea4\u6613\uff0cFalse \u4e3a\u6062\u590d\u4ea4\u6613\u3002")
    actor: str = Field(..., min_length=1, description="\u64cd\u4f5c\u4eba\u6807\u8bc6\uff08\u7528\u6237\u540d/\u90ae\u7bb1\u7b49\uff09\uff0c\u5199\u5165\u5ba1\u8ba1\u65e5\u5fd7\u3002")
    reason: str | None = Field(None, description="\u53ef\u9009\uff1a\u4eba\u5de5\u586b\u5199\u7684\u505c\u6b62/\u6062\u590d\u539f\u56e0\uff0c\u8bb0\u5165\u5ba1\u8ba1\u65e5\u5fd7\u548c\u544a\u8b66\u6d88\u606f\u3002")


class KillSwitchResponse(BaseModel):
    trading_halted: bool
    actor: str
    reason: str | None = None


# --------------------------------------------------------------------
# Strategy-instance capital allocation: list + preview / confirm
# --------------------------------------------------------------------


class AllocationInstanceOut(BaseModel):
    instance_id: str
    strategy_name: str
    exchange: str
    symbols: list[str]
    params: dict[str, str]
    notional_allocation: str
    enabled: bool
    created_at_ms: int
    updated_at_ms: int
    pct_of_account_cap: str | None = None
    """Percentage of ``account_notional_cap`` this instance's allocation represents;
    ``None`` when the cap itself is unavailable (see allocation_service.py)."""


class AllocationListResponse(BaseModel):
    instances: list[AllocationInstanceOut]
    total_allocated: str
    """Sum of every *enabled* instance's allocation (disabled instances are listed
    but excluded from this total -- see allocation_service.py)."""
    account_notional_cap: str | None
    account_notional_cap_source: str


class AllocationPreviewRequest(BaseModel):
    actor: str = Field(..., min_length=1, description="\u64cd\u4f5c\u4eba\u6807\u8bc6\uff0c\u5199\u5165\u5ba1\u8ba1\u65e5\u5fd7\u3002")
    instance_id: str = Field(..., min_length=1, description="\u7b56\u7565\u5b9e\u4f8b\u6807\u8bc6\uff1b\u5df2\u5b58\u5728\u5219\u8c03\u6574\uff0c\u4e0d\u5b58\u5728\u5219\u65b0\u589e\u3002")
    notional_allocation: str = Field(..., description="\u672c\u6b21\u5e0c\u671b\u8bbe\u7f6e\u7684\u540d\u4e49\u8d44\u91d1\u989d\u5ea6\uff08\u5341\u8fdb\u5236\u5b57\u7b26\u4e32\uff09\u3002")
    strategy_name: str | None = Field(None, description="\u65b0\u589e\u5b9e\u4f8b\u5fc5\u586b\uff1b\u8c03\u6574\u5df2\u6709\u5b9e\u4f8b\u65f6\u53ef\u7701\u7565\uff08\u6cbf\u7528\u5df2\u4fdd\u5b58\u7684\u503c\uff09\u3002")
    exchange: str | None = Field(None, description="\u540c\u4e0a\u3002")
    symbols: list[str] | None = Field(None, description="\u540c\u4e0a\uff0ccanonical symbol \u5217\u8868\uff0c\u5982 mock:BTC/USDT:SPOT\u3002")
    params: dict[str, str] | None = None
    enabled: bool | None = None


class AllocationPreviewResponse(BaseModel):
    request_id: str
    token: str
    expires_at_ms: int
    is_new: bool
    instance_preview: dict[str, Any]
    risk_result: dict[str, Any]
    account_notional_cap: str | None
    account_notional_cap_source: str
    other_instances_total_allocated: str
    total_allocated_after: str


class AllocationConfirmRequest(BaseModel):
    request_id: str
    token: str
    actor: str = Field(..., min_length=1)
    instance_id: str = Field(..., min_length=1)
    notional_allocation: str
    strategy_name: str | None = None
    exchange: str | None = None
    symbols: list[str] | None = None
    params: dict[str, str] | None = None
    enabled: bool | None = None


class AllocationConfirmResponse(BaseModel):
    request_id: str
    accepted: bool
    risk_result: dict[str, Any]
    instance: dict[str, Any] | None = None
    error: str | None = None


# --------------------------------------------------------------------
# Automatic trading runner controls (execution/auto_trader.py)
# --------------------------------------------------------------------


class AutoTraderModeRequest(BaseModel):
    mode: Literal["AUTO", "APPROVAL", "PAUSED"]
    reason: str | None = None


class AutoTraderPlanPreviewRequest(BaseModel):
    plan_id: str = Field(..., min_length=1)


class AutoTraderPlanApproveRequest(BaseModel):
    plan_id: str = Field(..., min_length=1)
    token: str = Field(..., min_length=1)


class AutoTraderPlanRejectRequest(BaseModel):
    plan_id: str = Field(..., min_length=1)
    reason: str | None = None


class AutoTraderFlattenConfirmRequest(BaseModel):
    request_id: str = Field(..., min_length=1)
    token: str = Field(..., min_length=1)
