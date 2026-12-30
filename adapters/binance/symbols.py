"""Native Binance symbol spelling <-> core.symbol.Symbol mapping.

Binance spot and USDT-M futures both spell symbols as a concatenated
string with no separator, e.g. ``BTCUSDT``. Splitting that back into
base/quote cannot be done correctly by generic heuristics alone (e.g.
``BNBUSDT`` vs a hypothetical ``BNBU`` + ``SDT``), so the authoritative
split always comes from Binance's own ``exchangeInfo`` response
(``baseAsset``/``quoteAsset`` fields), cached here per adapter instance.

A small built-in heuristic (longest known quote-asset suffix match) is
kept as a fallback ONLY for unit tests / offline scenarios that construct
a :class:`core.symbol.Symbol` without ever calling ``exchangeInfo`` --
production code paths should always populate the map from a real
``exchangeInfo`` call first (``SymbolMapper.load_from_exchange_info``).
"""
from __future__ import annotations

from core.symbol import MarketType, Symbol

# Ordered longest-first so e.g. "BUSD" is tried before "USD".
_KNOWN_QUOTE_ASSETS = (
    "USDT",
    "BUSD",
    "FDUSD",
    "USDC",
    "TUSD",
    "BTC",
    "ETH",
    "BNB",
    "EUR",
    "TRY",
    "BRL",
)


class SymbolMapper:
    """Bidirectional native-symbol <-> Symbol mapping for one Binance market."""

    def __init__(self, exchange: str, market_type: MarketType) -> None:
        self._exchange = exchange
        self._market_type = market_type
        # native_symbol -> (base, quote)
        self._native_to_parts: dict[str, tuple[str, str]] = {}

    def load_from_exchange_info(self, symbols_payload: list[dict[str, object]]) -> None:
        """Populate the map from a raw Binance ``exchangeInfo`` ``symbols`` list."""
        for entry in symbols_payload:
            native = str(entry["symbol"])
            base = str(entry["baseAsset"])
            quote = str(entry["quoteAsset"])
            self._native_to_parts[native] = (base, quote)

    def is_known(self, native_symbol: str) -> bool:
        return native_symbol in self._native_to_parts

    def to_symbol(self, native_symbol: str) -> Symbol:
        parts = self._native_to_parts.get(native_symbol)
        if parts is None:
            base, quote = _heuristic_split(native_symbol)
        else:
            base, quote = parts
        return Symbol(
            base=base,
            quote=quote,
            market_type=self._market_type,
            exchange=self._exchange,
            native_symbol=native_symbol,
        )

    def to_native(self, symbol: Symbol) -> str:
        # Symbol already carries its own native_symbol (round-tripped from
        # wherever it was constructed) -- prefer that over re-deriving it.
        if symbol.native_symbol:
            return symbol.native_symbol
        return f"{symbol.base}{symbol.quote}"


def _heuristic_split(native_symbol: str) -> tuple[str, str]:
    """Best-effort base/quote split without exchangeInfo data (tests/offline only)."""
    for quote in _KNOWN_QUOTE_ASSETS:
        if native_symbol.endswith(quote) and len(native_symbol) > len(quote):
            return native_symbol[: -len(quote)], quote
    # Unrecognized suffix: fall back to treating the whole thing as base
    # with an empty quote rather than raising -- callers that need a
    # guaranteed-correct split must use load_from_exchange_info.
    return native_symbol, ""
