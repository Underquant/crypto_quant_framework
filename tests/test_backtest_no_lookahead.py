"""No-lookahead tests for the backtest engine and replay merge.

Verification disclosure: same as every other new test file in this delivery (see
``tests/test_backtest_cost_model.py``'s docstring) -- checked with ``ast.parse()`` and
written to this project's conventions, not actually executed via ``pytest`` in this
sandbox (cross-package imports cannot resolve here; see root ``DELIVERY_NOTES.md``
\u00a73f). The pure merge-ordering algorithm in ``backtest.data_replay.merge_chronological``
was additionally re-implemented and run standalone (no project imports) during
development to confirm its ordering/tie-break behavior for real; see the session's
tool-call history for that run.
"""
from __future__ import annotations

from decimal import Decimal

from core.contract import ContractSpec
from core.market_data import Candle
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.ema_cross_trend_strategy import EmaCrossTrendStrategy

from backtest.data_replay import MultiSymbolEvent, merge_chronological
from backtest.engine import BacktestConfig, BacktestEngine
from risk.dashboard_risk_gate import DashboardRiskLimits


def _symbol(base: str) -> Symbol:
    return Symbol(base=base, quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol=f"{base}USDT")


def _candle(symbol: Symbol, open_ms: int, price: float) -> Candle:
    ts = Timestamp.from_ms(open_ms)
    close = Decimal(str(price))
    return Candle(
        symbol=symbol,
        open_time=ts,
        close_time=ts,
        interval="1m",
        open=close,
        high=close,
        low=close,
        close=close,
        volume=Decimal("100"),
        is_closed=True,
    )


def _spec(symbol: Symbol) -> ContractSpec:
    precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("1"),
    )
    return ContractSpec(symbol=symbol, precision=precision, is_active=True)


class TestMergeChronologicalOrdering:
    def test_interleaves_two_symbols_in_strict_time_order(self) -> None:
        symbol_a = _symbol("AAA")
        symbol_b = _symbol("BBB")
        candles_a = [_candle(symbol_a, t, 100 + i) for i, t in enumerate([0, 10, 30])]
        candles_b = [_candle(symbol_b, t, 200 + i) for i, t in enumerate([5, 10, 20])]

        events = list(merge_chronological({symbol_a: candles_a, symbol_b: candles_b}))
        times = [e.candle.open_time.epoch_ms for e in events]
        assert times == sorted(times)

        # At the tied timestamp (10), the alphabetically-earlier canonical symbol
        # (AAA's "mock:AAA/USDT:SPOT" < BBB's "mock:BBB/USDT:SPOT") is yielded first --
        # deterministic, not an artifact of dict/heap iteration order.
        tied = [e.symbol.base for e in events if e.candle.open_time.epoch_ms == 10]
        assert tied == ["AAA", "BBB"]

    def test_never_yields_a_later_open_time_before_an_earlier_one(self) -> None:
        symbol_a = _symbol("AAA")
        symbol_b = _symbol("BBB")
        candles_a = [_candle(symbol_a, t, 100) for t in [0, 7, 14, 21, 28]]
        candles_b = [_candle(symbol_b, t, 200) for t in [3, 9, 15, 25]]

        events = list(merge_chronological({symbol_a: candles_a, symbol_b: candles_b}))
        last_time = -1
        for event in events:
            t = event.candle.open_time.epoch_ms
            assert t >= last_time, "merge_chronological must never regress in time"
            last_time = t


def _price_path(prefix: list[float], tail: list[float]) -> list[float]:
    return list(prefix) + list(tail)


def _run_backtest(prices: list[float]) -> BacktestEngine:
    symbol = _symbol("BTC")
    spec = _spec(symbol)
    candles = [_candle(symbol, i * 60_000, p) for i, p in enumerate(prices)]
    events = list(merge_chronological({symbol: candles}))

    strategy = EmaCrossTrendStrategy(
        fast_period=3,
        slow_period=5,
        trend_filter_period=5,
        macd_fast_period=3,
        macd_slow_period=6,
        macd_signal_period=2,
        stop_loss_pct=Decimal("0.5"),
        target_weight=Decimal("1.0"),
    )
    # The DashboardRiskLimits defaults (2000 per order / 10000 per rebalance / 1000
    # daily loss) are deliberately conservative for the live dashboard, but with
    # target_weight=1.0 on 100k cash every order is ~100k notional, so the default
    # gate rejected every order and both runs produced zero fills -- making the
    # no-lookahead assertions vacuous. Raise the limits so trades actually happen.
    risk_limits = DashboardRiskLimits(
        max_order_notional=Decimal("1000000"),
        max_total_rebalance_notional=Decimal("1000000"),
        daily_loss_limit=Decimal("1000000"),
    )
    config = BacktestConfig(exchange="mock", initial_cash=Decimal("100000"), risk_limits=risk_limits)
    engine = BacktestEngine(config=config)
    result = engine.run(strategy, contract_specs={symbol.canonical: spec}, events=events)
    return result


class TestStrategyDecisionsDoNotLeakFutureBars:
    def test_prefix_of_equity_curve_is_identical_regardless_of_future_prices(self) -> None:
        """Construct two deterministic price paths that share an identical prefix (bars
        0..19) and diverge only afterward (bars 20+). If the engine or the strategy it
        drives ever let a later bar influence an earlier decision, the prefix of the
        resulting equity curve / fill log would differ between the two runs -- it must
        not.
        """
        prefix = [100.0] * 12 + [100.0 + 2.0 * i for i in range(1, 9)]  # 20 bars: flat then uptrend
        tail_a = [116.0 + 2.0 * i for i in range(1, 11)]  # keeps rising
        tail_b = [116.0 - 5.0 * i for i in range(1, 11)]  # sharply reverses instead

        result_a = _run_backtest(_price_path(prefix, tail_a))
        result_b = _run_backtest(_price_path(prefix, tail_b))

        prefix_len = len(prefix)
        equity_a_prefix = [equity for _, equity in result_a.equity_curve[:prefix_len]]
        equity_b_prefix = [equity for _, equity in result_b.equity_curve[:prefix_len]]
        assert equity_a_prefix == equity_b_prefix, (
            "equity curve over the shared price prefix must be identical across both "
            "runs -- a difference here means a future bar leaked into an earlier decision"
        )

        fills_a_prefix = [f for f in result_a.fills if f.timestamp.epoch_ms < prefix_len * 60_000]
        fills_b_prefix = [f for f in result_b.fills if f.timestamp.epoch_ms < prefix_len * 60_000]
        assert len(fills_a_prefix) == len(fills_b_prefix)
        trade_fills_a = [f for f in result_a.fills if f.side is not None and not f.is_funding and not f.rejected]
        assert trade_fills_a, "no trades executed -- the no-lookahead check would be vacuous"
        for fill_a, fill_b in zip(fills_a_prefix, fills_b_prefix):
            assert fill_a.side == fill_b.side
            assert fill_a.quantity == fill_b.quantity
            assert fill_a.price == fill_b.price

        # Sanity check the construction actually exercises divergence after the
        # prefix (otherwise this test would pass vacuously).
        assert result_a.equity_curve[-1][1] != result_b.equity_curve[-1][1]
