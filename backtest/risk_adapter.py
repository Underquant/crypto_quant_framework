"""Risk-gate wiring for the backtest engine -- the same risk contract execution/ and
the web dashboard use, not a parallel backtest-only risk engine.

``risk/dashboard_risk_gate.py``'s own docstring already states the project's
requirement plainly: strategy and risk-check interfaces must be shared across
backtest/paper/live, not reimplemented per runtime. ``execution/risk_gate.py``
provides ``RiskApprover`` (async, keyed to a live SQLite connection) for the real
executor; this module provides the synchronous analogue for the backtest loop, which
has no exchange connection and no shared SQLite config table to poll -- but both
wrap the exact same :class:`risk.dashboard_risk_gate.DashboardRiskGate` /
:class:`~risk.dashboard_risk_gate.PlannedOrder` /
:class:`~risk.interfaces.RiskCheckResult` types, so a limit (or a kill switch) means
the same thing and produces the same shape of answer in both runtimes.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from core.order import Order
from risk.dashboard_risk_gate import (
    DashboardRiskGate,
    DashboardRiskLimits,
    DashboardRiskState,
    PlannedOrder,
)
from risk.interfaces import RiskCheckResult


@dataclass
class BacktestRiskApprover:
    """Approves or rejects one simulated order before the backtest engine fills it.

    ``limits``/``state`` are plain in-memory dataclasses here (no SQLite, no shared
    config table) -- a backtest run is a single-process, single-run computation with
    no other writer that could change limits mid-run, so the "reload fresh on every
    call" discipline ``execution.risk_gate.DashboardRiskGateApprover`` needs (to stay
    in sync with the dashboard and the kill switch) has no equivalent requirement
    here. ``state.realized_pnl_today``/``state.unrealized_pnl_today`` should be kept
    updated by the engine as the run progresses (see
    ``backtest/engine.py``'s ``_sync_risk_state``) so the daily-loss-limit check is
    evaluated against the backtest's own simulated PnL, not left at zero for the whole
    run.
    """

    exchange: str
    limits: DashboardRiskLimits = field(default_factory=DashboardRiskLimits)
    state: DashboardRiskState = field(default_factory=DashboardRiskState)

    def approve(self, order: Order, *, reference_price: Decimal) -> RiskCheckResult:
        gate = DashboardRiskGate(limits=self.limits, state=self.state)
        planned = PlannedOrder(
            exchange=self.exchange,
            symbol_canonical=order.symbol.canonical,
            side=order.side.value,
            quantity=order.quantity,
            reference_price=reference_price,
        )
        return gate.evaluate_rebalance([planned])

    def sync_daily_pnl(self, *, realized_pnl_today: Decimal, unrealized_pnl_today: Decimal) -> None:
        self.state.realized_pnl_today = realized_pnl_today
        self.state.unrealized_pnl_today = unrealized_pnl_today
