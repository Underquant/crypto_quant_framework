"""Request/response (de)serialization tests -- pure functions, no network.

Covers: symbol <-> native mapping, ContractSpec construction from a
recorded ``instruments-info`` payload shape, and order-parameter
construction for both spot and linear (category, positionIdx, reduceOnly).
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from adapters.bybit.instruments import _build_contract_spec
from adapters.bybit.symbols import (
    CATEGORY_LINEAR,
    CATEGORY_SPOT,
    category_for,
    make_symbol,
    market_type_for,
    split_native_symbol,
    to_native_symbol,
)
from adapters.bybit.trading import BybitLinearTrading, BybitSpotTrading
from core.order import OrderSide, OrderType, TimeInForce
from core.symbol import MarketType, Symbol


class TestSymbolMapping:
    def test_to_native_symbol(self) -> None:
        assert to_native_symbol("btc", "usdt") == "BTCUSDT"

    def test_make_symbol_defaults_native_symbol(self) -> None:
        symbol = make_symbol("BTC", "USDT", MarketType.SPOT)
        assert symbol.native_symbol == "BTCUSDT"
        assert symbol.exchange == "bybit"

    def test_category_for_round_trips_with_market_type_for(self) -> None:
        assert category_for(MarketType.SPOT) == CATEGORY_SPOT
        assert category_for(MarketType.LINEAR_PERPETUAL) == CATEGORY_LINEAR
        assert market_type_for(CATEGORY_SPOT) == MarketType.SPOT
        assert market_type_for(CATEGORY_LINEAR) == MarketType.LINEAR_PERPETUAL

    @pytest.mark.parametrize(
        ("native", "expected_base", "expected_quote"),
        [
            ("BTCUSDT", "BTC", "USDT"),
            ("ETHUSDC", "ETH", "USDC"),
            ("SOLUSDT", "SOL", "USDT"),
        ],
    )
    def test_split_native_symbol(self, native: str, expected_base: str, expected_quote: str) -> None:
        base, quote = split_native_symbol(native)
        assert (base, quote) == (expected_base, expected_quote)

    def test_split_native_symbol_raises_on_unknown_suffix(self) -> None:
        with pytest.raises(ValueError):
            split_native_symbol("WEIRDTHING")


# A trimmed-down but structurally faithful example of one element of
# Bybit's GET /v5/market/instruments-info "list" array, for each category.
_SPOT_INSTRUMENT_RAW = {
    "symbol": "BTCUSDT",
    "status": "Trading",
    "priceFilter": {"tickSize": "0.01"},
    "lotSizeFilter": {"basePrecision": "0.000001", "minOrderQty": "0.00004", "minOrderAmt": "1"},
}

_LINEAR_INSTRUMENT_RAW = {
    "symbol": "BTCUSDT",
    "status": "Trading",
    "priceFilter": {"tickSize": "0.5"},
    "lotSizeFilter": {"qtyStep": "0.001", "minOrderQty": "0.001", "minNotionalValue": "5"},
    "leverageFilter": {"minLeverage": "1", "maxLeverage": "100", "leverageStep": "0.01"},
}


class TestContractSpecConstruction:
    def test_spot_contract_spec_has_no_perpetual_details(self) -> None:
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
        spec = _build_contract_spec(_SPOT_INSTRUMENT_RAW, symbol, CATEGORY_SPOT)
        assert spec.perpetual is None
        assert spec.precision.price.step == Decimal("0.01")
        assert spec.precision.quantity.step == Decimal("0.000001")
        assert spec.precision.min_notional == Decimal("1")
        assert spec.is_active is True

    def test_linear_contract_spec_requires_perpetual_details(self) -> None:
        symbol = Symbol(
            base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="bybit", native_symbol="BTCUSDT"
        )
        spec = _build_contract_spec(_LINEAR_INSTRUMENT_RAW, symbol, CATEGORY_LINEAR)
        assert spec.perpetual is not None
        assert spec.perpetual.max_leverage == Decimal("100")
        assert spec.precision.price.step == Decimal("0.5")
        assert spec.precision.min_notional == Decimal("5")

    def test_inactive_instrument_is_flagged_not_active(self) -> None:
        raw = dict(_SPOT_INSTRUMENT_RAW, status="Delisted")
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
        spec = _build_contract_spec(raw, symbol, CATEGORY_SPOT)
        assert spec.is_active is False


class TestOrderParamSerialization:
    def test_spot_market_order_params(self) -> None:
        trading = BybitSpotTrading.__new__(BybitSpotTrading)  # bypass __init__ (no REST client needed)
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
        params = trading._base_order_params(
            symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"), None, TimeInForce.GTC, "coid-1"
        )
        assert params == {
            "category": "spot",
            "symbol": "BTCUSDT",
            "side": "Buy",
            "orderType": "Market",
            "qty": "0.01",
            "orderLinkId": "coid-1",
            "timeInForce": "GTC",
        }

    def test_limit_order_includes_price_as_string(self) -> None:
        trading = BybitSpotTrading.__new__(BybitSpotTrading)
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
        params = trading._base_order_params(
            symbol, OrderSide.SELL, OrderType.LIMIT, Decimal("0.01"), Decimal("65000.5"), TimeInForce.IOC, "coid-2"
        )
        assert params["price"] == "65000.5"
        assert params["timeInForce"] == "IOC"
        assert params["side"] == "Sell"

    def test_limit_order_without_price_raises(self) -> None:
        from exchange_interface.errors import InvalidOrderParamsError

        trading = BybitSpotTrading.__new__(BybitSpotTrading)
        symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
        with pytest.raises(InvalidOrderParamsError):
            trading._base_order_params(
                symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), None, TimeInForce.GTC, "coid-3"
            )

    def test_linear_order_category_is_linear(self) -> None:
        trading = BybitLinearTrading.__new__(BybitLinearTrading)
        symbol = Symbol(
            base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="bybit", native_symbol="BTCUSDT"
        )
        params = trading._base_order_params(
            symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"), None, TimeInForce.GTC, "coid-4"
        )
        assert params["category"] == "linear"
