"""Shared pytest fixtures: a populated MockExchangeState + adapters."""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
from exchange_interface.mock_adapter.mock_state import FaultInjectionConfig, MockExchangeState
from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter


@pytest.fixture
def spot_symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")


@pytest.fixture
def perp_symbol() -> Symbol:
    return Symbol(
        base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="mock", native_symbol="BTCUSDT-PERP"
    )


@pytest.fixture
def mock_state(spot_symbol: Symbol, perp_symbol: Symbol) -> MockExchangeState:
    state = MockExchangeState()
    precision = PrecisionSpec(
        price=PrecisionRule(step=Decimal("0.01")),
        quantity=PrecisionRule(step=Decimal("0.0001"), min_value=Decimal("0.0001")),
        min_notional=Decimal("10"),
    )
    state.register_contract(ContractSpec(symbol=spot_symbol, precision=precision, is_active=True))
    state.register_contract(
        ContractSpec(
            symbol=perp_symbol,
            precision=precision,
            is_active=True,
            perpetual=PerpetualDetails(
                contract_multiplier=Decimal("1"),
                default_margin_mode=MarginMode.CROSS,
                max_leverage=Decimal("50"),
                funding=FundingSchedule(interval_hours=8),
                maintenance_margin_rate=Decimal("0.005"),
                liquidation_fee_rate=Decimal("0.001"),
            ),
        )
    )
    state.set_balance("USDT", free=Decimal("100000"))
    return state


@pytest.fixture
def mock_trading(mock_state: MockExchangeState) -> MockTradingAdapter:
    return MockTradingAdapter(mock_state)


@pytest.fixture
def mock_market_data(mock_state: MockExchangeState) -> MockMarketDataAdapter:
    return MockMarketDataAdapter(mock_state)


_LIVE_TEST_FILES = ("test_testnet_connectivity.py", "test_network_connectivity.py")


def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    """Auto-mark real-network tests as ``live`` so CI can run ``-m "not live"``."""
    for item in items:
        if item.path.name in _LIVE_TEST_FILES:
            item.add_marker(pytest.mark.live)
        if "tests/integration" in item.path.as_posix():
            item.add_marker(pytest.mark.integration)


@pytest.fixture(autouse=True)
def _isolate_strategy_env(monkeypatch):
    """A shell that sourced .env for paper trading (STRATEGY_EXCHANGE=paper) must not
    change the dashboard's default ``mock:...`` strategy weights the tests rely on."""
    monkeypatch.delenv("STRATEGY_EXCHANGE", raising=False)
    monkeypatch.delenv("STRATEGY_MARKET_TYPE", raising=False)
