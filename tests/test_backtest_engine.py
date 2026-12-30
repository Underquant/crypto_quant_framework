"""Unit/integration tests for ``backtest.engine.BacktestEngine``.

Verification disclosure: same as every other new test file in this delivery -- see
``tests/test_backtest_cost_model.py``'s docstring for the full, repeated statement.
In short: checked with ``ast.parse()``, written to this project's conventions, and
NOT executed via ``pytest`` in this sandbox (cross-package imports cannot resolve
here). The cash/fee/realized-PnL arithmetic each test below asserts was additionally
hand-verified with a standalone ``Decimal`` calculation during development (no project
imports involved) before being encoded as expected values here -- see the session's
tool-call history for that calculation.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from decimal import Decimal

from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.market_data import Candle
from core.order import OrderSide, OrderType
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from risk.dashboard_risk_gate import DashboardRiskLimits
from strategy.interfaces import MarketSnapshot, OrderIntent, PortfolioSnapshot, Strategy, StrategyParamSpec, TargetPosition

from backtest.cost_model import CostModel, FeeSchedule, FixedBpsSlippageModel, FundingSimulator
from backtest.data_replay import merge_chronological
from backtest.engine import BacktestConfig, BacktestEngine


def _symbol(market_type: MarketType = MarketType.SPOT) -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=market_type, exchange="mock", native_symbol="BTCUSDT")


def _candle(symbol: Symbol, open_ms: int, price: str) -> Candle:
    ts = Timestamp.from_ms(open_ms)
    close = Decimal(price)
    return Candle(
        symbol=symbol, open_time=ts, close_time=ts, interval="1m",
        open=close, high=close, low=close, close=close, volume=Decimal("10"), is_closed=True,
    )


def _spot_spec(symbol: Symbol) -> ContractSpec:
    precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("1"),
    )
    return ContractSpec(symbol=symbol, precision=precision, is_active=True)


def _perp_spec(symbol: Symbol, interval_hours: int = 8, multiplier: str = "1") -> ContractSpec:
    precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("1"),
    )
    return ContractSpec(
        symbol=symbol,
        precision=precision,
        is_active=True,
        perpetual=PerpetualDetails(
            contract_multiplier=Decimal(multiplier),
            default_margin_mode=MarginMode.CROSS,
            max_leverage=Decimal("20"),
            funding=FundingSchedule(interval_hours=interval_hours),
            maintenance_margin_rate=Decimal("0.01"),
            liquidation_fee_rate=Decimal("0.001"),
        ),
    )


@dataclass
class _ScriptedStrategy(Strategy):
    """Deterministic, hand-scripted target-quantity-by-bar-index strategy: used only to
    pin exact, hand-computable fills for the cash/fee/PnL assertions below -- not a
    trading paradigm, just a test fixture."""

    targets_by_index: dict[int, Decimal] = field(default_factory=dict)
    _index: int = field(default=0, init=False)

    def on_market_data(self, market: MarketSnapshot, portfolio: PortfolioSnapshot):
        target = self.targets_by_index.get(self._index)
        self._index += 1
        if target is None:
            current = Decimal("0")
            for pos in portfolio.positions:
                if pos.symbol.canonical == market.symbol.canonical:
                    current = pos.quantity
            return [TargetPosition(symbol=market.symbol, target_quantity=current)]
        return [TargetPosition(symbol=market.symbol, target_quantity=target)]

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return []

    def get_params(self):
        return {}

    def set_params(self, params) -> None:
        pass


class TestBuyThenSellCashAccounting:
    def test_fee_and_realized_pnl_match_hand_calculation(self) -> None:
        symbol = _symbol()
        spec = _spot_spec(symbol)
        prices = ["100", "100", "100", "110"]
        candles = [_candle(symbol, i * 60_000, p) for i, p in enumerate(prices)]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={1: Decimal("1"), 3: Decimal("0")})
        config = BacktestConfig(
            exchange="mock",
            initial_cash=Decimal("100000"),
            cost_model=CostModel(
                fee_schedule=FeeSchedule(maker_fee_rate=Decimal("0.001"), taker_fee_rate=Decimal("0.001")),
                slippage_model=FixedBpsSlippageModel(slippage_bps=Decimal("0")),
            ),
        )
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        trade_fills = [f for f in result.fills if not f.is_funding and not f.rejected]
        assert len(trade_fills) == 2
        buy_fill, sell_fill = trade_fills

        assert buy_fill.price == Decimal("100")
        assert buy_fill.fee == Decimal("0.100")
        assert buy_fill.realized_pnl == Decimal("0")

        assert sell_fill.price == Decimal("110")
        assert sell_fill.fee == Decimal("0.110")
        assert sell_fill.realized_pnl == Decimal("10")

        assert result.final_cash == Decimal("100009.790")
        # Flat position at the end -> equity equals cash exactly.
        assert result.equity_curve[-1][1] == result.final_cash
        assert result.metrics.num_trades == 1
        assert result.metrics.win_rate_pct == Decimal("100")


class TestPrecisionAndMinNotionalRejections:
    def test_quantity_below_step_rounds_to_zero_and_is_rejected(self) -> None:
        symbol = _symbol()
        precision = PrecisionSpec(
            price=PrecisionRule(step=Decimal("0.01")),
            quantity=PrecisionRule(step=Decimal("1"), min_value=Decimal("1")),
            min_notional=Decimal("1"),
        )
        spec = ContractSpec(symbol=symbol, precision=precision, is_active=True)
        candles = [_candle(symbol, 0, "100"), _candle(symbol, 60_000, "100")]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("0.5")})  # below the quantity step of 1
        config = BacktestConfig(exchange="mock")
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        rejected = [f for f in result.fills if f.rejected]
        assert len(rejected) == 1
        assert "quantity rounds to zero" in rejected[0].rejection_reason

    def test_notional_below_minimum_is_rejected(self) -> None:
        symbol = _symbol()
        precision = PrecisionSpec(
            price=PrecisionRule(step=Decimal("0.01")),
            quantity=PrecisionRule(step=Decimal("0.0001")),
            min_notional=Decimal("1000"),
        )
        spec = ContractSpec(symbol=symbol, precision=precision, is_active=True)
        candles = [_candle(symbol, 0, "100")]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("1")})  # notional = 100 < 1000 min
        config = BacktestConfig(exchange="mock")
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        rejected = [f for f in result.fills if f.rejected]
        assert len(rejected) == 1
        assert "min_notional" in rejected[0].rejection_reason


class TestRiskGateIsNeverBypassed:
    def test_order_exceeding_notional_limit_is_rejected_not_filled(self) -> None:
        symbol = _symbol()
        spec = _spot_spec(symbol)
        candles = [_candle(symbol, 0, "100")]
        events = list(merge_chronological({symbol: candles}))

        # Target a notional far beyond the configured per-order cap.
        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("1000")})  # 1000 * 100 = 100,000 notional
        config = BacktestConfig(
            exchange="mock",
            risk_limits=DashboardRiskLimits(max_order_notional=Decimal("500")),
        )
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        assert all(f.rejected for f in result.fills)
        assert result.final_cash == Decimal("100000")  # nothing was ever filled
        assert symbol.canonical not in result.final_positions or result.final_positions[symbol.canonical].quantity == 0

    def test_kill_switch_blocks_every_order(self) -> None:
        symbol = _symbol()
        spec = _spot_spec(symbol)
        candles = [_candle(symbol, 0, "100"), _candle(symbol, 60_000, "101")]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("1"), 1: Decimal("2")})
        config = BacktestConfig(
            exchange="mock",
            risk_limits=DashboardRiskLimits(trading_halted=True),
        )
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        assert all(f.rejected for f in result.fills)
        assert result.final_cash == Decimal("100000")


class TestFundingSettlement:
    def test_long_perpetual_position_pays_funding_at_interval_boundary(self) -> None:
        symbol = _symbol(MarketType.LINEAR_PERPETUAL)
        spec = _perp_spec(symbol, interval_hours=8)
        hour_ms = 3_600_000
        # Bars at 0h, 7h, 9h (crosses the 8h boundary between the 2nd and 3rd bar).
        candles = [
            _candle(symbol, 0, "100"),
            _candle(symbol, 7 * hour_ms, "100"),
            _candle(symbol, 9 * hour_ms, "100"),
        ]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("10")})  # open long 10 on the first bar, then hold
        config = BacktestConfig(
            exchange="mock",
            funding_simulator=FundingSimulator(assumed_funding_rate=Decimal("0.0001")),
        )
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        funding_fills = [f for f in result.fills if f.is_funding]
        assert len(funding_fills) == 1
        # payment = qty * mark_price * rate = 10 * 100 * 0.0001 = 0.1, long pays -> realized_pnl is negative
        assert funding_fills[0].realized_pnl == Decimal("-0.1")

    def test_no_settlement_before_the_first_interval_boundary(self) -> None:
        symbol = _symbol(MarketType.LINEAR_PERPETUAL)
        spec = _perp_spec(symbol, interval_hours=8)
        hour_ms = 3_600_000
        candles = [_candle(symbol, 0, "100"), _candle(symbol, 2 * hour_ms, "100")]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("10")})
        config = BacktestConfig(exchange="mock")
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        assert not any(f.is_funding for f in result.fills)

    def test_funding_disabled_flag_suppresses_all_settlement(self) -> None:
        symbol = _symbol(MarketType.LINEAR_PERPETUAL)
        spec = _perp_spec(symbol, interval_hours=1)
        hour_ms = 3_600_000
        candles = [_candle(symbol, 0, "100"), _candle(symbol, 2 * hour_ms, "100")]
        events = list(merge_chronological({symbol: candles}))

        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("10")})
        config = BacktestConfig(
            exchange="mock",
            funding_enabled=False,
            funding_simulator=FundingSimulator(assumed_funding_rate=Decimal("0.01")),
        )
        result = BacktestEngine(config=config).run(strategy, contract_specs={symbol.canonical: spec}, events=events)

        assert not any(f.is_funding for f in result.fills)


def _zero_cost_config() -> BacktestConfig:
    return BacktestConfig(
        exchange="mock",
        initial_cash=Decimal("100000"),
        funding_enabled=False,
        cost_model=CostModel(
            fee_schedule=FeeSchedule(maker_fee_rate=Decimal("0.001"), taker_fee_rate=Decimal("0.001")),
            slippage_model=FixedBpsSlippageModel(slippage_bps=Decimal("0")),
        ),
    )


@dataclass
class _IntentScript(Strategy):
    """Emits a fixed list of OrderIntents per bar index (empty list otherwise)."""

    intents_by_index: dict[int, list] = field(default_factory=dict)
    _index: int = field(default=0, init=False)

    def on_market_data(self, market: MarketSnapshot, portfolio: PortfolioSnapshot):
        out = self.intents_by_index.get(self._index, [])
        self._index += 1
        return out

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return []

    def get_params(self):
        return {}

    def set_params(self, params) -> None:
        pass


def _intent(symbol: Symbol, side: OrderSide, qty: str, *, reduce_only: bool = False,
            order_type: OrderType = OrderType.MARKET, price: str | None = None) -> OrderIntent:
    return OrderIntent(
        symbol=symbol, side=side, order_type=order_type, quantity=Decimal(qty),
        price=Decimal(price) if price is not None else None, reduce_only=reduce_only,
    )


class TestReduceOnly:
    def _run(self, intents_by_index):
        symbol = _symbol()
        candles = [_candle(symbol, i * 60_000, "100") for i in range(3)]
        strategy = _IntentScript(intents_by_index={k: [_intent(symbol, *v[0], **v[1])] for k, v in intents_by_index.items()})
        return BacktestEngine(config=_zero_cost_config()).run(
            strategy, contract_specs={symbol.canonical: _spot_spec(symbol)},
            events=list(merge_chronological({symbol: candles})),
        )

    def test_same_direction_reduce_only_is_rejected(self) -> None:
        result = self._run({0: ((OrderSide.BUY, "1"), {}), 1: ((OrderSide.BUY, "5"), {"reduce_only": True})})
        assert next(iter(result.final_positions.values())).quantity == Decimal("1")
        rejected = [f for f in result.fills if f.rejected]
        assert len(rejected) == 1 and "reduce_only" in rejected[0].rejection_reason

    def test_reduce_only_when_flat_is_rejected(self) -> None:
        result = self._run({0: ((OrderSide.SELL, "1"), {"reduce_only": True})})
        assert all(p.quantity == 0 for p in result.final_positions.values())
        assert len([f for f in result.fills if f.rejected]) == 1

    def test_opposite_reduce_only_is_clamped(self) -> None:
        result = self._run({0: ((OrderSide.BUY, "1"), {}), 1: ((OrderSide.SELL, "5"), {"reduce_only": True})})
        pos = next(iter(result.final_positions.values()))
        assert pos.quantity == Decimal("0")
        sell = [f for f in result.fills if not f.rejected and f.side == OrderSide.SELL]
        assert len(sell) == 1 and sell[0].quantity == Decimal("1")


class TestLimitPriceRounding:
    def _fill_price(self, side: OrderSide, price: str, bar_price: str) -> object:
        symbol = _symbol()
        candles = [_candle(symbol, 0, bar_price)]
        strategy = _IntentScript(intents_by_index={0: [_intent(symbol, side, "1", order_type=OrderType.LIMIT, price=price)]})
        result = BacktestEngine(config=_zero_cost_config()).run(
            strategy, contract_specs={symbol.canonical: _spot_spec(symbol)},
            events=list(merge_chronological({symbol: candles})),
        )
        return result.fills[0]

    def test_buy_limit_rounds_down(self) -> None:
        fill = self._fill_price(OrderSide.BUY, "100.009", "100.00")
        assert not fill.rejected and fill.price == Decimal("100.00")

    def test_sell_limit_rounds_up(self) -> None:
        fill = self._fill_price(OrderSide.SELL, "100.001", "100.01")
        assert not fill.rejected and fill.price == Decimal("100.01")


class TestContractMultiplier:
    def test_cash_fee_pnl_and_equity_scale_with_multiplier(self) -> None:
        symbol = _symbol(MarketType.LINEAR_PERPETUAL)
        spec = _perp_spec(symbol, multiplier="0.01")
        candles = [_candle(symbol, i * 60_000, p) for i, p in enumerate(["100", "110", "120"])]
        strategy = _ScriptedStrategy(targets_by_index={0: Decimal("10"), 2: Decimal("0")})
        result = BacktestEngine(config=_zero_cost_config()).run(
            strategy, contract_specs={symbol.canonical: spec}, events=list(merge_chronological({symbol: candles})),
        )
        buy, sell = [f for f in result.fills if not f.rejected and not f.is_funding]
        assert buy.fee == Decimal("0.01")  # 10 * 100 * 0.01 * 0.001
        assert sell.fee == Decimal("0.012")
        assert sell.realized_pnl == Decimal("2")  # 10 * (120 - 100) * 0.01
        # bar 1 equity: cash (100000 - 10 - 0.01) + 10 * 110 * 0.01
        assert result.equity_curve[1][1] == Decimal("100000.99")
        assert result.final_cash == Decimal("100000") + Decimal("2") - Decimal("0.022")
