"""Tests for HyperliquidWalletAuth: the AuthStrategy subclass (README section 3.3).

Verifies the auth integration shape (sign() returns body_extra carrying the
signature, never headers/query params, per the wallet-signature contract)
and that no private key ever leaks through identity() or into the signed
payload.
"""
from __future__ import annotations

import pytest

from exchange_interface.auth import AuthStrategy, SignedRequest
from exchange_interface.errors import AuthenticationError

from adapters.hyperliquid.auth import HyperliquidWalletAuth
from adapters.hyperliquid.config import TESTNET_SIGNATURE_CHAIN_ID


class TestHyperliquidWalletAuth:
    def test_is_an_auth_strategy(self, hl_auth: HyperliquidWalletAuth) -> None:
        assert isinstance(hl_auth, AuthStrategy)

    def test_identity_returns_wallet_address_not_key(self, hl_auth: HyperliquidWalletAuth, test_private_key_hex: str) -> None:
        identity = hl_auth.identity()
        assert identity.startswith("0x")
        assert len(identity) == 42
        assert test_private_key_hex not in identity
        assert test_private_key_hex.lower() not in identity.lower()

    def test_sign_returns_signed_request_with_body_extra(self, hl_auth: HyperliquidWalletAuth) -> None:
        action = {"type": "order", "orders": [{"a": 0, "b": True, "p": "100", "s": "1", "r": False}]}
        result = hl_auth.sign("POST", "/exchange", action)
        assert isinstance(result, SignedRequest)
        assert result.headers == {}
        assert result.query_params == {}
        assert "signature" in result.body_extra
        assert "nonce" in result.body_extra
        sig = result.body_extra["signature"]
        assert set(sig.keys()) == {"r", "s", "v"}
        assert sig["r"].startswith("0x")
        assert sig["s"].startswith("0x")
        assert isinstance(sig["v"], int)

    def test_sign_does_not_leak_private_key(self, hl_auth: HyperliquidWalletAuth, test_private_key_hex: str) -> None:
        action = {"type": "order", "orders": []}
        result = hl_auth.sign("POST", "/exchange", action)
        serialized = str(result.body_extra)
        assert test_private_key_hex not in serialized
        assert test_private_key_hex.lower() not in serialized.lower()

    def test_different_actions_produce_different_signatures(self, hl_auth: HyperliquidWalletAuth) -> None:
        sig1 = hl_auth.sign("POST", "/exchange", {"type": "order", "a": 1})
        sig2 = hl_auth.sign("POST", "/exchange", {"type": "order", "a": 2})
        assert sig1.body_extra["signature"] != sig2.body_extra["signature"]

    def test_rejects_missing_private_key(self, monkeypatch: pytest.MonkeyPatch) -> None:
        monkeypatch.delenv("HYPERLIQUID_PRIVATE_KEY", raising=False)
        with pytest.raises(AuthenticationError):
            HyperliquidWalletAuth(signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)

    def test_rejects_invalid_hex_key(self) -> None:
        with pytest.raises(AuthenticationError):
            HyperliquidWalletAuth("not-valid-hex", signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)

    def test_rejects_zero_private_key(self) -> None:
        with pytest.raises(AuthenticationError):
            HyperliquidWalletAuth("0" * 64, signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)

    def test_strips_0x_prefix(self, test_private_key_hex: str) -> None:
        auth_with_prefix = HyperliquidWalletAuth("0x" + test_private_key_hex, signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)
        auth_without_prefix = HyperliquidWalletAuth(test_private_key_hex, signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)
        assert auth_with_prefix.identity() == auth_without_prefix.identity()

    def test_reads_key_from_env_var(self, monkeypatch: pytest.MonkeyPatch, test_private_key_hex: str) -> None:
        monkeypatch.setenv("HYPERLIQUID_PRIVATE_KEY", test_private_key_hex)
        auth = HyperliquidWalletAuth(signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID)
        assert auth.identity().startswith("0x")
