"""Top-level integration conformance suite.

Runs the SAME interface-contract assertions against the mock adapter and
all three real-exchange adapters (Binance, Bybit, Hyperliquid), across
every supported (exchange, market) combination: binance-spot,
binance-perpetual, bybit-spot, bybit-perpetual, hyperliquid-spot,
hyperliquid-perpetual, plus "mock" as the reference target -- 7 targets
total, matching the task's "6 real combinations + mock" requirement.

IMPORTANT -- what this file does and does NOT prove
-----------------------------------------------------
Every real adapter here is wired to an in-memory Fake/mock REST double
(mirroring the same kind of double each adapter's own unit/contract test
suite already uses -- see ``tests/adapters/<exchange>/``), never a real
socket. That means these assertions verify:

* method signatures match the ``TradingInterface``/``MarketDataInterface``
  abstract contract (every adapter actually implements every abstract
  method with a compatible call shape),
* the SAME unified exception types (``InvalidSymbolError``,
  ``OrderNotFoundError``, ...) are raised for the SAME situations across
  all three exchanges and the mock reference implementation,
* ``place_order``/``get_trading_rules`` return the unified ``core.*``
  shapes (``Order``, ``ContractSpec``) with fields consistent with the
  requested market type.

It does **NOT** and cannot prove that any adapter's real wire-format
parsing, signing, or error-code mapping is correct against the real
Binance/Bybit/Hyperliquid APIs -- none of this suite makes a network call.
See the top-level ``DELIVERY_NOTES.md`` "Known risks & unverified items"
section for exactly what is and is not verified, and by what.
"""
from __future__ import annotations

from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from decimal import Decimal
from typing import Any

import pytest

from core.order import OrderSide, OrderStatus, OrderType
from core.symbol import MarketType, Symbol
from exchange_interface.errors import InvalidSymbolError, OrderNotFoundError
from exchange_interface.market_data_interface import MarketDataInterface
from exchange_interface.trading_interface import TradingInterface

# ---------------------------------------------------------------------------
# Shared target description
# ---------------------------------------------------------------------------


@dataclass
class ConformanceTarget:
    """Everything one (exchange, market) combination needs for the shared assertions."""

    label: str
    trading: TradingInterface
    valid_symbol: Symbol
    bogus_symbol: Symbol
    wrong_market_symbol: Symbol
    """Same exchange, opposite market_type -- used to probe cross-market rejection."""
    market_data: MarketDataInterface | None = None
    extra_cleanup: list[Callable[[], Awaitable[None]]] = field(default_factory=list)


def _symbol(exchange: str, market: MarketType, native: str, base: str = "BTC", quote: str = "USDT") -> Symbol:
    return Symbol(base=base, quote=quote, market_type=market, exchange=exchange, native_symbol=native)


# ---------------------------------------------------------------------------
# mock
# ---------------------------------------------------------------------------


async def _build_mock() -> ConformanceTarget:
    from core.contract import ContractSpec
    from core.precision import PrecisionRule, PrecisionSpec
    from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
    from exchange_interface.mock_adapter.mock_state import MockExchangeState
    from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter

    spot = _symbol("mock", MarketType.SPOT, "BTCUSDT")
    perp = _symbol("mock", MarketType.LINEAR_PERPETUAL, "BTCUSDT-PERP")
    bogus = _symbol("mock", MarketType.SPOT, "XXXYYY", base="XXX", quote="YYY")

    state = MockExchangeState()
    precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("10"),
    )
    state.register_contract(ContractSpec(symbol=spot, precision=precision, is_active=True))
    return ConformanceTarget(
        label="mock",
        trading=MockTradingAdapter(state),
        valid_symbol=spot,
        bogus_symbol=bogus,
        wrong_market_symbol=perp,
        market_data=MockMarketDataAdapter(state),
    )


# ---------------------------------------------------------------------------
# Binance (spot + perpetual) -- monkeypatches BinanceRestClient.request,
# mirroring tests/adapters/binance/test_binance_contract.py.
# ---------------------------------------------------------------------------

_BINANCE_SPOT_EXCHANGE_INFO = {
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

_BINANCE_FUTURES_EXCHANGE_INFO = {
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


def _binance_order_response(params: dict[str, Any], *, status: str = "FILLED") -> dict[str, Any]:
    qty = params.get("quantity", "0")
    return {
        "symbol": params["symbol"],
        "orderId": 1,
        "clientOrderId": params.get("newClientOrderId", "c1"),
        "price": params.get("price", "0"),
        "origQty": qty,
        "executedQty": qty if status == "FILLED" else "0",
        "cummulativeQuoteQty": "0",
        "status": status,
        "type": params.get("type", "MARKET"),
        "side": params.get("side", "BUY"),
    }


async def _build_binance_spot() -> ConformanceTarget:
    from adapters.binance.auth import BinanceHmacAuth
    from adapters.binance.config import SPOT_TESTNET
    from adapters.binance.spot_trading import BinanceSpotTradingAdapter

    auth = BinanceHmacAuth("test-key-not-real", "test-secret-not-real")
    adapter = BinanceSpotTradingAdapter(SPOT_TESTNET, auth)

    async def fake_request(method: str, path: str, *, params=None, signed=False, retry_on_timestamp_error=True):
        if path == "/api/v3/exchangeInfo":
            return _BINANCE_SPOT_EXCHANGE_INFO
        if method == "POST" and path == "/api/v3/order":
            return _binance_order_response(params or {})
        if method == "DELETE" and path == "/api/v3/order":
            raise OrderNotFoundError("Unknown order sent.", raw_code=-2011)
        raise AssertionError(f"unexpected call {method} {path}")

    adapter._rest.request = fake_request  # type: ignore[assignment]
    return ConformanceTarget(
        label="binance-spot",
        trading=adapter,
        valid_symbol=_symbol("binance", MarketType.SPOT, "BTCUSDT"),
        bogus_symbol=_symbol("binance", MarketType.SPOT, "XXXYYY", base="XXX", quote="YYY"),
        wrong_market_symbol=_symbol("binance", MarketType.LINEAR_PERPETUAL, "BTCUSDT"),
    )


async def _build_binance_perpetual() -> ConformanceTarget:
    from adapters.binance.auth import BinanceHmacAuth
    from adapters.binance.config import FUTURES_TESTNET
    from adapters.binance.futures_trading import BinanceFuturesTradingAdapter

    auth = BinanceHmacAuth("test-key-not-real", "test-secret-not-real")
    adapter = BinanceFuturesTradingAdapter(FUTURES_TESTNET, auth)

    async def fake_request(method: str, path: str, *, params=None, signed=False, retry_on_timestamp_error=True):
        if path == "/fapi/v1/exchangeInfo":
            return _BINANCE_FUTURES_EXCHANGE_INFO
        if method == "POST" and path == "/fapi/v1/order":
            return _binance_order_response(params or {})
        if method == "DELETE" and path == "/fapi/v1/order":
            raise OrderNotFoundError("Unknown order sent.", raw_code=-2011)
        raise AssertionError(f"unexpected call {method} {path}")

    adapter._rest.request = fake_request  # type: ignore[assignment]
    return ConformanceTarget(
        label="binance-perpetual",
        trading=adapter,
        valid_symbol=_symbol("binance", MarketType.LINEAR_PERPETUAL, "BTCUSDT"),
        bogus_symbol=_symbol("binance", MarketType.LINEAR_PERPETUAL, "XXXYYY", base="XXX", quote="YYY"),
        wrong_market_symbol=_symbol("binance", MarketType.SPOT, "BTCUSDT"),
    )


# ---------------------------------------------------------------------------
# Bybit (spot + linear) -- in-memory FakeBybitRest, mirroring
# tests/adapters/bybit/test_bybit_contract.py's double of the same name.
# ---------------------------------------------------------------------------


class _FakeBybitRest:
    """Minimal in-memory stand-in for BybitRestClient used only by this suite."""

    def __init__(self, category: str) -> None:
        self._category = category
        self.orders: dict[str, dict[str, Any]] = {}
        self._next_id = 1
        self.instruments: dict[str, dict[str, Any]] = {
            "BTCUSDT": {
                "symbol": "BTCUSDT",
                "status": "Trading",
                "priceFilter": {"tickSize": "0.01"},
                "lotSizeFilter": {
                    "basePrecision": "0.000001",
                    "qtyStep": "0.001",
                    "minOrderQty": "0.00004",
                    "minOrderAmt": "1",
                    "minNotionalValue": "5",
                },
                "leverageFilter": {"maxLeverage": "100"},
            }
        }

    async def close(self) -> None:
        return None

    async def get_instruments_info(self, category: str, symbol: str | None = None) -> dict[str, Any]:
        raw = self.instruments.get(symbol or "")
        return {"list": [raw] if raw else []}

    async def create_order(self, params: dict[str, Any]) -> dict[str, Any]:
        order_id = f"FAKE-{self._next_id}"
        self._next_id += 1
        self.orders[params["orderLinkId"]] = {
            "orderId": order_id,
            "orderLinkId": params["orderLinkId"],
            "symbol": params["symbol"],
            "side": params["side"],
            "orderType": params["orderType"],
            "qty": params["qty"],
            "price": params.get("price", "0"),
            "timeInForce": params.get("timeInForce", "GTC"),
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
        return {"list": []}

    async def get_order_history(self, params: dict[str, Any]) -> dict[str, Any]:
        return {"list": []}

    async def get_positions(self, params: dict[str, Any]) -> dict[str, Any]:
        return {"list": []}

    async def get_wallet_balance(self, params: dict[str, Any]) -> dict[str, Any]:
        return {"list": [{"coin": [{"coin": "USDT", "walletBalance": "10000", "availableToWithdraw": "9000"}]}]}

    async def set_leverage(self, params: dict[str, Any]) -> dict[str, Any]:
        return {}

    async def switch_margin_mode(self, params: dict[str, Any]) -> dict[str, Any]:
        return {}


async def _build_bybit_spot() -> ConformanceTarget:
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.trading import BybitSpotTrading

    config = BybitConfig(api_key="test-key-not-real", api_secret="test-secret-not-real", is_testnet=True, recv_window_ms=5000)
    fake_rest = _FakeBybitRest("spot")
    trading = BybitSpotTrading(config, rest=fake_rest)  # type: ignore[arg-type]
    return ConformanceTarget(
        label="bybit-spot",
        trading=trading,
        valid_symbol=_symbol("bybit", MarketType.SPOT, "BTCUSDT"),
        bogus_symbol=_symbol("bybit", MarketType.SPOT, "NOPE", base="XXX", quote="YYY"),
        wrong_market_symbol=_symbol("bybit", MarketType.LINEAR_PERPETUAL, "BTCUSDT"),
    )


async def _build_bybit_perpetual() -> ConformanceTarget:
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.trading import BybitLinearTrading

    config = BybitConfig(api_key="test-key-not-real", api_secret="test-secret-not-real", is_testnet=True, recv_window_ms=5000)
    fake_rest = _FakeBybitRest("linear")
    trading = BybitLinearTrading(config, rest=fake_rest)  # type: ignore[arg-type]
    return ConformanceTarget(
        label="bybit-perpetual",
        trading=trading,
        valid_symbol=_symbol("bybit", MarketType.LINEAR_PERPETUAL, "BTCUSDT"),
        bogus_symbol=_symbol("bybit", MarketType.LINEAR_PERPETUAL, "NOPE", base="XXX", quote="YYY"),
        wrong_market_symbol=_symbol("bybit", MarketType.SPOT, "BTCUSDT"),
    )


# ---------------------------------------------------------------------------
# Hyperliquid (spot + perpetual) -- in-memory FakeHyperliquidRest, mirroring
# tests/adapters/hyperliquid/conftest.py's double of the same name.
# ---------------------------------------------------------------------------


class _FakeHyperliquidRest:
    """Minimal in-memory stand-in for HyperliquidRestClient used only by this suite."""

    def __init__(self) -> None:
        self._next_oid = 1000

    # Market orders are priced off allMids (see HyperliquidTradingBase._reference_mid_price),
    # so the double must expose a mid for every valid symbol, keyed by native name.
    _ALL_MIDS = {"BTC": "60000", "PURR/USDC": "0.80"}

    async def post_info(self, body: dict) -> object:
        if body.get("type") == "allMids":
            return dict(self._ALL_MIDS)
        return {}

    async def post_exchange(self, action: dict) -> object:
        oid = self._next_oid
        self._next_oid += 1
        if action.get("type") == "order":
            return {"status": "ok", "response": {"type": "order", "data": {"statuses": [{"resting": {"oid": oid}}]}}}
        if action.get("type") == "cancel":
            return {"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}}
        return {"status": "ok", "response": {}}


class _FakeHyperliquidAuth:
    """Minimal AuthStrategy stand-in exposing only identity(); post_exchange above never calls sign()."""

    def identity(self) -> str:
        return "0x" + "ab" * 20

    def sign(self, method: str, path: str, params: dict) -> Any:  # pragma: no cover - unused by the fake rest
        raise AssertionError("the fake Hyperliquid REST double never calls AuthStrategy.sign()")


async def _build_hyperliquid_spot() -> ConformanceTarget:
    from adapters.hyperliquid.symbols import SpotAssetInfo, SymbolRegistry
    from adapters.hyperliquid.trading import HyperliquidSpotTrading

    registry = SymbolRegistry()
    registry.register_spot(SpotAssetInfo(asset_index=10000, base="PURR", quote="USDC", native_pair_name="PURR/USDC", sz_decimals=2))
    trading = HyperliquidSpotTrading(_FakeHyperliquidRest(), _FakeHyperliquidAuth(), registry)
    return ConformanceTarget(
        label="hyperliquid-spot",
        trading=trading,
        valid_symbol=_symbol("hyperliquid", MarketType.SPOT, "PURR/USDC", base="PURR", quote="USDC"),
        bogus_symbol=_symbol("hyperliquid", MarketType.SPOT, "NOPE/USDC", base="NOPE", quote="USDC"),
        wrong_market_symbol=_symbol("hyperliquid", MarketType.LINEAR_PERPETUAL, "BTC", base="BTC", quote="USDC"),
    )


async def _build_hyperliquid_perpetual() -> ConformanceTarget:
    from adapters.hyperliquid.symbols import PerpAssetInfo, SymbolRegistry
    from adapters.hyperliquid.trading import HyperliquidPerpTrading

    registry = SymbolRegistry()
    registry.register_perp(PerpAssetInfo(asset_index=3, coin="BTC", sz_decimals=5))
    trading = HyperliquidPerpTrading(_FakeHyperliquidRest(), _FakeHyperliquidAuth(), registry)
    return ConformanceTarget(
        label="hyperliquid-perpetual",
        trading=trading,
        valid_symbol=_symbol("hyperliquid", MarketType.LINEAR_PERPETUAL, "BTC", base="BTC", quote="USDC"),
        bogus_symbol=_symbol("hyperliquid", MarketType.LINEAR_PERPETUAL, "NOPE", base="NOPE", quote="USDC"),
        wrong_market_symbol=_symbol("hyperliquid", MarketType.SPOT, "PURR/USDC", base="PURR", quote="USDC"),
    )


# ---------------------------------------------------------------------------
# Registry of targets + the shared assertion suite
# ---------------------------------------------------------------------------

_BUILDERS: dict[str, Callable[[], Awaitable[ConformanceTarget]]] = {
    "mock": _build_mock,
    "binance-spot": _build_binance_spot,
    "binance-perpetual": _build_binance_perpetual,
    "bybit-spot": _build_bybit_spot,
    "bybit-perpetual": _build_bybit_perpetual,
    "hyperliquid-spot": _build_hyperliquid_spot,
    "hyperliquid-perpetual": _build_hyperliquid_perpetual,
}


async def _assert_trading_conformance(target: ConformanceTarget) -> None:
    trading = target.trading
    assert isinstance(trading, TradingInterface), f"{target.label}: not a TradingInterface"

    # 1. A market order returns an Order in a sensible (non-terminal-failure) state.
    order = await trading.place_order(target.valid_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("0.01"))
    assert order.status in (
        OrderStatus.NEW,
        OrderStatus.FILLED,
        OrderStatus.PARTIALLY_FILLED,
    ), f"{target.label}: unexpected status {order.status}"
    assert order.symbol.market_type == target.valid_symbol.market_type

    # 2. Idempotent resubmission with the same client_order_id (every adapter in this
    #    repo implements a process-local cache for this -- see each README's
    #    "known limitations" for exactly what guarantee that does/doesn't extend to).
    coid = f"conformance-{target.label}"
    first = await trading.place_order(
        target.valid_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("100"), client_order_id=coid
    )
    second = await trading.place_order(
        target.valid_symbol, OrderSide.BUY, OrderType.LIMIT, Decimal("0.01"), price=Decimal("100"), client_order_id=coid
    )
    assert first.exchange_order_id == second.exchange_order_id, f"{target.label}: idempotency contract violated"

    # 3. An unknown symbol raises InvalidSymbolError.
    with pytest.raises(InvalidSymbolError):
        await trading.place_order(target.bogus_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    # 4. A symbol of the wrong market type for this adapter instance also raises
    #    InvalidSymbolError (e.g. a perpetual symbol handed to a spot-only adapter).
    with pytest.raises(InvalidSymbolError):
        await trading.place_order(target.wrong_market_symbol, OrderSide.BUY, OrderType.MARKET, Decimal("1"))

    # 5. Canceling a never-placed order raises OrderNotFoundError.
    with pytest.raises(OrderNotFoundError):
        await trading.cancel_order(target.valid_symbol, client_order_id=f"{coid}-does-not-exist")

    # 6. get_trading_rules returns a ContractSpec consistent with the symbol's market type.
    spec = await trading.get_trading_rules(target.valid_symbol)
    assert spec.symbol.market_type == target.valid_symbol.market_type
    if target.valid_symbol.market_type == MarketType.LINEAR_PERPETUAL:
        assert spec.perpetual is not None, f"{target.label}: perpetual ContractSpec missing PerpetualDetails"
    else:
        assert spec.perpetual is None, f"{target.label}: spot ContractSpec must not carry PerpetualDetails"

    # 7. get_trading_rules on an unknown symbol also raises InvalidSymbolError.
    with pytest.raises(InvalidSymbolError):
        await trading.get_trading_rules(target.bogus_symbol)


@pytest.mark.parametrize("label", sorted(_BUILDERS))
async def test_trading_interface_conformance(label: str) -> None:
    """The same TradingInterface contract assertions, run against all 7 targets.

    No network access: every real-exchange target is wired to a
    hand-rolled in-memory fake of that exchange's own REST transport
    (see the `_Fake*Rest` classes above), never a live socket.
    """
    target = await _BUILDERS[label]()
    await _assert_trading_conformance(target)


# ---------------------------------------------------------------------------
# A lighter companion check for the MarketDataInterface side of the contract:
# every adapter must reject a funding subscription for a symbol whose market
# type doesn't carry a funding rate (spot symbols, or a wrong-market symbol
# handed to a perpetual-only instance), and this check requires no network
# since every adapter validates market_type before touching its websocket.
# ---------------------------------------------------------------------------


async def _build_mock_market_data() -> tuple[MarketDataInterface, Symbol]:
    from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
    from exchange_interface.mock_adapter.mock_state import MockExchangeState

    return MockMarketDataAdapter(MockExchangeState()), _symbol("mock", MarketType.SPOT, "BTCUSDT")


async def _build_binance_spot_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.binance.config import SPOT_TESTNET
    from adapters.binance.spot_market_data import BinanceSpotMarketDataAdapter

    return BinanceSpotMarketDataAdapter(SPOT_TESTNET), _symbol("binance", MarketType.SPOT, "BTCUSDT")


async def _build_binance_perp_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.binance.config import FUTURES_TESTNET
    from adapters.binance.futures_market_data import BinanceFuturesMarketDataAdapter

    # Deliberately hand the perpetual adapter a SPOT symbol: it must reject
    # funding subscription for the wrong market type without any network call.
    return BinanceFuturesMarketDataAdapter(FUTURES_TESTNET), _symbol("binance", MarketType.SPOT, "BTCUSDT")


async def _build_bybit_spot_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.market_data import BybitSpotMarketData

    config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
    return BybitSpotMarketData(config, rest=_FakeBybitRest("spot")), _symbol("bybit", MarketType.SPOT, "BTCUSDT")  # type: ignore[arg-type]


async def _build_bybit_perp_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.market_data import BybitLinearMarketData

    config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
    return BybitLinearMarketData(config, rest=_FakeBybitRest("linear")), _symbol("bybit", MarketType.SPOT, "BTCUSDT")  # type: ignore[arg-type]


async def _build_hyperliquid_spot_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.hyperliquid.market_data import HyperliquidSpotMarketData

    return HyperliquidSpotMarketData(_FakeHyperliquidRest(), "wss://unused.invalid/ws"), _symbol(
        "hyperliquid", MarketType.SPOT, "PURR/USDC", base="PURR", quote="USDC"
    )


async def _build_hyperliquid_perp_market_data() -> tuple[MarketDataInterface, Symbol]:
    from adapters.hyperliquid.market_data import HyperliquidPerpMarketData

    # Spot symbol handed to the perpetual-only adapter -- must reject without network.
    return HyperliquidPerpMarketData(_FakeHyperliquidRest(), "wss://unused.invalid/ws"), _symbol(
        "hyperliquid", MarketType.SPOT, "PURR/USDC", base="PURR", quote="USDC"
    )


_MARKET_DATA_BUILDERS: dict[str, Callable[[], Awaitable[tuple[MarketDataInterface, Symbol]]]] = {
    "mock": _build_mock_market_data,
    "binance-spot": _build_binance_spot_market_data,
    "binance-perpetual": _build_binance_perp_market_data,
    "bybit-spot": _build_bybit_spot_market_data,
    "bybit-perpetual": _build_bybit_perp_market_data,
    "hyperliquid-spot": _build_hyperliquid_spot_market_data,
    "hyperliquid-perpetual": _build_hyperliquid_perp_market_data,
}


@pytest.mark.parametrize("label", sorted(_MARKET_DATA_BUILDERS))
async def test_market_data_interface_conformance(label: str) -> None:
    """Every adapter implements MarketDataInterface and rejects funding for non-perpetual symbols."""
    market_data, non_perp_symbol = await _MARKET_DATA_BUILDERS[label]()
    assert isinstance(market_data, MarketDataInterface), f"{label}: not a MarketDataInterface"

    # Registering a connection-state callback must never require a live connection.
    states: list[Any] = []
    market_data.add_connection_state_callback(lambda s: states.append(s))

    with pytest.raises(InvalidSymbolError):
        await market_data.subscribe_funding(non_perp_symbol, lambda e: None)
