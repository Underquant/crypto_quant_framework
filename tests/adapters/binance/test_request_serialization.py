"""Unit tests for request/response serialization: order params, symbol mapping, order normalization."""
from __future__ import annotations

from decimal import Decimal

import pytest

from adapters.binance.instrument_info import build_futures_contract_spec, build_spot_contract_spec, parse_precision
from adapters.binance.order_mapping import build_order_params, normalize_order, resolve_status
from adapters.binance.symbols import SymbolMapper
from core.order import OrderSide, OrderStatus, OrderType, TimeInForce
from core.symbol import MarketType, Symbol


# --- symbol mapping ----------------------------------------------------------


class TestSymbolMapper:
    def test_load_from_exchange_info_and_round_trip(self) -> None:
        mapper = SymbolMapper("binance", MarketType.SPOT)
        mapper.load_from_exchange_info([{"symbol": "BTCUSDT", "baseAsset": "BTC", "quoteAsset": "USDT"}])
        symbol = mapper.to_symbol("BTCUSDT")
        assert symbol.base == "BTC"
        assert symbol.quote == "USDT"
        assert symbol.exchange == "binance"
        assert symbol.market_type == MarketType.SPOT
        assert mapper.to_native(symbol) == "BTCUSDT"

    def test_unknown_symbol_falls_back_to_heuristic_split(self) -> None:
        mapper = SymbolMapper("binance", MarketType.SPOT)
        symbol = mapper.to_symbol("ETHUSDT")
        assert symbol.base == "ETH"
        assert symbol.quote == "USDT"

    def test_to_native_prefers_symbols_own_native_symbol_field(self) -> None:
        mapper = SymbolMapper("binance", MarketType.LINEAR_PERPETUAL)
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="binance", native_symbol="BTCUSDT")
        assert mapper.to_native(symbol) == "BTCUSDT"


# --- order param serialization -------------------------------------------------


class TestBuildOrderParams:
    def test_market_order_params(self) -> None:
        params = build_order_params(
            "BTCUSDT", OrderSide.BUY, OrderType.MARKET, Decimal("0.01"),
            price=None, time_in_force=TimeInForce.GTC, client_order_id="abc123", reduce_only=False, is_futures=False,
        )
        assert params == {
            "symbol": "BTCUSDT",
            "side": "BUY",
            "type": "MARKET",
            "quantity": "0.01",
            "newClientOrderId": "abc123",
        }

    def test_limit_order_includes_price_and_tif(self) -> None:
        params = build_order_params(
            "BTCUSDT", OrderSide.SELL, OrderType.LIMIT, Decimal("0.5"),
            price=Decimal("51000.25"), time_in_force=TimeInForce.IOC, client_order_id="xyz", reduce_only=False, is_futures=False,
        )
        assert params["price"] == "51000.25"
        assert params["timeInForce"] == "IOC"
        assert params["type"] == "LIMIT"

    def test_limit_order_without_price_raises(self) -> None:
        with pytest.raises(ValueError):
            build_order_params(
                "BTCUSDT", OrderSide.BUY, OrderType.LIMIT, Decimal("1"),
                price=None, time_in_force=TimeInForce.GTC, client_order_id="x", reduce_only=False, is_futures=False,
            )

    def test_futures_reduce_only_flag_included_only_for_futures(self) -> None:
        futures_params = build_order_params(
            "BTCUSDT", OrderSide.SELL, OrderType.MARKET, Decimal("1"),
            price=None, time_in_force=TimeInForce.GTC, client_order_id="x", reduce_only=True, is_futures=True,
        )
        assert futures_params["reduceOnly"] == "true"

        spot_params = build_order_params(
            "BTCUSDT", OrderSide.SELL, OrderType.MARKET, Decimal("1"),
            price=None, time_in_force=TimeInForce.GTC, client_order_id="x", reduce_only=True, is_futures=False,
        )
        assert "reduceOnly" not in spot_params

    def test_quantity_never_serialized_in_scientific_notation(self) -> None:
        params = build_order_params(
            "SHIBUSDT", OrderSide.BUY, OrderType.MARKET, Decimal("0.00000001"),
            price=None, time_in_force=TimeInForce.GTC, client_order_id="x", reduce_only=False, is_futures=False,
        )
        assert "E" not in params["quantity"].upper()
        assert params["quantity"] == "0.00000001"


# --- order status mapping (HIGH RISK -- see order_mapping.py docstring) -------


class TestResolveStatus:
    @pytest.mark.parametrize(
        "native,filled,expected",
        [
            ("NEW", Decimal("0"), OrderStatus.NEW),
            ("PARTIALLY_FILLED", Decimal("0.5"), OrderStatus.PARTIALLY_FILLED),
            ("FILLED", Decimal("1"), OrderStatus.FILLED),
            ("CANCELED", Decimal("0"), OrderStatus.CANCELED),
            ("REJECTED", Decimal("0"), OrderStatus.REJECTED),
            ("EXPIRED", Decimal("0"), OrderStatus.EXPIRED),
            ("EXPIRED_IN_MATCH", Decimal("0"), OrderStatus.EXPIRED),
        ],
    )
    def test_direct_mappings(self, native: str, filled: Decimal, expected: OrderStatus) -> None:
        assert resolve_status(native, filled) == expected

    def test_pending_cancel_with_no_fill_maps_to_new(self) -> None:
        assert resolve_status("PENDING_CANCEL", Decimal("0")) == OrderStatus.NEW

    def test_pending_cancel_with_partial_fill_maps_to_partially_filled(self) -> None:
        assert resolve_status("PENDING_CANCEL", Decimal("0.3")) == OrderStatus.PARTIALLY_FILLED

    def test_unknown_status_raises_rather_than_guessing_live(self) -> None:
        # Matches Bybit: an unmapped status could be terminal, so never silently report it as live.
        with pytest.raises(ValueError):
            resolve_status("SOME_NEW_BINANCE_STATUS", Decimal("0"))


# --- order normalization from raw REST/WS payloads ----------------------------


class TestNormalizeOrder:
    def _symbol(self) -> Symbol:
        return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="binance", native_symbol="BTCUSDT")

    def test_normalize_rest_order_response(self) -> None:
        raw = {
            "symbol": "BTCUSDT",
            "orderId": 123456,
            "clientOrderId": "cqf-abc",
            "price": "50000.00",
            "origQty": "0.01000000",
            "executedQty": "0.01000000",
            "cummulativeQuoteQty": "500.00000000",
            "status": "FILLED",
            "timeInForce": "GTC",
            "type": "LIMIT",
            "side": "BUY",
            "updateTime": 1700000000000,
        }
        order = normalize_order(raw, self._symbol(), is_futures=False)
        assert order.exchange_order_id == "123456"
        assert order.client_order_id == "cqf-abc"
        assert order.status == OrderStatus.FILLED
        assert order.filled_quantity == Decimal("0.01000000")
        assert order.average_fill_price == Decimal("500.00000000") / Decimal("0.01000000")

    def test_normalize_execution_report_ws_payload(self) -> None:
        # Spot user-data stream "executionReport" uses single-letter keys.
        raw = {
            "e": "executionReport",
            "E": 1700000000000,
            "s": "BTCUSDT",
            "c": "cqf-ws-1",
            "S": "BUY",
            "o": "LIMIT",
            "f": "GTC",
            "q": "0.02000000",
            "p": "49000.00",
            "X": "PARTIALLY_FILLED",
            "i": 987654,
            "z": "0.01000000",
            "Z": "490.00000000",
        }
        order = normalize_order(raw, self._symbol(), is_futures=False)
        assert order.status == OrderStatus.PARTIALLY_FILLED
        assert order.filled_quantity == Decimal("0.01000000")
        assert order.client_order_id == "cqf-ws-1"
        assert order.exchange_order_id == "987654"

    def test_normalize_market_order_has_no_limit_price(self) -> None:
        raw = {
            "symbol": "BTCUSDT",
            "orderId": 1,
            "clientOrderId": "m1",
            "price": "0.00000000",
            "origQty": "0.01",
            "executedQty": "0.01",
            "status": "FILLED",
            "type": "MARKET",
            "side": "BUY",
        }
        order = normalize_order(raw, self._symbol(), is_futures=False)
        assert order.price is None

    def test_futures_rest_avg_price_used(self) -> None:
        raw = {
            "orderId": 7, "clientOrderId": "f1", "price": "0", "avgPrice": "61000.5", "origQty": "0.002",
            "executedQty": "0.002", "cumQuote": "122.001", "status": "FILLED", "type": "MARKET", "side": "BUY",
        }
        order = normalize_order(raw, self._symbol(), is_futures=True)
        assert order.average_fill_price == Decimal("61000.5")

    def test_futures_ws_ap_used(self) -> None:
        raw = {"c": "f2", "S": "SELL", "o": "MARKET", "q": "1", "X": "FILLED", "i": 8, "z": "1", "ap": "3000.25"}
        order = normalize_order(raw, self._symbol(), is_futures=True)
        assert order.average_fill_price == Decimal("3000.25")

    def test_futures_zero_avg_price_falls_back_to_cum_quote(self) -> None:
        raw = {
            "orderId": 9, "clientOrderId": "f3", "price": "100", "avgPrice": "0.00000", "origQty": "2",
            "executedQty": "2", "cumQuote": "201", "status": "FILLED", "type": "LIMIT", "side": "BUY",
        }
        order = normalize_order(raw, self._symbol(), is_futures=True)
        assert order.average_fill_price == Decimal("100.5")

    def test_futures_unfilled_has_no_avg_price(self) -> None:
        raw = {
            "orderId": 10, "clientOrderId": "f4", "price": "100", "avgPrice": "0", "origQty": "2",
            "executedQty": "0", "cumQuote": "0", "status": "NEW", "type": "LIMIT", "side": "BUY",
        }
        assert normalize_order(raw, self._symbol(), is_futures=True).average_fill_price is None


# --- instrument info parsing ---------------------------------------------------


class TestInstrumentInfo:
    def test_parse_precision_spot_filters(self) -> None:
        filters = [
            {"filterType": "PRICE_FILTER", "tickSize": "0.01000000"},
            {"filterType": "LOT_SIZE", "stepSize": "0.00010000", "minQty": "0.00010000", "maxQty": "9000.00000000"},
            {"filterType": "MIN_NOTIONAL", "minNotional": "10.00000000"},
        ]
        spec = parse_precision(filters, is_futures=False)
        assert spec.price.step == Decimal("0.01000000")
        assert spec.quantity.step == Decimal("0.00010000")
        assert spec.min_notional == Decimal("10.00000000")

    def test_parse_precision_futures_notional_field_name(self) -> None:
        filters = [
            {"filterType": "PRICE_FILTER", "tickSize": "0.10"},
            {"filterType": "LOT_SIZE", "stepSize": "0.001", "minQty": "0.001", "maxQty": "1000"},
            {"filterType": "MIN_NOTIONAL", "notional": "5"},
        ]
        spec = parse_precision(filters, is_futures=True)
        assert spec.min_notional == Decimal("5")

    def test_build_spot_contract_spec_has_no_perpetual_details(self) -> None:
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="binance", native_symbol="BTCUSDT")
        entry = {"status": "TRADING", "filters": []}
        spec = build_spot_contract_spec(symbol, entry)
        assert spec.perpetual is None
        assert spec.is_active is True

    def test_build_futures_contract_spec_has_perpetual_details(self) -> None:
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="binance", native_symbol="BTCUSDT")
        entry = {"status": "TRADING", "filters": []}
        spec = build_futures_contract_spec(symbol, entry)
        assert spec.perpetual is not None
        assert spec.perpetual.funding.interval_hours == 8
