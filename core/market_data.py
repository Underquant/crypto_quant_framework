"""Market data models: OHLCV candle, tick, orderbook snapshot, funding event.

All models carry a :class:`~core.symbol.Symbol` and a
:class:`~core.timestamp.Timestamp` so downstream consumers (storage,
strategy, risk) never need exchange context beyond what is already
embedded in the message.
"""
from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal
from enum import Enum

from core.symbol import Symbol
from core.timestamp import Timestamp


@dataclass(frozen=True, slots=True)
class Candle:
    """One OHLCV bar."""

    symbol: Symbol
    open_time: Timestamp
    close_time: Timestamp
    interval: str
    """Exchange-agnostic interval code, e.g. '1m', '5m', '1h', '1d'."""

    open: Decimal
    high: Decimal
    low: Decimal
    close: Decimal
    volume: Decimal
    quote_volume: Decimal | None = None
    trade_count: int | None = None
    is_closed: bool = True
    """False for an in-progress/partial bar some venues stream."""


class TickSide(str, Enum):
    BUY = "BUY"
    SELL = "SELL"


@dataclass(frozen=True, slots=True)
class Tick:
    """One public trade print."""

    symbol: Symbol
    timestamp: Timestamp
    price: Decimal
    quantity: Decimal
    side: TickSide
    """Aggressor side, i.e. which side the taker was on."""

    trade_id: str


@dataclass(frozen=True, slots=True)
class OrderBookLevel:
    price: Decimal
    quantity: Decimal


@dataclass(frozen=True, slots=True)
class OrderBookSnapshot:
    """A point-in-time order book snapshot (or incremental update applied to one).

    Levels are sorted best-first (bids descending, asks ascending) by the
    adapter before this object is constructed — consumers must not have
    to re-sort.
    """

    symbol: Symbol
    timestamp: Timestamp
    bids: tuple[OrderBookLevel, ...]
    asks: tuple[OrderBookLevel, ...]
    sequence: int | None = None
    """Exchange-provided sequence/update id, for detecting gaps/duplicates."""

    is_snapshot: bool = True
    """False when this represents an incremental diff rather than a full snapshot."""

    @property
    def best_bid(self) -> OrderBookLevel | None:
        return self.bids[0] if self.bids else None

    @property
    def best_ask(self) -> OrderBookLevel | None:
        return self.asks[0] if self.asks else None


@dataclass(frozen=True, slots=True)
class FundingEvent:
    """A funding rate event for a linear perpetual symbol.

    Covers both the periodic "funding rate announced/settled" event and
    can be reused for predicted/upcoming funding by setting
    ``is_settled=False``.
    """

    symbol: Symbol
    timestamp: Timestamp
    funding_rate: Decimal
    is_settled: bool = True
    next_funding_time: Timestamp | None = None
