"""Normalization unit tests for Hyperliquid market-data adapters.

Per README section 3.5, normalize_* are abstract methods specifically so
they can be tested with recorded/representative raw payloads independent of
any websocket. These fixtures follow Hyperliquid's documented websocket
payload shapes; see market_data.py's docstring for the caveat that they
have not been cross-checked against a live feed.
"""
from __future__ import annotations

from decimal import Decimal

from core.market_data import TickSide
from exchange_interface.auth import NullAuth

from adapters.hyperliquid.http_client import HyperliquidRestClient
from adapters.hyperliquid.market_data import HyperliquidPerpMarketData, HyperliquidSpotMarketData


def _spot_adapter() -> HyperliquidSpotMarketData:
    rest = HyperliquidRestClient("https://api.hyperliquid-testnet.xyz", NullAuth())
    return HyperliquidSpotMarketData(rest, "wss://api.hyperliquid-testnet.xyz/ws")


def _perp_adapter() -> HyperliquidPerpMarketData:
    rest = HyperliquidRestClient("https://api.hyperliquid-testnet.xyz", NullAuth())
    return HyperliquidPerpMarketData(rest, "wss://api.hyperliquid-testnet.xyz/ws")


class TestNormalizeCandle:
    def test_basic_fields(self, spot_symbol) -> None:
        adapter = _spot_adapter()
        raw = {"t": 1_700_000_000_000, "T": 1_700_000_059_999, "o": "1.23", "h": "1.30", "l": "1.20", "c": "1.25", "v": "1000", "n": 42}
        candle = adapter.normalize_candle(raw, spot_symbol, "1m")
        assert candle.open == Decimal("1.23")
        assert candle.close == Decimal("1.25")
        assert candle.high == Decimal("1.30")
        assert candle.low == Decimal("1.20")
        assert candle.volume == Decimal("1000")
        assert candle.trade_count == 42
        assert candle.open_time.epoch_ms == 1_700_000_000_000
        assert candle.interval == "1m"


class TestNormalizeTick:
    def test_buy_side(self, perp_symbol) -> None:
        adapter = _perp_adapter()
        raw = {"px": "50000.5", "sz": "0.01", "side": "B", "time": 1_700_000_000_000, "tid": "abc123"}
        tick = adapter.normalize_tick(raw, perp_symbol)
        assert tick.price == Decimal("50000.5")
        assert tick.quantity == Decimal("0.01")
        assert tick.side == TickSide.BUY
        assert tick.trade_id == "abc123"

    def test_sell_side(self, perp_symbol) -> None:
        adapter = _perp_adapter()
        raw = {"px": "100", "sz": "1", "side": "A", "time": 1_700_000_000_000, "tid": "t2"}
        tick = adapter.normalize_tick(raw, perp_symbol)
        assert tick.side == TickSide.SELL


class TestNormalizeOrderbook:
    def test_bids_and_asks(self, spot_symbol) -> None:
        adapter = _spot_adapter()
        raw = {
            "time": 1_700_000_000_000,
            "levels": [
                [{"px": "100.0", "sz": "1.0"}, {"px": "99.5", "sz": "2.0"}],
                [{"px": "100.5", "sz": "1.5"}, {"px": "101.0", "sz": "3.0"}],
            ],
        }
        snapshot = adapter.normalize_orderbook(raw, spot_symbol)
        assert len(snapshot.bids) == 2
        assert len(snapshot.asks) == 2
        assert snapshot.best_bid is not None and snapshot.best_bid.price == Decimal("100.0")
        assert snapshot.best_ask is not None and snapshot.best_ask.price == Decimal("100.5")


class TestNormalizeFunding:
    def test_funding_event_fields(self, perp_symbol) -> None:
        adapter = _perp_adapter()
        raw = {"time": 1_700_000_000_000, "funding": "0.0001", "nextFundingTime": 1_700_003_600_000}
        event = adapter.normalize_funding(raw, perp_symbol)
        assert event.funding_rate == Decimal("0.0001")
        assert event.next_funding_time is not None
        assert event.next_funding_time.epoch_ms == 1_700_003_600_000


class TestFundingSubscriptionContract:
    async def test_spot_rejects_funding_subscription(self, spot_symbol) -> None:
        import pytest

        from exchange_interface.errors import InvalidSymbolError

        adapter = _spot_adapter()
        with pytest.raises(InvalidSymbolError):
            await adapter.subscribe_funding(spot_symbol, lambda e: None)

    async def test_perp_accepts_funding_subscription_registration(self, perp_symbol, symbol_registry) -> None:
        adapter = _perp_adapter()
        adapter.registry = symbol_registry
        # subscribe_funding calls self._ws.subscribe which would try a real
        # socket; patch it out since this test only checks registration logic.
        adapter._ws.subscribe = _no_op_async
        await adapter.subscribe_funding(perp_symbol, lambda e: None)
        assert perp_symbol.native_symbol in adapter._funding_subs


async def _no_op_async(*args, **kwargs) -> None:
    return None
