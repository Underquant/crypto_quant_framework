"""Generic Bybit V5 websocket client: connect, heartbeat, reconnect, pub/sub dispatch.

Shared by the spot and linear market-data adapters (public channels) and
usable for the private order/position/wallet-update stream (private
channel, authenticated via :meth:`BybitHmacAuth.ws_auth_args`).

Reconnection policy: exponential backoff (starting at 1s, capped at
``max_backoff_seconds``), unbounded retries until :meth:`disconnect` is
called. Every reconnect (and the initial connect) is surfaced through
registered state handlers, and every previously-registered subscription
is replayed after a reconnect, since Bybit does not remember
subscriptions across a dropped socket.

Heartbeat: Bybit requires the *client* to send ``{"op": "ping"}`` roughly
every 20 seconds, or the server closes the connection; the server's
``{"op": "pong"}`` reply (and any inbound ``ping``) is swallowed rather
than dispatched to message handlers.
"""
from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Awaitable, Callable
from typing import Any

import websockets
from websockets.exceptions import ConnectionClosed

from adapters.bybit.auth import BybitHmacAuth
from exchange_interface.common.backoff import ReconnectBackoff
from exchange_interface.market_data_interface import ConnectionState

logger = logging.getLogger(__name__)

MessageHandler = Callable[[dict[str, Any]], "Awaitable[None] | None"]
StateHandler = Callable[[ConnectionState], "Awaitable[None] | None"]

HEARTBEAT_INTERVAL_SECONDS = 20.0
AUTH_TIMEOUT_SECONDS = 10.0


class BybitWebSocketAuthError(Exception):
    """Raised when the private-stream auth handshake fails or times out (triggers reconnect)."""


class BybitWebSocketClient:
    """Owns one websocket connection's full lifecycle (connect/reconnect/heartbeat)."""

    def __init__(
        self,
        url: str,
        *,
        auth: BybitHmacAuth | None = None,
        max_backoff_seconds: float = 30.0,
    ) -> None:
        self._url = url
        self._auth = auth
        # Shared exponential-backoff policy -- see exchange_interface/common/backoff.py.
        self._backoff_policy = ReconnectBackoff(1.0, max_backoff_seconds)
        self._ws: Any = None
        self._run_task: asyncio.Task[None] | None = None
        self._heartbeat_task: asyncio.Task[None] | None = None
        self._subscribed_topics: list[str] = []
        self._message_handlers: list[MessageHandler] = []
        self._state_handlers: list[StateHandler] = []
        self._state = ConnectionState.DISCONNECTED
        self._closing = False

    @property
    def state(self) -> ConnectionState:
        return self._state

    def add_message_handler(self, handler: MessageHandler) -> None:
        self._message_handlers.append(handler)

    def add_state_handler(self, handler: StateHandler) -> None:
        self._state_handlers.append(handler)

    async def connect(self) -> None:
        self._closing = False
        if self._run_task is None or self._run_task.done():
            self._run_task = asyncio.create_task(self._run_forever())
        # Give the connection loop a brief chance to establish before
        # returning, so callers that immediately subscribe don't race an
        # empty socket. Not a hard guarantee -- subscriptions issued
        # before the socket opens are queued and replayed on connect
        # regardless (see _run_forever).
        for _ in range(100):
            if self._state == ConnectionState.CONNECTED:
                return
            await asyncio.sleep(0.05)

    async def disconnect(self) -> None:
        self._closing = True
        if self._heartbeat_task is not None:
            self._heartbeat_task.cancel()
            self._heartbeat_task = None
        if self._run_task is not None:
            self._run_task.cancel()
            self._run_task = None
        if self._ws is not None:
            try:
                await self._ws.close()
            except Exception:  # noqa: BLE001 - best-effort close during teardown
                pass
            self._ws = None
        await self._set_state(ConnectionState.DISCONNECTED)

    async def subscribe(self, topics: list[str]) -> None:
        for topic in topics:
            if topic not in self._subscribed_topics:
                self._subscribed_topics.append(topic)
        if self._ws is not None:
            await self._send({"op": "subscribe", "args": topics})

    async def unsubscribe(self, topics: list[str]) -> None:
        self._subscribed_topics = [t for t in self._subscribed_topics if t not in topics]
        if self._ws is not None:
            await self._send({"op": "unsubscribe", "args": topics})

    async def send_auth(self) -> None:
        if self._auth is None:
            raise RuntimeError("cannot authenticate a websocket without a configured BybitHmacAuth")
        await self._send({"op": "auth", "args": self._auth.ws_auth_args()})

    async def _send(self, message: dict[str, Any]) -> None:
        if self._ws is None:
            return
        await self._ws.send(json.dumps(message))

    async def _set_state(self, state: ConnectionState) -> None:
        self._state = state
        for handler in self._state_handlers:
            result = handler(state)
            if asyncio.iscoroutine(result):
                await result

    async def _run_forever(self) -> None:
        first_attempt = True
        while not self._closing:
            try:
                await self._set_state(
                    ConnectionState.CONNECTING if first_attempt else ConnectionState.RECONNECTING
                )
                async with websockets.connect(self._url, ping_interval=None) as ws:
                    self._ws = ws
                    self._backoff_policy.reset()
                    await self._set_state(ConnectionState.CONNECTED)
                    if self._auth is not None:
                        await self.send_auth()
                        await self._await_auth_response()
                    if self._subscribed_topics:
                        await self._send({"op": "subscribe", "args": list(self._subscribed_topics)})
                    self._heartbeat_task = asyncio.create_task(self._heartbeat_loop())
                    await self._receive_loop()
            except asyncio.CancelledError:
                raise
            except (ConnectionClosed, OSError, asyncio.TimeoutError) as exc:
                logger.warning("Bybit websocket disconnected (%s); reconnecting in %.1fs", exc, self._backoff_policy.current_seconds)
            except Exception:
                logger.exception(
                    "Bybit websocket loop error; reconnecting in %.1fs", self._backoff_policy.current_seconds
                )
            finally:
                self._ws = None
                if self._heartbeat_task is not None:
                    self._heartbeat_task.cancel()
                    self._heartbeat_task = None
            first_attempt = False
            if self._closing:
                break
            await asyncio.sleep(self._backoff_policy.next_delay())
        await self._set_state(ConnectionState.DISCONNECTED)

    async def _await_auth_response(self, timeout: float = AUTH_TIMEOUT_SECONDS) -> None:
        """Block until Bybit replies to ``op=auth``; private topics must not be subscribed before that."""
        assert self._ws is not None
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            remaining = deadline - loop.time()
            if remaining <= 0:
                raise BybitWebSocketAuthError("timed out waiting for Bybit websocket auth response")
            try:
                raw = await asyncio.wait_for(self._ws.recv(), timeout=remaining)
            except asyncio.TimeoutError as exc:
                raise BybitWebSocketAuthError("timed out waiting for Bybit websocket auth response") from exc
            try:
                message = json.loads(raw)
            except ValueError:
                continue
            if not isinstance(message, dict) or message.get("op") != "auth":
                continue
            if message.get("success") is True:
                return
            raise BybitWebSocketAuthError(f"Bybit websocket authentication failed: {message}")

    async def _dispatch(self, message: dict[str, Any]) -> None:
        for handler in self._message_handlers:
            try:
                result = handler(message)
                if asyncio.iscoroutine(result):
                    await result
            except asyncio.CancelledError:
                raise
            except Exception:
                logger.exception("Bybit websocket message handler failed; message dropped: %r", message)

    async def _heartbeat_loop(self) -> None:
        try:
            while True:
                await asyncio.sleep(HEARTBEAT_INTERVAL_SECONDS)
                await self._send({"op": "ping"})
        except asyncio.CancelledError:
            return

    async def _receive_loop(self) -> None:
        assert self._ws is not None
        async for raw in self._ws:
            try:
                message = json.loads(raw)
            except ValueError:
                logger.warning("Bybit websocket sent a non-JSON frame: %r", raw[:200])
                continue
            if not isinstance(message, dict):
                logger.warning("Bybit websocket sent a non-object frame: %r", message)
                continue
            op = message.get("op")
            if op in ("ping", "pong"):
                continue  # heartbeat ack/echo, nothing to dispatch
            if op == "auth" and not message.get("success", True):
                logger.error("Bybit websocket authentication failed: %s", message)
                continue
            if op == "subscribe" and not message.get("success", True):
                logger.error("Bybit websocket subscription failed: %s", message)
                continue
            await self._dispatch(message)
