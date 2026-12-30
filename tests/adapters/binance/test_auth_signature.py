"""Unit tests for Binance HMAC-SHA256 request signing.

Uses Binance's own published example from the API documentation
("SIGNED Endpoint Examples for POST /api/v3/order") as the test vector --
if these fail, the signing algorithm itself (not just this adapter's
wiring of it) is wrong and must not be used against any real account.
"""
from __future__ import annotations

import pytest

from adapters.binance.auth import BinanceHmacAuth, BinanceUnsignedAuth
from exchange_interface.errors import AuthenticationError

# Binance API docs' own worked example:
# https://binance-docs.github.io/apidocs/spot/en/#signed-trade-and-user_data-endpoint-security
_DOC_API_SECRET = "NhqPtmdSJYdKjVHjA7PZj4Mge3R5YNiP1e3UZjInClVN65XAbvqqM6A7H5fATj0j"
_DOC_API_KEY = "vmPUZE6mv9SD5VNHk4HlWFsOr6aKE2zvsw0MuIgwCIPy6utIco14y7Ju91duEh8A"
_DOC_PARAMS = {
    "symbol": "LTCBTC",
    "side": "BUY",
    "type": "LIMIT",
    "timeInForce": "GTC",
    "quantity": "1",
    "price": "0.1",
    "recvWindow": "5000",
    "timestamp": "1499827319559",
}
_DOC_EXPECTED_SIGNATURE = "c8db56825ae71d6d79447849e617115f4a920fa2acdcab2b053c4b2838bd6b71"


class TestBinanceHmacAuth:
    def test_signature_matches_binance_documented_example(self) -> None:
        auth = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        signed = auth.sign("POST", "/api/v3/order", dict(_DOC_PARAMS))
        assert signed.query_params["signature"] == _DOC_EXPECTED_SIGNATURE

    def test_signature_is_deterministic(self) -> None:
        auth = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        sig1 = auth.sign("POST", "/api/v3/order", dict(_DOC_PARAMS)).query_params["signature"]
        sig2 = auth.sign("POST", "/api/v3/order", dict(_DOC_PARAMS)).query_params["signature"]
        assert sig1 == sig2

    def test_signature_changes_with_any_param_change(self) -> None:
        auth = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        base_sig = auth.sign("POST", "/api/v3/order", dict(_DOC_PARAMS)).query_params["signature"]
        mutated = dict(_DOC_PARAMS)
        mutated["quantity"] = "2"
        mutated_sig = auth.sign("POST", "/api/v3/order", mutated).query_params["signature"]
        assert base_sig != mutated_sig

    def test_signature_changes_with_different_secret(self) -> None:
        auth_a = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        auth_b = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET + "x")
        sig_a = auth_a.sign("POST", "/api/v3/order", dict(_DOC_PARAMS)).query_params["signature"]
        sig_b = auth_b.sign("POST", "/api/v3/order", dict(_DOC_PARAMS)).query_params["signature"]
        assert sig_a != sig_b

    def test_api_key_goes_in_header_never_in_query_params(self) -> None:
        auth = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        signed = auth.sign("POST", "/api/v3/order", dict(_DOC_PARAMS))
        assert signed.headers["X-MBX-APIKEY"] == _DOC_API_KEY
        assert "apiKey" not in signed.query_params
        assert _DOC_API_KEY not in signed.query_params.values()

    def test_identity_never_leaks_full_key_or_secret(self) -> None:
        auth = BinanceHmacAuth(_DOC_API_KEY, _DOC_API_SECRET)
        identity = auth.identity()
        assert _DOC_API_SECRET not in identity
        assert _DOC_API_KEY not in identity  # only a short suffix is allowed
        assert identity.endswith(_DOC_API_KEY[-6:])

    def test_missing_credentials_raise_authentication_error(self) -> None:
        with pytest.raises(AuthenticationError):
            BinanceHmacAuth(None, None)
        with pytest.raises(AuthenticationError):
            BinanceHmacAuth("key-only", None)
        with pytest.raises(AuthenticationError):
            BinanceHmacAuth(None, "secret-only")


class TestBinanceUnsignedAuth:
    def test_unsigned_auth_produces_empty_signed_request(self) -> None:
        auth = BinanceUnsignedAuth()
        signed = auth.sign("GET", "/api/v3/exchangeInfo", {})
        assert signed.headers == {}
        assert signed.query_params == {}

    def test_unsigned_auth_identity(self) -> None:
        assert BinanceUnsignedAuth().identity() == "binance-public"
