"""Binance Spot trading adapter: orders, balances, trading rules.

Positions always return an empty list for spot (spot has balances, not
leveraged positions), matching ``TradingInterface.get_positions``'s
documented spot behavior. ``set_leverage``/``set_margin_mode`` are left as
the base class's no-op defaults -- spot has neither concept.
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any

import aiohttp

from adapters.binance.config import BinanceEndpoints
from adapters.binance.instrument_info import build_spot_contract_spec
from adapters.binance.order_mapping import build_order_params, normalize_order
from adapters.binance.rest_client import BinanceRestClient
from adapters.binance.symbols import SymbolMapper
from core.balance import Balance
from core.contract import ContractSpec
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import InvalidSymbolError, OrderNotFoundError
from exchange_interface.trading_interface import TradingInterface

EXCHANGE_ID = "binance"


class BinanceSpotTradingAdapter(TradingInterface):
    """TradingInterface implementation for Binance Spot."""

    def __init__(
        self,
        endpoints: BinanceEndpoints,
        auth: AuthStrategy,
        *,
        session: aiohttp.ClientSession | None = None,
    ) -> None:
        self._auth = auth
        self._rest = BinanceRestClient(
            endpoints.rest_base_url, auth, server_time_path="/api/v3/time", session=session
        )
        self._symbols = SymbolMapper(EXCHANGE_ID, MarketType.SPOT)
        self._symbols_loaded = False
        # Local cache of client_order_id -> Order purely for idempotent
        # resubmission detection; Binance itself also rejects a duplicate
        # newClientOrderId with -2010-family errors, but checking locally
        # first avoids an unnecessary round trip and a confusing error for
        # the common "retry with the same id" case.
        self._order_cache: dict[str, Order] = {}

    async def close(self) -> None:
        await self._rest.close()

    async def _ensure_symbols_loaded(self) -> None:
        if self._symbols_loaded:
            return
        payload = await self._rest.request("GET", "/api/v3/exchangeInfo", signed=False)
        self._symbols.load_from_exchange_info(payload.get("symbols", []))
        self._symbols_loaded = True

    async def place_order(
        self,
        symbol: Symbol,
        side: OrderSide,
        order_type: OrderType,
        quantity: Decimal,
        *,
        price: Decimal | None = None,
        time_in_force: TimeInForce = TimeInForce.GTC,
        client_order_id: str | None = None,
        reduce_only: bool = False,
    ) -> Order:
        await self._ensure_symbols_loaded()
        if symbol.market_type != MarketType.SPOT:
            raise InvalidSymbolError(f"{symbol.canonical} is not a SPOT symbol")

        coid = client_order_id or _generate_client_order_id()
        if coid in self._order_cache:
            return self._order_cache[coid]

        native_symbol = self._symbols.to_native(symbol)
        if not self._symbols.is_known(native_symbol):
            # Mirrors Binance's -1121 "Invalid symbol." without a signed round trip.
            raise InvalidSymbolError(f"unknown symbol {symbol.canonical}", raw_code=-1121)
        params = build_order_params(
            native_symbol,
            side,
            order_type,
            quantity,
            price=price,
            time_in_force=time_in_force,
            client_order_id=coid,
            reduce_only=False,  # spot has no reduce-only concept
            is_futures=False,
        )
        raw = await self._rest.request("POST", "/api/v3/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=False)
        self._order_cache[order.client_order_id] = order
        return order

    async def cancel_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        params: dict[str, Any] = {"symbol": native_symbol}
        if client_order_id:
            params["origClientOrderId"] = client_order_id
        if exchange_order_id:
            params["orderId"] = exchange_order_id
        if not client_order_id and not exchange_order_id:
            raise OrderNotFoundError("must supply client_order_id or exchange_order_id to cancel")
        raw = await self._rest.request("DELETE", "/api/v3/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=False)
        if order.status not in (OrderStatus.CANCELED,):
            order.transition_to(OrderStatus.CANCELED)
        self._order_cache[order.client_order_id] = order
        return order

    async def get_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        params: dict[str, Any] = {"symbol": native_symbol}
        if client_order_id:
            params["origClientOrderId"] = client_order_id
        if exchange_order_id:
            params["orderId"] = exchange_order_id
        if not client_order_id and not exchange_order_id:
            raise OrderNotFoundError("must supply client_order_id or exchange_order_id to query")
        raw = await self._rest.request("GET", "/api/v3/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=False)
        self._order_cache[order.client_order_id] = order
        return order

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        await self._ensure_symbols_loaded()
        params: dict[str, Any] = {}
        if symbol is not None:
            params["symbol"] = self._symbols.to_native(symbol)
        raw_list = await self._rest.request("GET", "/api/v3/openOrders", params=params, signed=True)
        orders = []
        for raw in raw_list:
            sym = symbol if symbol is not None else self._symbols.to_symbol(str(raw["symbol"]))
            orders.append(normalize_order(raw, sym, is_futures=False))
        return orders

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        # Spot has no leveraged "position" concept -- balances are the
        # closest analog and are exposed via get_balances() instead, per
        # TradingInterface's documented spot behavior.
        return []

    async def get_balances(self) -> list[Balance]:
        raw = await self._rest.request("GET", "/api/v3/account", signed=True)
        balances = []
        now = Timestamp.now()
        for entry in raw.get("balances", []):
            free = Decimal(str(entry["free"]))
            locked = Decimal(str(entry["locked"]))
            if free == 0 and locked == 0:
                continue
            balances.append(Balance(asset=str(entry["asset"]), free=free, locked=locked, updated_at=now))
        return balances

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        payload = await self._rest.request(
            "GET", "/api/v3/exchangeInfo", params={"symbol": native_symbol}, signed=False
        )
        symbols_list = [e for e in payload.get("symbols", []) if e.get("symbol") == native_symbol]
        if not symbols_list:
            raise InvalidSymbolError(f"unknown symbol {symbol.canonical}")
        return build_spot_contract_spec(symbol, symbols_list[0])


def _generate_client_order_id() -> str:
    import uuid

    return f"cqf-{uuid.uuid4().hex[:20]}"
