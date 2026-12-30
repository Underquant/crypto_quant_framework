"""Shared async REST transport for Hyperliquid's /info and /exchange endpoints.

Both endpoints are POST-only, JSON-in/JSON-out. This module centralizes:
  * building the request body (merging an auth strategy's ``body_extra``
    for signed ``/exchange`` calls),
  * mapping HTTP/connection failures and Hyperliquid's free-text error
    responses through ``errors.py`` into the unified exception hierarchy,
  * a bounded retry for transient network errors (not for business errors).

Uses ``httpx`` (already a framework dependency per pyproject.toml) rather
than introducing a new HTTP dependency, per README section 6 step 8.
"""
from __future__ import annotations

import asyncio
from typing import Any

import httpx

from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import ExchangeError, NetworkError

from adapters.hyperliquid.errors import map_error_message, map_transport_exception


class HyperliquidRestClient:
    """Thin async JSON-POST client for Hyperliquid's ``/info`` and ``/exchange`` endpoints."""

    def __init__(
        self,
        base_url: str,
        auth: AuthStrategy,
        *,
        timeout_seconds: float = 10.0,
        max_retries: int = 2,
        client: httpx.AsyncClient | None = None,
    ) -> None:
        self._base_url = base_url.rstrip("/")
        self._auth = auth
        self._timeout = timeout_seconds
        self._max_retries = max_retries
        self._client = client or httpx.AsyncClient(timeout=timeout_seconds)
        self._owns_client = client is None

    async def aclose(self) -> None:
        if self._owns_client:
            await self._client.aclose()

    async def post_info(self, body: dict[str, Any]) -> Any:
        """POST to /info. Public endpoint: no signature required."""
        return await self._post("/info", body, signed=False)

    async def post_exchange(self, action: dict[str, Any]) -> Any:
        """POST to /exchange. Signs ``action`` via the configured AuthStrategy."""
        signed = self._auth.sign("POST", "/exchange", action)
        body: dict[str, Any] = {"action": action}
        body.update(signed.body_extra)
        return await self._post("/exchange", body, signed=True)

    async def _post(self, path: str, body: dict[str, Any], *, signed: bool) -> Any:
        url = f"{self._base_url}{path}"
        last_exc: Exception | None = None
        for attempt in range(self._max_retries + 1):
            try:
                response = await self._client.post(url, json=body)
            except httpx.TimeoutException as exc:
                last_exc = exc
                if attempt < self._max_retries:
                    await asyncio.sleep(0.25 * (attempt + 1))
                    continue
                raise map_transport_exception(exc) from exc
            except httpx.HTTPError as exc:
                last_exc = exc
                if attempt < self._max_retries:
                    await asyncio.sleep(0.25 * (attempt + 1))
                    continue
                raise map_transport_exception(exc) from exc
            except Exception as exc:  # pragma: no cover - defensive catch-all at the boundary
                raise NetworkError(f"unexpected transport failure calling Hyperliquid: {exc}") from exc

            return self._handle_response(response)

        # Should not be reachable: loop either returns or raises.
        raise map_transport_exception(last_exc or NetworkError("unknown transport failure"))  # pragma: no cover

    def _handle_response(self, response: httpx.Response) -> Any:
        status = response.status_code
        try:
            payload = response.json()
        except Exception:
            payload = None

        if status == 429:
            raise map_error_message(response.text or "rate limited", http_status=429)
        if status >= 500:
            raise map_error_message(response.text or "server error", http_status=status)
        if status >= 400:
            message = self._extract_error_text(payload, response.text)
            raise map_error_message(message, http_status=status)

        if isinstance(payload, dict) and payload.get("status") == "err":
            message = payload.get("response") or payload.get("error") or "unknown error"
            raise map_error_message(str(message), http_status=status)

        return payload

    @staticmethod
    def _extract_error_text(payload: Any, fallback_text: str) -> str:
        if isinstance(payload, dict):
            for key in ("error", "response", "message", "msg"):
                if key in payload:
                    return str(payload[key])
        return fallback_text or "unknown error"
