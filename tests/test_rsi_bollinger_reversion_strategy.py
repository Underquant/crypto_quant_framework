"""Unit tests for ``strategy.rsi_bollinger_reversion_strategy.RsiBollingerReversionStrategy``.

Uses constructed, fully deterministic price sequences (no randomness): a flat
warm-up range, then a sharp drop (RSI oversold + close below the lower
Bollinger Band), then a sharp recovery (RSI overbought + close above the
upper Bollinger Band).
"""
from __future__ import annotations

from decimal import Decimal

from core.balance import Balance
from core.market_data import Candle
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot
from strategy.rsi_bollinger_reversion_strategy import RsiBollingerReversionStrategy


def _symbol() -> Symbol:
    return Symbol(base="ETH", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="ETHUSDT")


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
    prices = [100.0] * 25  # flat warm-up: tight Bollinger Bands around 100
    cur = 100.0
    for _ in range(8):
        cur -= 3.0
        prices.append(cur)  # sharp drop -> oversold, below lower band
    for _ in range(10):
        cur += 6.0
        prices.append(cur)  # sharp recovery -> overbought, above upper band
    return prices


def test_rsi_bollinger_reversion_enters_on_oversold_dip_and_exits_on_overbought_recovery() -> None:
    symbol = _symbol()
    prices = _price_path()

    strategy = RsiBollingerReversionStrategy(
        bb_period=20,
        bb_std_dev=Decimal("2"),
        rsi_period=14,
        rsi_oversold=Decimal("30"),
        rsi_overbought=Decimal("70"),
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

    assert entry_seen, "expected a long entry on the constructed oversold dip"
    assert exit_seen, "expected the position to be flattened on the constructed overbought recovery"


def test_rsi_bollinger_reversion_stays_flat_without_enough_history() -> None:
    symbol = _symbol()
    strategy = RsiBollingerReversionStrategy(bb_period=20, rsi_period=14)
    cash_balance = Balance(asset="USDT", free=Decimal("100000"), locked=Decimal("0"), updated_at=Timestamp.now())
    portfolio = PortfolioSnapshot(positions=tuple(), balances=(cash_balance,))

    candle = _candle(symbol, 0, 100.0)
    market = MarketSnapshot(symbol=symbol, latest_candle=candle, latest_tick=None, latest_orderbook=None)
    target = strategy.on_market_data(market, portfolio)[0]

    assert target.target_quantity == Decimal(0)


def test_get_set_params_roundtrip() -> None:
    strategy = RsiBollingerReversionStrategy()
    schema_names = {spec.name for spec in strategy.get_param_schema()}
    assert schema_names == set(strategy.get_params().keys())

    strategy.set_params({"rsi_oversold": Decimal("25"), "bb_period": 25})
    assert strategy.rsi_oversold == Decimal("25")
    assert strategy.bb_period == 25
