"""A minimal, concrete reference ``Strategy`` implementation.

Nothing in ``risk/``, ``strategy/`` had a concrete implementation before
this file -- every class there was an abstract placeholder (see each
module's own docstring: "concrete ... logic is intentionally left as
TODO"). The web dashboard (``web_dashboard/``) needs *something* real to
call to answer "what is the strategy's current target position" and "what
parameters does it expose" -- it cannot invent that logic itself without
violating the product boundary ("don't let the dashboard compute or accept
arbitrary positions").

``TargetWeightStrategy`` is that minimum: a simple, fully transparent
rebalancer that holds a declared set of parameters (per-symbol target
portfolio weights plus a rebalance threshold) and emits
:class:`~strategy.interfaces.TargetPosition` outputs computed directly
from those parameters and the current portfolio snapshot. It is a
reference/demo implementation, not a trading-signal engine -- it does not
look at price history, indicators, or any model. Replace it with a real
strategy by implementing the same :class:`~strategy.interfaces.Strategy`
contract; the dashboard talks to whatever object is registered in
``web_dashboard/backend/strategy_registry.py`` without caring which
concrete class it is.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from core.balance import Balance
from core.position import Position
from strategy.interfaces import (
    MarketSnapshot,
    OrderIntent,
    PortfolioSnapshot,
    Strategy,
    StrategyParamSpec,
    TargetPosition,
)


@dataclass
class TargetWeightStrategy(Strategy):
    """Target-weight rebalancer: each symbol's target quantity = weight * portfolio equity / price.

    Parameters (see :meth:`get_param_schema`):
        rebalance_threshold_pct: Minimum relative drift (|target - actual| / |target|)
            before a symbol is considered "off target" at all. Purely a
            read/display concern here -- the dashboard, not this class,
            decides whether to surface a rebalance action; this threshold
            exists so small dust differences don't get flagged.
        max_single_order_notional: Soft cap this strategy will never request
            more than, expressed in quote currency, per symbol per decision.
            This is a strategy-level sanity bound, independent of (and in
            addition to) whatever the risk module itself enforces.

    ``target_weights`` (symbol.canonical -> weight, weights need not sum to
    1.0, a smaller sum just means a larger uninvested cash buffer) is kept
    as a parameter too, exposed through ``get_params``/``set_params`` under
    keys ``weight:<symbol.canonical>``, generated dynamically from whatever
    symbols are currently configured -- so the dashboard's parameter editor
    never needs to know the symbol list in advance.
    """

    target_weights: dict[str, Decimal] = field(default_factory=dict)
    rebalance_threshold_pct: Decimal = Decimal("0.01")
    max_single_order_notional: Decimal = Decimal("5000")

    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent] | list[TargetPosition]:
        """Return this symbol's target position given current equity and price.

        Equity is approximated as free+locked balances valued at 1:1 for the
        quote asset plus existing position notional at the latest mark
        price. This is intentionally simple (see module docstring) -- it is
        a reference implementation, not a production valuation engine.
        """
        weight = self.target_weights.get(market.symbol.canonical, Decimal("0"))
        price = self._latest_price(market)
        if price is None or price <= 0:
            return [TargetPosition(symbol=market.symbol, target_quantity=Decimal("0"))]

        equity = self._estimate_equity(portfolio, price, market.symbol.canonical)
        target_notional = equity * weight
        if self.max_single_order_notional > 0:
            cap = self.max_single_order_notional
            if target_notional > cap:
                target_notional = cap
            elif target_notional < -cap:
                target_notional = -cap
        target_quantity = (target_notional / price).quantize(Decimal("0.00000001"))
        return [TargetPosition(symbol=market.symbol, target_quantity=target_quantity)]

    @staticmethod
    def _latest_price(market: MarketSnapshot) -> Decimal | None:
        if market.latest_tick is not None:
            return market.latest_tick.price
        if market.latest_candle is not None:
            return market.latest_candle.close
        return None

    @staticmethod
    def _estimate_equity(portfolio: PortfolioSnapshot, price: Decimal, symbol_canonical: str) -> Decimal:
        cash = sum((b.total for b in portfolio.balances), Decimal("0"))
        position_notional = Decimal("0")
        for pos in portfolio.positions:
            if pos.symbol.canonical == symbol_canonical:
                position_notional += pos.quantity * price
        return cash + position_notional

    # ------------------------------------------------------------------
    # Parameter schema / get / set (web_dashboard's "调整策略参数" surface)
    # ------------------------------------------------------------------

    def get_param_schema(self) -> list[StrategyParamSpec]:
        schema = [
            StrategyParamSpec(
                name="rebalance_threshold_pct",
                value_type="decimal",
                default=Decimal("0.01"),
                description="触发\"偏离目标仓位\"提示所需的最小相对偏离比例（仅用于展示判定，不影响下单金额计算）。",
                min_value=Decimal("0"),
                max_value=Decimal("1"),
            ),
            StrategyParamSpec(
                name="max_single_order_notional",
                value_type="decimal",
                default=Decimal("5000"),
                description="策略对单个交易对单次目标仓位计算允许的名义金额上限（计价货币），独立于风控模块的限额。",
                min_value=Decimal("0"),
                max_value=None,
            ),
        ]
        for symbol_canonical in sorted(self.target_weights):
            schema.append(
                StrategyParamSpec(
                    name=f"weight:{symbol_canonical}",
                    value_type="decimal",
                    default=self.target_weights[symbol_canonical],
                    description=f"{symbol_canonical} 的目标组合权重（可为负表示目标空头）。",
                    min_value=Decimal("-1"),
                    max_value=Decimal("1"),
                )
            )
        return schema

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        params: dict[str, Decimal | int | bool | str] = {
            "rebalance_threshold_pct": self.rebalance_threshold_pct,
            "max_single_order_notional": self.max_single_order_notional,
        }
        for symbol_canonical, weight in self.target_weights.items():
            params[f"weight:{symbol_canonical}"] = weight
        return params

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        """Apply new parameter values.

        Callers (the dashboard's params/confirm endpoint) are responsible
        for validating each value against :meth:`get_param_schema` *before*
        calling this -- this method applies values as given, it does not
        re-validate, by design: the schema a value was validated against
        might legitimately be the "preview-time" schema, and re-validating
        differently here would reintroduce a bypass path.
        """
        for key, value in params.items():
            if key.startswith("weight:"):
                symbol_canonical = key[len("weight:") :]
                self.target_weights[symbol_canonical] = Decimal(str(value))
            elif key == "rebalance_threshold_pct":
                self.rebalance_threshold_pct = Decimal(str(value))
            elif key == "max_single_order_notional":
                self.max_single_order_notional = Decimal(str(value))
            else:
                raise KeyError(f"unknown strategy parameter {key!r}")
