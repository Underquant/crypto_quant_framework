"""Unit tests for ``strategy.ema_cross_trend_strategy.EmaCrossTrendStrategy``.

Uses constructed, fully deterministic price sequences (no randomness) so the
assertions exercise the exact crossover/trend-filter/MACD-confirmation logic
rather than depending on any external data or sampled noise.
"""
from __future__ import annotations

from decimal import Decimal

from core.balance import Balance
from core.market_data import Candle
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.ema_cross_trend_strategy import EmaCrossTrendStrategy
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot


def _symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")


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


def _price_path() -> list[float]:
    """Flat warm-up, then a clean sustained uptrend, then a sharp reversal down."""
    prices = [100.0] * 12
    cur = 100.0
    for _ in range(30):
        cur += 2.0
        prices.append(cur)
    for _ in range(15):
        cur -= 5.0
        prices.append(cur)
    return prices


def test_ema_cross_trend_strategy_enters_long_on_uptrend_and_exits_on_reversal() -> None:
    symbol = _symbol()
    prices = _price_path()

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

    cash_balance = Balance(asset="USDT", free=Decimal("100000"), locked=Decimal("0"), updated_at=Timestamp.now())
    current_position: Position | None = None
    entry_seen = False
    exit_seen = False

    for index, price in enumerate(prices):
        candle = _candle(symbol, index, price)
        positions = (current_position,) if current_position is not None else tuple()
        portfolio = PortfolioSnapshot(positions=positions, balances=(cash_balance,))
        market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)

        target = strategy.on_market_data(market, portfolio)[0]
        target_qty = target.target_quantity
        prev_qty = current_position.quantity if current_position is not None else Decimal(0)

        if prev_qty == 0 and target_qty > 0:
            entry_seen = True
        if prev_qty > 0 and target_qty == 0:
            exit_seen = True

        if target_qty != prev_qty:
            current_position = (
                Position(
                    symbol=symbol,
                    side=PositionSide.LONG,
                    quantity=target_qty,
                    entry_price=candle.close,
                    updated_at=Timestamp.now(),
                )
                if target_qty > 0
                else None
            )

    assert entry_seen, "expected a long entry during the constructed uptrend"
    assert exit_seen, "expected the position to be flattened during the constructed reversal"


def test_ema_cross_trend_strategy_stays_flat_without_enough_history() -> None:
    symbol = _symbol()
    strategy = EmaCrossTrendStrategy(fast_period=20, slow_period=50, trend_filter_period=100)
    cash_balance = Balance(asset="USDT", free=Decimal("100000"), locked=Decimal("0"), updated_at=Timestamp.now())
    portfolio = PortfolioSnapshot(positions=tuple(), balances=(cash_balance,))

    candle = _candle(symbol, 0, 100.0)
    market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)
    target = strategy.on_market_data(market, portfolio)[0]

    assert target.target_quantity == Decimal(0)


def test_get_set_params_roundtrip() -> None:
    strategy = EmaCrossTrendStrategy()
    schema_names = {spec.name for spec in strategy.get_param_schema()}
    assert schema_names == set(strategy.get_params().keys())

    strategy.set_params({"fast_period": 10, "stop_loss_pct": Decimal("0.1")})
    assert strategy.fast_period == 10
    assert strategy.stop_loss_pct == Decimal("0.1")
