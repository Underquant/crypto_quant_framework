"""Contract tests for the Bybit adapter, mirroring tests/test_mock_adapter_contract.py.

All REST calls are served by an in-memory ``FakeBybitRest`` double (same
method surface as ``adapters.bybit.rest_client.BybitRestClient``, no real
network) so these assert the adapter's *behavioral* contract --
``TradingInterface``/``MarketDataInterface`` shape, exception mapping,
and the order-status state machine -- independent of whether
api-testnet.bybit.com is reachable from this sandbox (see
``test_testnet_connectivity.py`` for the real-network attempt).
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any

import pytest

from adapters.bybit.config import BybitConfig
from adapters.bybit.market_data import BybitLinearMarketData, BybitSpotMarketData
from adapters.bybit.trading import BybitLinearTrading, BybitSpotTrading
from core.contract import MarginMode
from core.order import OrderSide, OrderStatus, OrderType, TimeInForce
from core.symbol import MarketType, Symbol
from exchange_interface.errors import ExchangeError, InvalidSymbolError, OrderNotFoundError

SPOT_SYMBOL = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")
LINEAR_SYMBOL = Symbol(
    base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="bybit", native_symbol="BTCUSDT"
)


class FakeBybitRest:
    """Minimal in-memory double of BybitRestClient's method surface."""

    def __init__(self) -> None:
        self.orders: dict[str, dict[str, Any]] = {}
        self.create_order_calls = 0
        self.set_leverage_calls: list[dict[str, Any]] = []
        self.instruments: dict[tuple[str, str], dict[str, Any] | None] = {
            ("spot", "BTCUSDT"): {
                "symbol": "BTCUSDT",
                "status": "Trading",
                "priceFilter": {"tickSize": "0.01"},
                "lotSizeFilter": {"basePrecision": "0.000001", "minOrderQty": "0.00004", "minOrderAmt": "1"},
            },
            ("linear", "BTCUSDT"): {
                "symbol": "BTCUSDT",
                "status": "Trading",
                "priceFilter": {"tickSize": "0.5"},
                "lotSizeFilter": {"qtyStep": "0.001", "minOrderQty": "0.001", "minNotionalValue": "5"},
                "leverageFilter": {"maxLeverage": "100"},
            },
            ("spot", "NOPE"): None,
        }

    async def close(self) -> None:
        return None

    async def get_instruments_info(self, category: str, symbol: str | None = None) -> dict[str, Any]:
        raw = self.instruments.get((category, symbol or ""))
        return {"list": [raw] if raw else []}

    async def create_order(self, params: dict[str, Any]) -> dict[str, Any]:
        self.create_order_calls += 1
        order_id = f"FAKE-{self.create_order_calls}"
        self.orders[params["orderLinkId"]] = {
            "orderId": order_id,
            "orderLinkId": params["orderLinkId"],
            "symbol": params["symbol"],
            "side": params["side"],
            "orderType": params["orderType"],
            "qty": params["qty"],
            "price": params.get("price", "0"),
            "timeInForce": params["timeInForce"],
            "reduceOnly": params.get("reduceOnly", False),
            "orderStatus": "New",
            "cumExecQty": "0",
            "avgPrice": "0",
        }
        return {"orderId": order_id, "orderLinkId": params["orderLinkId"]}

    async def cancel_order(self, params: dict[str, Any]) -> dict[str, Any]:
        coid = params.get("orderLinkId")
        order = self.orders.get(coid) if coid else None
        if order is None:
            raise OrderNotFoundError(f"order {coid} not found", raw_code=110001)
        order["orderStatus"] = "Cancelled"
        return {"orderId": order["orderId"], "orderLinkId": coid}

    async def get_open_orders(self, params: dict[str, Any]) -> dict[str, Any]:
        coid = params.get("orderLinkId")
        if coid:
            order = self.orders.get(coid)
            if order is None or order["orderStatus"] in ("Filled", "Cancelled", "Rejected"):
                return {"list": []}
            return {"list": [order]}
        open_orders = [o for o in self.orders.values() if o["orderStatus"] not in ("Filled", "Cancelled", "Rejected")]
        return {"list": open_orders}

    async def get_order_history(self, params: dict[str, Any]) -> dict[str, Any]:
        coid = params.get("orderLinkId")
        if coid and coid in self.orders:
            return {"list": [self.orders[coid]]}
        return {"list": []}

    async def get_positions(self, params: dict[str, Any]) -> dict[str, Any]:
        return {
            "list": [
                {
                    "symbol": "BTCUSDT",
                    "side": "Buy",
                    "size": "0.5",
                    "avgPrice": "60000",
                    "unrealisedPnl": "100",
                    "cumRealisedPnl": "10",
                    "leverage": "10",
                    "tradeMode": 0,
                    "liqPrice": "40000",
                    "updatedTime": "1700000000000",
                }
            ]
        }

    async def get_wallet_balance(self, params: dict[str, Any]) -> dict[str, Any]:
        return {"list": [{"coin": [{"coin": "USDT", "walletBalance": "10000", "availableToWithdraw": "9000"}]}]}

    async def set_leverage(self, params: dict[str, Any]) -> dict[str, Any]:
        self.set_leverage_calls.append(params)
        return {}

    async def switch_margin_mode(self, params: dict[str, Any]) -> dict[str, Any]:
        return {}


@pytest.fixture
def fake_rest() -> FakeBybitRest:
    return FakeBybitRest()


@pytest.fixture
def spot_trading(fake_rest: FakeBybitRest, bybit_test_config: BybitConfig) -> BybitSpotTrading:
    return BybitSpotTrading(bybit_test_config, rest=fake_rest)  # type: ignore[arg-type]


@pytest.fixture
def linear_trading(fake_rest: FakeBybitRest, bybit_test_config: BybitConfig) -> BybitLinearTrading:
    return BybitLinearTrading(bybit_test_config, rest=fake_rest)  # type: ignore[arg-type]


class TestTradingContract:
    async def test_place_market_order_returns_new_order(self, spot_trading: BybitSpotTrading) -> None:
        order = await spot_trading.place_order(SPOT_SYMBOL, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))
        assert order.status == OrderStatus.NEW
        assert order.exchange_order_id is not None

    async def test_place_order_is_idempotent_on_client_order_id(
        self, spot_trading: BybitSpotTrading, fake_rest: FakeBybitRest
    ) -> None:
        order1 = await spot_trading.place_order(
            SPOT_SYMBOL, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        order2 = await spot_trading.place_order(
            SPOT_SYMBOL, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="dup-1"
        )
        assert order1.exchange_order_id == order2.exchange_order_id
        assert fake_rest.create_order_calls == 1  # second call never hit the network

    async def test_place_order_wrong_market_type_raises_invalid_symbol(self, spot_trading: BybitSpotTrading) -> None:
        with pytest.raises(InvalidSymbolError):
            await spot_trading.place_order(LINEAR_SYMBOL, OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    async def test_cancel_unknown_order_raises_order_not_found(self, spot_trading: BybitSpotTrading) -> None:
        with pytest.raises(OrderNotFoundError):
            await spot_trading.cancel_order(SPOT_SYMBOL, client_order_id="does-not-exist")

    async def test_cancel_updates_local_cache_to_canceled(self, spot_trading: BybitSpotTrading) -> None:
        order = await spot_trading.place_order(
            SPOT_SYMBOL, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("50000"), client_order_id="c-1"
        )
        canceled = await spot_trading.cancel_order(SPOT_SYMBOL, client_order_id="c-1")
        assert canceled.status == OrderStatus.CANCELED
        assert order.status == OrderStatus.CANCELED  # same cached object, mutated in place

    async def test_cancel_uncached_order_fetches_real_order(
        self, spot_trading: BybitSpotTrading, fake_rest: FakeBybitRest, bybit_test_config: BybitConfig
    ) -> None:
        await spot_trading.place_order(
            SPOT_SYMBOL, OrderSide.SELL, OrderType.LIMIT, Decimal("0.03"), price=Decimal("70000"), client_order_id="c-x"
        )
        fresh = BybitSpotTrading(bybit_test_config, rest=fake_rest)  # type: ignore[arg-type]
        canceled = await fresh.cancel_order(SPOT_SYMBOL, client_order_id="c-x")
        assert canceled.status == OrderStatus.CANCELED
        assert canceled.side == OrderSide.SELL
        assert canceled.quantity == Decimal("0.03")

    async def test_get_order_maps_filled_status(self, spot_trading: BybitSpotTrading, fake_rest: FakeBybitRest) -> None:
        await spot_trading.place_order(
            SPOT_SYMBOL, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"), client_order_id="c-2"
        )
        fake_rest.orders["c-2"]["orderStatus"] = "Filled"
        fake_rest.orders["c-2"]["cumExecQty"] = "0.01"
        fake_rest.orders["c-2"]["avgPrice"] = "61000"
        order = await spot_trading.get_order(SPOT_SYMBOL, client_order_id="c-2")
        assert order.status == OrderStatus.FILLED
        assert order.filled_quantity == Decimal("0.01")

    async def test_get_order_not_found_raises(self, spot_trading: BybitSpotTrading) -> None:
        with pytest.raises(OrderNotFoundError):
            await spot_trading.get_order(SPOT_SYMBOL, client_order_id="never-existed")

    async def test_get_trading_rules_unknown_symbol_raises(self, spot_trading: BybitSpotTrading) -> None:
        bogus = Symbol(base="XXX", quote="YYY", market_type=MarketType.SPOT, exchange="bybit", native_symbol="NOPE")
        with pytest.raises(InvalidSymbolError):
            await spot_trading.get_trading_rules(bogus)

    async def test_get_trading_rules_returns_contract_spec_consistent_with_market_type(
        self, spot_trading: BybitSpotTrading
    ) -> None:
        spec = await spot_trading.get_trading_rules(SPOT_SYMBOL)
        assert spec.symbol.canonical == SPOT_SYMBOL.canonical
        assert spec.perpetual is None

    async def test_spot_get_positions_is_always_empty(self, spot_trading: BybitSpotTrading) -> None:
        assert await spot_trading.get_positions() == []

    async def test_linear_get_positions_maps_fields(self, linear_trading: BybitLinearTrading) -> None:
        positions = await linear_trading.get_positions(LINEAR_SYMBOL)
        assert len(positions) == 1
        pos = positions[0]
        assert pos.leverage == Decimal("10")
        assert pos.margin_mode == MarginMode.CROSS
        assert pos.liquidation_price == Decimal("40000")

    async def test_get_balances_maps_free_and_locked(self, spot_trading: BybitSpotTrading) -> None:
        balances = await spot_trading.get_balances()
        usdt = next(b for b in balances if b.asset == "USDT")
        assert usdt.free == Decimal("9000")
        assert usdt.locked == Decimal("1000")
        assert usdt.total == Decimal("10000")

    async def test_linear_place_order_sets_position_idx_and_reduce_only(
        self, linear_trading: BybitLinearTrading, fake_rest: FakeBybitRest
    ) -> None:
        # Capture params by wrapping create_order.
        captured: dict[str, Any] = {}
        original = fake_rest.create_order

        async def capturing_create_order(params: dict[str, Any]) -> dict[str, Any]:
            captured.update(params)
            return await original(params)

        fake_rest.create_order = capturing_create_order  # type: ignore[method-assign]
        await linear_trading.place_order(
            LINEAR_SYMBOL, OrderSide.SELL, OrderType.MARKET, Decimal("0.01"), reduce_only=True
        )
        assert captured["positionIdx"] == 0
        assert captured["reduceOnly"] is True
        assert captured["category"] == "linear"

    async def test_set_leverage_swallows_not_modified_error(
        self, linear_trading: BybitLinearTrading, fake_rest: FakeBybitRest
    ) -> None:
        async def raise_not_modified(params: dict[str, Any]) -> dict[str, Any]:
            raise ExchangeError("leverage not modified", raw_code=110043)

        fake_rest.set_leverage = raise_not_modified  # type: ignore[method-assign]
        await linear_trading.set_leverage(LINEAR_SYMBOL, Decimal("10"))  # must not raise

    async def test_set_leverage_propagates_other_errors(
        self, linear_trading: BybitLinearTrading, fake_rest: FakeBybitRest
    ) -> None:
        async def raise_other(params: dict[str, Any]) -> dict[str, Any]:
            raise ExchangeError("some other failure", raw_code=10016)

        fake_rest.set_leverage = raise_other  # type: ignore[method-assign]
        with pytest.raises(ExchangeError):
            await linear_trading.set_leverage(LINEAR_SYMBOL, Decimal("10"))

    async def test_spot_set_leverage_is_a_default_no_op(self, spot_trading: BybitSpotTrading) -> None:
        await spot_trading.set_leverage(SPOT_SYMBOL, Decimal("5"))  # inherited no-op, must not raise


class TestOrderStatusMapping:
    """Directly exercises the highest-risk mapping table (see trading.py docstring)."""

    @pytest.mark.parametrize(
        ("native_status", "expected"),
        [
            ("New", OrderStatus.NEW),
            ("Created", OrderStatus.NEW),
            ("PartiallyFilled", OrderStatus.PARTIALLY_FILLED),
            ("Filled", OrderStatus.FILLED),
            ("Cancelled", OrderStatus.CANCELED),
            ("Rejected", OrderStatus.REJECTED),
        ],
    )
    async def test_status_round_trips_through_get_order(
        self, spot_trading: BybitSpotTrading, fake_rest: FakeBybitRest, native_status: str, expected: OrderStatus
    ) -> None:
        await spot_trading.place_order(SPOT_SYMBOL, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"), client_order_id="s-1")
        fake_rest.orders["s-1"]["orderStatus"] = native_status
        if expected == OrderStatus.FILLED:
            fake_rest.orders["s-1"]["cumExecQty"] = fake_rest.orders["s-1"]["qty"]
        order = await spot_trading.get_order(SPOT_SYMBOL, client_order_id="s-1")
        assert order.status == expected

    def test_unmapped_status_raises_value_error_rather_than_guessing(self) -> None:
        from adapters.bybit.trading import _map_status

        with pytest.raises(ValueError):
            _map_status("SomeFutureBybitStatusNotYetSeen")


class TestMarketDataContract:
    @pytest.fixture
    def spot_md(self, bybit_test_config: BybitConfig) -> BybitSpotMarketData:
        return BybitSpotMarketData(bybit_test_config)

    @pytest.fixture
    def linear_md(self, bybit_test_config: BybitConfig) -> BybitLinearMarketData:
        return BybitLinearMarketData(bybit_test_config)

    async def test_funding_subscription_rejects_spot_symbol(self, spot_md: BybitSpotMarketData) -> None:
        with pytest.raises(InvalidSymbolError):
            await spot_md.subscribe_funding(SPOT_SYMBOL, lambda e: None)

    async def test_subscribe_wrong_market_type_raises_invalid_symbol(self, spot_md: BybitSpotMarketData) -> None:
        with pytest.raises(InvalidSymbolError):
            await spot_md.subscribe_ticks(LINEAR_SYMBOL, lambda t: None)

    def test_normalize_candle(self, spot_md: BybitSpotMarketData) -> None:
        raw = {
            "start": 1_700_000_000_000,
            "end": 1_700_000_059_999,
            "open": "50000",
            "high": "50100",
            "low": "49900",
            "close": "50050",
            "volume": "12.5",
            "turnover": "625000",
            "confirm": True,
        }
        candle = spot_md.normalize_candle(raw, SPOT_SYMBOL, "1m")
        assert candle.close == Decimal("50050")
        assert candle.is_closed is True

    def test_normalize_tick(self, spot_md: BybitSpotMarketData) -> None:
        raw = {"T": 1_700_000_000_000, "s": "BTCUSDT", "S": "Buy", "v": "0.1", "p": "50000", "i": "t1"}
        tick = spot_md.normalize_tick(raw, SPOT_SYMBOL)
        assert tick.price == Decimal("50000")
        assert tick.trade_id == "t1"

    def test_normalize_orderbook(self, spot_md: BybitSpotMarketData) -> None:
        raw = {
            "b": [["50000", "1.5"], ["49990", "2"]],
            "a": [["50010", "1"], ["50020", "3"]],
            "ts": 1_700_000_000_000,
            "u": 123,
            "is_snapshot": True,
        }
        snapshot = spot_md.normalize_orderbook(raw, SPOT_SYMBOL)
        assert snapshot.best_bid is not None and snapshot.best_bid.price == Decimal("50000")
        assert snapshot.best_ask is not None and snapshot.best_ask.price == Decimal("50010")
        assert snapshot.sequence == 123

    def test_normalize_funding(self, linear_md: BybitLinearMarketData) -> None:
        raw = {"fundingRate": "0.0001", "nextFundingTime": "1700028800000", "ts": 1_700_000_000_000}
        event = linear_md.normalize_funding(raw, LINEAR_SYMBOL)
        assert event.funding_rate == Decimal("0.0001")
        assert event.is_settled is False
        assert event.next_funding_time is not None
