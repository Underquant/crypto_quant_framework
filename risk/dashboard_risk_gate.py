"""The first concrete risk-check implementation in this repository.

Every class in :mod:`risk.interfaces` was an abstract placeholder before
this file -- no real limit logic existed anywhere in ``risk/``. The web
dashboard's "半自动调仓" (semi-automatic rebalance) and "调策略参数"
features both have a hard, non-negotiable requirement: every write must
pass a risk check that can genuinely reject with a reason, not a decorative
call that always passes. This module provides that -- but it is
deliberately narrow in scope:

* It only guards the dashboard's own write paths
  (``web_dashboard/backend/rebalance_service.py`` and
  ``params_service.py``). It is NOT a general-purpose, always-on trading
  risk engine, is not wired into any live order loop, and must not be
  assumed to be the sole risk control for a real automated strategy.
* Limits are read from the existing SQLite ``config`` table
  (``storage.sqlite_models.ConfigRecord``, key ``"dashboard_risk_limits"``)
  so they are inspectable/editable the same way other configuration is,
  without inventing a new config mechanism.
* It reuses :class:`risk.interfaces.RiskCheckResult` as its result type
  (no new "is this allowed" shape is introduced) and the ``core.order.Order``
  /``core.position.Position`` models for its inputs.

See ``DELIVERY_NOTES.md`` and ``web_dashboard/README.md`` for the explicit
statement that this is reviewed-by-construction logic, not something that
has processed real exchange risk events.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from core.order import Order
from core.position import Position
from risk.interfaces import RiskCheckResult, breaches_daily_loss, exceeds_limit


@dataclass
class DashboardRiskLimits:
    """Threshold configuration for :class:`DashboardRiskGate`.

    All fields have conservative (small/zero) defaults so an operator must
    explicitly raise them, rather than the dashboard defaulting open.
    """

    max_order_notional: Decimal = Decimal("2000")
    """Reject a single preview order whose |quantity * reference_price| exceeds this."""

    max_total_rebalance_notional: Decimal = Decimal("10000")
    """Reject a rebalance preview whose summed absolute notional across all orders exceeds this."""

    daily_loss_limit: Decimal = Decimal("1000")
    """If realized+unrealized PnL today is <= -daily_loss_limit, reject all new rebalance orders."""

    trading_halted: bool = False
    """Manual kill switch: when true, every dashboard write is rejected regardless of other checks."""

    max_orders_per_rebalance: int = 20
    """Sanity cap on the number of orders a single rebalance preview may contain."""


@dataclass
class DashboardRiskState:
    """The mutable, observable side of risk status (what the read-only risk panel shows)."""

    realized_pnl_today: Decimal = Decimal("0")
    unrealized_pnl_today: Decimal = Decimal("0")
    last_rejection_reason: str | None = None
    last_rejection_at_ms: int | None = None
    rejection_count_today: int = 0


@dataclass
class PlannedOrder:
    """One order a rebalance preview intends to submit, with the reference price used to size it.

    Deliberately not reusing ``core.order.Order`` here: an ``Order`` models
    a *submitted* order (it carries ``client_order_id``, ``status``, fill
    state ...), none of which exists yet at preview time. ``PlannedOrder``
    is the minimal shape needed before an ``Order`` can be constructed --
    the rebalance service converts each ``PlannedOrder`` into a real
    ``core.order.Order`` only at confirm time.
    """

    exchange: str
    symbol_canonical: str
    side: str
    quantity: Decimal
    reference_price: Decimal

    @property
    def estimated_notional(self) -> Decimal:
        return abs(self.quantity) * self.reference_price


@dataclass
class DashboardRiskGate:
    """Composes the dashboard's risk checks into one pass/fail decision with a human-readable reason."""

    limits: DashboardRiskLimits = field(default_factory=DashboardRiskLimits)
    state: DashboardRiskState = field(default_factory=DashboardRiskState)

    def evaluate_rebalance(self, planned_orders: list[PlannedOrder]) -> RiskCheckResult:
        if self.limits.trading_halted:
            return RiskCheckResult(passed=False, reason="风控：交易已被人工暂停（kill switch 已启用），拒绝本次调仓。")

        combined_pnl = self.state.realized_pnl_today + self.state.unrealized_pnl_today
        if breaches_daily_loss(combined_pnl, self.limits.daily_loss_limit):
            return RiskCheckResult(
                passed=False,
                reason=(
                    f"风控：当日盈亏 {combined_pnl} 已触及/超过日内最大亏损限额 "
                    f"-{self.limits.daily_loss_limit}，拒绝新的调仓请求。"
                ),
            )

        if not planned_orders:
            return RiskCheckResult(passed=False, reason="风控：本次调仓没有产生任何订单，无需提交（当前持仓已与目标一致）。")

        if len(planned_orders) > self.limits.max_orders_per_rebalance:
            return RiskCheckResult(
                passed=False,
                reason=(
                    f"风控：本次调仓包含 {len(planned_orders)} 笔订单，超过单次调仓订单数量上限 "
                    f"{self.limits.max_orders_per_rebalance}。"
                ),
            )

        total_notional = Decimal("0")
        for planned in planned_orders:
            notional = planned.estimated_notional
            if exceeds_limit(notional, self.limits.max_order_notional):
                return RiskCheckResult(
                    passed=False,
                    reason=(
                        f"风控：{planned.exchange}/{planned.symbol_canonical} 单笔预估名义金额 "
                        f"{notional} 超过单笔订单上限 {self.limits.max_order_notional}。"
                    ),
                )
            total_notional += notional

        if exceeds_limit(total_notional, self.limits.max_total_rebalance_notional):
            return RiskCheckResult(
                passed=False,
                reason=(
                    f"风控：本次调仓合计预估名义金额 {total_notional} 超过单次调仓总额上限 "
                    f"{self.limits.max_total_rebalance_notional}。"
                ),
            )

        return RiskCheckResult(passed=True, reason=None)

    def evaluate_param_change(self, strategy_name: str, new_params: dict) -> RiskCheckResult:
        """Params changes are gated by the same kill switch, nothing else.

        Per-parameter bound validation (min/max from ``StrategyParamSpec``)
        happens in ``web_dashboard/backend/params_service.py`` *before* this
        is even called -- this check only covers whether changing parameters
        is allowed *at all* right now (e.g. during an active halt an
        operator should not be able to quietly widen risk by raising a
        strategy's position-size parameter either).
        """
        if self.limits.trading_halted:
            return RiskCheckResult(
                passed=False,
                reason=f"风控：交易已被人工暂停（kill switch 已启用），拒绝修改策略 {strategy_name!r} 的参数。",
            )
        return RiskCheckResult(passed=True, reason=None)

    def record_rejection(self, reason: str, at_ms: int) -> None:
        self.state.last_rejection_reason = reason
        self.state.last_rejection_at_ms = at_ms
        self.state.rejection_count_today += 1


def diff_positions_to_orders(
    exchange: str,
    current_positions: dict[str, Position],
    target_quantities: dict[str, Decimal],
    reference_prices: dict[str, Decimal],
    *,
    min_notional_to_act: Decimal = Decimal("1"),
) -> list[PlannedOrder]:
    """Compute the orders needed to move from current positions to target quantities.

    ``current_positions`` and ``target_quantities``/``reference_prices`` are
    keyed by ``Symbol.canonical``. Returns one :class:`PlannedOrder` per
    symbol whose |target - current| * reference_price exceeds
    ``min_notional_to_act`` (dust differences are skipped, not rounded up
    into a tiny forced order).
    """
    planned: list[PlannedOrder] = []
    symbols = set(current_positions) | set(target_quantities)
    for symbol_canonical in sorted(symbols):
        current_qty = current_positions[symbol_canonical].quantity if symbol_canonical in current_positions else Decimal("0")
        target_qty = target_quantities.get(symbol_canonical, Decimal("0"))
        price = reference_prices.get(symbol_canonical)
        delta = target_qty - current_qty
        if price is None or delta == 0:
            continue
        if abs(delta) * price < min_notional_to_act:
            continue
        side = "BUY" if delta > 0 else "SELL"
        planned.append(
            PlannedOrder(
                exchange=exchange,
                symbol_canonical=symbol_canonical,
                side=side,
                quantity=abs(delta),
                reference_price=price,
            )
        )
    return planned


# ---------------------------------------------------------------------------
# Shared (de)serialization between DashboardRiskLimits/DashboardRiskState and the
# plain-dict JSON shape stored under the "dashboard_risk_limits"/"dashboard_risk_state"
# config keys.
#
# Why these live here and not only in web_dashboard/backend/risk_service.py: the
# execution layer (execution/risk_gate.py) also needs to load/save the *same* risk
# state from the *same* SQLite config table -- in particular the shared kill switch
# (`trading_halted`) that execution/kill_switch.py flips after a reconciliation
# discrepancy must be visible to the dashboard's own risk gate on the very next
# request, and vice versa. Factoring the dict<->dataclass mapping here (risk/, which
# neither web_dashboard nor execution needs to avoid importing) lets both call sites
# use one definition of "what these JSON keys mean" instead of maintaining two
# independent copies that could silently drift apart. Neither this module nor these
# functions touch sqlite3 directly -- callers pass in/receive plain dicts already
# read from/to be written to whatever config store they use
# (`web_dashboard/backend/db.get_config/set_config` or `execution/storage.py`'s
# equivalents, which read/write the exact same table).
# ---------------------------------------------------------------------------


def dashboard_risk_limits_from_config(saved: dict | None) -> DashboardRiskLimits:
    """Rebuild a :class:`DashboardRiskLimits` from the JSON dict stored under the
    ``"dashboard_risk_limits"`` config key (or defaults, if ``saved`` is falsy)."""
    limits = DashboardRiskLimits()
    if saved:
        for field_name in ("max_order_notional", "max_total_rebalance_notional", "daily_loss_limit"):
            if field_name in saved:
                setattr(limits, field_name, Decimal(str(saved[field_name])))
        if "max_orders_per_rebalance" in saved:
            limits.max_orders_per_rebalance = int(saved["max_orders_per_rebalance"])
        if "trading_halted" in saved:
            limits.trading_halted = bool(saved["trading_halted"])
    return limits


def dashboard_risk_state_from_config(saved: dict | None) -> DashboardRiskState:
    """Rebuild a :class:`DashboardRiskState` from the JSON dict stored under the
    ``"dashboard_risk_state"`` config key (or defaults, if ``saved`` is falsy)."""
    state = DashboardRiskState()
    if saved:
        state.realized_pnl_today = Decimal(str(saved.get("realized_pnl_today", "0")))
        state.unrealized_pnl_today = Decimal(str(saved.get("unrealized_pnl_today", "0")))
        state.last_rejection_reason = saved.get("last_rejection_reason")
        state.last_rejection_at_ms = saved.get("last_rejection_at_ms")
        state.rejection_count_today = int(saved.get("rejection_count_today", 0))
    return state


def dashboard_risk_state_to_config(state: DashboardRiskState) -> dict:
    """The inverse of :func:`dashboard_risk_state_from_config` -- the dict to persist
    back under the ``"dashboard_risk_state"`` config key."""
    return {
        "realized_pnl_today": str(state.realized_pnl_today),
        "unrealized_pnl_today": str(state.unrealized_pnl_today),
        "last_rejection_reason": state.last_rejection_reason,
        "last_rejection_at_ms": state.last_rejection_at_ms,
        "rejection_count_today": state.rejection_count_today,
    }
