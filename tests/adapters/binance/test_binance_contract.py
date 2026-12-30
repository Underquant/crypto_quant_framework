"""Contract tests for the Binance adapters, mirroring tests/test_mock_adapter_contract.py.

All network I/O is mocked (``BinanceRestClient.request`` is monkeypatched)
so these tests assert the adapter's *shape* and *error-handling behavior*
against the TradingInterface/MarketDataInterface contract without ever
touching a real socket -- see README section 5 "Testing requirements" and
the task's "contract tests" requirement (mock network, verify interface
shape and error paths).
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any
from unittest.mock import AsyncMock

import pytest

from adapters.binance.auth import BinanceHmacAuth
from adapters.binance.config import SPOT_TESTNET, FUTURES_TESTNET
from adapters.binance.futures_trading import BinanceFuturesTradingAdapter
from adapters.binance.spot_market_data import BinanceSpotMarketDataAdapter
from adapters.binance.spot_trading import BinanceSpotTradingAdapter
from core.order import OrderSide, OrderStatus, OrderType
from core.symbol import MarketType, Symbol
from exchange_interface.errors import InvalidSymbolError, OrderNotFoundError


def _fake_auth() -> BinanceHmacAuth:
    return BinanceHmacAuth("test-key-not-real", "test-secret-not-real")


_SPOT_EXCHANGE_INFO = {
    "symbols": [
        {
            "symbol": "BTCUSDT",
            "baseAsset": "BTC",
            "quoteAsset": "USDT",
            "status": "TRADING",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.01"},
                {"filterType": "LOT_SIZE", "stepSize": "0.0001", "minQty": "0.0001", "maxQty": "9000"},
                {"filterType": "MIN_NOTIONAL", "minNotional": "10"},
            ],
        }
    ]
}

_FUTURES_EXCHANGE_INFO = {
    "symbols": [
        {
            "symbol": "BTCUSDT",
            "baseAsset": "BTC",
            "quoteAsset": "USDT",
            "status": "TRADING",
            "filters": [
                {"filterType": "PRICE_FILTER", "tickSize": "0.1"},
                {"filterType": "LOT_SIZE", "stepSize": "0.001", "minQty": "0.001", "maxQty": "1000"},
                {"filterType": "MIN_NOTIONAL", "notional": "5"},
            ],
        }
    ]
}


def _spot_symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="binance", native_symbol="BTCUSDT")


def _perp_symbol() -> Symbol:
    return Symbol(
        base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="binance", native_symbol="BTCUSDT"
    )


def _make_spot_adapter() -> BinanceSpotTradingAdapter:
    return BinanceSpotTradingAdapter(SPOT_TESTNET, _fake_auth())


def _make_futures_adapter() -> BinanceFuturesTradingAdapter:
    return BinanceFuturesTradingAdapter(FUTURES_TESTNET, _fake_auth())


class TestSpotTradingContract:
    @pytest.fixture
    def adapter(self) -> BinanceSpotTradingAdapter:
        return _make_spot_adapter()

    async def _mock_rest(self, adapter: BinanceSpotTradingAdapter, responses: dict[str, Any]) -> AsyncMock:
        """Patch adapter._rest.request to return canned responses keyed by HTTP path."""

        async def fake_request(method: str, path: str, *, params=None, signed=False, retry_on_timestamp_error=True):
            if path == "/api/v3/exchangeInfo":
                return _SPOT_EXCHANGE_INFO
            if path in responses:
                return responses[path]
            raise AssertionError(f"unexpected call: {method} {path}")

        adapter._rest.request = fake_request  # type: ignore[assignment]
        return adapter

    async def test_place_market_order_returns_order_in_valid_state(self, adapter: BinanceSpotTradingAdapter) -> None:
        await self._mock_rest(
            adapter,
            {
                "/api/v3/order": {
                    "symbol": "BTCUSDT",
                    "orderId": 1,
                    "clientOrderId": "c1",
                    "price": "0",
                    "origQty": "0.01",
                    "executedQty": "0.01",
                    "cummulativeQuoteQty": "500",
                    "status": "FILLED",
                    "type": "MARKET",
                    "side": "BUY",
                }
            },
        )
        order = await adapter.place_order(_spot_symbol(), OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))
        assert order.status == OrderStatus.FILLED
        assert order.filled_quantity == Decimal("0.01")

    async def test_place_order_is_idempotent_on_client_order_id(self, adapter: BinanceSpotTradingAdapter) -> None:
        call_count = {"n": 0}

        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            if path == "/api/v3/exchangeInfo":
                return _SPOT_EXCHANGE_INFO
            call_count["n"] += 1
            return {
                "symbol": "BTCUSDT",
                "orderId": 1,
                "clientOrderId": params["newClientOrderId"],
                "price": "50000",
                "origQty": "0.01",
                "executedQty": "0",
                "status": "NEW",
                "type": "LIMIT",
                "side": "BUY",
            }

        adapter._rest.request = fake_request  # type: ignore[assignment]
        order1 = await adapter.place_order(
            _spot_symbol(), OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        order2 = await adapter.place_order(
            _spot_symbol(), OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        assert order1.exchange_order_id == order2.exchange_order_id
        assert call_count["n"] == 1  # second call served from local idempotency cache, no network call

    async def test_place_order_wrong_market_type_raises_invalid_symbol(self, adapter: BinanceSpotTradingAdapter) -> None:
        await self._mock_rest(adapter, {})
        with pytest.raises(InvalidSymbolError):
            await adapter.place_order(_perp_symbol(), OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    async def test_cancel_without_identifiers_raises_order_not_found(self, adapter: BinanceSpotTradingAdapter) -> None:
        await self._mock_rest(adapter, {})
        with pytest.raises(OrderNotFoundError):
            await adapter.cancel_order(_spot_symbol())

    async def test_get_trading_rules_returns_contract_spec_consistent_with_market_type(
        self, adapter: BinanceSpotTradingAdapter
    ) -> None:
        await self._mock_rest(adapter, {})
        spec = await adapter.get_trading_rules(_spot_symbol())
        assert spec.symbol.market_type == MarketType.SPOT
        assert spec.perpetual is None
        assert spec.precision.min_notional == Decimal("10")

    async def test_get_trading_rules_unknown_symbol_raises_invalid_symbol(self, adapter: BinanceSpotTradingAdapter) -> None:
        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            return {"symbols": []}

        adapter._rest.request = fake_request  # type: ignore[assignment]
        with pytest.raises(InvalidSymbolError):
            await adapter.get_trading_rules(_spot_symbol())

    async def test_get_positions_always_empty_for_spot(self, adapter: BinanceSpotTradingAdapter) -> None:
        assert await adapter.get_positions() == []


class TestFuturesTradingContract:
    @pytest.fixture
    def adapter(self) -> BinanceFuturesTradingAdapter:
        return _make_futures_adapter()

    async def test_get_trading_rules_returns_perpetual_contract_spec(self, adapter: BinanceFuturesTradingAdapter) -> None:
        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            return _FUTURES_EXCHANGE_INFO

        adapter._rest.request = fake_request  # type: ignore[assignment]
        spec = await adapter.get_trading_rules(_perp_symbol())
        assert spec.symbol.market_type == MarketType.LINEAR_PERPETUAL
        assert spec.perpetual is not None
        assert spec.precision.min_notional == Decimal("5")

    async def test_place_order_wrong_market_type_raises_invalid_symbol(self, adapter: BinanceFuturesTradingAdapter) -> None:
        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            return _FUTURES_EXCHANGE_INFO

        adapter._rest.request = fake_request  # type: ignore[assignment]
        with pytest.raises(InvalidSymbolError):
            await adapter.place_order(_spot_symbol(), OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    async def test_get_positions_filters_out_flat_entries(self, adapter: BinanceFuturesTradingAdapter) -> None:
        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            if path == "/fapi/v1/exchangeInfo":
                return _FUTURES_EXCHANGE_INFO
            if path == "/fapi/v2/positionRisk":
                return [
                    {"symbol": "BTCUSDT", "positionAmt": "0", "entryPrice": "0", "unRealizedProfit": "0"},
                    {
                        "symbol": "BTCUSDT",
                        "positionAmt": "0.5",
                        "entryPrice": "50000",
                        "unRealizedProfit": "10",
                        "leverage": "10",
                        "marginType": "cross",
                        "liquidationPrice": "45000",
                    },
                ]
            raise AssertionError(f"unexpected path {path}")

        adapter._rest.request = fake_request  # type: ignore[assignment]
        positions = await adapter.get_positions()
        assert len(positions) == 1
        assert positions[0].quantity == Decimal("0.5")
        assert positions[0].leverage == Decimal("10")

    async def test_set_margin_mode_treats_dash_4046_as_success(self, adapter: BinanceFuturesTradingAdapter) -> None:
        from core.contract import MarginMode
        from exchange_interface.errors import ExchangeError

        async def fake_request(method, path, *, params=None, signed=False, retry_on_timestamp_error=True):
            if path == "/fapi/v1/exchangeInfo":
                return _FUTURES_EXCHANGE_INFO
            if path == "/fapi/v1/marginType":
                raise ExchangeError("No need to change margin type.", raw_code=-4046)
            raise AssertionError(f"unexpected path {path}")

        adapter._rest.request = fake_request  # type: ignore[assignment]
        # Should not raise.
        await adapter.set_margin_mode(_perp_symbol(), MarginMode.ISOLATED)


class TestSpotMarketDataContract:
    async def test_subscribe_funding_rejects_spot_symbol(self) -> None:
        adapter = BinanceSpotMarketDataAdapter(SPOT_TESTNET)
        with pytest.raises(InvalidSymbolError):
            await adapter.subscribe_funding(_spot_symbol(), lambda e: None)

    def test_normalize_candle_from_recorded_fixture(self) -> None:
        adapter = BinanceSpotMarketDataAdapter(SPOT_TESTNET)
        raw = {
            "e": "kline",
            "s": "BTCUSDT",
            "k": {
                "t": 1700000000000,
                "T": 1700000059999,
                "i": "1m",
                "o": "50000.00",
                "h": "50100.00",
                "l": "49900.00",
                "c": "50050.00",
                "v": "12.5",
                "q": "625000",
                "n": 42,
                "x": True,
            },
        }
        candle = adapter.normalize_candle(raw, _spot_symbol(), "1m")
        assert candle.close == Decimal("50050.00")
        assert candle.is_closed is True

    def test_normalize_tick_aggressor_side_from_buyer_maker_flag(self) -> None:
        adapter = BinanceSpotMarketDataAdapter(SPOT_TESTNET)
        raw = {"T": 1700000000000, "p": "50000", "q": "0.1", "t": 555, "m": True}
        tick = adapter.normalize_tick(raw, _spot_symbol())
        from core.market_data import TickSide

        assert tick.side == TickSide.SELL  # buyer is maker -> aggressor (taker) was the seller

    def test_normalize_orderbook_levels(self) -> None:
        adapter = BinanceSpotMarketDataAdapter(SPOT_TESTNET)
        raw = {"lastUpdateId": 100, "bids": [["50000", "1"]], "asks": [["50001", "2"]]}
        book = adapter.normalize_orderbook(raw, _spot_symbol())
        assert book.best_bid.price == Decimal("50000")
        assert book.best_ask.price == Decimal("50001")
