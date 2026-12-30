"""Binance USDT-M Futures trading adapter: orders, positions, balances, leverage, margin mode."""
from __future__ import annotations

from decimal import Decimal
from typing import Any

import aiohttp

from adapters.binance.config import BinanceEndpoints
from adapters.binance.instrument_info import build_futures_contract_spec
from adapters.binance.order_mapping import build_order_params, normalize_order
from adapters.binance.rest_client import BinanceRestClient
from adapters.binance.symbols import SymbolMapper
from core.balance import Balance
from core.contract import ContractSpec, MarginMode
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import InvalidSymbolError, OrderNotFoundError
from exchange_interface.trading_interface import TradingInterface

EXCHANGE_ID = "binance"


class BinanceFuturesTradingAdapter(TradingInterface):
    """TradingInterface implementation for Binance USDT-M linear perpetual futures."""

    def __init__(
        self,
        endpoints: BinanceEndpoints,
        auth: AuthStrategy,
        *,
        session: aiohttp.ClientSession | None = None,
    ) -> None:
        self._auth = auth
        self._rest = BinanceRestClient(
            endpoints.rest_base_url, auth, server_time_path="/fapi/v1/time", session=session
        )
        self._symbols = SymbolMapper(EXCHANGE_ID, MarketType.LINEAR_PERPETUAL)
        self._symbols_loaded = False
        self._order_cache: dict[str, Order] = {}

    async def close(self) -> None:
        await self._rest.close()

    async def _ensure_symbols_loaded(self) -> None:
        if self._symbols_loaded:
            return
        payload = await self._rest.request("GET", "/fapi/v1/exchangeInfo", signed=False)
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
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a LINEAR_PERPETUAL symbol")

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
            reduce_only=reduce_only,
            is_futures=True,
        )
        raw = await self._rest.request("POST", "/fapi/v1/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=True)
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
        raw = await self._rest.request("DELETE", "/fapi/v1/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=True)
        if order.status != OrderStatus.CANCELED and not order.is_terminal:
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
        raw = await self._rest.request("GET", "/fapi/v1/order", params=params, signed=True)
        order = normalize_order(raw, symbol, is_futures=True)
        self._order_cache[order.client_order_id] = order
        return order

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        await self._ensure_symbols_loaded()
        params: dict[str, Any] = {}
        if symbol is not None:
            params["symbol"] = self._symbols.to_native(symbol)
        raw_list = await self._rest.request("GET", "/fapi/v1/openOrders", params=params, signed=True)
        orders = []
        for raw in raw_list:
            sym = symbol if symbol is not None else self._symbols.to_symbol(str(raw["symbol"]))
            orders.append(normalize_order(raw, sym, is_futures=True))
        return orders

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        await self._ensure_symbols_loaded()
        params: dict[str, Any] = {}
        if symbol is not None:
            params["symbol"] = self._symbols.to_native(symbol)
        raw_list = await self._rest.request("GET", "/fapi/v2/positionRisk", params=params, signed=True)
        positions = []
        now = Timestamp.now()
        for raw in raw_list:
            qty = Decimal(str(raw.get("positionAmt", "0")))
            if qty == 0:
                continue  # flat -- not a real exposure, omit rather than returning a zero-qty Position
            sym = symbol if symbol is not None else self._symbols.to_symbol(str(raw["symbol"]))
            side = PositionSide.LONG if qty > 0 else PositionSide.SHORT
            margin_mode = MarginMode.ISOLATED if str(raw.get("marginType", "cross")).lower() == "isolated" else MarginMode.CROSS
            liq_price_raw = raw.get("liquidationPrice")
            positions.append(
                Position(
                    symbol=sym,
                    side=side,
                    quantity=abs(qty),
                    entry_price=Decimal(str(raw.get("entryPrice", "0"))),
                    updated_at=now,
                    unrealized_pnl=Decimal(str(raw.get("unRealizedProfit", "0"))),
                    realized_pnl=Decimal("0"),  # positionRisk does not report realized PnL; see README limitations
                    leverage=Decimal(str(raw.get("leverage"))) if raw.get("leverage") is not None else None,
                    margin_mode=margin_mode,
                    liquidation_price=Decimal(str(liq_price_raw)) if liq_price_raw not in (None, "0") else None,
                    unrealized_funding=None,  # not reported by positionRisk; see README limitations
                )
            )
        return positions

    async def get_balances(self) -> list[Balance]:
        raw_list = await self._rest.request("GET", "/fapi/v2/balance", signed=True)
        balances = []
        now = Timestamp.now()
        for entry in raw_list:
            total = Decimal(str(entry.get("balance", "0")))
            available = Decimal(str(entry.get("availableBalance", "0")))
            locked = total - available
            if total == 0 and available == 0:
                continue
            balances.append(
                Balance(
                    asset=str(entry["asset"]),
                    free=available,
                    locked=locked if locked > 0 else Decimal("0"),
                    updated_at=now,
                )
            )
        return balances

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        payload = await self._rest.request("GET", "/fapi/v1/exchangeInfo", signed=False)
        symbols_list = [e for e in payload.get("symbols", []) if e.get("symbol") == native_symbol]
        if not symbols_list:
            raise InvalidSymbolError(f"unknown symbol {symbol.canonical}")
        return build_futures_contract_spec(symbol, symbols_list[0])

    async def set_leverage(self, symbol: Symbol, leverage: Decimal) -> None:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        params = {"symbol": native_symbol, "leverage": int(leverage)}
        await self._rest.request("POST", "/fapi/v1/leverage", params=params, signed=True)

    async def set_margin_mode(self, symbol: Symbol, margin_mode: MarginMode) -> None:
        await self._ensure_symbols_loaded()
        native_symbol = self._symbols.to_native(symbol)
        params = {"symbol": native_symbol, "marginType": margin_mode.value}
        try:
            await self._rest.request("POST", "/fapi/v1/marginType", params=params, signed=True)
        except Exception as exc:  # noqa: BLE001
            # Binance returns -4046 "No need to change margin type" when the
            # symbol is already in the requested mode -- treat that as a
            # successful no-op rather than surfacing an error, since the
            # caller's desired end state is already true.
            if getattr(exc, "raw_code", None) == -4046:
                return
            raise


def _generate_client_order_id() -> str:
    import uuid

    return f"cqf-{uuid.uuid4().hex[:20]}"
