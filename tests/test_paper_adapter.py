"""Paper-trading adapter: simulated fills/fees/PnL, limit crossing, persistence, registry."""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.order import OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import PositionSide
from core.symbol import MarketType, Symbol
from exchange_interface.errors import InsufficientBalanceError, InvalidOrderParamsError, OrderNotFoundError
from exchange_interface.paper_adapter import PaperConfig, PaperTradingAdapter, StaticPriceSource
from exchange_interface.registry import available_adapters, create_adapter_pair

SPOT = Symbol("BTC", "USDT", MarketType.SPOT, "paper", "BTCUSDT")
PERP = Symbol("BTC", "USDT", MarketType.LINEAR_PERPETUAL, "paper", "BTCUSDT")


def _spot(tmp_path, prices=None, **overrides):
    source = StaticPriceSource(prices or {"BTCUSDT": 100})
    cfg = dict(state_path=tmp_path / "paper.json", initial_quote=Decimal("1000"), slippage_bps=Decimal("0"),
               taker_fee_rate=Decimal("0.001"), maker_fee_rate=Decimal("0.0005"))
    cfg.update(overrides)
    return PaperTradingAdapter(PaperConfig(**cfg), price_source=source), source


def _balances(bals):
    return {b.asset: b for b in bals}


async def test_market_buy_fills_at_ask_with_slippage_and_taker_fee(tmp_path):
    adapter, source = _spot(tmp_path, slippage_bps=Decimal("10"))
    source.set_price("BTCUSDT", bid=99, ask=101)
    order = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("2"), client_order_id="b1")
    fill = Decimal("101") * Decimal("1.001")
    assert order.status == OrderStatus.FILLED
    assert order.average_fill_price == fill
    bals = _balances(await adapter.get_balances())
    assert bals["BTC"].total == Decimal("2")
    assert bals["USDT"].total == Decimal("1000") - 2 * fill - 2 * fill * Decimal("0.001")
    summary = await adapter.account_summary()
    assert Decimal(summary["fees_paid"]) == 2 * fill * Decimal("0.001")


async def test_sell_realizes_pnl_and_position_tracks_avg_entry(tmp_path):
    adapter, source = _spot(tmp_path, taker_fee_rate=Decimal("0"))
    await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("1"))
    source.set_price("BTCUSDT", 120)
    await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("1"))
    [pos] = await adapter.get_positions()
    assert pos.side == PositionSide.LONG and pos.quantity == 2 and pos.entry_price == Decimal("110")
    source.set_price("BTCUSDT", 130)
    await adapter.place_order(SPOT, OrderSide.SELL, OrderType.MARKET, Decimal("1"))
    [pos] = await adapter.get_positions()
    assert pos.realized_pnl == Decimal("20")
    summary = await adapter.account_summary()
    assert Decimal(summary["equity"]) == Decimal("1000") - 100 - 120 + 130 + 130
    assert Decimal(summary["total_pnl"]) == Decimal("40")


async def test_limit_order_rests_then_fills_when_price_crosses(tmp_path):
    adapter, source = _spot(tmp_path)
    order = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("90"), client_order_id="l1")
    assert order.status == OrderStatus.NEW
    bals = _balances(await adapter.get_balances())
    assert bals["USDT"].locked == Decimal("90") * Decimal("1.0005")
    source.set_price("BTCUSDT", 95)
    assert (await adapter.get_order(SPOT, client_order_id="l1")).status == OrderStatus.NEW
    source.set_price("BTCUSDT", 89)
    filled = await adapter.get_order(SPOT, client_order_id="l1")
    assert filled.status == OrderStatus.FILLED and filled.average_fill_price == Decimal("90")
    bals = _balances(await adapter.get_balances())
    assert bals["USDT"].locked == 0
    assert bals["USDT"].total == Decimal("1000") - 90 - Decimal("90") * Decimal("0.0005")  # maker fee
    assert await adapter.get_open_orders() == []


async def test_marketable_limit_fills_immediately_and_ioc_expires(tmp_path):
    adapter, _ = _spot(tmp_path)
    taker = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("105"))
    assert taker.status == OrderStatus.FILLED and taker.average_fill_price == Decimal("100")
    ioc = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("50"), time_in_force=TimeInForce.IOC)
    assert ioc.status == OrderStatus.EXPIRED


async def test_cancel_and_rejections(tmp_path):
    adapter, _ = _spot(tmp_path)
    order = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("50"), client_order_id="x")
    assert (await adapter.cancel_order(SPOT, client_order_id="x")).status == OrderStatus.CANCELED
    with pytest.raises(OrderNotFoundError):
        await adapter.cancel_order(SPOT, client_order_id="x")
    with pytest.raises(InsufficientBalanceError):
        await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("20"))
    with pytest.raises(InsufficientBalanceError):
        await adapter.place_order(SPOT, OrderSide.SELL, OrderType.MARKET, Decimal("1"))
    with pytest.raises(InvalidOrderParamsError):
        await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))  # below min notional
    assert order.client_order_id == "x"


async def test_client_order_id_dedupe(tmp_path):
    adapter, _ = _spot(tmp_path)
    first = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("1"), client_order_id="same")
    second = await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("1"), client_order_id="same")
    assert first.exchange_order_id == second.exchange_order_id
    assert _balances(await adapter.get_balances())["BTC"].total == 1


async def test_state_persists_across_restarts(tmp_path):
    adapter, source = _spot(tmp_path)
    await adapter.place_order(SPOT, OrderSide.BUY, OrderType.MARKET, Decimal("3"))
    await adapter.place_order(SPOT, OrderSide.SELL, OrderType.LIMIT, Decimal("1"), price=Decimal("150"), client_order_id="rest")
    reopened = PaperTradingAdapter(PaperConfig(state_path=tmp_path / "paper.json", initial_quote=Decimal("999999")), price_source=source)
    bals = _balances(await reopened.get_balances())
    assert bals["BTC"].total == 3 and bals["BTC"].locked == 1
    assert bals["USDT"].total < 1000  # initial_quote of the new config is ignored: the file wins
    assert [o.client_order_id for o in await reopened.get_open_orders()] == ["rest"]


async def test_perpetual_short_flip_realized_pnl_and_margin(tmp_path):
    source = StaticPriceSource({"BTCUSDT": 100})
    adapter = PaperTradingAdapter(
        PaperConfig(market="perpetual", state_path=None, initial_quote=Decimal("1000"), slippage_bps=Decimal("0"),
                    taker_fee_rate=Decimal("0"), leverage=Decimal("2")),
        price_source=source,
    )
    await adapter.place_order(PERP, OrderSide.SELL, OrderType.MARKET, Decimal("3"))
    source.set_price("BTCUSDT", 90)
    await adapter.place_order(PERP, OrderSide.BUY, OrderType.MARKET, Decimal("5"))
    [pos] = await adapter.get_positions()
    assert pos.side == PositionSide.LONG and pos.quantity == 2 and pos.entry_price == 90
    assert pos.realized_pnl == Decimal("30") and pos.liquidation_price is not None
    [bal] = await adapter.get_balances()
    assert bal.total == Decimal("1030") and bal.locked == Decimal("90")  # 2 * 90 / 2x
    with pytest.raises(InvalidOrderParamsError):
        await adapter.place_order(PERP, OrderSide.BUY, OrderType.MARKET, Decimal("1"), reduce_only=True)
    with pytest.raises(InsufficientBalanceError):
        await adapter.place_order(PERP, OrderSide.BUY, OrderType.MARKET, Decimal("100"))
    assert adapter.margin_ratio() > 1


async def test_registry_builds_paper_pair(tmp_path):
    assert ("paper", "spot") in available_adapters() and ("paper", "perpetual") in available_adapters()
    source = StaticPriceSource({"BTCUSDT": 100})
    pair = await create_adapter_pair("paper", "spot", price_source=source,
                                     config=PaperConfig(state_path=tmp_path / "p.json", initial_quote=Decimal("500")))
    assert pair.exchange == "paper"
    spec = await pair.trading.get_trading_rules(SPOT)
    assert spec.perpetual is None and spec.precision.min_notional == Decimal("5")
    assert _balances(await pair.trading.get_balances())["USDT"].total == Decimal("500")
