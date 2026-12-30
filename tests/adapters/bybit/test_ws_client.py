"""Bybit websocket client: auth handshake ordering and handler/loop error resilience (no network)."""
from __future__ import annotations

import asyncio
import json

import pytest

from adapters.bybit import ws_client as ws_mod
from adapters.bybit.ws_client import BybitWebSocketAuthError, BybitWebSocketClient


class FakeWS:
    def __init__(self, inbound: list[str]) -> None:
        self.sent: list[dict] = []
        self._inbound: asyncio.Queue[str] = asyncio.Queue()
        for item in inbound:
            self._inbound.put_nowait(item)

    async def send(self, raw: str) -> None:
        self.sent.append(json.loads(raw))

    async def recv(self) -> str:
        return await self._inbound.get()

    def __aiter__(self):
        return self

    async def __anext__(self) -> str:
        if self._inbound.empty():
            raise StopAsyncIteration
        return self._inbound.get_nowait()

    async def close(self) -> None:
        return None


class FakeAuth:
    def ws_auth_args(self) -> list:
        return ["key", 1, "sig"]


class TestAuthHandshake:
    async def test_waits_for_auth_success_before_returning(self) -> None:
        client = BybitWebSocketClient("wss://unused", auth=FakeAuth())  # type: ignore[arg-type]
        client._ws = FakeWS([json.dumps({"op": "pong"}), json.dumps({"op": "auth", "success": True})])
        await client._await_auth_response(timeout=1.0)

    async def test_auth_failure_raises(self) -> None:
        client = BybitWebSocketClient("wss://unused", auth=FakeAuth())  # type: ignore[arg-type]
        client._ws = FakeWS([json.dumps({"op": "auth", "success": False, "ret_msg": "bad sig"})])
        with pytest.raises(BybitWebSocketAuthError):
            await client._await_auth_response(timeout=1.0)

    async def test_auth_timeout_raises(self) -> None:
        client = BybitWebSocketClient("wss://unused", auth=FakeAuth())  # type: ignore[arg-type]
        client._ws = FakeWS([])
        with pytest.raises(BybitWebSocketAuthError):
            await client._await_auth_response(timeout=0.05)

    async def test_private_subscribe_sent_only_after_auth_ack(self, monkeypatch: pytest.MonkeyPatch) -> None:
        fake = FakeWS([json.dumps({"op": "auth", "success": True})])

        class _Ctx:
            async def __aenter__(self):
                return fake

            async def __aexit__(self, *exc):
                return False

        client = BybitWebSocketClient("wss://unused", auth=FakeAuth())  # type: ignore[arg-type]
        client._subscribed_topics = ["order"]
        monkeypatch.setattr(ws_mod.websockets, "connect", lambda *a, **k: _Ctx())

        async def stop_after_receive() -> None:
            client._closing = True

        monkeypatch.setattr(client, "_receive_loop", stop_after_receive)
        await client._run_forever()
        assert [m["op"] for m in fake.sent] == ["auth", "subscribe"]


class TestResilience:
    async def test_bad_handler_does_not_stop_dispatch(self) -> None:
        client = BybitWebSocketClient("wss://unused")
        seen: list[dict] = []

        def bad(_msg: dict) -> None:
            raise RuntimeError("boom")

        client.add_message_handler(bad)
        client.add_message_handler(seen.append)
        client._ws = FakeWS([json.dumps({"topic": "a"}), json.dumps({"topic": "b"})])
        await client._receive_loop()
        assert [m["topic"] for m in seen] == ["a", "b"]

    async def test_unexpected_loop_error_reconnects(self, monkeypatch: pytest.MonkeyPatch) -> None:
        attempts = 0
        client = BybitWebSocketClient("wss://unused")

        def connect(*_a, **_k):
            nonlocal attempts
            attempts += 1
            if attempts >= 2:
                client._closing = True
            raise RuntimeError("unexpected")

        async def no_sleep(_s: float) -> None:
            return None

        monkeypatch.setattr(ws_mod.websockets, "connect", connect)
        monkeypatch.setattr(ws_mod.asyncio, "sleep", no_sleep)
        await client._run_forever()
        assert attempts == 2
