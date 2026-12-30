"""Contract tests for HyperliquidSpotTrading, mirroring tests/test_mock_adapter_contract.py
(README section 5: "Any new exchange adapter must pass an equivalent suite").

Uses FakeHyperliquidRest (conftest.py) instead of a real network connection
-- no real funds, no real network, per the task's constraints.
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.order import OrderSide, OrderStatus, OrderType
from core.symbol import MarketType, Symbol
from exchange_interface.errors import InvalidSymbolError, OrderNotFoundError

from adapters.hyperliquid.trading import HyperliquidSpotTrading
from tests.adapters.hyperliquid.conftest import FakeAuth, FakeHyperliquidRest


def _trading(fake_rest: FakeHyperliquidRest, registry) -> HyperliquidSpotTrading:
    return HyperliquidSpotTrading(fake_rest, FakeAuth(), registry)


class TestSpotTradingContract:
    async def test_place_limit_order_returns_valid_order(self, fake_rest, symbol_registry, spot_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("0.5"))
        assert order.status in (OrderStatus.NEW, OrderStatus.FILLED, OrderStatus.PARTIALLY_FILLED)
        assert order.exchange_order_id is not None

    async def test_place_market_order_fetches_reference_price(self, fake_rest, symbol_registry, spot_symbol) -> None:
        fake_rest.set_info_response("allMids", {spot_symbol.native_symbol: "0.80"})
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("1"))
        assert order.exchange_order_id is not None
        # market orders are translated to an aggressively-priced IOC limit
        placed_action = fake_rest.posted_exchange[0]
        assert placed_action["orders"][0]["t"]["limit"]["tif"] == "Ioc"

    async def test_place_order_idempotent_on_client_order_id(self, fake_rest, symbol_registry, spot_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        o1 = await trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("0.5"), client_order_id="dup-1"
        )
        o2 = await trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("0.5"), client_order_id="dup-1"
        )
        assert o1.exchange_order_id == o2.exchange_order_id
        # Only one /exchange call should have actually been sent.
        assert len(fake_rest.posted_exchange) == 1

    async def test_place_order_unknown_symbol_raises_invalid_symbol(self, fake_rest, symbol_registry) -> None:
        trading = _trading(fake_rest, symbol_registry)
        bogus = Symbol(base="ZZZ", quote="USDC", market_type=MarketType.SPOT, exchange="hyperliquid", native_symbol="ZZZ/USDC")
        with pytest.raises(InvalidSymbolError):
            await trading.place_order(bogus, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("1"))

    async def test_cancel_unknown_order_raises_order_not_found(self, fake_rest, symbol_registry) -> None:
        trading = _trading(fake_rest, symbol_registry)
        with pytest.raises(OrderNotFoundError):
            await trading.cancel_order(None, client_order_id="does-not-exist")  # type: ignore[arg-type]

    async def test_cancel_terminal_order_raises_order_not_found(self, fake_rest, symbol_registry, spot_symbol) -> None:
        fake_rest.queue_exchange_response(
            {"status": "ok", "response": {"type": "order", "data": {"statuses": [{"filled": {"oid": 1, "totalSz": "1", "avgPx": "0.5"}}]}}}
        )
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("0.5"))
        assert order.status == OrderStatus.FILLED
        with pytest.raises(OrderNotFoundError):
            await trading.cancel_order(spot_symbol, client_order_id=order.client_order_id)

    async def test_cancel_resting_order_transitions_to_canceled(self, fake_rest, symbol_registry, spot_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("0.5"))
        assert order.status == OrderStatus.NEW
        canceled = await trading.cancel_order(spot_symbol, client_order_id=order.client_order_id)
        assert canceled.status == OrderStatus.CANCELED

    async def test_order_rejection_is_surfaced(self, fake_rest, symbol_registry, spot_symbol) -> None:
        fake_rest.queue_exchange_response(
            {"status": "ok", "response": {"type": "order", "data": {"statuses": [{"error": "Order size below minimum"}]}}}
        )
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.0001"), price=Decimal("0.5"))
        assert order.status == OrderStatus.REJECTED
        assert order.rejection_reason == "Order size below minimum"

    async def test_get_trading_rules_returns_contract_spec(self, fake_rest, symbol_registry, spot_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        spec = await trading.get_trading_rules(spot_symbol)
        assert spec.symbol.canonical == spot_symbol.canonical
        assert spec.perpetual is None

    async def test_get_trading_rules_unknown_symbol_raises(self, fake_rest, symbol_registry) -> None:
        trading = _trading(fake_rest, symbol_registry)
        bogus = Symbol(base="ZZZ", quote="USDC", market_type=MarketType.SPOT, exchange="hyperliquid", native_symbol="ZZZ/USDC")
        with pytest.raises(InvalidSymbolError):
            await trading.get_trading_rules(bogus)

    async def test_get_positions_always_empty_for_spot(self, fake_rest, symbol_registry) -> None:
        trading = _trading(fake_rest, symbol_registry)
        assert await trading.get_positions() == []

    async def test_get_balances_parses_response(self, fake_rest, symbol_registry) -> None:
        fake_rest.set_info_response(
            "spotClearinghouseState", {"balances": [{"coin": "USDC", "total": "100.0", "hold": "10.0"}]}
        )
        trading = _trading(fake_rest, symbol_registry)
        balances = await trading.get_balances()
        assert len(balances) == 1
        assert balances[0].asset == "USDC"
        assert balances[0].free == Decimal("90.0")
        assert balances[0].locked == Decimal("10.0")
