"""Hyperliquid websocket reconnect: single-flight under concurrency, retries until success (no network)."""
from __future__ import annotations

import asyncio

import pytest

from adapters.hyperliquid.ws_client import HyperliquidWebsocketClient


class TestReconnect:
    async def test_concurrent_reconnects_are_single_flight_and_retry(self, monkeypatch: pytest.MonkeyPatch) -> None:
        client = HyperliquidWebsocketClient("wss://unused", reconnect_backoff_seconds=0.001, max_reconnect_backoff_seconds=0.002)
        calls = 0

        async def connect_once() -> None:
            nonlocal calls
            calls += 1
            if calls < 3:
                raise ConnectionError("down")
            client._ws = object()  # type: ignore[assignment]

        monkeypatch.setattr(client, "_connect_once", connect_once)
        await asyncio.gather(client._reconnect(), client._reconnect())
        assert calls == 3
        assert client._ws is not None

    async def test_reconnect_stops_when_stopping(self, monkeypatch: pytest.MonkeyPatch) -> None:
        client = HyperliquidWebsocketClient("wss://unused", reconnect_backoff_seconds=0.001, max_reconnect_backoff_seconds=0.002)
        calls = 0

        async def connect_once() -> None:
            nonlocal calls
            calls += 1
            client._stopping = True
            raise ConnectionError("down")

        monkeypatch.setattr(client, "_connect_once", connect_once)
        await client._reconnect()
        assert calls == 1
