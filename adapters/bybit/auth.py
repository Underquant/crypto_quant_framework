"""Bybit V5 API Key + Secret (HMAC-SHA256) authentication strategy.

Bybit V5 signs a REST request by concatenating, in this exact order::

    timestamp + api_key + recv_window + payload

where ``payload`` is:

* the raw query string (already URL-encoded, in the exact key order it
  will be sent) for GET requests, or
* the compact JSON body string (``json.dumps(params, separators=(",", ":"))``,
  in the exact key order it will be sent) for POST requests.

The HMAC-SHA256 digest (hex) of that concatenation is sent as the
``X-BAPI-SIGN`` header, alongside ``X-BAPI-API-KEY``, ``X-BAPI-TIMESTAMP``,
``X-BAPI-SIGN-TYPE`` and ``X-BAPI-RECV-WINDOW``.

CRITICAL (flag for human review): the string signed here and the string
actually transmitted by the REST client MUST be byte-identical, or Bybit
rejects the request with retCode 10004 ("error sign"). ``rest_client.py``
builds the query string / JSON body exactly once via :func:`canonical_payload`
and reuses that *same* string both to sign and to send, specifically so
the two can never drift apart. If you change how parameters are
constructed in ``rest_client.py`` (e.g. add a parameter after signing),
re-verify this invariant still holds.

Websocket private-channel authentication uses a *different* signing
scheme (see :meth:`BybitHmacAuth.ws_auth_args`): it signs the literal
string ``"GET/realtime" + expires_ms``, not a request payload.
"""
from __future__ import annotations

import hashlib
import hmac
import json
import time
from typing import Any
from urllib.parse import urlencode

from exchange_interface.auth import AuthStrategy, SignedRequest
from exchange_interface.errors import AuthenticationError

SIGN_TYPE = "2"


def canonical_payload(method: str, params: dict[str, Any]) -> str:
    """Build the exact string Bybit expects appended to ``timestamp+api_key+recv_window``.

    * GET -> URL-encoded query string, in ``params`` insertion order.
    * POST/PUT/DELETE -> compact JSON body, in ``params`` insertion order.

    Both the signer (:meth:`BybitHmacAuth.sign`) and the HTTP sender
    (``rest_client.BybitRestClient``) MUST call this on the *same*
    ``params`` object (same order, same values) -- see module docstring.
    """
    if not params:
        return ""
    if method.upper() == "GET":
        return urlencode(params, doseq=True)
    return json.dumps(params, separators=(",", ":"))


class BybitHmacAuth(AuthStrategy):
    """HMAC-SHA256 API key/secret signing for Bybit V5 Spot and Linear Perpetual.

    One instance can be shared across a spot adapter and a linear adapter
    for the same account, and across REST calls and the private
    websocket (via :meth:`ws_auth_args`).
    """

    def __init__(self, api_key: str | None, api_secret: str | None, recv_window_ms: int = 5000) -> None:
        if not api_key or not api_secret:
            raise AuthenticationError(
                "Bybit API key/secret not configured; set BYBIT_API_KEY and "
                "BYBIT_API_SECRET environment variables (see adapters/bybit/README.md). "
                "Never hardcode credentials in source."
            )
        self._api_key = api_key
        self._api_secret = api_secret
        self.recv_window_ms = recv_window_ms

    @property
    def api_key(self) -> str:
        return self._api_key

    @property
    def recv_window(self) -> str:
        return str(self.recv_window_ms)

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        """Sign one REST call.

        ``params`` must be exactly what will be sent (the query dict for
        GET, the body dict for POST), in final key order -- see
        :func:`canonical_payload`. Does not mutate ``params``.
        """
        timestamp = str(int(time.time() * 1000))
        payload = canonical_payload(method, params)
        to_sign = f"{timestamp}{self._api_key}{self.recv_window}{payload}"
        signature = hmac.new(
            self._api_secret.encode("utf-8"), to_sign.encode("utf-8"), hashlib.sha256
        ).hexdigest()
        headers = {
            "X-BAPI-API-KEY": self._api_key,
            "X-BAPI-TIMESTAMP": timestamp,
            "X-BAPI-SIGN": signature,
            "X-BAPI-SIGN-TYPE": SIGN_TYPE,
            "X-BAPI-RECV-WINDOW": self.recv_window,
        }
        return SignedRequest(headers=headers)

    def identity(self) -> str:
        # Never expose the secret or the full key -- only a short, stable
        # suffix useful for distinguishing accounts in logs.
        tail = self._api_key[-6:] if len(self._api_key) >= 6 else self._api_key
        return f"bybit-key-...{tail}"

    def ws_auth_args(self, *, expires_in_ms: int = 10_000) -> list[Any]:
        """Build the ``args`` array for a private-websocket ``{"op": "auth"}`` frame.

        Bybit's websocket auth scheme signs the literal string
        ``"GET/realtime" + expires`` (a *different* scheme from the REST
        signing above) with the same HMAC-SHA256 secret, where ``expires``
        is a future epoch-ms the signature is valid until.
        """
        expires = int(time.time() * 1000) + expires_in_ms
        to_sign = f"GET/realtime{expires}"
        signature = hmac.new(
            self._api_secret.encode("utf-8"), to_sign.encode("utf-8"), hashlib.sha256
        ).hexdigest()
        return [self._api_key, expires, signature]


class BybitPublicAuth(AuthStrategy):
    """No-op auth for public (unauthenticated) Bybit endpoints.

    Used by market-data-only sessions that never place orders and so
    never need a real API key (Bybit's public REST/WS endpoints do not
    require authentication).
    """

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        return SignedRequest()

    def identity(self) -> str:
        return "bybit-public"
