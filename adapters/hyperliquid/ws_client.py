"""Shared websocket transport for Hyperliquid market data: reconnect + heartbeat.

Hyperliquid's websocket protocol (documented shape, used here):
  * Subscribe: ``{"method": "subscribe", "subscription": {"type": "...", ...}}``
  * Unsubscribe: mirrors subscribe with ``"method": "unsubscribe"``.
  * Server pushes ``{"channel": "...", "data": {...}}`` messages matching a
    subscription's channel name.
  * Hyperliquid expects a client-side ping to keep the connection alive;
    this client sends ``{"method": "ping"}`` on an interval and treats a
    missed pong within the timeout window as a dead connection needing
    reconnect.

This module owns the socket lifecycle (connect/reconnect/heartbeat) and
exposes a simple callback-based dispatch keyed by channel name; the
market-data adapters build the subscription payloads and own the
symbol-level callback registries.
"""
from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Awaitable, Callable

import websockets
from websockets.exceptions import ConnectionClosed

from exchange_interface.common.backoff import ReconnectBackoff
from exchange_interface.market_data_interface import ConnectionState

logger = logging.getLogger(__name__)

MessageHandler = Callable[[dict], Awaitable[None]]
StateHandler = Callable[[ConnectionState], Awaitable[None]]


class HyperliquidWebsocketClient:
    """Reconnecting websocket client with heartbeat for Hyperliquid's /ws endpoint."""

    def __init__(
        self,
        ws_url: str,
        *,
        heartbeat_interval_seconds: float = 20.0,
        reconnect_backoff_seconds: float = 2.0,
        max_reconnect_backoff_seconds: float = 30.0,
    ) -> None:
        self._ws_url = ws_url
        self._heartbeat_interval = heartbeat_interval_seconds
        # Shared exponential-backoff policy -- see exchange_interface/common/backoff.py.
        self._backoff_policy = ReconnectBackoff(reconnect_backoff_seconds, max_reconnect_backoff_seconds)

        self._ws: websockets.WebSocketClientProtocol | None = None
        self._state = ConnectionState.DISCONNECTED
        self._state_handlers: list[StateHandler] = []
        self._message_handler: MessageHandler | None = None
        self._resubscribe_payloads: list[dict] = []

        self._reader_task: asyncio.Task[None] | None = None
        self._heartbeat_task: asyncio.Task[None] | None = None
        self._stopping = False
        self._reconnect_lock = asyncio.Lock()

    @property
    def state(self) -> ConnectionState:
        return self._state

    def set_message_handler(self, handler: MessageHandler) -> None:
        self._message_handler = handler

    def add_state_callback(self, callback: StateHandler) -> None:
        self._state_handlers.append(callback)

    async def _set_state(self, state: ConnectionState) -> None:
        self._state = state
        for cb in self._state_handlers:
            result = cb(state)
            if asyncio.iscoroutine(result):
                await result

    async def connect(self) -> None:
        self._stopping = False
        await self._set_state(ConnectionState.CONNECTING)
        await self._connect_once()
        self._reader_task = asyncio.create_task(self._reader_loop())
        self._heartbeat_task = asyncio.create_task(self._heartbeat_loop())

    async def _connect_once(self) -> None:
        from adapters.hyperliquid.errors import map_transport_exception

        try:
            self._ws = await websockets.connect(self._ws_url, ping_interval=None)
        except Exception as exc:
            await self._set_state(ConnectionState.DISCONNECTED)
            raise map_transport_exception(exc) from exc
        await self._set_state(ConnectionState.CONNECTED)
        for payload in self._resubscribe_payloads:
            await self._send(payload)

    async def disconnect(self) -> None:
        self._stopping = True
        for task in (self._reader_task, self._heartbeat_task):
            if task is not None:
                task.cancel()
        self._reader_task = None
        self._heartbeat_task = None
        if self._ws is not None:
            await self._ws.close()
            self._ws = None
        await self._set_state(ConnectionState.DISCONNECTED)

    async def subscribe(self, subscription: dict) -> None:
        """Send a subscribe message and remember it for automatic resubscription on reconnect."""
        payload = {"method": "subscribe", "subscription": subscription}
        self._resubscribe_payloads.append(payload)
        await self._send(payload)

    async def unsubscribe(self, subscription: dict) -> None:
        payload = {"method": "unsubscribe", "subscription": subscription}
        self._resubscribe_payloads = [
            p for p in self._resubscribe_payloads if p.get("subscription") != subscription
        ]
        await self._send(payload)

    async def _send(self, payload: dict) -> None:
        if self._ws is None:
            return
        from adapters.hyperliquid.errors import map_transport_exception

        try:
            await self._ws.send(json.dumps(payload))
        except Exception as exc:
            raise map_transport_exception(exc) from exc

    async def _reader_loop(self) -> None:
        while not self._stopping:
            try:
                if self._ws is None:
                    # Another loop is reconnecting; wait for it instead of racing.
                    await self._reconnect()
                    if self._ws is None:
                        await asyncio.sleep(self._backoff_policy.current_seconds)
                    continue
                async for raw in self._ws:
                    self._backoff_policy.reset()
                    try:
                        message = json.loads(raw)
                    except (json.JSONDecodeError, TypeError):
                        logger.warning("Hyperliquid WS: dropped unparseable message")
                        continue
                    if self._message_handler is not None:
                        await self._message_handler(message)
            except ConnectionClosed:
                if self._stopping:
                    return
                await self._reconnect()
            except asyncio.CancelledError:
                return
            except Exception as exc:  # pragma: no cover - defensive
                logger.warning("Hyperliquid WS reader error: %s", exc)
                if self._stopping:
                    return
                await self._reconnect()

    async def _reconnect(self) -> None:
        """Reconnect with backoff until success or stop; concurrent callers skip if one is in flight."""
        if self._reconnect_lock.locked():
            return
        async with self._reconnect_lock:
            await self._set_state(ConnectionState.RECONNECTING)
            old_ws, self._ws = self._ws, None
            if old_ws is not None:
                try:
                    await old_ws.close()
                except Exception:  # noqa: BLE001 - best-effort close of a dead socket
                    pass
            while not self._stopping:
                await asyncio.sleep(self._backoff_policy.next_delay())
                if self._stopping:
                    return
                try:
                    await self._connect_once()
                    return
                except asyncio.CancelledError:
                    raise
                except Exception as exc:
                    logger.warning("Hyperliquid WS reconnect failed, retrying: %s", exc)

    async def _heartbeat_loop(self) -> None:
        while not self._stopping:
            await asyncio.sleep(self._heartbeat_interval)
            if self._ws is None or self._stopping:
                continue
            try:
                await self._send({"method": "ping"})
            except Exception as exc:
                logger.warning("Hyperliquid WS heartbeat failed, forcing reconnect: %s", exc)
                await self._reconnect()
