"""Bybit V5 trading adapter: orders, positions, balances, leverage, margin mode.

Category ("spot"/"linear") is fixed per adapter instance -- use
:class:`BybitSpotTrading` for Spot and :class:`BybitLinearTrading` for
USDT-margined Linear Perpetual. Both can share one
:class:`~adapters.bybit.rest_client.BybitRestClient` /
:class:`~adapters.bybit.auth.BybitHmacAuth` pair for the same account.

RISK FLAG FOR HUMAN REVIEW (order status mapping): ``_STATUS_MAP`` below
(Bybit wire string -> ``core.order.OrderStatus``) is the single
highest-risk piece of this adapter. Get it wrong and the execution layer
believes an order is resting when it is actually filled/canceled, or vice
versa -- in production that is a real-money incident, not just a test
failure. This mapping was written from Bybit's V5 API documentation
without the ability to verify it against a live order lifecycle in this
sandbox (no network egress to Bybit here, see README/tests). Re-verify
every value against Bybit's current docs and a real testnet order
lifecycle trace before this adapter is used for anything beyond
dry-run / paper trading.

RISK FLAG FOR HUMAN REVIEW (position mode): this adapter always submits
``positionIdx=0`` (one-way position mode) on linear orders. It does not
support Bybit's hedge mode (``positionIdx`` 1/2 for long/short legs). If
the target account has hedge mode enabled, every linear order placed
through this adapter will be rejected by Bybit with a parameter error --
confirm the account's position mode (`/v5/position/switch-mode`) is set
to one-way (`0`) before using :class:`BybitLinearTrading`, or extend this
adapter to pass through a caller-supplied position side first.
"""
from __future__ import annotations

import uuid
from decimal import Decimal
from typing import Any

from adapters.bybit.config import BybitConfig
from adapters.bybit.instruments import fetch_contract_spec
from adapters.bybit.rest_client import BybitRestClient
from adapters.bybit.symbols import CATEGORY_LINEAR, CATEGORY_SPOT, make_symbol, split_native_symbol
from core.balance import Balance
from core.contract import ContractSpec, MarginMode
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.auth import AuthStrategy, NullAuth
from exchange_interface.errors import ExchangeError, InvalidOrderParamsError, InvalidSymbolError, OrderNotFoundError
from exchange_interface.trading_interface import TradingInterface

# Bybit orderStatus (V5) -> unified OrderStatus. Anything NOT in this map
# is treated as an error (see _map_status) rather than silently guessed.
#
# Bybit statuses, as documented: Created, New, Rejected, PartiallyFilled,
# PartiallyFilledCanceled, Filled, Cancelled, Untriggered, Triggered,
# Deactivated, Active.
_STATUS_MAP: dict[str, OrderStatus] = {
    "Created": OrderStatus.NEW,
    "New": OrderStatus.NEW,
    "Untriggered": OrderStatus.NEW,
    "Triggered": OrderStatus.NEW,
    "Active": OrderStatus.NEW,
    "PartiallyFilled": OrderStatus.PARTIALLY_FILLED,
    "Filled": OrderStatus.FILLED,
    "Cancelled": OrderStatus.CANCELED,
    "PartiallyFilledCanceled": OrderStatus.CANCELED,
    "Deactivated": OrderStatus.CANCELED,
    "Rejected": OrderStatus.REJECTED,
}

_SIDE_TO_BYBIT = {OrderSide.BUY: "Buy", OrderSide.SELL: "Sell"}
_BYBIT_TO_SIDE = {"Buy": OrderSide.BUY, "Sell": OrderSide.SELL}
_TYPE_TO_BYBIT = {OrderType.MARKET: "Market", OrderType.LIMIT: "Limit"}
_BYBIT_TO_TYPE = {"Market": OrderType.MARKET, "Limit": OrderType.LIMIT}
_TIF_TO_BYBIT = {TimeInForce.GTC: "GTC", TimeInForce.IOC: "IOC", TimeInForce.FOK: "FOK"}
_BYBIT_TO_TIF = {v: k for k, v in _TIF_TO_BYBIT.items()}

_LEVERAGE_NOT_MODIFIED_RET_CODE = 110043


def _map_status(native: str) -> OrderStatus:
    try:
        return _STATUS_MAP[native]
    except KeyError as exc:
        raise ValueError(
            f"unmapped Bybit order status {native!r} -- update adapters/bybit/trading.py _STATUS_MAP "
            "after checking Bybit's current V5 docs; refusing to guess an order's lifecycle state."
        ) from exc


class BybitTradingBase(TradingInterface):
    """Shared implementation; concrete subclasses fix ``category``."""

    category: str = ""

    def __init__(
        self,
        config: BybitConfig | None = None,
        auth: AuthStrategy | None = None,
        *,
        rest: BybitRestClient | None = None,
    ) -> None:
        if not self.category:
            raise NotImplementedError("subclass must set `category` (use BybitSpotTrading/BybitLinearTrading)")
        self._config = config or BybitConfig.from_env()
        self._auth = auth or NullAuth()
        self._rest = rest or BybitRestClient(self._config, self._auth)
        # Client-side idempotency cache, keyed by client_order_id -- see
        # place_order() docstring for exactly what guarantee this does
        # and does not provide.
        self._orders_by_coid: dict[str, Order] = {}
        self._listed_symbols: set[str] = set()

    async def close(self) -> None:
        await self._rest.close()

    def _expected_market_type(self) -> MarketType:
        return MarketType.SPOT if self.category == CATEGORY_SPOT else MarketType.LINEAR_PERPETUAL

    def _check_symbol(self, symbol: Symbol) -> None:
        if symbol.market_type != self._expected_market_type():
            raise InvalidSymbolError(f"{symbol.canonical} is not valid for a category={self.category} adapter")

    async def _ensure_listed(self, symbol: Symbol) -> None:
        """Raise InvalidSymbolError if Bybit has no instrument info for ``symbol``.

        Successful lookups are cached per adapter instance so only the first
        order for a given symbol pays the extra instruments-info round trip.
        """
        if symbol.native_symbol in self._listed_symbols:
            return
        await fetch_contract_spec(self._rest, symbol)
        self._listed_symbols.add(symbol.native_symbol)

    def _guess_symbol(self, native_symbol: str) -> Symbol:
        base, quote = split_native_symbol(native_symbol)
        return make_symbol(base, quote, self._expected_market_type(), native_symbol=native_symbol)

    def _base_order_params(
        self,
        symbol: Symbol,
        side: OrderSide,
        order_type: OrderType,
        quantity: Decimal,
        price: Decimal | None,
        time_in_force: TimeInForce,
        client_order_id: str,
    ) -> dict[str, Any]:
        params: dict[str, Any] = {
            "category": self.category,
            "symbol": symbol.native_symbol,
            "side": _SIDE_TO_BYBIT[side],
            "orderType": _TYPE_TO_BYBIT[order_type],
            "qty": str(quantity),
            "orderLinkId": client_order_id,
            "timeInForce": _TIF_TO_BYBIT[time_in_force],
        }
        if order_type == OrderType.LIMIT:
            if price is None:
                raise InvalidOrderParamsError("price is required for LIMIT orders")
            params["price"] = str(price)
        return params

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
        """Submit a new spot order.

        Idempotency note: a retry with the same ``client_order_id``
        *within this adapter instance's lifetime* returns the
        previously-submitted ``Order`` object without a network call.
        This does NOT protect across process restarts -- that would
        require persisting the client_order_id -> order mapping
        (e.g. in ``storage/``) and is left to the execution layer. Bybit
        itself also rejects a duplicate ``orderLinkId`` for a still-open
        order, but the exact retCode/behavior for a duplicate on an
        *already-terminal* order was not verified against a live account
        in this sandbox -- treat Bybit-side dedup as a backstop, not the
        primary guarantee.
        """
        self._check_symbol(symbol)
        coid = client_order_id or f"bybit-{uuid.uuid4().hex[:16]}"
        if coid in self._orders_by_coid:
            return self._orders_by_coid[coid]
        await self._ensure_listed(symbol)

        params = self._base_order_params(symbol, side, order_type, quantity, price, time_in_force, coid)
        result = await self._rest.create_order(params)

        order = Order(
            client_order_id=coid,
            symbol=symbol,
            side=side,
            order_type=order_type,
            quantity=quantity,
            price=price,
            time_in_force=time_in_force,
            reduce_only=reduce_only,
            exchange_order_id=str(result["orderId"]) if result.get("orderId") else None,
            status=OrderStatus.NEW,
        )
        self._orders_by_coid[coid] = order
        # Bybit's create-order response does not include fill state -- the
        # caller must poll get_order()/get_open_orders() (or the private
        # order-update WS stream) to learn about fills. This call only
        # confirms acceptance by the matching engine.
        return order

    async def cancel_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        self._check_symbol(symbol)
        if not client_order_id and not exchange_order_id:
            raise OrderNotFoundError("must supply client_order_id or exchange_order_id to cancel")

        params: dict[str, Any] = {"category": self.category, "symbol": symbol.native_symbol}
        if client_order_id:
            params["orderLinkId"] = client_order_id
        if exchange_order_id:
            params["orderId"] = exchange_order_id

        # Raises OrderNotFoundError itself (via errors.raise_for_bybit_result)
        # if Bybit reports the order unknown/already terminal -- no local
        # try/except needed here, see errors.py RET_CODE_MAP (110001 /
        # 170213 / 170216).
        result = await self._rest.cancel_order(params)

        cached = self._orders_by_coid.get(client_order_id or "")
        if cached is not None:
            cached.transition_to(OrderStatus.CANCELED)
            return cached

        # Not in local cache: fetch the real order rather than fabricating side/qty.
        fetched = await self.get_order(
            symbol,
            client_order_id=client_order_id or (str(result.get("orderLinkId") or "") or None),
            exchange_order_id=str(result.get("orderId") or exchange_order_id or "") or None,
        )
        if not fetched.is_terminal:
            # Cancel was acknowledged; the query may lag the matching engine.
            fetched.transition_to(OrderStatus.CANCELED)
        return fetched

    async def get_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        self._check_symbol(symbol)
        if not client_order_id and not exchange_order_id:
            raise OrderNotFoundError("must supply client_order_id or exchange_order_id")

        params: dict[str, Any] = {"category": self.category, "symbol": symbol.native_symbol}
        if client_order_id:
            params["orderLinkId"] = client_order_id
        if exchange_order_id:
            params["orderId"] = exchange_order_id

        result = await self._rest.get_open_orders(params)
        items: list[dict[str, Any]] = result.get("list", [])
        if not items:
            # Not open -- /v5/order/history covers terminal orders
            # (filled/canceled/rejected) that have dropped off the open list.
            result = await self._rest.get_order_history(params)
            items = result.get("list", [])
        if not items:
            raise OrderNotFoundError(
                f"order not found for symbol={symbol.canonical} "
                f"client_order_id={client_order_id} exchange_order_id={exchange_order_id}"
            )
        return self._order_from_raw(items[0], symbol)

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        params: dict[str, Any] = {"category": self.category}
        if symbol is not None:
            self._check_symbol(symbol)
            params["symbol"] = symbol.native_symbol
        elif self.category == CATEGORY_LINEAR:
            # Bybit requires either `symbol` or `settleCoin` for linear
            # open-orders queries without a specific symbol.
            params["settleCoin"] = "USDT"
        result = await self._rest.get_open_orders(params)
        items: list[dict[str, Any]] = result.get("list", [])
        return [self._order_from_raw(item, symbol) for item in items]

    def _order_from_raw(self, raw: dict[str, Any], symbol: Symbol | None) -> Order:
        native_symbol = raw.get("symbol") or (symbol.native_symbol if symbol else "")
        resolved_symbol = symbol or self._guess_symbol(native_symbol)
        coid = raw.get("orderLinkId") or raw.get("orderId", "")
        qty = Decimal(str(raw.get("qty", "0")))
        filled_qty = Decimal(str(raw.get("cumExecQty", "0")))
        avg_price_raw = raw.get("avgPrice")
        tif_raw = raw.get("timeInForce", "GTC")

        order = Order(
            client_order_id=coid,
            symbol=resolved_symbol,
            side=_BYBIT_TO_SIDE.get(raw.get("side", "Buy"), OrderSide.BUY),
            order_type=_BYBIT_TO_TYPE.get(raw.get("orderType", "Limit"), OrderType.LIMIT),
            quantity=qty,
            price=Decimal(str(raw["price"])) if raw.get("price") not in (None, "", "0") else None,
            time_in_force=_BYBIT_TO_TIF.get(tif_raw, TimeInForce.GTC),
            reduce_only=bool(raw.get("reduceOnly", False)),
            exchange_order_id=str(raw["orderId"]) if raw.get("orderId") else None,
            status=OrderStatus.NEW,
            filled_quantity=filled_qty,
            average_fill_price=Decimal(str(avg_price_raw)) if avg_price_raw not in (None, "", "0") else None,
        )
        target_status = _map_status(raw.get("orderStatus", "New"))
        if target_status != OrderStatus.NEW:
            order.transition_to(target_status)

        if coid not in self._orders_by_coid:
            self._orders_by_coid[coid] = order
        return order

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        if self.category == CATEGORY_SPOT:
            return []  # Spot has no leveraged positions; holdings show up as balances.
        if symbol is not None:
            self._check_symbol(symbol)
            params: dict[str, Any] = {"category": self.category, "symbol": symbol.native_symbol}
        else:
            params = {"category": self.category, "settleCoin": "USDT"}
        result = await self._rest.get_positions(params)
        items: list[dict[str, Any]] = result.get("list", [])
        positions = []
        for item in items:
            if Decimal(str(item.get("size", "0"))) == 0:
                continue  # Bybit returns a zero-size row for a flat symbol; skip rather than report FLAT noise.
            positions.append(self._position_from_raw(item, symbol))
        return positions

    def _position_from_raw(self, raw: dict[str, Any], symbol: Symbol | None) -> Position:
        native_symbol = raw.get("symbol", "")
        resolved_symbol = symbol or self._guess_symbol(native_symbol)
        side_raw = raw.get("side", "")
        side = PositionSide.LONG if side_raw == "Buy" else PositionSide.SHORT if side_raw == "Sell" else PositionSide.FLAT
        # tradeMode: 0 = cross margin, 1 = isolated margin (per symbol, unified account).
        margin_mode = MarginMode.ISOLATED if raw.get("tradeMode") == 1 else MarginMode.CROSS
        liq_price = raw.get("liqPrice")
        updated_time = raw.get("updatedTime")
        leverage = raw.get("leverage")
        return Position(
            symbol=resolved_symbol,
            side=side,
            quantity=Decimal(str(raw.get("size", "0"))),
            entry_price=Decimal(str(raw.get("avgPrice", "0"))),
            updated_at=Timestamp.from_ms(int(updated_time)) if updated_time else Timestamp.now(),
            unrealized_pnl=Decimal(str(raw.get("unrealisedPnl", "0"))),
            realized_pnl=Decimal(str(raw.get("cumRealisedPnl", "0"))),
            leverage=Decimal(str(leverage)) if leverage not in (None, "", "0") else None,
            margin_mode=margin_mode,
            liquidation_price=Decimal(str(liq_price)) if liq_price not in (None, "", "0") else None,
            # Bybit's /v5/position/list does not break out accrued
            # unrealized funding separately from unrealisedPnl; left
            # unset rather than double-counting or guessing a split.
            unrealized_funding=None,
        )

    async def get_balances(self) -> list[Balance]:
        """Return Unified Trading Account coin balances.

        Both spot and linear adapters query the same ``accountType=UNIFIED``
        wallet -- Bybit's Unified Trading Account pools spot and
        derivatives collateral into one balance per coin. See README
        "known limitations" for what this means for callers that expect
        a spot-only or perpetual-only balance view.
        """
        result = await self._rest.get_wallet_balance({"accountType": "UNIFIED"})
        accounts: list[dict[str, Any]] = result.get("list", [])
        balances: list[Balance] = []
        for account in accounts:
            for coin in account.get("coin", []):
                asset = coin.get("coin", "")
                wallet_balance = Decimal(str(coin.get("walletBalance", "0") or "0"))
                available_raw = coin.get("availableToWithdraw")
                free = Decimal(str(available_raw)) if available_raw not in (None, "") else wallet_balance
                locked = max(wallet_balance - free, Decimal("0"))
                balances.append(Balance(asset=asset, free=free, locked=locked, updated_at=Timestamp.now()))
        return balances

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        self._check_symbol(symbol)
        return await fetch_contract_spec(self._rest, symbol)


class BybitSpotTrading(BybitTradingBase):
    """Bybit Spot trading adapter.

    ``set_leverage``/``set_margin_mode`` are left as the
    :class:`TradingInterface` default no-ops -- Bybit Spot has neither
    leverage nor margin mode (margin/leveraged spot trading on Bybit is a
    distinct product not covered by this adapter).
    """

    category = CATEGORY_SPOT


class BybitLinearTrading(BybitTradingBase):
    """Bybit USDT-margined Linear Perpetual trading adapter.

    See module docstring for the one-way-mode-only limitation and the
    order-status-mapping risk flag; both apply to this class.
    """

    category = CATEGORY_LINEAR

    # One-way position mode index for every order this adapter places.
    # Hedge mode (long/short as separate legs) is NOT supported -- see
    # module docstring.
    _POSITION_IDX_ONE_WAY = 0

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
        self._check_symbol(symbol)
        coid = client_order_id or f"bybit-{uuid.uuid4().hex[:16]}"
        if coid in self._orders_by_coid:
            return self._orders_by_coid[coid]
        await self._ensure_listed(symbol)

        params = self._base_order_params(symbol, side, order_type, quantity, price, time_in_force, coid)
        params["positionIdx"] = self._POSITION_IDX_ONE_WAY
        params["reduceOnly"] = bool(reduce_only)

        result = await self._rest.create_order(params)
        order = Order(
            client_order_id=coid,
            symbol=symbol,
            side=side,
            order_type=order_type,
            quantity=quantity,
            price=price,
            time_in_force=time_in_force,
            reduce_only=reduce_only,
            exchange_order_id=str(result["orderId"]) if result.get("orderId") else None,
            status=OrderStatus.NEW,
        )
        self._orders_by_coid[coid] = order
        return order

    async def set_leverage(self, symbol: Symbol, leverage: Decimal) -> None:
        self._check_symbol(symbol)
        params = {
            "category": self.category,
            "symbol": symbol.native_symbol,
            "buyLeverage": str(leverage),
            "sellLeverage": str(leverage),
        }
        try:
            await self._rest.set_leverage(params)
        except ExchangeError as exc:
            # Bybit treats "set to the value it's already at" as an error
            # (110043 "leverage not modified") rather than a silent no-op.
            # Swallow only that specific, benign case; everything else
            # propagates as a real failure.
            if exc.raw_code == _LEVERAGE_NOT_MODIFIED_RET_CODE:
                return
            raise

    async def set_margin_mode(self, symbol: Symbol, margin_mode: MarginMode) -> None:
        """Switch isolated/cross margin for ``symbol`` via ``/v5/position/switch-isolated``.

        Bybit requires ``buyLeverage``/``sellLeverage`` on this call even
        though it is semantically a margin-mode switch, not a leverage
        change -- this adapter does not know the account's current
        leverage for the symbol, so it resubmits "1" (1x) defensively.
        Call :meth:`set_leverage` with the desired leverage AFTER this
        call if a specific leverage is required; sequencing it before
        would have this call silently reset it back to 1x.
        """
        self._check_symbol(symbol)
        is_isolated = margin_mode == MarginMode.ISOLATED
        params = {
            "category": self.category,
            "symbol": symbol.native_symbol,
            "tradeMode": 1 if is_isolated else 0,
            "buyLeverage": "1",
            "sellLeverage": "1",
        }
        await self._rest.switch_margin_mode(params)
