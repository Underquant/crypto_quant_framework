"""Thin async REST client for Bybit V5, shared by spot and linear adapters.

Centralizes: base URL selection (testnet/mainnet via ``BybitConfig``),
request signing via :class:`~adapters.bybit.auth.BybitHmacAuth`, retCode
-> unified exception mapping, and transport-error mapping. Endpoint
helper methods return the raw ``result`` payload (already retCode
-checked) -- normalizing that payload into ``core.*`` models is the
caller's (``trading.py`` / ``instruments.py`` / ``market_data.py``) job,
not this client's.
"""
from __future__ import annotations

import asyncio
import json
import os
from typing import Any

import aiohttp

from adapters.bybit.auth import BybitHmacAuth, BybitPublicAuth, canonical_payload
from adapters.bybit.config import BybitConfig
from adapters.bybit.errors import raise_for_bybit_result, raise_for_http_status
from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import AuthenticationError, ExchangeTimeoutError, NetworkError

DEFAULT_TIMEOUT_SECONDS = 10.0


class BybitRestClient:
    """Signs, sends, and error-maps Bybit V5 REST calls.

    One instance is enough for both a spot and a linear adapter sharing
    the same credentials/testnet setting; pass the same instance to both
    to share a connection pool.
    """

    def __init__(
        self,
        config: BybitConfig,
        auth: AuthStrategy | None = None,
        *,
        timeout_seconds: float = DEFAULT_TIMEOUT_SECONDS,
        session: aiohttp.ClientSession | None = None,
    ) -> None:
        self._config = config
        self._auth = auth or BybitPublicAuth()
        self._base_url = config.endpoints.rest_base_url
        self._timeout = aiohttp.ClientTimeout(total=timeout_seconds)
        self._session = session

    async def _get_session(self) -> aiohttp.ClientSession:
        if self._session is None or self._session.closed:
            # aiohttp does not honour HTTPS_PROXY/HTTP_PROXY by default; an
            # explicit opt-in env var lets local services (e.g. a proxy on
            # 127.0.0.1:3067) reach Bybit without changing global settings.
            proxy = (os.environ.get("BYBIT_HTTP_PROXY") or "").strip() or None
            self._session = aiohttp.ClientSession(timeout=self._timeout, proxy=proxy)
        return self._session

    async def close(self) -> None:
        if self._session is not None and not self._session.closed:
            await self._session.close()

    async def request(
        self, method: str, path: str, params: dict[str, Any] | None = None, *, signed: bool = False
    ) -> dict[str, Any]:
        """Issue one request, returning the ``result`` field of a successful response.

        Raises an ``exchange_interface.errors`` subclass for every
        failure mode: bad retCode, HTTP error, timeout, or connection
        failure. Never lets a raw ``aiohttp`` exception escape.
        """
        params = dict(params or {})
        method_upper = method.upper()
        headers: dict[str, str] = {"Content-Type": "application/json"}

        if signed:
            if not isinstance(self._auth, BybitHmacAuth):
                raise AuthenticationError(
                    "signed Bybit request attempted without a configured BybitHmacAuth "
                    "(set BYBIT_API_KEY/BYBIT_API_SECRET and pass a BybitHmacAuth instance)"
                )
            signed_request = self._auth.sign(method_upper, path, params)
            headers.update(signed_request.headers)

        url = f"{self._base_url}{path}"
        try:
            session = await self._get_session()
            if method_upper == "GET":
                # NOTE: the query string actually sent by aiohttp (built
                # from `params`) must match what canonical_payload() built
                # for signing. aiohttp's `params=` encodes in dict
                # insertion order, matching canonical_payload's urlencode,
                # as long as `params` is not mutated between sign() and
                # here -- which it is not (sign() does not mutate params).
                async with session.get(url, params=params, headers=headers) as resp:
                    return await self._handle_response(resp)
            else:
                body = canonical_payload(method_upper, params)
                async with session.request(method_upper, url, data=body, headers=headers) as resp:
                    return await self._handle_response(resp)
        except asyncio.TimeoutError as exc:
            raise ExchangeTimeoutError(f"Bybit request timed out: {method} {path}") from exc
        except aiohttp.ClientError as exc:
            raise NetworkError(f"Bybit transport error on {method} {path}: {exc}") from exc

    async def _handle_response(self, resp: aiohttp.ClientResponse) -> dict[str, Any]:
        text = await resp.text()
        if resp.status != 200:
            raise_for_http_status(resp.status, text)

        try:
            payload = json.loads(text)
        except ValueError as exc:
            raise NetworkError(f"Bybit returned a non-JSON response: {text[:200]!r}") from exc

        ret_code = payload.get("retCode", -1)
        ret_msg = payload.get("retMsg", "")
        raise_for_bybit_result(ret_code, ret_msg)
        result = payload.get("result", {})
        return result if isinstance(result, dict) else {"list": result}

    # --- Market data (public) ---------------------------------------------------

    async def get_instruments_info(self, category: str, symbol: str | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"category": category}
        if symbol:
            params["symbol"] = symbol
        return await self.request("GET", "/v5/market/instruments-info", params)

    async def get_kline(self, category: str, symbol: str, interval: str, limit: int = 200) -> dict[str, Any]:
        params = {"category": category, "symbol": symbol, "interval": interval, "limit": limit}
        return await self.request("GET", "/v5/market/kline", params)

    async def get_tickers(self, category: str, symbol: str | None = None) -> dict[str, Any]:
        params: dict[str, Any] = {"category": category}
        if symbol:
            params["symbol"] = symbol
        return await self.request("GET", "/v5/market/tickers", params)

    # --- Trading (private) --------------------------------------------------------

    async def create_order(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("POST", "/v5/order/create", params, signed=True)

    async def cancel_order(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("POST", "/v5/order/cancel", params, signed=True)

    async def get_open_orders(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("GET", "/v5/order/realtime", params, signed=True)

    async def get_order_history(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("GET", "/v5/order/history", params, signed=True)

    async def get_positions(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("GET", "/v5/position/list", params, signed=True)

    async def get_wallet_balance(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("GET", "/v5/account/wallet-balance", params, signed=True)

    async def set_leverage(self, params: dict[str, Any]) -> dict[str, Any]:
        return await self.request("POST", "/v5/position/set-leverage", params, signed=True)

    async def switch_margin_mode(self, params: dict[str, Any]) -> dict[str, Any]:
        """``/v5/position/switch-isolated``: toggle isolated vs. cross margin for a symbol."""
        return await self.request("POST", "/v5/position/switch-isolated", params, signed=True)

    async def switch_position_mode(self, params: dict[str, Any]) -> dict[str, Any]:
        """``/v5/position/switch-mode``: toggle one-way vs. hedge position mode."""
        return await self.request("POST", "/v5/position/switch-mode", params, signed=True)
