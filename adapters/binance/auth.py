"""Binance API Key + Secret (HMAC-SHA256) authentication strategy.

Binance signs requests by:

1. Serializing all request parameters (query string for GET/DELETE, form
   body for POST in the official clients, though Binance also accepts
   POST params as a query string -- this adapter always sends params as a
   query string for simplicity and because every signed Binance REST
   endpoint accepts that) into ``key=value`` pairs joined with ``&``, in
   the exact order they will be transmitted -- Binance does NOT require
   alphabetical sorting, but the signature MUST be computed over the exact
   byte string that is sent, so this adapter preserves insertion order
   between signing and sending (see ``rest_client.py``).
2. Computing ``HMAC_SHA256(secret, canonical_query_string)`` and
   hex-encoding the digest.
3. Appending ``signature=<hex digest>`` to the query string.
4. Sending the API key in the ``X-MBX-APIKEY`` header (never in the
   query string/body).

This class only computes the signature over whatever ``params`` it is
given -- the caller (``rest_client.BinanceRestClient``) is responsible for
adding ``timestamp`` (and ``recvWindow``) to ``params`` *before* calling
``sign()``, since those are part of the signed payload.
"""
from __future__ import annotations

import hashlib
import hmac
from typing import Any
from urllib.parse import urlencode

from exchange_interface.auth import AuthStrategy, SignedRequest
from exchange_interface.errors import AuthenticationError


class BinanceHmacAuth(AuthStrategy):
    """HMAC-SHA256 API key/secret signing for Binance Spot and USDT-M Futures.

    Both venues (spot and futures) use the identical signing scheme, so one
    instance can be shared across a spot and a futures adapter for the same
    account.
    """

    def __init__(self, api_key: str | None, api_secret: str | None) -> None:
        if not api_key or not api_secret:
            raise AuthenticationError(
                "Binance API key/secret not configured; set BINANCE_API_KEY and "
                "BINANCE_API_SECRET (see adapters/binance/README.md)"
            )
        self._api_key = api_key
        self._api_secret = api_secret

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        """Sign ``params`` (which must already include ``timestamp``).

        Returns a :class:`SignedRequest` whose ``query_params`` contains
        only the ``signature`` field -- the caller is expected to send
        ``params`` (unmodified, in the same order) followed by this
        signature as the final query parameter. Putting the full signed
        query string together is deliberately left to the caller because
        only the caller (``rest_client``) controls exact param ordering
        and encoding of the outgoing request.
        """
        query_string = urlencode(params, doseq=True)
        signature = hmac.new(
            self._api_secret.encode("utf-8"),
            query_string.encode("utf-8"),
            hashlib.sha256,
        ).hexdigest()
        return SignedRequest(
            headers={"X-MBX-APIKEY": self._api_key},
            query_params={"signature": signature},
        )

    def identity(self) -> str:
        # Never expose the secret or the full key -- only a short, stable
        # suffix useful for distinguishing accounts in logs.
        tail = self._api_key[-6:] if len(self._api_key) >= 6 else self._api_key
        return f"binance-key-...{tail}"

    @property
    def api_key(self) -> str:
        return self._api_key


class BinanceUnsignedAuth(AuthStrategy):
    """No-op auth for public (unauthenticated) Binance endpoints.

    Used by market-data-only sessions that never place orders and so never
    need a real API key (Binance's public REST/WS endpoints do not require
    authentication).
    """

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        return SignedRequest()

    def identity(self) -> str:
        return "binance-public"
