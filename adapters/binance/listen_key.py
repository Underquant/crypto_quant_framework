"""listenKey lifecycle for Binance user-data streams (spot + futures).

Binance's order/balance/position push updates are delivered over a
*separate* websocket keyed by a ``listenKey`` obtained via a signed REST
call -- not over the public combined-stream endpoint used for market
data. The key expires after 60 minutes without a keep-alive ``PUT``; this
module provides the three REST calls needed (create/keepalive/close) plus
a helper that wires a :class:`~adapters.binance.ws_client.BinanceWebSocketClient`
up to the periodic keep-alive loop.

Spot and futures use different paths for the same three operations:

================  ==========================  ===========================
Operation         Spot                         USDT-M Futures
================  ==========================  ===========================
Create            POST /api/v3/userDataStream  POST /fapi/v1/listenKey
Keepalive         PUT  /api/v3/userDataStream   PUT  /fapi/v1/listenKey
Close             DELETE /api/v3/userDataStream DELETE /fapi/v1/listenKey
================  ==========================  ===========================

Both venues require the key itself as a stream suffix on the *websocket*
URL path (``/ws/<listenKey>``), not as a stream name on the combined
endpoint -- callers add it directly via
``BinanceWebSocketClient.add_stream(listen_key)`` after creating it.
"""
from __future__ import annotations

from adapters.binance.rest_client import BinanceRestClient
from adapters.binance.ws_client import BinanceWebSocketClient

_SPOT_PATH = "/api/v3/userDataStream"
_FUTURES_PATH = "/fapi/v1/listenKey"


async def create_listen_key(rest: BinanceRestClient, *, is_futures: bool) -> str:
    path = _FUTURES_PATH if is_futures else _SPOT_PATH
    # Binance's "create" call does not require a signature (it authenticates
    # via the API key header alone) even though it is account-scoped.
    payload = await rest.request("POST", path, signed=False)
    return str(payload["listenKey"])


async def keepalive_listen_key(rest: BinanceRestClient, listen_key: str, *, is_futures: bool) -> None:
    path = _FUTURES_PATH if is_futures else _SPOT_PATH
    params = {} if is_futures else {"listenKey": listen_key}
    # Futures' PUT does not take the key as a param (it keeps alive
    # whichever key is associated with the API key); spot's PUT requires
    # ``listenKey`` explicitly.
    await rest.request("PUT", path, params=params, signed=False)


async def close_listen_key(rest: BinanceRestClient, listen_key: str, *, is_futures: bool) -> None:
    path = _FUTURES_PATH if is_futures else _SPOT_PATH
    params = {} if is_futures else {"listenKey": listen_key}
    await rest.request("DELETE", path, params=params, signed=False)


async def start_user_data_stream(
    rest: BinanceRestClient, ws: BinanceWebSocketClient, *, is_futures: bool
) -> str:
    """Create a listenKey, subscribe the websocket to it, and start keepalive.

    Returns the listenKey so the caller can close it explicitly on
    shutdown (``close_listen_key``) -- the websocket disconnect alone does
    not invalidate it server-side.
    """
    listen_key = await create_listen_key(rest, is_futures=is_futures)
    await ws.add_stream(listen_key)

    async def _refresh() -> None:
        await keepalive_listen_key(rest, listen_key, is_futures=is_futures)

    ws.start_listen_key_keepalive(_refresh)
    return listen_key
