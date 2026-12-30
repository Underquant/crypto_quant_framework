"""Unit tests for ``strategy.momentum_rotation_strategy.MomentumRotationStrategy``.

Uses three constructed, fully deterministic price paths: a strong uptrend
(highest momentum), a mild uptrend (positive but lower momentum), and a
downtrend (negative momentum). No randomness -- the ranking and the
absolute-momentum filter are checked against known, hand-picked trends.
"""
from __future__ import annotations

from decimal import Decimal

from core.balance import Balance
from core.market_data import Candle
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot
from strategy.momentum_rotation_strategy import MomentumRotationStrategy


def _symbol(base: str) -> Symbol:
    return Symbol(base=base, quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol=f"{base}USDT")


def _candle(symbol: Symbol, index: int, close_price: float) -> Candle:
    ts = Timestamp.from_ms(1_700_000_000_000 + index * 60_000)
    close = Decimal(str(close_price))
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


def test_momentum_rotation_picks_top_n_positive_movers_and_excludes_negative_momentum() -> None:
    sym_a = _symbol("AAA")  # strong uptrend -> highest momentum
    sym_b = _symbol("BBB")  # mild uptrend -> positive but lower momentum
    sym_c = _symbol("CCC")  # downtrend -> negative momentum, must be excluded

    bar_count = 40
    lookback = 10
    prices_a = [100.0 + i * 3.0 for i in range(bar_count)]
    prices_b = [100.0 + i * 1.0 for i in range(bar_count)]
    prices_c = [100.0 - i * 2.0 for i in range(bar_count)]

    strategy = MomentumRotationStrategy(
        lookback_period=lookback,
        top_n=2,
        min_momentum_pct=Decimal("0"),
        benchmark_symbol_canonical="",
        target_weight=Decimal("1.0"),
    )

    cash_balance = Balance(asset="USDT", free=Decimal("100000"), locked=Decimal("0"), updated_at=Timestamp.now())
    portfolio = PortfolioSnapshot(positions=tuple(), balances=(cash_balance,))

    last_targets: dict[str, Decimal] = {}
    for index in range(bar_count):
        for symbol, prices in ((sym_a, prices_a), (sym_b, prices_b), (sym_c, prices_c)):
            candle = _candle(symbol, index, prices[index])
            market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)
            target = strategy.on_market_data(market, portfolio)[0]
            last_targets[symbol.canonical] = target.target_quantity

    assert last_targets[sym_a.canonical] > 0, "the strongest-momentum asset must receive a positive target position"
    assert last_targets[sym_b.canonical] > 0, "the second-strongest (still positive) momentum asset must qualify"
    assert last_targets[sym_c.canonical] == 0, "the negative-momentum asset must be excluded by the absolute filter"


def test_momentum_rotation_benchmark_fallback_receives_unqualified_slot_weight() -> None:
    sym_a = _symbol("AAA")  # only slot that independently qualifies
    sym_benchmark = _symbol("BTC")  # benchmark: modest positive momentum

    bar_count = 40
    lookback = 10
    prices_a = [100.0 + i * 3.0 for i in range(bar_count)]
    prices_benchmark = [100.0 + i * 0.5 for i in range(bar_count)]

    strategy = MomentumRotationStrategy(
        lookback_period=lookback,
        top_n=3,  # more slots than qualifying candidates -> extra slots fall back to the benchmark
        min_momentum_pct=Decimal("0"),
        benchmark_symbol_canonical=sym_benchmark.canonical,
        target_weight=Decimal("1.0"),
    )

    cash_balance = Balance(asset="USDT", free=Decimal("100000"), locked=Decimal("0"), updated_at=Timestamp.now())
    portfolio = PortfolioSnapshot(positions=tuple(), balances=(cash_balance,))

    last_targets: dict[str, Decimal] = {}
    for index in range(bar_count):
        for symbol, prices in ((sym_a, prices_a), (sym_benchmark, prices_benchmark)):
            candle = _candle(symbol, index, prices[index])
            market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)
            target = strategy.on_market_data(market, portfolio)[0]
            last_targets[symbol.canonical] = target.target_quantity

    assert last_targets[sym_a.canonical] > 0
    assert last_targets[sym_benchmark.canonical] > 0, "benchmark should receive fallback weight for unqualified slots"


def test_get_set_params_roundtrip() -> None:
    strategy = MomentumRotationStrategy()
    schema_names = {spec.name for spec in strategy.get_param_schema()}
    assert schema_names == set(strategy.get_params().keys())

    strategy.set_params({"top_n": 5, "benchmark_symbol_canonical": "mock:BTC/USDT:SPOT"})
    assert strategy.top_n == 5
    assert strategy.benchmark_symbol_canonical == "mock:BTC/USDT:SPOT"
