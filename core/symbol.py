"""Exchange-agnostic trading-pair (symbol) model.

Every adapter must translate the exchange's native symbol spelling
(``BTCUSDT``, ``BTC-USD-PERP``, ``BTC/USDC:USDC`` ...) into this canonical
:class:`Symbol` as early as possible, and translate back to the native
spelling only at the point of sending a request. Nothing above the adapter
boundary should ever see a raw exchange symbol string.
"""
from __future__ import annotations

from dataclasses import dataclass
from enum import Enum


class MarketType(str, Enum):
    """The kind of market a symbol trades on."""

    SPOT = "SPOT"
    LINEAR_PERPETUAL = "LINEAR_PERPETUAL"


@dataclass(frozen=True, slots=True)
class Symbol:
    """Canonical, exchange-agnostic identifier for a tradable instrument.

    Attributes:
        base: Base asset, e.g. ``"BTC"``.
        quote: Quote asset, e.g. ``"USDT"``.
        market_type: Spot or linear perpetual.
        exchange: Short exchange id this symbol was sourced from/for, e.g.
            ``"binance"``, ``"bybit"``, ``"hyperliquid"``. Kept on the model
            (rather than only in a dict key) because the same base/quote
            pair can have different contract specs per venue.
        native_symbol: The exchange's own spelling, preserved so the
            adapter can round-trip requests without re-deriving it.
    """

    base: str
    quote: str
    market_type: MarketType
    exchange: str
    native_symbol: str

    @property
    def canonical(self) -> str:
        """A human-readable, exchange-agnostic key, e.g. ``binance:BTC/USDT:LINEAR_PERPETUAL``."""
        return f"{self.exchange}:{self.base}/{self.quote}:{self.market_type.value}"

    def __str__(self) -> str:  # pragma: no cover - trivial
        return self.canonical
