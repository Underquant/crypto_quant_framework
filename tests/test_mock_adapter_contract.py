"""Contract tests for the mock adapter.

Any real exchange adapter (Binance/Bybit/Hyperliquid) should have an
analogous test module asserting the same behavioral contract against its
own implementation — see README "Testing requirements".
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.order import OrderSide, OrderStatus, OrderType
from core.symbol import Symbol
from exchange_interface.errors import (
    ExchangeTimeoutError,
    InvalidSymbolError,
    OrderNotFoundError,
    RateLimitError,
)
from exchange_interface.market_data_interface import ConnectionState
from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
from exchange_interface.mock_adapter.mock_state import FaultInjectionConfig, MockExchangeState
from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter


class TestTradingContract:
    async def test_place_market_order_fills_immediately(self, mock_trading: MockTradingAdapter, spot_symbol: Symbol) -> None:
        order = await mock_trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))
        assert order.status == OrderStatus.FILLED
        assert order.filled_quantity == Decimal("0.01")

    async def test_place_order_is_idempotent_on_client_order_id(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol
    ) -> None:
        order1 = await mock_trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        order2 = await mock_trading.place_order(
            spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        assert order1.exchange_order_id == order2.exchange_order_id

    async def test_place_order_unknown_symbol_raises_invalid_symbol(
        self, mock_trading: MockTradingAdapter
    ) -> None:
        bogus = Symbol(base="XXX", quote="YYY", market_type=__import__("core.symbol", fromlist=["MarketType"]).MarketType.SPOT, exchange="mock", native_symbol="XXXYYY")
        with pytest.raises(InvalidSymbolError):
            await mock_trading.place_order(bogus, OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    async def test_cancel_unknown_order_raises_order_not_found(self, mock_trading: MockTradingAdapter) -> None:
        with pytest.raises(OrderNotFoundError):
            await mock_trading.cancel_order(None, client_order_id="does-not-exist")  # type: ignore[arg-type]

    async def test_cancel_terminal_order_raises_order_not_found(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol
    ) -> None:
        order = await mock_trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))
        assert order.status == OrderStatus.FILLED
        with pytest.raises(OrderNotFoundError):
            await mock_trading.cancel_order(spot_symbol, client_order_id=order.client_order_id)

    async def test_partial_fill_simulation(self, mock_state: MockExchangeState, spot_symbol: Symbol) -> None:
        mock_state.fault_config = FaultInjectionConfig(partial_fill_ratio=Decimal("0.5"))
        trading = MockTradingAdapter(mock_state)
        order = await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("50000"))
        assert order.status == OrderStatus.PARTIALLY_FILLED
        assert order.filled_quantity == Decimal("0.5")
        assert order.remaining_quantity == Decimal("0.5")

    async def test_rate_limit_simulation(self, mock_state: MockExchangeState, spot_symbol: Symbol) -> None:
        mock_state.fault_config = FaultInjectionConfig(rate_limit_every_n_calls=2)
        trading = MockTradingAdapter(mock_state)
        await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))  # call 1: ok
        with pytest.raises(RateLimitError):
            await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))  # call 2: limited

    async def test_timeout_simulation(self, mock_state: MockExchangeState, spot_symbol: Symbol) -> None:
        mock_state.fault_config = FaultInjectionConfig(timeout_every_n_calls=1)
        trading = MockTradingAdapter(mock_state)
        with pytest.raises(ExchangeTimeoutError):
            await trading.place_order(spot_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))

    async def test_get_trading_rules_returns_contract_spec(
        self, mock_trading: MockTradingAdapter, spot_symbol: Symbol
    ) -> None:
        spec = await mock_trading.get_trading_rules(spot_symbol)
        assert spec.symbol.canonical == spot_symbol.canonical
        assert spec.precision.min_notional == Decimal("10")

    async def test_get_trading_rules_unknown_symbol_raises(self, mock_trading: MockTradingAdapter) -> None:
        bogus = Symbol(base="XXX", quote="YYY", market_type=__import__("core.symbol", fromlist=["MarketType"]).MarketType.SPOT, exchange="mock", native_symbol="XXXYYY")
        with pytest.raises(InvalidSymbolError):
            await mock_trading.get_trading_rules(bogus)


class TestMarketDataContract:
    async def test_candle_subscription_receives_normalized_candle(
        self, mock_market_data: MockMarketDataAdapter, spot_symbol: Symbol
    ) -> None:
        received = []
        await mock_market_data.connect()
        await mock_market_data.subscribe_candles(spot_symbol, "1m", lambda c: received.append(c))
        await mock_market_data.push_raw_candle(
            spot_symbol,
            "1m",
            {
                "open_time": 1_700_000_000_000,
                "close_time": 1_700_000_059_999,
                "open": "50000",
                "high": "50100",
                "low": "49900",
                "close": "50050",
                "volume": "12.5",
            },
        )
        assert len(received) == 1
        assert received[0].close == Decimal("50050")

    async def test_funding_subscription_rejects_spot_symbol(
        self, mock_market_data: MockMarketDataAdapter, spot_symbol: Symbol
    ) -> None:
        with pytest.raises(InvalidSymbolError):
            await mock_market_data.subscribe_funding(spot_symbol, lambda e: None)

    async def test_funding_subscription_accepts_perp_symbol(
        self, mock_market_data: MockMarketDataAdapter, perp_symbol: Symbol
    ) -> None:
        received = []
        await mock_market_data.subscribe_funding(perp_symbol, lambda e: received.append(e))
        await mock_market_data.push_raw_funding(
            perp_symbol, {"timestamp": 1_700_000_000_000, "funding_rate": "0.0001"}
        )
        assert len(received) == 1
        assert received[0].funding_rate == Decimal("0.0001")

    async def test_duplicate_message_simulation(
        self, mock_state: MockExchangeState, spot_symbol: Symbol
    ) -> None:
        mock_state.fault_config = FaultInjectionConfig(duplicate_message_every_n=1)
        adapter = MockMarketDataAdapter(mock_state)
        received = []
        await adapter.subscribe_ticks(spot_symbol, lambda t: received.append(t))
        await adapter.push_raw_tick(
            spot_symbol, {"timestamp": 1_700_000_000_000, "price": "50000", "quantity": "0.1", "side": "BUY", "trade_id": "t1"}
        )
        assert len(received) == 2  # delivered twice on purpose

    async def test_disconnect_reconnect_simulation_fires_connection_state_callback(
        self, mock_state: MockExchangeState, spot_symbol: Symbol
    ) -> None:
        mock_state.fault_config = FaultInjectionConfig(disconnect_after_n_messages=1)
        adapter = MockMarketDataAdapter(mock_state)
        states: list[ConnectionState] = []
        adapter.add_connection_state_callback(lambda s: states.append(s))
        await adapter.connect()
        await adapter.subscribe_ticks(spot_symbol, lambda t: None)
        await adapter.push_raw_tick(
            spot_symbol, {"timestamp": 1_700_000_000_000, "price": "50000", "quantity": "0.1", "side": "BUY", "trade_id": "t2"}
        )
        assert ConnectionState.RECONNECTING in states
        assert states[-1] == ConnectionState.CONNECTED

    async def test_unsubscribe_stops_delivery(
        self, mock_market_data: MockMarketDataAdapter, spot_symbol: Symbol
    ) -> None:
        received = []
        await mock_market_data.subscribe_ticks(spot_symbol, lambda t: received.append(t))
        await mock_market_data.unsubscribe(spot_symbol)
        await mock_market_data.push_raw_tick(
            spot_symbol, {"timestamp": 1_700_000_000_000, "price": "50000", "quantity": "0.1", "side": "BUY", "trade_id": "t3"}
        )
        assert received == []
