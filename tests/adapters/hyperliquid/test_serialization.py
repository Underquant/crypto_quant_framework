"""Tests that request parameters are serialized into Hyperliquid's wire shape correctly.

Focuses on the order-action payload (asset index resolution, price/size as
strings, boolean buy/sell, reduce_only, client-order-id -> cloid mapping) --
the part of the integration most likely to silently break if core.order's
Decimal/Enum types change shape upstream.
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.order import OrderSide, OrderStatus, OrderType, TimeInForce
from exchange_interface.errors import InvalidOrderParamsError, OrderNotFoundError

from adapters.hyperliquid.trading import HyperliquidPerpTrading, HyperliquidSpotTrading, _derive_cloid, _round_price
from tests.adapters.hyperliquid.conftest import FakeAuth, FakeHyperliquidRest


class TestCloidDerivation:
    def test_deterministic(self) -> None:
        assert _derive_cloid("my-order-1") == _derive_cloid("my-order-1")

    def test_distinct_ids_differ(self) -> None:
        assert _derive_cloid("order-a") != _derive_cloid("order-b")

    def test_format_is_16_byte_hex(self) -> None:
        cloid = _derive_cloid("x")
        assert cloid.startswith("0x")
        assert len(cloid) == 2 + 32  # 0x + 16 bytes * 2 hex chars


class TestOrderPayloadSerialization:
    async def test_limit_order_fields(self, symbol_registry, spot_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        trading = HyperliquidSpotTrading(fake_rest, FakeAuth(), symbol_registry)
        await trading.place_order(
            spot_symbol,
            OrderSide.SELL,
            OrderType.LIMIT,
            Decimal("2.5"),
            price=Decimal("0.91"),
            time_in_force=TimeInForce.GTC,
            client_order_id="ser-test-1",
        )
        action = fake_rest.posted_exchange[0]
        assert action["type"] == "order"
        order_payload = action["orders"][0]
        assert order_payload["a"] == symbol_registry.spot_asset_index(spot_symbol)
        assert order_payload["b"] is False  # sell
        assert order_payload["p"] == "0.91"
        assert order_payload["s"] == "2.5"
        assert order_payload["r"] is False
        assert order_payload["t"]["limit"]["tif"] == "Gtc"
        assert order_payload["c"] == _derive_cloid("ser-test-1")

    async def test_reduce_only_flag_propagates(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        await trading.place_order(
            perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), reduce_only=True
        )
        assert fake_rest.posted_exchange[0]["orders"][0]["r"] is True

    async def test_quantity_and_price_are_strings_not_floats(self, symbol_registry, perp_symbol) -> None:
        """Hyperliquid expects price/size as decimal strings; float serialization can silently
        lose precision Decimal preserves, so this is asserted explicitly."""
        fake_rest = FakeHyperliquidRest()
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        await trading.place_order(
            perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.123456789"), price=Decimal("50000.123456789")
        )
        order_payload = fake_rest.posted_exchange[0]["orders"][0]
        assert isinstance(order_payload["p"], str)
        assert isinstance(order_payload["s"], str)
        assert order_payload["p"] == "50000.123456789"
        assert order_payload["s"] == "0.123456789"

    async def test_cancel_payload_uses_asset_index_and_exchange_order_id(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        order = await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("1"))
        await trading.cancel_order(perp_symbol, client_order_id=order.client_order_id)
        cancel_action = fake_rest.posted_exchange[-1]
        assert cancel_action["type"] == "cancel"
        assert cancel_action["cancels"][0]["a"] == symbol_registry.perp_asset_index(perp_symbol)
        assert cancel_action["cancels"][0]["o"] == int(order.exchange_order_id)


class TestClientOrderIdGeneration:
    async def test_default_client_order_ids_are_unique(self, symbol_registry, perp_symbol) -> None:
        trading = HyperliquidPerpTrading(FakeHyperliquidRest(), FakeAuth(), symbol_registry)
        ids = set()
        for _ in range(50):
            order = await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("1"))
            assert order.client_order_id.startswith("hl-")
            ids.add(order.client_order_id)
        assert len(ids) == 50


class TestTimeInForce:
    async def test_fok_is_rejected(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        with pytest.raises(InvalidOrderParamsError):
            await trading.place_order(
                perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("1"),
                time_in_force=TimeInForce.FOK,
            )
        assert fake_rest.posted_exchange == []


class TestMarketPriceRounding:
    def test_round_price_sig_figs_and_direction(self) -> None:
        assert _round_price(Decimal("63000.123"), 1, round_up=True) == Decimal("63001")
        assert _round_price(Decimal("63000.123"), 1, round_up=False) == Decimal("63000")
        assert _round_price(Decimal("0.123456789"), 6, round_up=True) == Decimal("0.12346")
        assert _round_price(Decimal("0.0000123456"), 6, round_up=False) == Decimal("0.000012")
        assert _round_price(Decimal("99999.5"), 1, round_up=True) == Decimal("100000")

    async def test_market_buy_price_rounded_up_and_formatted(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.set_info_response("allMids", {perp_symbol.native_symbol: "60001.7"})
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.0100"))
        payload = fake_rest.posted_exchange[0]["orders"][0]
        assert payload["p"] == "63002"  # 63001.785 -> 5 sig figs, rounded up
        assert payload["s"] == "0.01"

    async def test_market_sell_price_rounded_down(self, symbol_registry, spot_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.set_info_response("allMids", {spot_symbol.native_symbol: "0.123456"})
        trading = HyperliquidSpotTrading(fake_rest, FakeAuth(), symbol_registry)
        await trading.place_order(spot_symbol, OrderSide.SELL, OrderType.MARKET, Decimal("10"))
        payload = fake_rest.posted_exchange[0]["orders"][0]
        assert payload["p"] == "0.11728"  # 0.1172832 -> 5 sig figs, down
        assert payload["s"] == "10"


def _filled_response(total_sz: str, avg_px: str) -> dict:
    return {
        "status": "ok",
        "response": {"type": "order", "data": {"statuses": [{"filled": {"oid": 77, "totalSz": total_sz, "avgPx": avg_px}}]}},
    }


class TestFilledResponseParsing:
    async def test_full_fill_sets_quantity_and_price(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.queue_exchange_response(_filled_response("0.5", "60000.5"))
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        order = await trading.place_order(
            perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.5"), price=Decimal("60001"), time_in_force=TimeInForce.IOC
        )
        assert order.status == OrderStatus.FILLED
        assert order.filled_quantity == Decimal("0.5")
        assert order.average_fill_price == Decimal("60000.5")
        assert order.exchange_order_id == "77"

    async def test_partial_ioc_fill_cancels_remainder(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.set_info_response("allMids", {perp_symbol.native_symbol: "60000"})
        fake_rest.queue_exchange_response(_filled_response("0.2", "60010"))
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        order = await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.5"))
        assert order.status == OrderStatus.CANCELED
        assert order.filled_quantity == Decimal("0.2")
        assert order.average_fill_price == Decimal("60010")

    async def test_partial_gtc_fill_is_partially_filled(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.queue_exchange_response(_filled_response("0.2", "60010"))
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        order = await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.5"), price=Decimal("60010"))
        assert order.status == OrderStatus.PARTIALLY_FILLED


class TestCancelWithoutExchangeId:
    async def test_cancel_without_oid_raises_and_sends_nothing(self, symbol_registry, perp_symbol) -> None:
        fake_rest = FakeHyperliquidRest()
        fake_rest.queue_exchange_response({"status": "ok", "response": {"type": "order", "data": {"statuses": [{}]}}})
        trading = HyperliquidPerpTrading(fake_rest, FakeAuth(), symbol_registry)
        order = await trading.place_order(perp_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("1"))
        assert order.exchange_order_id is None
        with pytest.raises(OrderNotFoundError):
            await trading.cancel_order(perp_symbol, client_order_id=order.client_order_id)
        assert len(fake_rest.posted_exchange) == 1
