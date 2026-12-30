"""Bybit <-> core.Symbol mapping.

Bybit's V5 API spells spot and linear-perpetual USDT-margined symbols
identically (``"BTCUSDT"``) -- the ``category`` query/body parameter is
what tells Bybit (and this adapter) which market the symbol refers to,
not the symbol string itself. So the native-symbol round trip is trivial
(base + quote concatenated), but ``category`` must always travel
alongside it; every method in this package that takes a native symbol
string also requires the caller's own ``category``/adapter instance to
disambiguate it.
"""
from __future__ import annotations

from core.symbol import MarketType, Symbol

EXCHANGE_ID = "bybit"

CATEGORY_SPOT = "spot"
CATEGORY_LINEAR = "linear"

# Longest-match-first list of quote assets Bybit uses, for best-effort
# parsing of a bare native symbol string (e.g. from a websocket topic)
# back into (base, quote) when no symbol registry entry is available.
_KNOWN_QUOTE_ASSETS: tuple[str, ...] = ("USDT", "USDC", "USD", "DAI", "BTC", "ETH")


def category_for(market_type: MarketType) -> str:
    if market_type == MarketType.SPOT:
        return CATEGORY_SPOT
    if market_type == MarketType.LINEAR_PERPETUAL:
        return CATEGORY_LINEAR
    raise ValueError(f"unsupported market type for Bybit: {market_type}")


def market_type_for(category: str) -> MarketType:
    if category == CATEGORY_SPOT:
        return MarketType.SPOT
    if category == CATEGORY_LINEAR:
        return MarketType.LINEAR_PERPETUAL
    raise ValueError(f"unsupported Bybit category: {category}")


def to_native_symbol(base: str, quote: str) -> str:
    return f"{base.upper()}{quote.upper()}"


def make_symbol(
    base: str, quote: str, market_type: MarketType, *, native_symbol: str | None = None
) -> Symbol:
    return Symbol(
        base=base.upper(),
        quote=quote.upper(),
        market_type=market_type,
        exchange=EXCHANGE_ID,
        native_symbol=native_symbol or to_native_symbol(base, quote),
    )


def split_native_symbol(
    native_symbol: str, quote_assets: tuple[str, ...] = _KNOWN_QUOTE_ASSETS
) -> tuple[str, str]:
    """Best-effort split of a Bybit symbol string into ``(base, quote)``.

    Bybit does not delimit base/quote in the wire symbol (``BTCUSDT``), so
    this relies on a list of known quote-asset suffixes. Prefer carrying
    the already-known ``(base, quote)`` from your own symbol registry
    instead of calling this where possible; it exists for parsing
    exchange-pushed data (e.g. websocket topics, order responses) where
    only the native string is available and the adapter's own registry
    has not seen that symbol yet.
    """
    upper = native_symbol.upper()
    for quote in sorted(quote_assets, key=len, reverse=True):
        if upper.endswith(quote) and len(upper) > len(quote):
            return upper[: -len(quote)], quote
    raise ValueError(f"cannot split native symbol {native_symbol!r} into base/quote")
