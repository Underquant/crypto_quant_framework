"""Shared fixtures for Bybit adapter tests.

These fixtures build config/symbol objects only -- no real network
access and no real credentials. ``BYBIT_API_KEY``/``BYBIT_API_SECRET``
used here are obviously-fake test-only strings, never real credentials.
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from adapters.bybit.auth import BybitHmacAuth
from adapters.bybit.config import BybitConfig
from adapters.bybit.rest_client import BybitRestClient
from core.symbol import MarketType, Symbol

TEST_API_KEY = "test-key-not-real-0000"
TEST_API_SECRET = "test-secret-not-real-0000"


@pytest.fixture
def bybit_spot_symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")


@pytest.fixture
def bybit_linear_symbol() -> Symbol:
    return Symbol(
        base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="bybit", native_symbol="BTCUSDT"
    )


@pytest.fixture
def bybit_test_config() -> BybitConfig:
    return BybitConfig(api_key=TEST_API_KEY, api_secret=TEST_API_SECRET, is_testnet=True, recv_window_ms=5000)


@pytest.fixture
def bybit_test_auth(bybit_test_config: BybitConfig) -> BybitHmacAuth:
    return BybitHmacAuth(bybit_test_config.api_key, bybit_test_config.api_secret, bybit_test_config.recv_window_ms)


@pytest.fixture
def bybit_rest_client(bybit_test_config: BybitConfig, bybit_test_auth: BybitHmacAuth) -> BybitRestClient:
    return BybitRestClient(bybit_test_config, bybit_test_auth)
