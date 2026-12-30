"""Binance order wire-format <-> core.order.Order mapping.

**Risk note (flag for manual review):** Binance's order status enum has
more states than ``core.order.OrderStatus``, and two of them do not map
cleanly:

* ``PENDING_CANCEL`` -- order is in the process of being canceled but not
  yet confirmed canceled. This is NOT terminal on Binance, so it is mapped
  to the order's current non-terminal status (``PARTIALLY_FILLED`` if any
  quantity has filled, else ``NEW``) rather than ``CANCELED``, to avoid
  the state machine (``Order.transition_to``) raising
  ``InvalidOrderTransitionError`` if a later ``CANCELED`` update arrives
  (NEW/PARTIALLY_FILLED -> CANCELED is legal; CANCELED -> CANCELED would
  be a no-op, but PENDING_CANCEL mapped to CANCELED prematurely would
  make a subsequent real fill update illegal). Callers polling order
  status should not treat this intermediate state as a confirmed
  cancellation.
* ``EXPIRED_IN_MATCH`` (order auto-canceled by the matching engine, e.g.
  STP) -- mapped to ``EXPIRED`` since both are terminal, non-fill
  outcomes, but this loses the "why" (self-trade prevention vs. normal
  time-based expiry). The native Binance status string is preserved on
  the returned ``Order`` only indirectly via logs at the call site, not
  on the ``Order`` model itself (the unified model has no field for it) --
  if your strategy logic depends on distinguishing these, that
  information is currently discarded. **This is the state-machine mapping
  most worth a careful second look before relying on it in production.**
"""
from __future__ import annotations

import logging
from decimal import Decimal
from typing import Any

from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.symbol import Symbol
from core.timestamp import Timestamp

logger = logging.getLogger(__name__)

_STATUS_MAP: dict[str, OrderStatus] = {
    "NEW": OrderStatus.NEW,
    "PARTIALLY_FILLED": OrderStatus.PARTIALLY_FILLED,
    "FILLED": OrderStatus.FILLED,
    "CANCELED": OrderStatus.CANCELED,
    "REJECTED": OrderStatus.REJECTED,
    "EXPIRED": OrderStatus.EXPIRED,
    "EXPIRED_IN_MATCH": OrderStatus.EXPIRED,
}

_SIDE_MAP = {"BUY": OrderSide.BUY, "SELL": OrderSide.SELL}
_TYPE_MAP = {"MARKET": OrderType.MARKET, "LIMIT": OrderType.LIMIT}
_TIF_MAP = {"GTC": TimeInForce.GTC, "IOC": TimeInForce.IOC, "FOK": TimeInForce.FOK}

_REVERSE_TYPE_MAP = {OrderType.MARKET: "MARKET", OrderType.LIMIT: "LIMIT"}
_REVERSE_SIDE_MAP = {OrderSide.BUY: "BUY", OrderSide.SELL: "SELL"}
_REVERSE_TIF_MAP = {TimeInForce.GTC: "GTC", TimeInForce.IOC: "IOC", TimeInForce.FOK: "FOK"}


def resolve_status(native_status: str, filled_quantity: Decimal) -> OrderStatus:
    """Map a native Binance order status string to the unified OrderStatus.

    See module docstring for the ``PENDING_CANCEL`` / ``EXPIRED_IN_MATCH``
    caveats -- this is a manual-review risk area.
    """
    if native_status == "PENDING_CANCEL":
        return OrderStatus.PARTIALLY_FILLED if filled_quantity > 0 else OrderStatus.NEW
    mapped = _STATUS_MAP.get(native_status)
    if mapped is None:
        # Fail loudly (matches Bybit): guessing "live" could leave a dead order treated as open.
        logger.error("unknown Binance order status: %r", native_status)
        raise ValueError(f"unknown Binance order status: {native_status!r}")
    return mapped


def build_order_params(
    native_symbol: str,
    side: OrderSide,
    order_type: OrderType,
    quantity: Decimal,
    *,
    price: Decimal | None,
    time_in_force: TimeInForce,
    client_order_id: str,
    reduce_only: bool,
    is_futures: bool,
) -> dict[str, Any]:
    """Serialize unified order-placement arguments into Binance REST params.

    Order of insertion matters for signature correctness (see
    ``auth.BinanceHmacAuth``) only in that it must match between signing
    and sending -- this function and ``rest_client.request`` both treat
    the dict as ordered (Python dicts preserve insertion order), so as
    long as callers don't re-order ``params`` between build and send, the
    signature stays valid regardless of the specific order chosen here.
    """
    params: dict[str, Any] = {
        "symbol": native_symbol,
        "side": _REVERSE_SIDE_MAP[side],
        "type": _REVERSE_TYPE_MAP[order_type],
        "quantity": _format_decimal(quantity),
        "newClientOrderId": client_order_id,
    }
    if order_type == OrderType.LIMIT:
        if price is None:
            raise ValueError("price is required for LIMIT orders")
        params["price"] = _format_decimal(price)
        params["timeInForce"] = _REVERSE_TIF_MAP[time_in_force]
    if is_futures and reduce_only:
        params["reduceOnly"] = "true"
    return params


def _format_decimal(value: Decimal) -> str:
    # Binance rejects scientific notation; format as a plain fixed string.
    return format(value, "f")


def normalize_order(raw: dict[str, Any], symbol: Symbol, *, is_futures: bool) -> Order:
    """Build a unified Order from a Binance order response/update payload.

    Handles both REST responses (``POST/GET .../order``) and user-data WS
    ``executionReport`` (spot) / ``ORDER_TRADE_UPDATE`` (futures) payloads
    by accepting whichever of the aliased field names is present.
    """
    client_order_id = str(raw.get("clientOrderId") or raw.get("c") or raw.get("C") or "")
    exchange_order_id = raw.get("orderId") or raw.get("i")
    native_status = str(raw.get("status") or raw.get("X") or "NEW")
    side = _SIDE_MAP[str(raw.get("side") or raw.get("S"))]
    order_type = _TYPE_MAP.get(str(raw.get("type") or raw.get("o") or "LIMIT"), OrderType.LIMIT)
    tif = _TIF_MAP.get(str(raw.get("timeInForce") or raw.get("f") or "GTC"), TimeInForce.GTC)

    quantity = Decimal(str(raw.get("origQty") or raw.get("q") or "0"))
    filled_quantity = Decimal(str(raw.get("executedQty") or raw.get("z") or "0"))
    price_raw = raw.get("price") or raw.get("p")
    price = Decimal(str(price_raw)) if price_raw not in (None, "0", "0.00000000") else None

    avg_price: Decimal | None = None
    # Futures REST reports avgPrice, futures WS reports ap; spot only gives cumulative quote.
    for key in ("avgPrice", "ap"):
        avg_raw = raw.get(key)
        if avg_raw not in (None, "") and Decimal(str(avg_raw)) != 0:
            avg_price = Decimal(str(avg_raw))
            break
    if avg_price is None and filled_quantity > 0:
        cumulative_quote = raw.get("cummulativeQuoteQty") or raw.get("cumQuote") or raw.get("Z")
        if cumulative_quote not in (None, "") and Decimal(str(cumulative_quote)) != 0:
            avg_price = Decimal(str(cumulative_quote)) / filled_quantity

    reduce_only = bool(raw.get("reduceOnly") or raw.get("R") or False)

    order = Order(
        client_order_id=client_order_id,
        symbol=symbol,
        side=side,
        order_type=order_type,
        quantity=quantity,
        price=price,
        time_in_force=tif,
        reduce_only=reduce_only,
        exchange_order_id=str(exchange_order_id) if exchange_order_id is not None else None,
    )
    order.filled_quantity = filled_quantity
    order.average_fill_price = avg_price
    resolved = resolve_status(native_status, filled_quantity)
    if resolved != order.status:
        order.transition_to(resolved)
    update_time = raw.get("updateTime") or raw.get("E") or raw.get("T")
    if update_time is not None:
        order.updated_at = Timestamp.from_ms(int(update_time))
    return order
