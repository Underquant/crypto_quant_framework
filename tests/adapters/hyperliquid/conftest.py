"""Shared fixtures for Hyperliquid adapter tests.

No real network calls or real credentials anywhere in this test suite.
Private keys used here are generated on the fly (random, test-only) --
never hardcoded, per the task's security requirement.
"""
from __future__ import annotations

import os
import secrets

import pytest

from core.symbol import MarketType, Symbol
from adapters.hyperliquid import crypto_minimal as crypto
from adapters.hyperliquid.auth import HyperliquidWalletAuth
from adapters.hyperliquid.config import TESTNET_SIGNATURE_CHAIN_ID
from adapters.hyperliquid.symbols import PerpAssetInfo, SpotAssetInfo, SymbolRegistry


def _random_private_key_hex() -> str:
    """A fresh random secp256k1-range private key, generated per test process -- never persisted."""
    while True:
        candidate = secrets.randbits(256)
        if 0 < candidate < crypto.CURVE_ORDER:
            return f"{candidate:064x}"


@pytest.fixture
def test_private_key_hex() -> str:
    return _random_private_key_hex()


@pytest.fixture
def hl_auth(test_private_key_hex: str) -> HyperliquidWalletAuth:
    return HyperliquidWalletAuth(test_private_key_hex, signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)


@pytest.fixture
def spot_symbol() -> Symbol:
    return Symbol(base="PURR", quote="USDC", market_type=MarketType.SPOT, exchange="hyperliquid", native_symbol="PURR/USDC")


@pytest.fixture
def perp_symbol() -> Symbol:
    return Symbol(base="BTC", quote="USDC", market_type=MarketType.LINEAR_PERPETUAL, exchange="hyperliquid", native_symbol="BTC")


@pytest.fixture
def symbol_registry(spot_symbol: Symbol, perp_symbol: Symbol) -> SymbolRegistry:
    registry = SymbolRegistry()
    registry.register_spot(
        SpotAssetInfo(asset_index=10000, base="PURR", quote="USDC", native_pair_name=spot_symbol.native_symbol, sz_decimals=2)
    )
    registry.register_perp(PerpAssetInfo(asset_index=3, coin=perp_symbol.native_symbol, sz_decimals=5))
    return registry


@pytest.fixture(autouse=True)
def _no_mainnet_env(monkeypatch: pytest.MonkeyPatch) -> None:
    """Belt-and-suspenders: ensure tests never accidentally run against mainnet config."""
    monkeypatch.delenv("HYPERLIQUID_MAINNET_CONFIRM", raising=False)
    monkeypatch.setenv("HYPERLIQUID_TESTNET", "true")


class FakeHyperliquidRest:
    """In-memory stand-in for HyperliquidRestClient, used by trading contract tests.

    Duck-types ``post_info``/``post_exchange`` so it can be passed directly
    to HyperliquidSpotTrading/HyperliquidPerpTrading without touching a
    real socket, mirroring how MockExchangeState stands in for a real
    exchange in the framework's own mock_adapter.
    """

    def __init__(self) -> None:
        self.info_responses: dict[str, object] = {}
        self.exchange_responses: list[object] = []
        self.posted_info: list[dict] = []
        self.posted_exchange: list[dict] = []
        self._next_oid = 1000

    def queue_exchange_response(self, response: object) -> None:
        self.exchange_responses.append(response)

    def set_info_response(self, info_type: str, response: object) -> None:
        self.info_responses[info_type] = response

    async def post_info(self, body: dict) -> object:
        self.posted_info.append(body)
        return self.info_responses.get(body.get("type"), {})

    async def post_exchange(self, action: dict) -> object:
        self.posted_exchange.append(action)
        if self.exchange_responses:
            return self.exchange_responses.pop(0)
        # Default: synthesize a "resting" ack with an incrementing oid, so
        # tests that don't care about the exact response shape still get a
        # self-consistent order lifecycle.
        oid = self._next_oid
        self._next_oid += 1
        if action.get("type") == "order":
            return {"status": "ok", "response": {"type": "order", "data": {"statuses": [{"resting": {"oid": oid}}]}}}
        if action.get("type") == "cancel":
            return {"status": "ok", "response": {"type": "cancel", "data": {"statuses": ["success"]}}}
        return {"status": "ok", "response": {}}


@pytest.fixture
def fake_rest() -> FakeHyperliquidRest:
    return FakeHyperliquidRest()


class FakeAuth:
    """Minimal AuthStrategy stand-in exposing only identity(), for trading tests."""

    def identity(self) -> str:
        return "0x" + "ab" * 20
