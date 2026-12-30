"""Shared Binance WebSocket client: connect/reconnect loop + ping/pong + listenKey keepalive.

Binance WS conventions this client implements:

* The combined-stream endpoint (``/stream?streams=a/b/c``) is used so a
  single socket can carry many subscriptions (kline/trade/depth/etc.) --
  this matches how Binance recommends multiplexing to conserve connection
  limits.
* Binance's own documented server-side ping cadence differs by product --
  confirmed directly against Binance's current API docs while fixing this
  client's previously-oversized timeout (see ``observability/REALTIME_ANALYSIS.md``
  §3.4/§6.4 for the diagnosis that flagged this): the Spot "General WebSocket
  Streams information" page (developers.binance.com/en/docs/products/spot/web-socket-streams)
  states the server sends a ping frame every 20 seconds and disconnects if no
  pong is returned within one minute, while the USDS-M Futures "Websocket Market
  Streams" page states a 3-minute ping / 10-minute pong-timeout for that product
  instead. This module's :class:`BinanceWebSocketClient` is shared by BOTH the
  spot and futures market-data adapters (see ``adapters/binance/spot_market_data.py``
  / ``futures_market_data.py``), so the constants below are set to the tighter,
  Spot-documented cadence (20s / 60s) rather than the laxer Futures one: pinging
  more often than a server strictly requires is always safe, pinging less often
  than the fastest consumer needs is not. The ``websockets`` library replies to
  the exchange's own ping frames automatically at the protocol level, so no
  application-level handling is required for *that* -- this client still runs
  its own periodic no-op keepalive via the library's built-in ping (``ping_interval``) for extra safety against
  silently-dead sockets, and treats any close/exception as a trigger to
  reconnect with exponential backoff.
* User-data streams (needed for live order/position/balance push updates)
  are authenticated via a ``listenKey`` obtained from a signed REST call,
  not via the WS handshake itself, and that key expires after 60 minutes
  of REST inactivity -- so it must be refreshed with a ``PUT`` call at a
  shorter interval (every 30 minutes here) for as long as the stream
  should stay open. This client exposes :meth:`start_listen_key_keepalive`
  for that purpose; it is a thin wrapper and adapters decide whether they
  need it (market-data-only sessions do not).
"""
from __future__ import annotations

import asyncio
import json
import logging
from collections.abc import Awaitable, Callable
from typing import Any

import websockets
from websockets.exceptions import ConnectionClosed

from exchange_interface.common.backoff import ReconnectBackoff
from exchange_interface.market_data_interface import ConnectionState, ConnectionStateCallback

logger = logging.getLogger(__name__)

MessageHandler = Callable[[dict[str, Any]], Awaitable[None] | None]

_INITIAL_BACKOFF_SECONDS = 1.0
_MAX_BACKOFF_SECONDS = 30.0
_PING_INTERVAL_SECONDS = 20
"""Was 180s. Binance's Spot WebSocket Streams docs (see module docstring) document
a 20-second server ping cadence for that product; USDS-M Futures streams use 3
minutes instead, but this client is shared by both adapters, so it standardizes on
the tighter, officially-documented number. This also brings Binance in line with
Bybit's and Hyperliquid's own 20-second application-heartbeat interval (see
``adapters/bybit/ws_client.py``'s ``HEARTBEAT_INTERVAL_SECONDS`` and
``adapters/hyperliquid/ws_client.py``'s ``heartbeat_interval_seconds`` default) --
previously Binance was a clear outlier at 9x those two; it no longer is."""
_PING_TIMEOUT_SECONDS = 60
"""Was 600s (10 minutes) -- previously the single biggest outlier identified in
``observability/REALTIME_ANALYSIS.md`` §3.4: up to 10 minutes of a silently-dead
connection before this client would even notice, versus Bybit/Hyperliquid's ~20s
class of detection latency. 60s matches Binance's own documented Spot pong-timeout
(one minute) exactly -- not an arbitrary round number -- and is 3x
``_PING_INTERVAL_SECONDS`` to tolerate normal network jitter without false-positive
disconnects."""
_LISTEN_KEY_KEEPALIVE_SECONDS = 30 * 60  # Refresh well inside the 60-minute expiry.


class BinanceWebSocketClient:
    """Owns one combined-stream websocket connection with auto-reconnect.

    Subscriptions are tracked as a set of raw Binance stream names (e.g.
    ``"btcusdt@kline_1m"``); the client resubscribes all of them
    automatically after a reconnect since Binance combined streams are
    selected entirely by the connection URL.
    """

    def __init__(self, ws_base_url: str) -> None:
        self._ws_base_url = ws_base_url.rstrip("/")
        self._streams: set[str] = set()
        self._message_handler: MessageHandler | None = None
        self._state_callbacks: list[ConnectionStateCallback] = []
        self._connection_state = ConnectionState.DISCONNECTED
        self._run_task: asyncio.Task[None] | None = None
        self._stopping = False
        self._listen_key_task: asyncio.Task[None] | None = None

    def set_message_handler(self, handler: MessageHandler) -> None:
        self._message_handler = handler

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._state_callbacks.append(callback)

    async def _set_state(self, state: ConnectionState) -> None:
        self._connection_state = state
        for cb in self._state_callbacks:
            result = cb(state)
            if asyncio.iscoroutine(result):
                await result

    def _build_url(self) -> str:
        if not self._streams:
            # Binance requires at least one stream on the combined endpoint;
            # callers should not connect before subscribing, but fall back
            # to the raw base URL rather than crash if they do.
            return self._ws_base_url
        joined = "/".join(sorted(self._streams))
        return f"{self._ws_base_url}/stream?streams={joined}"

    async def add_stream(self, stream_name: str) -> None:
        """Add a stream subscription; triggers a reconnect if already connected."""
        is_new = stream_name not in self._streams
        self._streams.add(stream_name)
        if is_new and self._run_task is not None:
            await self._reconnect_now()

    async def remove_stream(self, stream_name: str) -> None:
        if stream_name in self._streams:
            self._streams.discard(stream_name)
            if self._run_task is not None:
                await self._reconnect_now()

    async def _reconnect_now(self) -> None:
        # Cancel and let the run loop's reconnect-with-backoff path restart
        # immediately against the new stream set.
        if self._run_task is not None:
            self._run_task.cancel()
            try:
                await self._run_task
            except (asyncio.CancelledError, Exception):  # noqa: BLE001 - best-effort teardown
                pass
        self._stopping = False
        self._run_task = asyncio.ensure_future(self._run_forever())

    async def connect(self) -> None:
        if self._run_task is not None and not self._run_task.done():
            return
        self._stopping = False
        self._run_task = asyncio.ensure_future(self._run_forever())
        # Give the connection loop a chance to establish before returning,
        # matching MarketDataInterface.connect()'s "safe to subscribe after
        # this returns" contract.
        for _ in range(50):
            if self._connection_state == ConnectionState.CONNECTED:
                break
            await asyncio.sleep(0.05)

    async def disconnect(self) -> None:
        self._stopping = True
        if self._run_task is not None:
            self._run_task.cancel()
            try:
                await self._run_task
            except (asyncio.CancelledError, Exception):  # noqa: BLE001
                pass
            self._run_task = None
        if self._listen_key_task is not None:
            self._listen_key_task.cancel()
            self._listen_key_task = None
        await self._set_state(ConnectionState.DISCONNECTED)

    async def _run_forever(self) -> None:
        # Shared exponential-backoff policy -- see exchange_interface/common/backoff.py.
        backoff_policy = ReconnectBackoff(_INITIAL_BACKOFF_SECONDS, _MAX_BACKOFF_SECONDS)
        first_attempt = True
        while not self._stopping:
            try:
                await self._set_state(ConnectionState.CONNECTING if first_attempt else ConnectionState.RECONNECTING)
                url = self._build_url()
                async with websockets.connect(
                    url, ping_interval=_PING_INTERVAL_SECONDS, ping_timeout=_PING_TIMEOUT_SECONDS
                ) as ws:
                    await self._set_state(ConnectionState.CONNECTED)
                    backoff_policy.reset()
                    first_attempt = False
                    async for raw_message in ws:
                        await self._handle_raw_message(raw_message)
            except asyncio.CancelledError:
                raise
            except ConnectionClosed:
                logger.warning("binance websocket connection closed; reconnecting")
            except Exception:  # noqa: BLE001 - any transport error triggers reconnect
                logger.exception("binance websocket error; reconnecting")

            if self._stopping:
                break
            await asyncio.sleep(backoff_policy.next_delay())

    async def _handle_raw_message(self, raw_message: str | bytes) -> None:
        try:
            payload = json.loads(raw_message)
        except ValueError:
            logger.warning("binance websocket sent non-JSON message; dropping")
            return
        if self._message_handler is not None:
            result = self._message_handler(payload)
            if asyncio.iscoroutine(result):
                await result

    # --- listenKey keepalive (user-data stream only) ------------------------

    def start_listen_key_keepalive(
        self, refresh_callback: Callable[[], Awaitable[None]], interval_seconds: float = _LISTEN_KEY_KEEPALIVE_SECONDS
    ) -> None:
        """Run ``refresh_callback`` periodically to keep a listenKey alive.

        ``refresh_callback`` is expected to call the exchange's
        ``PUT /.../listenKey`` endpoint; any error it raises is logged and
        the loop keeps retrying on the same schedule rather than giving up,
        since a single missed PUT should not silently kill the user-data
        stream permanently.
        """
        if self._listen_key_task is not None:
            return

        async def _loop() -> None:
            while True:
                await asyncio.sleep(interval_seconds)
                try:
                    await refresh_callback()
                except Exception:  # noqa: BLE001
                    logger.exception("binance listenKey keepalive refresh failed; will retry next interval")

        self._listen_key_task = asyncio.ensure_future(_loop())

    @property
    def connection_state(self) -> ConnectionState:
        return self._connection_state
