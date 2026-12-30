"""Hyperliquid <-> core.symbol.Symbol mapping.

Hyperliquid's native spellings:
  * Perpetuals: a bare coin ticker, e.g. ``"BTC"``, ``"ETH"`` -- the quote
    asset is implicitly USDC margin; Hyperliquid's ``meta`` endpoint returns
    an ordered list of perp "universe" entries indexed by position, and
    requests reference an asset by that integer index (not the string) in
    most ``/exchange`` action payloads. This module keeps the string<->index
    mapping alongside the Symbol mapping so trading.py can resolve either.
  * Spot: a ``"@{index}"`` style native id (Hyperliquid spot markets are
    indexed pairs like ``@0``, ``@1``, ...) backed by ``spotMeta`` listing
    the actual base/quote tokens for each index. Human-readable pair names
    (e.g. ``PURR/USDC``) are exposed in ``spotMeta`` too and are used here
    as the canonical ``base``/``quote`` split.
"""
from __future__ import annotations

from dataclasses import dataclass

from core.symbol import MarketType, Symbol

EXCHANGE_ID = "hyperliquid"


@dataclass(frozen=True, slots=True)
class PerpAssetInfo:
    """One entry from Hyperliquid's ``meta.universe`` list."""

    asset_index: int
    coin: str
    sz_decimals: int


@dataclass(frozen=True, slots=True)
class SpotAssetInfo:
    """One entry from Hyperliquid's ``spotMeta`` describing a tradable pair."""

    asset_index: int
    """Index used in /exchange order requests; Hyperliquid spot asset ids are offset by 10000."""

    base: str
    quote: str
    native_pair_name: str
    sz_decimals: int


def perp_symbol(coin: str) -> Symbol:
    """Build the canonical Symbol for a Hyperliquid perpetual, quoted in USDC margin."""
    return Symbol(
        base=coin,
        quote="USDC",
        market_type=MarketType.LINEAR_PERPETUAL,
        exchange=EXCHANGE_ID,
        native_symbol=coin,
    )


def spot_symbol(base: str, quote: str, native_pair_name: str) -> Symbol:
    """Build the canonical Symbol for a Hyperliquid spot pair."""
    return Symbol(
        base=base,
        quote=quote,
        market_type=MarketType.SPOT,
        exchange=EXCHANGE_ID,
        native_symbol=native_pair_name,
    )


class SymbolRegistry:
    """Bidirectional lookup between core.symbol.Symbol and Hyperliquid's native asset indices.

    Populated from parsed ``meta``/``spotMeta`` responses (see
    ``market_data.py``'s ``fetch_*_universe`` helpers); trading.py and
    market_data.py share one instance per adapter so order-placement and
    normalization agree on indices.
    """

    def __init__(self) -> None:
        self._perp_by_coin: dict[str, PerpAssetInfo] = {}
        self._spot_by_pair: dict[str, SpotAssetInfo] = {}

    def register_perp(self, info: PerpAssetInfo) -> None:
        self._perp_by_coin[info.coin] = info

    def register_spot(self, info: SpotAssetInfo) -> None:
        self._spot_by_pair[info.native_pair_name] = info

    def perp_asset_index(self, symbol: Symbol) -> int:
        info = self._perp_by_coin.get(symbol.native_symbol)
        if info is None:
            from exchange_interface.errors import InvalidSymbolError

            raise InvalidSymbolError(f"unknown Hyperliquid perp coin: {symbol.native_symbol}")
        return info.asset_index

    def spot_asset_index(self, symbol: Symbol) -> int:
        info = self._spot_by_pair.get(symbol.native_symbol)
        if info is None:
            from exchange_interface.errors import InvalidSymbolError

            raise InvalidSymbolError(f"unknown Hyperliquid spot pair: {symbol.native_symbol}")
        return info.asset_index

    def perp_info(self, coin: str) -> PerpAssetInfo | None:
        return self._perp_by_coin.get(coin)

    def spot_info(self, native_pair_name: str) -> SpotAssetInfo | None:
        return self._spot_by_pair.get(native_pair_name)

    def all_perp_coins(self) -> list[str]:
        return list(self._perp_by_coin.keys())

    def all_spot_pairs(self) -> list[str]:
        return list(self._spot_by_pair.keys())
