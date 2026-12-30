"""Fill/trade model — one execution against an order."""
from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal

from core.order import OrderSide
from core.symbol import Symbol
from core.timestamp import Timestamp


@dataclass(frozen=True, slots=True)
class Trade:
    """A single fill. An order can accumulate multiple trades."""

    trade_id: str
    client_order_id: str
    exchange_order_id: str | None
    symbol: Symbol
    side: OrderSide
    price: Decimal
    quantity: Decimal
    fee: Decimal
    fee_asset: str
    timestamp: Timestamp
    is_maker: bool
