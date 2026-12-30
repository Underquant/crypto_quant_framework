"""Contract tests for HyperliquidPerpTrading: positions, leverage/margin-mode mapping.

Mirrors tests/test_mock_adapter_contract.py's structure for the perpetual-
specific surface the mock adapter doesn't need to cover (set_leverage /
set_margin_mode / get_positions).
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.contract import MarginMode
from core.order import OrderSide, OrderStatus, OrderType
from core.position import PositionSide
from core.symbol import MarketType, Symbol
from exchange_interface.errors import InvalidSymbolError

from adapters.hyperliquid.trading import HyperliquidPerpTrading
from tests.adapters.hyperliquid.conftest import FakeAuth, FakeHyperliquidRest


def _trading(fake_rest: FakeHyperliquidRest, registry) -> HyperliquidPerpTrading:
    return HyperliquidPerpTrading(fake_rest, FakeAuth(), registry)


class TestPerpTradingContract:
    async def test_place_limit_order_returns_valid_order(self, fake_rest, symbol_registry, perp_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        order = await trading.place_order(perp_symbol, OrderSide.SELL, OrderType.LIMIT, Decimal("0.1"), price=Decimal("60000"))
        assert order.status == OrderStatus.NEW
        assert order.exchange_order_id is not None

    async def test_place_order_unknown_symbol_raises(self, fake_rest, symbol_registry) -> None:
        trading = _trading(fake_rest, symbol_registry)
        bogus = Symbol(base="ZZZ", quote="USDC", market_type=MarketType.LINEAR_PERPETUAL, exchange="hyperliquid", native_symbol="ZZZ")
        with pytest.raises(InvalidSymbolError):
            await trading.place_order(bogus, OrderSide.BUY, OrderType.LIMIT, Decimal("1"), price=Decimal("1"))

    async def test_get_trading_rules_returns_perpetual_details(self, fake_rest, symbol_registry, perp_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        spec = await trading.get_trading_rules(perp_symbol)
        assert spec.perpetual is not None
        assert spec.perpetual.max_leverage > 0

    async def test_get_positions_parses_response(self, fake_rest, symbol_registry, perp_symbol) -> None:
        fake_rest.set_info_response(
            "clearinghouseState",
            {
                "assetPositions": [
                    {
                        "position": {
                            "coin": perp_symbol.native_symbol,
                            "szi": "0.5",
                            "entryPx": "50000",
                            "unrealizedPnl": "100",
                            "leverage": {"type": "cross", "value": "10"},
                            "liquidationPx": "40000",
                        }
                    }
                ],
                "marginSummary": {"accountValue": "10000", "totalMarginUsed": "500"},
            },
        )
        trading = _trading(fake_rest, symbol_registry)
        positions = await trading.get_positions()
        assert len(positions) == 1
        pos = positions[0]
        assert pos.side == PositionSide.LONG
        assert pos.quantity == Decimal("0.5")
        assert pos.leverage == Decimal("10")
        assert pos.margin_mode == MarginMode.CROSS
        assert pos.liquidation_price == Decimal("40000")

    async def test_get_positions_filters_zero_size(self, fake_rest, symbol_registry) -> None:
        fake_rest.set_info_response(
            "clearinghouseState",
            {"assetPositions": [{"position": {"coin": "BTC", "szi": "0", "entryPx": "0"}}], "marginSummary": {}},
        )
        trading = _trading(fake_rest, symbol_registry)
        assert await trading.get_positions() == []

    async def test_get_balances_uses_margin_summary(self, fake_rest, symbol_registry) -> None:
        fake_rest.set_info_response("clearinghouseState", {"marginSummary": {"accountValue": "1000", "totalMarginUsed": "250"}})
        trading = _trading(fake_rest, symbol_registry)
        balances = await trading.get_balances()
        assert balances[0].asset == "USDC"
        assert balances[0].free == Decimal("750")
        assert balances[0].locked == Decimal("250")

    async def test_set_leverage_sends_update_leverage_action(self, fake_rest, symbol_registry, perp_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        await trading.set_leverage(perp_symbol, Decimal("20"))
        action = fake_rest.posted_exchange[-1]
        assert action["type"] == "updateLeverage"
        assert action["leverage"] == 20
        assert action["isCross"] is True  # defaults to cross when no mode was set yet

    async def test_set_margin_mode_preserves_previous_leverage(self, fake_rest, symbol_registry, perp_symbol) -> None:
        trading = _trading(fake_rest, symbol_registry)
        await trading.set_leverage(perp_symbol, Decimal("15"))
        await trading.set_margin_mode(perp_symbol, MarginMode.ISOLATED)
        action = fake_rest.posted_exchange[-1]
        assert action["type"] == "updateLeverage"
        assert action["leverage"] == 15  # carried over from the earlier set_leverage call
        assert action["isCross"] is False
