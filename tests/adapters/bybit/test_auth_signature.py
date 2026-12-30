"""Signature-algorithm correctness tests -- no network required.

These pin down the exact byte-for-byte string Bybit expects so a future
refactor of ``rest_client.py``/``auth.py`` cannot silently desynchronize
the signed string from the transmitted one (the #1 real-money risk in
this adapter -- see trading.py/auth.py module docstrings).
"""
from __future__ import annotations

import hashlib
import hmac

import pytest

from adapters.bybit.auth import BybitHmacAuth, BybitPublicAuth, canonical_payload
from exchange_interface.errors import AuthenticationError


def _expected_signature(secret: str, to_sign: str) -> str:
    return hmac.new(secret.encode("utf-8"), to_sign.encode("utf-8"), hashlib.sha256).hexdigest()


class TestCanonicalPayload:
    def test_get_empty_params_is_empty_string(self) -> None:
        assert canonical_payload("GET", {}) == ""

    def test_get_params_url_encoded_in_insertion_order(self) -> None:
        params = {"category": "spot", "symbol": "BTCUSDT"}
        assert canonical_payload("GET", params) == "category=spot&symbol=BTCUSDT"

    def test_post_params_compact_json_in_insertion_order(self) -> None:
        params = {"category": "linear", "symbol": "BTCUSDT", "side": "Buy"}
        assert canonical_payload("POST", params) == '{"category":"linear","symbol":"BTCUSDT","side":"Buy"}'

    def test_post_empty_params_is_empty_string(self) -> None:
        assert canonical_payload("POST", {}) == ""


class TestBybitHmacAuthSign:
    def test_requires_credentials(self) -> None:
        with pytest.raises(AuthenticationError):
            BybitHmacAuth(None, None)
        with pytest.raises(AuthenticationError):
            BybitHmacAuth("key-only", None)

    def test_sign_get_matches_manual_hmac_computation(self) -> None:
        auth = BybitHmacAuth("MYKEY", "MYSECRET", recv_window_ms=5000)
        params = {"category": "spot", "symbol": "BTCUSDT"}
        signed = auth.sign("GET", "/v5/market/instruments-info", params)

        timestamp = signed.headers["X-BAPI-TIMESTAMP"]
        payload = canonical_payload("GET", params)
        expected_to_sign = f"{timestamp}MYKEY5000{payload}"
        expected_signature = _expected_signature("MYSECRET", expected_to_sign)

        assert signed.headers["X-BAPI-SIGN"] == expected_signature
        assert signed.headers["X-BAPI-API-KEY"] == "MYKEY"
        assert signed.headers["X-BAPI-RECV-WINDOW"] == "5000"
        assert signed.headers["X-BAPI-SIGN-TYPE"] == "2"

    def test_sign_post_matches_manual_hmac_computation(self) -> None:
        auth = BybitHmacAuth("MYKEY", "MYSECRET", recv_window_ms=5000)
        params = {"category": "linear", "symbol": "BTCUSDT", "side": "Buy", "orderType": "Market", "qty": "0.01"}
        signed = auth.sign("POST", "/v5/order/create", params)

        timestamp = signed.headers["X-BAPI-TIMESTAMP"]
        payload = canonical_payload("POST", params)
        expected_to_sign = f"{timestamp}MYKEY5000{payload}"
        expected_signature = _expected_signature("MYSECRET", expected_to_sign)

        assert signed.headers["X-BAPI-SIGN"] == expected_signature

    def test_sign_does_not_mutate_params(self) -> None:
        auth = BybitHmacAuth("MYKEY", "MYSECRET")
        params = {"category": "spot", "symbol": "BTCUSDT"}
        original = dict(params)
        auth.sign("GET", "/v5/market/instruments-info", params)
        assert params == original

    def test_different_params_produce_different_signatures(self) -> None:
        auth = BybitHmacAuth("MYKEY", "MYSECRET")
        sig_a = auth.sign("GET", "/x", {"a": "1"}).headers["X-BAPI-SIGN"]
        sig_b = auth.sign("GET", "/x", {"a": "2"}).headers["X-BAPI-SIGN"]
        assert sig_a != sig_b

    def test_identity_never_exposes_full_key_or_secret(self) -> None:
        auth = BybitHmacAuth("1234567890ABCDEF", "super-secret-value")
        identity = auth.identity()
        assert "super-secret-value" not in identity
        assert "1234567890ABCDEF" not in identity
        assert identity.endswith("ABCDEF")


class TestWsAuthArgs:
    def test_ws_auth_args_shape_and_signature(self) -> None:
        auth = BybitHmacAuth("MYKEY", "MYSECRET")
        args = auth.ws_auth_args(expires_in_ms=10_000)
        assert len(args) == 3
        api_key, expires, signature = args
        assert api_key == "MYKEY"
        assert isinstance(expires, int)

        expected_signature = _expected_signature("MYSECRET", f"GET/realtime{expires}")
        assert signature == expected_signature

    def test_ws_auth_args_uses_different_scheme_than_rest_sign(self) -> None:
        # The REST scheme includes api_key + recv_window in the signed
        # string; the WS scheme does not. Confirms the two are not
        # accidentally the same code path.
        auth = BybitHmacAuth("MYKEY", "MYSECRET")
        _, expires, ws_signature = auth.ws_auth_args(expires_in_ms=10_000)
        rest_to_sign = f"{expires}MYKEY5000"
        rest_style_signature = _expected_signature("MYSECRET", rest_to_sign)
        assert ws_signature != rest_style_signature


class TestBybitPublicAuth:
    def test_public_auth_returns_empty_signed_request(self) -> None:
        auth = BybitPublicAuth()
        signed = auth.sign("GET", "/v5/market/instruments-info", {"category": "spot"})
        assert signed.headers == {}
        assert signed.query_params == {}

    def test_public_auth_identity(self) -> None:
        assert BybitPublicAuth().identity() == "bybit-public"
