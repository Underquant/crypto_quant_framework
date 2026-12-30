"""Shared exponential-backoff policy for websocket reconnect loops.

Binance (`adapters/binance/ws_client.py`), Bybit
(`adapters/bybit/ws_client.py`), and Hyperliquid
(`adapters/hyperliquid/ws_client.py`) each hand-rolled the identical
"double the wait, cap it, reset on success" reconnect policy
independently. This class is the one implementation; each adapter's
``ws_client.py`` now constructs a :class:`ReconnectBackoff` with its own
previously-hardcoded initial/max values (preserving each adapter's exact
prior timing -- this is a mechanical extraction, not a behavior change)
instead of re-deriving the arithmetic inline.
"""
from __future__ import annotations

from dataclasses import dataclass


@dataclass
class ReconnectBackoff:
    """Exponential backoff with a cap, resettable after a successful connection.

    Usage::

        backoff = ReconnectBackoff(initial_seconds=1.0, max_seconds=30.0)
        while True:
            try:
                await connect()
                backoff.reset()
            except ConnectionError:
                await asyncio.sleep(backoff.next_delay())
    """

    initial_seconds: float = 1.0
    max_seconds: float = 30.0
    multiplier: float = 2.0

    def __post_init__(self) -> None:
        if self.initial_seconds <= 0:
            raise ValueError("initial_seconds must be > 0")
        if self.max_seconds < self.initial_seconds:
            raise ValueError("max_seconds must be >= initial_seconds")
        self._current = self.initial_seconds

    @property
    def current_seconds(self) -> float:
        """The delay that would be returned by the *next* call to :meth:`next_delay`."""
        return self._current

    def next_delay(self) -> float:
        """Return the delay to sleep for before the next reconnect attempt, then advance it."""
        delay = self._current
        self._current = min(self._current * self.multiplier, self.max_seconds)
        return delay

    def reset(self) -> None:
        """Call after a successful (re)connection so the next failure starts from ``initial_seconds`` again."""
        self._current = self.initial_seconds
