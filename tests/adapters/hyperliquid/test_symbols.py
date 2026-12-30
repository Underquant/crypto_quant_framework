"""Tests for the Hyperliquid Symbol/SymbolRegistry mapping helpers."""
from __future__ import annotations

import pytest

from core.symbol import MarketType

from adapters.hyperliquid.symbols import PerpAssetInfo, SpotAssetInfo, SymbolRegistry, perp_symbol, spot_symbol


class TestSymbolBuilders:
    def test_perp_symbol_shape(self) -> None:
        sym = perp_symbol("ETH")
        assert sym.base == "ETH"
        assert sym.quote == "USDC"
        assert sym.market_type == MarketType.LINEAR_PERPETUAL
        assert sym.exchange == "hyperliquid"
        assert sym.native_symbol == "ETH"

    def test_spot_symbol_shape(self) -> None:
        sym = spot_symbol("PURR", "USDC", "PURR/USDC")
        assert sym.market_type == MarketType.SPOT
        assert sym.native_symbol == "PURR/USDC"


class TestSymbolRegistry:
    def test_perp_round_trip(self, perp_symbol) -> None:  # noqa: F811 - fixture shadowing is intentional
        registry = SymbolRegistry()
        registry.register_perp(PerpAssetInfo(asset_index=7, coin=perp_symbol.native_symbol, sz_decimals=4))
        assert registry.perp_asset_index(perp_symbol) == 7

    def test_spot_round_trip(self, spot_symbol) -> None:  # noqa: F811
        registry = SymbolRegistry()
        registry.register_spot(
            SpotAssetInfo(asset_index=10003, base="PURR", quote="USDC", native_pair_name=spot_symbol.native_symbol, sz_decimals=2)
        )
        assert registry.spot_asset_index(spot_symbol) == 10003

    def test_unknown_perp_raises_invalid_symbol(self, perp_symbol) -> None:  # noqa: F811
        from exchange_interface.errors import InvalidSymbolError

        registry = SymbolRegistry()
        with pytest.raises(InvalidSymbolError):
            registry.perp_asset_index(perp_symbol)

    def test_unknown_spot_raises_invalid_symbol(self, spot_symbol) -> None:  # noqa: F811
        from exchange_interface.errors import InvalidSymbolError

        registry = SymbolRegistry()
        with pytest.raises(InvalidSymbolError):
            registry.spot_asset_index(spot_symbol)
