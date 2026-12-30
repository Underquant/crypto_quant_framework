"""Pluggable risk-approval hook that the executor calls before submitting any order.

Originally (see this module's git history / ``risk/dashboard_risk_gate.py``'s own
docstring) the only concrete approver available was
:class:`DashboardRiskGateApprover`, which only re-runs the web dashboard's narrow
rebalance checks (kill switch, per-order/total notional, daily loss limit) -- nothing
about position size, leverage, market-data staleness, or perpetual margin/liquidation/
funding. A strategy wired directly to :class:`~execution.order_executor
.SqliteOrderExecutor` (never going through the dashboard) only ever got whatever those
checks cover.

This module now also provides :class:`GeneralRiskGateApprover` (adapts
``risk.general_risk_gate.GeneralRiskGate`` -- the full, composable chain -- to the
executor's one-order-at-a-time ``approve()`` call) and :class:`CompositeRiskApprover`
(runs several approvers in sequence, first rejection wins), plus
:func:`default_combined_approver`, which is now the recommended construction for any
real ``SqliteOrderExecutor`` instance: it runs the general chain *and* the dashboard's
own checks, so neither path's rules are weaker than the other's, and the shared kill
switch (``execution.kill_switch`` / the ``dashboard_risk_limits.trading_halted`` config
key) genuinely blocks both. ``web_dashboard/backend/rebalance_service.py`` and
``observability/diagnostics.py`` have been updated to use it instead of
``DashboardRiskGateApprover`` alone.
"""
from __future__ import annotations

import sqlite3
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from decimal import Decimal

from core.contract import ContractSpec
from core.order import Order
from core.position import Position
from core.timestamp import Timestamp
from execution import kill_switch as execution_kill_switch
from execution import storage as execution_storage
from risk.dashboard_risk_gate import (
    DashboardRiskGate,
    PlannedOrder,
    dashboard_risk_limits_from_config,
    dashboard_risk_state_from_config,
)
from risk.general_risk_gate import GeneralRiskGate, general_risk_limits_from_config
from risk.interfaces import OrderRiskContext, RiskCheckResult

_LIMITS_KEY = "dashboard_risk_limits"
_STATE_KEY = "dashboard_risk_state"
_GENERAL_LIMITS_KEY = "general_risk_limits"


@dataclass
class RiskApprovalContext:
    """Optional extra account/market context a caller of
    :meth:`RiskApprover.approve` can supply to enable the full general risk-check
    chain (position/leverage/staleness/margin/liquidation/funding -- see
    ``risk/general_risk_gate.py``) beyond what ``reference_price`` alone covers.

    Every field defaults to ``None``/empty/zero so existing call sites that only ever
    passed ``reference_price`` keep compiling and running unchanged -- they simply get
    whichever rules can still run without this data; rules whose data is missing fail
    CLOSED (reject), per ``risk/README.md``, rather than silently skipping themselves.
    """

    contract_spec: ContractSpec | None = None
    requested_leverage: Decimal | None = None
    position_before: Position | None = None
    positions_by_symbol: dict[str, Position] = field(default_factory=dict)
    """As of ``execution/position_aggregator.py``'s integration into
    ``execution.order_executor.SqliteOrderExecutor.execute()``, whatever is set here
    by a caller is OVERWRITTEN before the risk approver ever sees it -- ``execute()``
    always queries the true, freshly-aggregated, account-wide merged position via
    ``execution.position_aggregator.aggregate_account_positions`` instead. Left on this
    dataclass (rather than removed) only because ``RiskApprover.approve()`` is a public
    seam other callers besides ``SqliteOrderExecutor`` could use directly; such a caller
    is still responsible for populating this field itself. See
    ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a72.3/\u00a75 for the gap this closes.
    """
    reference_prices_by_symbol: dict[str, Decimal] = field(default_factory=dict)
    market_data_timestamp: Timestamp | None = None
    mark_price: Decimal | None = None
    funding_rate: Decimal | None = None
    margin_ratio: Decimal | None = None
    realized_pnl_today: Decimal = Decimal("0")
    unrealized_pnl_today: Decimal = Decimal("0")

    strategy_instance_id: str | None = None
    """Which registered :class:`strategy.allocation.StrategyInstance` this order
    belongs to (see ``strategy/MULTI_STRATEGY_DESIGN.md``). ``None`` keeps the exact
    pre-multi-strategy behavior: no per-instance attribution, no per-instance
    sub-limit check, and no ``strategy_instance_id`` recorded against the persisted
    order/trade rows -- every existing single-strategy call site that never sets this
    field keeps behaving exactly as it did before this field existed."""

    strategy_allocated_notional: Decimal | None = None
    """This instance's own notional capital allocation -- forwarded verbatim to
    ``risk.general_risk_gate.StrategyAllocationLimitRule``."""

    strategy_positions_by_symbol: dict[str, Position] = field(default_factory=dict)
    """This instance's OWN positions only (never the account-wide merged view -- see
    ``risk.interfaces.OrderRiskContext.strategy_positions_by_symbol``'s docstring)."""


class RiskApprover(ABC):
    """Approves or rejects one order before it is submitted to an exchange.

    Takes the open SQLite connection the executor is already using for this call so an
    implementation can read fresh risk state (in particular the shared kill switch) on
    every call instead of trusting an in-memory snapshot captured at construction time,
    which could go stale the moment anyone else (a reconciliation pass, an operator)
    changes it. ``context`` carries the optional extra data described by
    :class:`RiskApprovalContext`; implementations that don't need it may ignore it.
    """

    @abstractmethod
    def approve(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        reference_price: Decimal | None = None,
        context: RiskApprovalContext | None = None,
    ) -> RiskCheckResult:
        raise NotImplementedError


@dataclass
class AlwaysApprove(RiskApprover):
    """Unconditional approval.

    Test-only -- see module docstring. ``SqliteOrderExecutor`` requires an explicit
    ``risk_approver=`` constructor argument precisely so a caller cannot silently skip
    this step by relying on an implicit "approve everything" default; this class exists
    so tests that are not exercising risk behavior can opt into that explicitly and
    visibly instead.
    """

    def approve(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        reference_price: Decimal | None = None,
        context: RiskApprovalContext | None = None,
    ) -> RiskCheckResult:
        return RiskCheckResult(passed=True, reason=None)


@dataclass
class DashboardRiskGateApprover(RiskApprover):
    """Adapts ``risk.dashboard_risk_gate.DashboardRiskGate`` (designed around a batch of
    ``PlannedOrder``\\ s for a rebalance preview) to the executor's one-order-at-a-time
    ``approve()`` call, by wrapping the single order in a one-element batch, and reloads
    the gate's limits/state fresh from the shared ``config`` table on every call (see
    ``execution/kill_switch.py`` for why that freshness matters).

    Narrow by design (see module docstring) -- combine with :class:`GeneralRiskGateApprover`
    via :class:`CompositeRiskApprover` (or use :func:`default_combined_approver`) to also
    get position/leverage/staleness/perpetual checks.
    """

    exchange: str

    def approve(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        reference_price: Decimal | None = None,
        context: RiskApprovalContext | None = None,
    ) -> RiskCheckResult:
        gate = self._load_gate(conn)
        if reference_price is None:
            return RiskCheckResult(
                passed=False,
                reason=(
                    "risk check requires reference_price to estimate notional; "
                    "none was supplied for this order"
                ),
            )
        planned = PlannedOrder(
            exchange=self.exchange,
            symbol_canonical=order.symbol.canonical,
            side=order.side.value,
            quantity=order.quantity,
            reference_price=reference_price,
        )
        return gate.evaluate_rebalance([planned])

    @staticmethod
    def _load_gate(conn: sqlite3.Connection) -> DashboardRiskGate:
        limits = dashboard_risk_limits_from_config(execution_storage.get_config(conn, _LIMITS_KEY))
        state = dashboard_risk_state_from_config(execution_storage.get_config(conn, _STATE_KEY))
        return DashboardRiskGate(limits=limits, state=state)


@dataclass
class GeneralRiskGateApprover(RiskApprover):
    """Adapts ``risk.general_risk_gate.GeneralRiskGate`` (the full composable chain --
    position/leverage/order-size caps, market-data staleness, daily loss, and
    perpetual margin/liquidation/funding checks) to the executor's ``approve()`` call.

    Reloads ``GeneralRiskLimits`` fresh from the shared ``config`` table (key
    ``"general_risk_limits"``) on every call, and reads the shared kill switch via
    ``execution.kill_switch.is_halted`` -- the exact same boolean
    ``DashboardRiskGateApprover``/the dashboard's own UI see, so a halt flipped by
    either side is visible to both on the very next call.
    """

    exchange: str

    def approve(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        reference_price: Decimal | None = None,
        context: RiskApprovalContext | None = None,
    ) -> RiskCheckResult:
        extra = context or RiskApprovalContext()
        halted = execution_kill_switch.is_halted(conn)
        limits = general_risk_limits_from_config(execution_storage.get_config(conn, _GENERAL_LIMITS_KEY))
        gate = GeneralRiskGate(limits=limits)

        risk_context = OrderRiskContext(
            order=order,
            reference_price=reference_price,
            mark_price=extra.mark_price,
            contract_spec=extra.contract_spec,
            requested_leverage=extra.requested_leverage,
            position_before=extra.position_before,
            positions_by_symbol=extra.positions_by_symbol,
            reference_prices_by_symbol=extra.reference_prices_by_symbol,
            market_data_timestamp=extra.market_data_timestamp,
            funding_rate=extra.funding_rate,
            margin_ratio=extra.margin_ratio,
            realized_pnl_today=extra.realized_pnl_today,
            unrealized_pnl_today=extra.unrealized_pnl_today,
            trading_halted=halted,
            strategy_instance_id=extra.strategy_instance_id,
            strategy_allocated_notional=extra.strategy_allocated_notional,
            strategy_positions_by_symbol=extra.strategy_positions_by_symbol,
        )
        return gate.evaluate_order(risk_context)


@dataclass
class CompositeRiskApprover(RiskApprover):
    """Runs several approvers in sequence; the first rejection wins. All approvers see
    the same ``context``/``reference_price``, and each reloads its own fresh state from
    ``conn`` (none of them cache anything from construction time)."""

    approvers: list[RiskApprover]

    def approve(
        self,
        conn: sqlite3.Connection,
        order: Order,
        *,
        reference_price: Decimal | None = None,
        context: RiskApprovalContext | None = None,
    ) -> RiskCheckResult:
        for approver in self.approvers:
            result = approver.approve(conn, order, reference_price=reference_price, context=context)
            if not result.passed:
                return result
        return RiskCheckResult(passed=True, reason=None)


def default_combined_approver(exchange: str) -> RiskApprover:
    """The recommended risk approver for a real ``SqliteOrderExecutor``: runs the full
    general risk-check chain AND the dashboard's own narrow checks, so an order routed
    directly through the executor (bypassing the dashboard) is held to at least the
    same bar as one routed through the dashboard, and vice versa -- neither path is
    the "weak" one. See module docstring.
    """
    return CompositeRiskApprover(
        [GeneralRiskGateApprover(exchange=exchange), DashboardRiskGateApprover(exchange=exchange)]
    )
