"""Exchange-agnostic market-data interface.

Design decisions:

* Subscriptions are push-based: callers register a callback per data kind
  per symbol and the adapter invokes it whenever a normalized message
  arrives. This matches how exchange websocket feeds actually work and
  avoids forcing a polling model onto streaming venues.
* Reconnection is handled *inside* the adapter (it owns the websocket
  lifecycle) but the adapter MUST surface connection-state changes via
  :meth:`MarketDataInterface.add_connection_state_callback` so strategy/
  execution code can pause/resume safely instead of trading on stale data.
* ``normalize_*`` hooks are exposed as abstract methods (not just internal
  helpers) so contract tests can call them directly with recorded raw
  payloads, independent of network I/O — this lets adapter authors unit
  test their wire-format parsing without mocking a websocket.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from collections.abc import Awaitable, Callable
from enum import Enum
from typing import Any

from core.market_data import Candle, FundingEvent, OrderBookSnapshot, Tick
from core.symbol import Symbol

CandleCallback = Callable[[Candle], Awaitable[None] | None]
TickCallback = Callable[[Tick], Awaitable[None] | None]
OrderBookCallback = Callable[[OrderBookSnapshot], Awaitable[None] | None]
FundingCallback = Callable[[FundingEvent], Awaitable[None] | None]


class ConnectionState(str, Enum):
    DISCONNECTED = "DISCONNECTED"
    CONNECTING = "CONNECTING"
    CONNECTED = "CONNECTED"
    RECONNECTING = "RECONNECTING"


ConnectionStateCallback = Callable[[ConnectionState], Awaitable[None] | None]


class MarketDataInterface(ABC):
    """Abstract market-data feed. One instance per exchange connection/session.

    All subscribe methods are idempotent: subscribing to the same
    ``(symbol, interval)`` twice must not create duplicate upstream
    subscriptions (the adapter should ref-count or dedupe), though
    callers may still register multiple local callbacks.
    """

    @abstractmethod
    async def connect(self) -> None:
        """Establish the underlying connection(s). Must be safe to call once before any subscribe."""
        raise NotImplementedError

    @abstractmethod
    async def disconnect(self) -> None:
        """Tear down the underlying connection(s) and stop any reconnect loop."""
        raise NotImplementedError

    @abstractmethod
    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        raise NotImplementedError

    @abstractmethod
    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        raise NotImplementedError

    @abstractmethod
    async def subscribe_orderbook(self, symbol: Symbol, callback: OrderBookCallback, *, depth: int = 20) -> None:
        raise NotImplementedError

    @abstractmethod
    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        """Subscribe to funding rate events. Must raise InvalidSymbolError for non-perpetual symbols."""
        raise NotImplementedError

    @abstractmethod
    async def unsubscribe(self, symbol: Symbol) -> None:
        """Remove all subscriptions (candles/ticks/orderbook/funding) for ``symbol``."""
        raise NotImplementedError

    @abstractmethod
    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        """Register a callback invoked on every connection-state transition, including reconnects."""
        raise NotImplementedError

    # --- Normalization hooks -------------------------------------------------
    # These convert a raw, exchange-native payload (already JSON-decoded)
    # into the unified core models. Exposed as abstract methods (rather than
    # private helpers) so contract tests can feed recorded fixtures directly.

    @abstractmethod
    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        raise NotImplementedError

    @abstractmethod
    def normalize_tick(self, raw: dict[str, Any], symbol: Symbol) -> Tick:
        raise NotImplementedError

    @abstractmethod
    def normalize_orderbook(self, raw: dict[str, Any], symbol: Symbol) -> OrderBookSnapshot:
        raise NotImplementedError

    @abstractmethod
    def normalize_funding(self, raw: dict[str, Any], symbol: Symbol) -> FundingEvent:
        raise NotImplementedError
