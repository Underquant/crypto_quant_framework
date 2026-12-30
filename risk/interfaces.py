"""Risk-management interfaces and the shared order-risk contract.

Originally this module only fixed the *shape* of risk checks (abstract classes with
``raise NotImplementedError`` bodies) so execution/strategy code could be written
against a stable contract before any real rule existed. ``risk/dashboard_risk_gate.py``
then added the first concrete implementation, but it is deliberately narrow: it only
guards the web dashboard's own rebalance/param write paths (see that module's
docstring). This delivery completes the rest of ``risk/`` with a *general-purpose*
risk-check chain (``risk/general_risk_gate.py``) that a strategy talking directly to
``execution.order_executor.SqliteOrderExecutor`` -- i.e. not going through the
dashboard at all -- still has to pass.

What lives here vs. ``risk/general_risk_gate.py``
--------------------------------------------------
* This module defines the *contracts*: the per-check abstract classes (several of
  which predate this delivery and are left unchanged in shape), the shared
  :class:`OrderRiskContext` data every concrete order-level check reads from, the
  composable :class:`RiskRule` protocol used to build a checklist rather than one
  hardcoded function, and :func:`exceeds_limit` / :func:`breaches_daily_loss` -- the
  two numeric-comparison primitives that both ``risk/dashboard_risk_gate.py`` and
  ``risk/general_risk_gate.py`` call into, so the "is this over the limit" arithmetic
  exists in exactly one place rather than two drifting copies.
* ``risk/general_risk_gate.py`` holds every concrete rule implementation, the
  configurable limits dataclass, and the composable gate that chains the rules.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from decimal import Decimal

from core.contract import ContractSpec
from core.order import Order
from core.position import Position
from core.symbol import Symbol
from core.timestamp import Timestamp


@dataclass(frozen=True, slots=True)
class RiskCheckResult:
    passed: bool
    reason: str | None = None


def exceeds_limit(value: Decimal, limit: Decimal | None) -> bool:
    """``True`` iff ``limit`` is configured (not ``None``, i.e. not "unlimited") and
    ``value`` exceeds it. The single comparison every notional/quantity/leverage cap
    in ``risk/`` should call through -- both ``risk/dashboard_risk_gate.py`` and
    ``risk/general_risk_gate.py`` use this instead of each re-writing ``value >
    limit``, so there is one definition of "over the limit" for the whole module.
    """
    return limit is not None and value > limit


def breaches_daily_loss(combined_pnl_today: Decimal, daily_loss_limit: Decimal | None) -> bool:
    """``True`` iff a daily loss limit is configured and today's combined
    (realized + unrealized) PnL has reached or passed ``-daily_loss_limit``. Shared by
    ``risk/dashboard_risk_gate.py`` (dashboard-scoped PnL) and
    ``risk/general_risk_gate.py`` (``DailyLossLimitRule``, for the executor's direct
    path) so both read the identical threshold semantics.
    """
    return daily_loss_limit is not None and combined_pnl_today <= -daily_loss_limit


# ---------------------------------------------------------------------------
# Per-concern abstract checks. Each fixes one check's input/output shape;
# risk/general_risk_gate.py provides the concrete implementation used in the
# composable chain. Kept as narrow, single-purpose interfaces (rather than folding
# everything into OrderRiskContext-based RiskRule from the start) so a caller that
# only has e.g. "symbol + proposed position" on hand, with none of the rest of
# OrderRiskContext populated, can still use the check directly.
# ---------------------------------------------------------------------------


class PositionLimitCheck(ABC):
    """Caps total exposure per symbol (and/or portfolio-wide)."""

    @abstractmethod
    def check(self, symbol: Symbol, proposed_position: Position) -> RiskCheckResult:
        raise NotImplementedError


class LeverageLimitCheck(ABC):
    """Caps allowed leverage per symbol for perpetual trading."""

    @abstractmethod
    def check(self, symbol: Symbol, leverage: Decimal) -> RiskCheckResult:
        raise NotImplementedError


class OrderSizeLimitCheck(ABC):
    """Caps the notional/quantity of a single order."""

    @abstractmethod
    def check(self, order: Order) -> RiskCheckResult:
        raise NotImplementedError


class DailyLossLimitCheck(ABC):
    """Halts trading once realized+unrealized PnL breaches a daily loss threshold."""

    @abstractmethod
    def check(self, realized_pnl_today: Decimal, unrealized_pnl_today: Decimal) -> RiskCheckResult:
        raise NotImplementedError


class MarketDataStalenessCheck(ABC):
    """Blocks trading decisions made on stale market data."""

    @abstractmethod
    def check(self, symbol: Symbol, last_update: Timestamp, now: Timestamp) -> RiskCheckResult:
        raise NotImplementedError


class MarginRatioCheck(ABC):
    """Rejects an order when the account's current margin ratio for a perpetual
    position is at/below an unsafe margin relative to the maintenance margin rate.

    ``margin_ratio`` is deliberately passed in rather than computed inside the check
    from ``ContractSpec.perpetual.maintenance_margin_rate`` -- see
    ``risk/general_risk_gate.py``'s ``MarginRatioRule`` and ``risk/README.md`` for why
    that constant is a placeholder on all three adapters today and must not be trusted
    for this calculation without a real data source behind it.
    """

    @abstractmethod
    def check(self, position: Position, margin_ratio: Decimal | None) -> RiskCheckResult:
        raise NotImplementedError


class LiquidationDistanceCheck(ABC):
    """Rejects an order that would leave/keep a position too close to its liquidation
    price.

    Implementations are expected to use ``position.liquidation_price`` (which, per
    adapter, may be the exchange's own reported value or ``None``) rather than derive
    it from the placeholder maintenance-margin constants -- see
    ``risk/general_risk_gate.py``'s ``LiquidationDistanceRule`` and ``risk/README.md``.
    """

    @abstractmethod
    def check(self, position: Position, mark_price: Decimal) -> RiskCheckResult:
        raise NotImplementedError


class FundingRateConstraintCheck(ABC):
    """Optionally restricts opening/increasing a perpetual position during extreme
    funding. Never applies to a ``reduce_only`` order (closing/de-risking is always
    allowed regardless of funding)."""

    @abstractmethod
    def check(self, symbol: Symbol, funding_rate: Decimal | None, *, is_opening: bool) -> RiskCheckResult:
        raise NotImplementedError


# ---------------------------------------------------------------------------
# The composable order-level chain: one shared context + one rule protocol, so the
# executor's pre-submission risk approval is "run this list of rules" rather than a
# single hardcoded function. See risk/general_risk_gate.py for every concrete rule.
# ---------------------------------------------------------------------------


@dataclass(frozen=True, slots=True)
class OrderRiskContext:
    """Everything a composable :class:`RiskRule` might need to evaluate one order.

    Every field beyond ``order`` is optional and defaults to "no data" (``None``/empty/
    zero) on purpose: a caller that cannot supply e.g. ``positions_by_symbol`` simply
    gets that rule's conservative "cannot evaluate" rejection (see
    ``risk/general_risk_gate.py``) rather than the rule silently skipping itself and
    passing -- never the other way around. ``trading_halted`` is populated by whoever
    has access to the shared SQLite kill switch (``execution.kill_switch.is_halted``)
    before constructing this context; this module intentionally does not depend on
    ``execution`` or ``sqlite3`` to stay independently testable.
    """

    order: Order
    reference_price: Decimal | None = None
    mark_price: Decimal | None = None
    contract_spec: ContractSpec | None = None
    requested_leverage: Decimal | None = None
    position_before: Position | None = None
    positions_by_symbol: dict[str, Position] = field(default_factory=dict)
    reference_prices_by_symbol: dict[str, Decimal] = field(default_factory=dict)
    market_data_timestamp: Timestamp | None = None
    now: Timestamp = field(default_factory=Timestamp.now)
    funding_rate: Decimal | None = None
    margin_ratio: Decimal | None = None
    realized_pnl_today: Decimal = Decimal("0")
    unrealized_pnl_today: Decimal = Decimal("0")
    trading_halted: bool = False

    strategy_instance_id: str | None = None
    """Set by a multi-strategy-aware caller (see ``strategy/allocation.py`` and
    ``strategy/MULTI_STRATEGY_DESIGN.md``) to identify which strategy instance this
    order belongs to. ``None`` means "no multi-strategy attribution supplied" -- every
    rule that reads this must treat that as "this check is not applicable", never as
    "attribute to some default instance"."""

    strategy_allocated_notional: Decimal | None = None
    """This instance's own notional capital allocation (see
    ``strategy.allocation.StrategyInstance.notional_allocation``). Only meaningful
    together with ``strategy_instance_id``; see ``risk/general_risk_gate.py``'s
    ``StrategyAllocationLimitRule``."""

    strategy_positions_by_symbol: dict[str, Position] = field(default_factory=dict)
    """Positions attributable to THIS strategy instance alone, keyed by
    ``Symbol.canonical`` -- a subset/shadow view, NEVER a substitute for
    ``positions_by_symbol`` (which must always carry the true, exchange-reported,
    account-wide merged position). See ``risk/general_risk_gate.py``'s
    ``StrategyAllocationLimitRule`` docstring and ``strategy/MULTI_STRATEGY_DESIGN.md``
    "风控限额的策略间关系" for why conflating the two would silently under-count
    combined exposure when two instances trade the same symbol."""


class RiskRule(ABC):
    """One entry in a composable risk-check chain (see
    ``risk.general_risk_gate.GeneralRiskGate``). ``name`` identifies the rule in logs/
    tests; ``evaluate`` returns a single pass/fail decision for this rule alone --
    composition (first-failure-wins) is the gate's job, not the rule's.
    """

    name: str = "risk_rule"

    @abstractmethod
    def evaluate(self, context: OrderRiskContext) -> RiskCheckResult:
        raise NotImplementedError
