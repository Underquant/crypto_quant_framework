"""Position model — spot holdings and perpetual positions.

Spot has no concept of "position" beyond a balance, but we still model a
spot holding through :class:`Position` with ``market_type=SPOT`` and
perpetual-only fields left ``None`` so risk/strategy code can handle both
through one type when convenient (e.g. "current exposure per symbol").
"""
from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal
from enum import Enum

from core.contract import MarginMode
from core.symbol import Symbol
from core.timestamp import Timestamp


class PositionSide(str, Enum):
    LONG = "LONG"
    SHORT = "SHORT"
    FLAT = "FLAT"


@dataclass(frozen=True, slots=True)
class Position:
    """Current exposure in one symbol.

    Perpetual-only fields (``entry_price`` is used by both, but
    ``liquidation_price``, ``margin_mode``, ``leverage``, ``unrealized_funding``
    are perpetual-only and must be ``None`` for spot holdings).
    """

    symbol: Symbol
    side: PositionSide
    quantity: Decimal
    entry_price: Decimal
    updated_at: Timestamp
    unrealized_pnl: Decimal = Decimal("0")
    realized_pnl: Decimal = Decimal("0")
    leverage: Decimal | None = None
    margin_mode: MarginMode | None = None
    liquidation_price: Decimal | None = None
    unrealized_funding: Decimal | None = None
