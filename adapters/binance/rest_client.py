"""Shared low-level signed/unsigned REST client for Binance Spot and Futures.

Both markets use the same transport conventions (HMAC query-string
signing, ``X-MBX-APIKEY`` header, ``timestamp``/``recvWindow`` params on
signed endpoints, JSON error bodies), so one client class is parameterized
by ``base_url`` and reused by both the spot and futures trading/market-data
adapters, per README section 6.8 ("prefer aiohttp/httpx + websockets,
shared across adapters").
"""
from __future__ import annotations

import asyncio
import time
from typing import Any

import aiohttp

from adapters.binance.auth import BinanceHmacAuth
from adapters.binance.errors import map_binance_error
from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import ExchangeTimeoutError, NetworkError

_DEFAULT_TIMEOUT_SECONDS = 10.0


class BinanceRestClient:
    """Minimal async REST client: signs, sends, maps errors, nothing else.

    Deliberately does not know about orders/symbols/market data -- those
    concerns live in the trading/market-data adapters that use this client.
    """

    def __init__(
        self,
        base_url: str,
        auth: AuthStrategy,
        *,
        server_time_path: str,
        recv_window_ms: int = 5000,
        session: aiohttp.ClientSession | None = None,
        timeout_seconds: float = _DEFAULT_TIMEOUT_SECONDS,
    ) -> None:
        self._base_url = base_url.rstrip("/")
        self._auth = auth
        self._recv_window_ms = recv_window_ms
        self._session = session
        self._owns_session = session is None
        self._timeout_seconds = timeout_seconds
        self._server_time_path = server_time_path
        # Server-minus-local clock offset in ms, refreshed via resync_time().
        # Used to pre-correct timestamps so we rarely hit -1021.
        self._clock_offset_ms = 0

    async def _get_session(self) -> aiohttp.ClientSession:
        if self._session is None:
            self._session = aiohttp.ClientSession()
            self._owns_session = True
        return self._session

    async def close(self) -> None:
        if self._owns_session and self._session is not None:
            await self._session.close()
            self._session = None

    def _now_ms(self) -> int:
        return int(time.time() * 1000) + self._clock_offset_ms

    async def resync_time(self) -> None:
        """Fetch the server time and cache the clock offset to pre-empt -1021 errors."""
        try:
            payload = await self.request("GET", self._server_time_path, signed=False)
            server_time = int(payload["serverTime"])
            self._clock_offset_ms = server_time - int(time.time() * 1000)
        except NetworkError:
            # Best-effort only -- if the sync call itself fails, leave the
            # offset at whatever it was (0 on first run) and let normal
            # per-request retry-on-1021 logic handle drift.
            pass

    async def request(
        self,
        method: str,
        path: str,
        *,
        params: dict[str, Any] | None = None,
        signed: bool = False,
        retry_on_timestamp_error: bool = True,
    ) -> Any:
        """Send one REST request, signing it if ``signed``, and map errors.

        Returns the parsed JSON body on success (2xx). Never lets a native
        ``aiohttp`` exception escape -- everything is mapped to
        ``exchange_interface.errors.*``.
        """
        params = dict(params or {})
        headers: dict[str, str] = {}

        if signed:
            params["timestamp"] = self._now_ms()
            params["recvWindow"] = self._recv_window_ms
            signed_request = self._auth.sign(method, path, params)
            headers.update(signed_request.headers)
            params.update(signed_request.query_params)
        elif isinstance(self._auth, BinanceHmacAuth):
            # Public endpoint but we still have a key configured: Binance
            # recommends sending the API key header even on some
            # higher-weight public endpoints to get a friendlier rate
            # limit bucket. Harmless to include.
            headers["X-MBX-APIKEY"] = self._auth.api_key

        url = f"{self._base_url}{path}"
        session = await self._get_session()
        timeout = aiohttp.ClientTimeout(total=self._timeout_seconds)

        try:
            async with session.request(method, url, params=params, headers=headers, timeout=timeout) as resp:
                text = await resp.text()
                body: dict[str, Any] | None
                try:
                    import json

                    body = json.loads(text) if text else None
                except ValueError:
                    body = None

                if resp.status >= 400 or (isinstance(body, dict) and "code" in body and int(body["code"]) < 0):
                    retry_after = None
                    if "Retry-After" in resp.headers:
                        try:
                            retry_after = float(resp.headers["Retry-After"])
                        except ValueError:
                            retry_after = None
                    error = map_binance_error(resp.status, body, retry_after_seconds=retry_after)
                    code = body.get("code") if isinstance(body, dict) else None
                    if (
                        signed
                        and retry_on_timestamp_error
                        and code == -1021
                    ):
                        # Timestamp outside recvWindow: resync the clock
                        # offset once and retry exactly once.
                        await self.resync_time()
                        return await self._retry_with_fresh_timestamp(method, path, params, signed)
                    raise error
                return body
        except asyncio.TimeoutError as exc:
            raise ExchangeTimeoutError("Binance request timed out") from exc
        except aiohttp.ClientError as exc:
            raise NetworkError(f"Binance network error: {exc}") from exc

    async def _retry_with_fresh_timestamp(
        self, method: str, path: str, previous_params: dict[str, Any], signed: bool
    ) -> Any:
        # Strip the stale timestamp/recvWindow/signature so request() can
        # regenerate them with the freshly-synced clock offset.
        clean = {
            k: v
            for k, v in previous_params.items()
            if k not in {"timestamp", "recvWindow", "signature"}
        }
        return await self.request(method, path, params=clean, signed=signed, retry_on_timestamp_error=False)
