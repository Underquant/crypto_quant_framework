"""The general-purpose risk-check chain: position/leverage caps, per-order size caps,
market-data-staleness, daily-loss kill switch, and perpetual-specific margin/
liquidation/funding checks -- all composable, all configurable, none decorative.

Why this module exists (vs. only ``risk/dashboard_risk_gate.py``)
-------------------------------------------------------------------
``risk/dashboard_risk_gate.py`` says plainly in its own docstring that it is scoped to
the web dashboard's rebalance/param write paths only -- "must not be assumed to be the
sole risk control for a real automated strategy". Nothing enforced that warning: a
strategy wired directly to ``execution.order_executor.SqliteOrderExecutor`` (bypassing
the dashboard entirely) only ever had to pass whatever ``risk_approver`` the caller
happened to construct the executor with -- including ``AlwaysApprove`` or the
dashboard's narrow gate, neither of which checks position size, leverage, market-data
freshness, margin ratio, liquidation distance, or funding rate at all. This module is
the fix: a general chain covering all of those, meant to be the *default* risk
approval for any executor instance, dashboard-routed or not (see
``execution/risk_gate.py``'s ``GeneralRiskGateApprover``/``default_combined_approver``
and ``execution/order_executor.py``'s/``web_dashboard/backend/rebalance_service.py``'s
wiring).

Composability, not one hardcoded function
-------------------------------------------
:class:`GeneralRiskGate` is a list of :class:`~risk.interfaces.RiskRule`\\ s
(``risk/interfaces.py``), evaluated in order, first failure wins. Any deployment can
construct its own subset/ordering/extra rules instead of the project default returned
by :func:`build_default_rules` -- nothing here special-cases "the one true check
function".

Known, explicitly-disclosed limitation: perpetual margin/liquidation checks
-----------------------------------------------------------------------------
``DELIVERY_NOTES.md`` (\u00a73e) and every adapter's own README already disclose that
``ContractSpec.perpetual.maintenance_margin_rate``/``liquidation_fee_rate`` are flat
placeholder constants on Binance, Bybit, and Hyperliquid -- not real, tiered,
per-notional-bracket exchange data. This module does **not** paper over that:

* :class:`MarginRatioRule` never derives a margin ratio from those placeholder
  constants itself. It only ever validates a ``margin_ratio`` the caller supplies on
  ``OrderRiskContext`` (meant to come from a real source once one exists -- e.g. a
  future adapter call that reads the exchange's own live margin-ratio field). If no
  real value is supplied, the rule returns "cannot evaluate" and **rejects**
  conservatively -- it never assumes "no data" means "safe".
* :class:`LiquidationDistanceRule` uses ``Position.liquidation_price`` (which, for
  Binance/Bybit/Hyperliquid, several adapters populate directly from the exchange's
  own reported field for a *live* position -- see ``adapters/*/trading.py`` reading
  ``liquidationPrice``/``liquidationPx`` off the raw payload -- it does not derive this
  from the placeholder maintenance-margin constant). When that field is ``None``
  (spot, no open position, or an adapter/mock that never set it), the rule again
  rejects conservatively rather than silently passing.

See ``risk/README.md`` for the full, prominent write-up of this limitation and exactly
which fields/call sites it affects.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from core.order import OrderSide
from risk.interfaces import (
    DailyLossLimitCheck,
    LeverageLimitCheck,
    MarketDataStalenessCheck,
    OrderRiskContext,
    OrderSizeLimitCheck,
    RiskCheckResult,
    RiskRule,
    breaches_daily_loss,
    exceeds_limit,
)


def _signed_quantity(position) -> Decimal:
    """``Position.quantity`` is an unsigned magnitude; direction lives in ``.side``."""
    if position is None:
        return Decimal("0")
    if position.side.value == "SHORT":
        return -position.quantity
    if position.side.value == "LONG":
        return position.quantity
    return Decimal("0")  # FLAT


def _projected_signed_quantity(context: OrderRiskContext) -> Decimal:
    current = _signed_quantity(context.position_before)
    side_sign = Decimal("1") if context.order.side == OrderSide.BUY else Decimal("-1")
    return current + side_sign * context.order.quantity


def _projected_signed_quantity_from(position, order) -> Decimal:
    """Same projection as :func:`_projected_signed_quantity`, but starting from an
    explicit ``position`` (e.g. the entry found while iterating
    ``positions_by_symbol``) instead of ``context.position_before`` -- used by
    ``AccountNotionalLimitRule`` so the projected quantity for the order's own symbol
    is always derived from the SAME position object the account-wide loop is already
    using for that symbol, never a second, potentially different field."""
    current = _signed_quantity(position)
    side_sign = Decimal("1") if order.side == OrderSide.BUY else Decimal("-1")
    return current + side_sign * order.quantity


# ---------------------------------------------------------------------------
# Configurable thresholds
# ---------------------------------------------------------------------------


@dataclass
class GeneralRiskLimits:
    """Every threshold a deployment can tune. ``None`` means "this check is disabled
    by explicit operator choice" -- distinct from "no data available", which is always
    a conservative rejection inside the rule itself, never an implicit "disabled".

    Defaults are conservative/small, matching ``risk.dashboard_risk_gate
    .DashboardRiskLimits``'s own convention: an operator must explicitly widen them.
    """

    max_order_notional: Decimal | None = Decimal("2000")
    """Reject a single order whose |quantity * price| exceeds this."""

    max_position_notional_per_symbol: Decimal | None = Decimal("5000")
    """Reject an order that would push one symbol's |signed position| * price past this."""

    max_position_quantity_per_symbol: Decimal | None = None
    """Optional additional cap expressed in raw quantity instead of notional."""

    max_account_notional: Decimal | None = Decimal("20000")
    """Reject an order that would push total account exposure (sum of |notional| across
    every symbol, this order's projected effect included) past this."""

    max_leverage: Decimal | None = Decimal("5")
    """Operator-configured leverage cap for perpetuals, independent of (and never
    looser than) the exchange's own ``ContractSpec.perpetual.max_leverage``."""

    max_market_data_staleness_seconds: Decimal = Decimal("30")
    """Reject an order if the market data timestamp backing the decision is older than
    this many seconds (or missing entirely)."""

    min_margin_ratio: Decimal | None = Decimal("0.15")
    """Perpetual only. See ``MarginRatioRule``/module docstring for the placeholder-
    data caveat: this can only ever be checked when the caller supplies a real
    ``margin_ratio``; otherwise every order is rejected as "cannot evaluate"."""

    min_liquidation_distance_ratio: Decimal | None = Decimal("0.10")
    """Perpetual only. See ``LiquidationDistanceRule``/module docstring: evaluated
    against ``Position.liquidation_price`` when present; rejected as "cannot evaluate"
    when absent."""

    max_abs_funding_rate_to_open: Decimal | None = None
    """Perpetual only, disabled by default (``None``). When set, rejects opening/
    increasing (non-``reduce_only``) orders while |funding_rate| exceeds this. Unlike
    every other rule in this module, missing funding-rate data does NOT cause a
    rejection here -- this check is explicitly optional/best-effort per the delivery
    objective, and is documented as the one rule in this chain that fails open on
    missing data. See risk/README.md."""

    daily_loss_limit: Decimal | None = Decimal("1000")
    """If realized+unrealized PnL today is <= -daily_loss_limit, reject all new
    orders. Mirrors ``DashboardRiskLimits.daily_loss_limit`` but is independently
    configurable -- the executor's direct path and the dashboard's path may want
    different daily loss tolerances."""


# ---------------------------------------------------------------------------
# Concrete single-purpose checks (fill in risk/interfaces.py's placeholders)
# ---------------------------------------------------------------------------


class SimpleOrderSizeLimitCheck(OrderSizeLimitCheck):
    def __init__(self, max_notional: Decimal | None) -> None:
        self.max_notional = max_notional

    def check(self, order) -> RiskCheckResult:
        if self.max_notional is None:
            return RiskCheckResult(True, None)
        if order.price is None:
            return RiskCheckResult(
                "风控：市价单且未提供参考价格，无法校验单笔订单名义金额上限，保守拒绝。",
            )
        notional = abs(order.quantity) * order.price
        if exceeds_limit(notional, self.max_notional):
            return RiskCheckResult(
                False,
                f"风控：{order.symbol.canonical} 单笔订单名义金额 {notional} 超过上限 {self.max_notional}。",
            )
        return RiskCheckResult(True, None)


class SimpleLeverageLimitCheck(LeverageLimitCheck):
    def __init__(self, max_leverage: Decimal | None) -> None:
        self.max_leverage = max_leverage

    def check(self, symbol, leverage: Decimal) -> RiskCheckResult:
        if self.max_leverage is None:
            return RiskCheckResult(True, None)
        if exceeds_limit(leverage, self.max_leverage):
            return RiskCheckResult(
                False,
                f"风控：{symbol.canonical} 请求杠杆 {leverage}x 超过上限 {self.max_leverage}x。",
            )
        return RiskCheckResult(True, None)


class SimpleMarketDataStalenessCheck(MarketDataStalenessCheck):
    def __init__(self, max_staleness_seconds: Decimal) -> None:
        self.max_staleness_seconds = max_staleness_seconds

    def check(self, symbol, last_update, now) -> RiskCheckResult:
        age_ms = now.epoch_ms - last_update.epoch_ms
        if age_ms < 0:
            return RiskCheckResult(
                False,
                f"风控：{symbol.canonical} 行情时间戳晚于当前时间（时钟不一致或数据损坏），拒绝下单。",
            )
        age_seconds = Decimal(age_ms) / Decimal(1000)
        if age_seconds > self.max_staleness_seconds:
            return RiskCheckResult(
                False,
                f"风控：{symbol.canonical} 用于决策的行情已过期 {age_seconds} 秒"
                f"（上限 {self.max_staleness_seconds} 秒），拒绝基于陈旧行情下单。",
            )
        return RiskCheckResult(True, None)


class SimpleDailyLossLimitCheck(DailyLossLimitCheck):
    def __init__(self, daily_loss_limit: Decimal | None) -> None:
        self.daily_loss_limit = daily_loss_limit

    def check(self, realized_pnl_today: Decimal, unrealized_pnl_today: Decimal) -> RiskCheckResult:
        combined = realized_pnl_today + unrealized_pnl_today
        if breaches_daily_loss(combined, self.daily_loss_limit):
            return RiskCheckResult(
                False,
                f"风控：当日盈亏 {combined} 已触及/超过日内最大亏损限额 -{self.daily_loss_limit}，拒绝新订单。",
            )
        return RiskCheckResult(True, None)


# ---------------------------------------------------------------------------
# Composable RiskRule wrappers (what GeneralRiskGate actually chains together)
# ---------------------------------------------------------------------------


class KillSwitchRule(RiskRule):
    name = "kill_switch"

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if context.trading_halted:
            return RiskCheckResult(False, "风控：交易已被人工暂停（kill switch 已启用），拒绝提交订单。")
        return RiskCheckResult(True, None)


class DailyLossLimitRule(RiskRule):
    name = "daily_loss_limit"

    def __init__(self, daily_loss_limit: Decimal | None) -> None:
        self._checker = SimpleDailyLossLimitCheck(daily_loss_limit)

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        return self._checker.check(context.realized_pnl_today, context.unrealized_pnl_today)


class MarketDataStalenessRule(RiskRule):
    name = "market_data_staleness"

    def __init__(self, max_staleness_seconds: Decimal) -> None:
        self._checker = SimpleMarketDataStalenessCheck(max_staleness_seconds)

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if context.market_data_timestamp is None:
            return RiskCheckResult(
                False,
                "风控：缺少用于本次决策的行情时间戳，无法判断是否使用了过期行情，保守拒绝下单。",
            )
        return self._checker.check(context.order.symbol, context.market_data_timestamp, context.now)


class OrderNotionalLimitRule(RiskRule):
    name = "order_notional_limit"

    def __init__(self, max_order_notional: Decimal | None) -> None:
        self.max_order_notional = max_order_notional

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.max_order_notional is None:
            return RiskCheckResult(True, None)
        price = context.order.price or context.reference_price
        if price is None:
            return RiskCheckResult(False, "风控：缺少参考价格，无法估算订单名义金额，保守拒绝下单。")
        notional = abs(context.order.quantity) * price
        if exceeds_limit(notional, self.max_order_notional):
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 单笔订单预估名义金额 {notional} "
                f"超过单笔上限 {self.max_order_notional}。",
            )
        return RiskCheckResult(True, None)


class SymbolPositionLimitRule(RiskRule):
    name = "symbol_position_limit"

    def __init__(self, max_notional: Decimal | None, max_quantity: Decimal | None) -> None:
        self.max_notional = max_notional
        self.max_quantity = max_quantity

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.max_notional is None and self.max_quantity is None:
            return RiskCheckResult(True, None)

        projected_qty = _projected_signed_quantity(context)

        if self.max_quantity is not None and exceeds_limit(abs(projected_qty), self.max_quantity):
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 成交后持仓数量 {abs(projected_qty)} "
                f"将超过单品种数量上限 {self.max_quantity}。",
            )

        if self.max_notional is not None:
            price = context.mark_price or context.reference_price
            if price is None:
                return RiskCheckResult(False, "风控：缺少标记/参考价格，无法校验单品种持仓名义上限，保守拒绝。")
            projected_notional = abs(projected_qty) * price
            if exceeds_limit(projected_notional, self.max_notional):
                return RiskCheckResult(
                    False,
                    f"风控：{context.order.symbol.canonical} 成交后持仓名义金额 {projected_notional} "
                    f"将超过单品种名义上限 {self.max_notional}。",
                )
        return RiskCheckResult(True, None)


class AccountNotionalLimitRule(RiskRule):
    name = "account_notional_limit"

    def __init__(self, max_account_notional: Decimal | None) -> None:
        self.max_account_notional = max_account_notional

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.max_account_notional is None:
            return RiskCheckResult(True, None)

        this_canonical = context.order.symbol.canonical
        total = Decimal("0")
        accounted_this_symbol = False

        for canonical, position in context.positions_by_symbol.items():
            if canonical == this_canonical:
                qty = _projected_signed_quantity_from(position, context.order)
                price = context.mark_price or context.reference_price or context.reference_prices_by_symbol.get(canonical)
                accounted_this_symbol = True
            else:
                qty = _signed_quantity(position)
                price = context.reference_prices_by_symbol.get(canonical)
            if qty == 0:
                continue
            if price is None:
                return RiskCheckResult(
                    False,
                    f"风控：缺少 {canonical} 的参考价格，无法校验账户总敞口上限，保守拒绝。",
                )
            total += abs(qty) * price

        if not accounted_this_symbol:
            price = context.mark_price or context.reference_price
            if price is None:
                return RiskCheckResult(False, "风控：缺少参考价格，无法把本次订单计入账户总敞口上限校验，保守拒绝。")
            total += abs(context.order.quantity) * price

        if exceeds_limit(total, self.max_account_notional):
            return RiskCheckResult(
                False,
                f"风控：成交后账户总敞口名义金额 {total} 将超过账户总上限 {self.max_account_notional}。",
            )
        return RiskCheckResult(True, None)


class StrategyAllocationLimitRule(RiskRule):
    """Caps ONE strategy instance's own projected exposure at its own capital
    allocation (``context.strategy_allocated_notional``) -- the per-instance analogue
    of :class:`AccountNotionalLimitRule`, scoped to
    ``context.strategy_positions_by_symbol`` instead of the account-wide
    ``context.positions_by_symbol``.

    Why this is a SEPARATE rule from ``AccountNotionalLimitRule``, not a replacement
    for it (see ``strategy/MULTI_STRATEGY_DESIGN.md`` "风控限额的策略间关系" for the
    full design rationale)
    ----------------------------------------------------------------------------------
    A multi-strategy deployment needs BOTH of these checks to run, always, on every
    order, in this gate's chain -- never one instead of the other:

    * :class:`AccountNotionalLimitRule` reads ``positions_by_symbol``, which MUST be
      the true, exchange-reported, account-wide merged position for every symbol
      (summed across every strategy instance trading that account, because the
      exchange itself only ever has one merged position per symbol regardless of how
      many internal strategies contributed to it). This is the hard, shared ceiling no
      combination of instances may ever cross.
    * This rule reads ``strategy_positions_by_symbol``, a per-instance SUBSET view,
      and enforces only that one instance's own slice stays inside its own allocation.
      It says nothing about any other instance and must never be used as a substitute
      for the account-wide check.

    The known, explicitly-fixed hazard this guards against: if a caller only ever
    evaluated a per-instance sub-limit (this rule) and never the account-wide one, two
    instances each trading the same symbol, each comfortably within its OWN
    allocation, could together push the account's true combined exposure in that
    symbol well past what the account can support -- each instance's own risk check
    would have no visibility into the other's position at all. ``build_default_rules``
    below always includes both rules in the same chain specifically so this cannot
    happen through ordinary use of :class:`GeneralRiskGate` -- see
    ``execution/order_executor.py``'s cross-instance locking (acquired before this
    gate runs) for why the two instances' checks are also not even allowed to race
    each other using stale data.

    Fails CLOSED, like every other rule in this module (see module docstring): if
    ``context.strategy_instance_id`` is set but ``context.strategy_allocated_notional``
    is missing, this rejects rather than silently passing. If
    ``context.strategy_instance_id`` is ``None`` (caller did not opt into multi-
    strategy attribution at all -- e.g. the legacy single-strategy dashboard path),
    this rule does not apply and passes, exactly like every other perpetual-only rule
    passes for a spot order it has nothing to say about.
    """

    name = "strategy_allocation_limit"

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if context.strategy_instance_id is None:
            return RiskCheckResult(True, None)
        if context.strategy_allocated_notional is None:
            return RiskCheckResult(
                False,
                f"风控：策略实例 {context.strategy_instance_id} 未提供其自身的名义资金额度"
                f"（strategy_allocated_notional），无法校验该实例自身的敞口上限，保守拒绝下单。",
            )

        this_canonical = context.order.symbol.canonical
        total = Decimal("0")
        accounted_this_symbol = False
        for canonical, position in context.strategy_positions_by_symbol.items():
            if canonical == this_canonical:
                qty = _projected_signed_quantity_from(position, context.order)
                price = context.mark_price or context.reference_price or context.reference_prices_by_symbol.get(canonical)
                accounted_this_symbol = True
            else:
                qty = _signed_quantity(position)
                price = context.reference_prices_by_symbol.get(canonical)
            if qty == 0:
                continue
            if price is None:
                return RiskCheckResult(
                    False,
                    f"风控：缺少 {canonical} 的参考价格，无法校验策略实例 {context.strategy_instance_id} "
                    f"自身的分配额度上限，保守拒绝。",
                )
            total += abs(qty) * price

        if not accounted_this_symbol:
            price = context.mark_price or context.reference_price
            if price is None:
                return RiskCheckResult(
                    False,
                    f"风控：缺少参考价格，无法把本笔订单计入策略实例 {context.strategy_instance_id} "
                    f"自身分配额度上限的校验，保守拒绝。",
                )
            total += abs(context.order.quantity) * price

        if exceeds_limit(total, context.strategy_allocated_notional):
            return RiskCheckResult(
                False,
                f"风控：策略实例 {context.strategy_instance_id} 成交后自身敞口名义金额 {total} "
                f"将超过其自身资金分配额度 {context.strategy_allocated_notional}"
                f"（注意：这是该实例自己的子限额，独立于账户整体上限）。",
            )
        return RiskCheckResult(True, None)


class LeverageLimitRule(RiskRule):
    name = "leverage_limit"

    def __init__(self, configured_max_leverage: Decimal | None) -> None:
        self.configured_max_leverage = configured_max_leverage

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if context.contract_spec is None or context.contract_spec.perpetual is None:
            return RiskCheckResult(True, None)  # leverage is meaningless for spot

        leverage = context.requested_leverage
        if leverage is None and context.position_before is not None:
            leverage = context.position_before.leverage
        if leverage is None:
            return RiskCheckResult(
                False,
                "风控：未提供杠杆倍数，永续合约下单无法校验杠杆上限，保守拒绝。",
            )

        exchange_max = context.contract_spec.perpetual.max_leverage
        cap = exchange_max
        if self.configured_max_leverage is not None:
            cap = self.configured_max_leverage if cap is None else min(cap, self.configured_max_leverage)

        if exceeds_limit(leverage, cap):
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 请求杠杆 {leverage}x 超过上限 {cap}x "
                f"（交易所上限 {exchange_max}x，平台配置上限 {self.configured_max_leverage}x）。",
            )
        return RiskCheckResult(True, None)


class MarginRatioRule(RiskRule):
    """See module docstring's "Known, explicitly-disclosed limitation" section --
    this rule NEVER derives a margin ratio from the placeholder
    ``maintenance_margin_rate`` constant; it only validates whatever real value the
    caller supplies via ``OrderRiskContext.margin_ratio``.
    """

    name = "margin_ratio"

    def __init__(self, min_margin_ratio: Decimal | None) -> None:
        self.min_margin_ratio = min_margin_ratio

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.min_margin_ratio is None:
            return RiskCheckResult(True, None)
        if context.contract_spec is None or context.contract_spec.perpetual is None:
            return RiskCheckResult(True, None)
        if context.margin_ratio is None:
            return RiskCheckResult(
                False,
                "风控：当前保证金率未知（无可靠实时数据来源），出于保守策略拒绝永续合约订单。"
                "已知限制：三家交易所适配器当前的 maintenance_margin_rate 是占位常量而非真实分档数据，"
                "不能据此推导保证金率 —— 详见 risk/README.md。",
            )
        if context.margin_ratio < self.min_margin_ratio:
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 当前保证金率 {context.margin_ratio} "
                f"低于安全边际 {self.min_margin_ratio}，拒绝该订单。",
            )
        return RiskCheckResult(True, None)


class LiquidationDistanceRule(RiskRule):
    """See module docstring's "Known, explicitly-disclosed limitation" section --
    this rule uses ``Position.liquidation_price`` (real exchange data for several
    adapters on a live position) rather than deriving a liquidation price from the
    placeholder maintenance-margin constants.
    """

    name = "liquidation_distance"

    def __init__(self, min_distance_ratio: Decimal | None) -> None:
        self.min_distance_ratio = min_distance_ratio

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.min_distance_ratio is None:
            return RiskCheckResult(True, None)
        if context.contract_spec is None or context.contract_spec.perpetual is None:
            return RiskCheckResult(True, None)
        if context.position_before is None or context.position_before.liquidation_price is None:
            return RiskCheckResult(
                False,
                "风控：当前仓位缺少强平价数据，无法校验强平距离，出于保守策略拒绝。"
                "详见 risk/README.md 已知限制：本检查依赖 Position.liquidation_price，"
                "若适配器/交易所未提供该字段则不能假定安全。",
            )
        price = context.mark_price or context.reference_price
        if price is None or price <= 0:
            return RiskCheckResult(False, "风控：缺少标记/参考价格，无法校验强平距离，保守拒绝。")

        liquidation_price = context.position_before.liquidation_price
        distance_ratio = abs(price - liquidation_price) / price
        if distance_ratio < self.min_distance_ratio:
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 当前价格 {price} 距离强平价 {liquidation_price} "
                f"仅剩 {distance_ratio:.2%}，低于安全边际 {self.min_distance_ratio:.2%}，拒绝该订单。"
                "（若 liquidation_price 并非来自交易所真实数据，该距离不可用于真实强平保护 —— 见 risk/README.md）",
            )
        return RiskCheckResult(True, None)


class FundingRateRule(RiskRule):
    """Optional and, unlike every other rule here, fails OPEN on missing data -- see
    ``GeneralRiskLimits.max_abs_funding_rate_to_open`` and risk/README.md for why that
    asymmetry is deliberate and documented, not an oversight.
    """

    name = "funding_rate_constraint"

    def __init__(self, max_abs_funding_rate_to_open: Decimal | None) -> None:
        self.max_abs_funding_rate_to_open = max_abs_funding_rate_to_open

    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        if self.max_abs_funding_rate_to_open is None:
            return RiskCheckResult(True, None)
        if context.contract_spec is None or context.contract_spec.perpetual is None:
            return RiskCheckResult(True, None)
        if context.order.reduce_only:
            return RiskCheckResult(True, None)
        if context.funding_rate is None:
            return RiskCheckResult(True, None)  # deliberately fails open; see docstring
        if abs(context.funding_rate) > self.max_abs_funding_rate_to_open:
            return RiskCheckResult(
                False,
                f"风控：{context.order.symbol.canonical} 当前资金费率 {context.funding_rate} 绝对值"
                f"超过开仓限制 {self.max_abs_funding_rate_to_open}，拒绝新开/加仓（可平仓/减仓）。",
            )
        return RiskCheckResult(True, None)


def build_default_rules(limits: GeneralRiskLimits) -> list[RiskRule]:
    """The project-default rule ordering: cheapest/most-decisive first (kill switch,
    daily loss, staleness), then sizing/exposure, then perpetual-specific checks last.
    A deployment is free to pass its own ``rules=`` list to :class:`GeneralRiskGate`
    instead -- this is only the default.
    """
    return [
        KillSwitchRule(),
        DailyLossLimitRule(limits.daily_loss_limit),
        MarketDataStalenessRule(limits.max_market_data_staleness_seconds),
        OrderNotionalLimitRule(limits.max_order_notional),
        SymbolPositionLimitRule(limits.max_position_notional_per_symbol, limits.max_position_quantity_per_symbol),
        AccountNotionalLimitRule(limits.max_account_notional),
        StrategyAllocationLimitRule(),
        LeverageLimitRule(limits.max_leverage),
        MarginRatioRule(limits.min_margin_ratio),
        LiquidationDistanceRule(limits.min_liquidation_distance_ratio),
        FundingRateRule(limits.max_abs_funding_rate_to_open),
    ]


@dataclass
class GeneralRiskGate:
    """Composes a list of :class:`~risk.interfaces.RiskRule`\\ s into one pass/fail
    decision, first failure wins. If ``rules`` is not supplied, it is built fresh from
    ``limits`` via :func:`build_default_rules`.
    """

    limits: GeneralRiskLimits = field(default_factory=GeneralRiskLimits)
    rules: list[RiskRule] = field(default_factory=list)

    def __post_init__(self) -> None:
        if not self.rules:
            self.rules = build_default_rules(self.limits)

    def evaluate_order(self, context: OrderRiskContext) -> RiskCheckResult:
        for rule in self.rules:
            result = rule.evaluate(context)
            if not result.passed:
                return result
        return RiskCheckResult(True, None)


# ---------------------------------------------------------------------------
# Shared (de)serialization between GeneralRiskLimits and the plain-dict JSON shape
# stored under the "general_risk_limits" config key -- same pattern as
# risk.dashboard_risk_gate's dashboard_risk_limits_from_config/_to_config, so both
# sets of thresholds live in the same config table and are editable the same way.
# Deliberately does NOT carry a trading_halted field: the kill switch stays the single
# shared flag under "dashboard_risk_limits" (see execution/kill_switch.py) rather than
# being duplicated here -- see risk/README.md "共享开关" section.
# ---------------------------------------------------------------------------

_DECIMAL_FIELDS = (
    "max_order_notional",
    "max_position_notional_per_symbol",
    "max_position_quantity_per_symbol",
    "max_account_notional",
    "max_leverage",
    "max_market_data_staleness_seconds",
    "min_margin_ratio",
    "min_liquidation_distance_ratio",
    "max_abs_funding_rate_to_open",
    "daily_loss_limit",
)

_NULLABLE_DECIMAL_FIELDS = frozenset(_DECIMAL_FIELDS) - {"max_market_data_staleness_seconds"}


def general_risk_limits_from_config(saved: dict | None) -> GeneralRiskLimits:
    limits = GeneralRiskLimits()
    if not saved:
        return limits
    for field_name in _DECIMAL_FIELDS:
        if field_name not in saved:
            continue
        raw = saved[field_name]
        if raw is None and field_name in _NULLABLE_DECIMAL_FIELDS:
            setattr(limits, field_name, None)
        else:
            setattr(limits, field_name, Decimal(str(raw)))
    return limits


def general_risk_limits_to_config(limits: GeneralRiskLimits) -> dict:
    return {field_name: (str(getattr(limits, field_name)) if getattr(limits, field_name) is not None else None) for field_name in _DECIMAL_FIELDS}
