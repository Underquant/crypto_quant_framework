"""Binance Spot market-data adapter: REST exchangeInfo + WebSocket kline/trade/depth.

Funding rate subscription is intentionally unsupported for spot (there is
no such concept) and raises ``InvalidSymbolError``, matching the contract
tested by ``mock_adapter`` (``test_funding_subscription_rejects_spot_symbol``).
"""
from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
from decimal import Decimal
from typing import Any

import aiohttp

from adapters.binance.config import BinanceEndpoints
from adapters.binance.rest_client import BinanceRestClient
from adapters.binance.symbols import SymbolMapper
from adapters.binance.ws_client import BinanceWebSocketClient
from core.market_data import Candle, FundingEvent, OrderBookLevel, OrderBookSnapshot, Tick, TickSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.auth import AuthStrategy, NullAuth
from exchange_interface.errors import InvalidSymbolError
from exchange_interface.market_data_interface import (
    CandleCallback,
    ConnectionState,
    ConnectionStateCallback,
    FundingCallback,
    MarketDataInterface,
    OrderBookCallback,
    TickCallback,
)

EXCHANGE_ID = "binance"


class BinanceSpotMarketDataAdapter(MarketDataInterface):
    """Spot market data: REST for instrument rules, WebSocket for streaming feeds."""

    def __init__(
        self,
        endpoints: BinanceEndpoints,
        *,
        auth: AuthStrategy | None = None,
        session: aiohttp.ClientSession | None = None,
    ) -> None:
        self._endpoints = endpoints
        self._auth = auth or NullAuth()
        self._rest = BinanceRestClient(
            endpoints.rest_base_url, self._auth, server_time_path="/api/v3/time", session=session
        )
        self._ws = BinanceWebSocketClient(endpoints.ws_base_url)
        self._symbols = SymbolMapper(EXCHANGE_ID, MarketType.SPOT)
        self._candle_subs: dict[str, list[CandleCallback]] = {}
        self._tick_subs: dict[str, list[TickCallback]] = {}
        self._orderbook_subs: dict[str, list[OrderBookCallback]] = {}
        # native stream name -> (kind, symbol.canonical, interval-or-None)
        self._stream_index: dict[str, tuple[str, str, str | None]] = {}
        self._ws.set_message_handler(self._on_ws_message)

    async def close(self) -> None:
        await self._rest.close()

    # --- lifecycle -----------------------------------------------------------

    async def connect(self) -> None:
        await self._load_exchange_info()
        await self._ws.connect()

    async def disconnect(self) -> None:
        await self._ws.disconnect()

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._ws.add_connection_state_callback(callback)

    async def _load_exchange_info(self) -> None:
        payload = await self._rest.request("GET", "/api/v3/exchangeInfo", signed=False)
        self._symbols.load_from_exchange_info(payload.get("symbols", []))

    # --- subscriptions ---------------------------------------------------------

    def _native(self, symbol: Symbol) -> str:
        return self._symbols.to_native(symbol).lower()

    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        self._candle_subs.setdefault(symbol.canonical, []).append(callback)
        stream = f"{self._native(symbol)}@kline_{interval}"
        self._stream_index[stream] = ("candle", symbol.canonical, interval)
        await self._ws.add_stream(stream)

    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        self._tick_subs.setdefault(symbol.canonical, []).append(callback)
        stream = f"{self._native(symbol)}@trade"
        self._stream_index[stream] = ("tick", symbol.canonical, None)
        await self._ws.add_stream(stream)

    async def subscribe_orderbook(self, symbol: Symbol, callback: OrderBookCallback, *, depth: int = 20) -> None:
        self._orderbook_subs.setdefault(symbol.canonical, []).append(callback)
        allowed_depths = (5, 10, 20)
        chosen_depth = min(allowed_depths, key=lambda d: abs(d - depth))
        stream = f"{self._native(symbol)}@depth{chosen_depth}@100ms"
        self._stream_index[stream] = ("orderbook", symbol.canonical, None)
        await self._ws.add_stream(stream)

    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        raise InvalidSymbolError(f"{symbol.canonical} is spot; funding rate is not applicable")

    async def unsubscribe(self, symbol: Symbol) -> None:
        self._candle_subs.pop(symbol.canonical, None)
        self._tick_subs.pop(symbol.canonical, None)
        self._orderbook_subs.pop(symbol.canonical, None)
        dead_streams = [s for s, (_, canon, _) in self._stream_index.items() if canon == symbol.canonical]
        for stream in dead_streams:
            del self._stream_index[stream]
            await self._ws.remove_stream(stream)

    # --- WS message dispatch -----------------------------------------------

    async def _on_ws_message(self, payload: dict[str, Any]) -> None:
        # Combined-stream envelope: {"stream": "...", "data": {...}}
        stream = payload.get("stream")
        data = payload.get("data")
        if stream is None or data is None:
            return
        route = self._stream_index.get(stream)
        if route is None:
            return
        kind, canonical, interval = route

        if kind == "candle" and interval is not None:
            symbol = self._symbol_for_canonical(canonical, data.get("s", ""))
            candle = self.normalize_candle(data, symbol, interval)
            await self._deliver(self._candle_subs.get(canonical, []), candle)
        elif kind == "tick":
            symbol = self._symbol_for_canonical(canonical, data.get("s", ""))
            tick = self.normalize_tick(data, symbol)
            await self._deliver(self._tick_subs.get(canonical, []), tick)
        elif kind == "orderbook":
            symbol = self._symbol_for_canonical(canonical, data.get("s", ""))
            snapshot = self.normalize_orderbook(data, symbol)
            await self._deliver(self._orderbook_subs.get(canonical, []), snapshot)

    def _symbol_for_canonical(self, canonical: str, native_symbol: str) -> Symbol:
        # Reconstruct a Symbol consistent with what the caller subscribed
        # with; native_symbol from the wire is authoritative for spelling.
        return self._symbols.to_symbol(native_symbol) if native_symbol else self._symbols.to_symbol("")

    async def _deliver(self, callbacks: list[Callable[[Any], Awaitable[None] | None]], message: Any) -> None:
        for cb in callbacks:
            result = cb(message)
            if asyncio.iscoroutine(result):
                await result

    # --- normalization -------------------------------------------------------
    # Raw payload shapes per Binance docs:
    # kline (combined stream "data"): {"e":"kline","E":...,"s":"BTCUSDT","k":{"t":open_time,"T":close_time,
    #   "i":"1m","o":"...","h":"...","l":"...","c":"...","v":"...","n":123,"x":true,"q":"quote_vol"}}
    # trade: {"e":"trade","E":...,"s":"BTCUSDT","t":12345,"p":"...","q":"...","T":...,"m":true/false}
    # depth: {"lastUpdateId":...,"bids":[["p","q"],...],"asks":[...]}  (partial-depth stream)

    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        k = raw.get("k", raw)  # accept either the full kline event or just the "k" sub-object
        return Candle(
            symbol=symbol,
            open_time=Timestamp.from_ms(int(k["t"])),
            close_time=Timestamp.from_ms(int(k["T"])),
            interval=interval,
            open=Decimal(str(k["o"])),
            high=Decimal(str(k["h"])),
            low=Decimal(str(k["l"])),
            close=Decimal(str(k["c"])),
            volume=Decimal(str(k["v"])),
            quote_volume=Decimal(str(k["q"])) if "q" in k else None,
            trade_count=int(k["n"]) if "n" in k else None,
            is_closed=bool(k.get("x", True)),
        )

    def normalize_tick(self, raw: dict[str, Any], symbol: Symbol) -> Tick:
        # "m" is true when the buyer is the market maker, i.e. the
        # aggressor (taker) was the seller.
        is_buyer_maker = bool(raw.get("m", False))
        side = TickSide.SELL if is_buyer_maker else TickSide.BUY
        return Tick(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(raw.get("T") or raw.get("E"))),
            price=Decimal(str(raw["p"])),
            quantity=Decimal(str(raw["q"])),
            side=side,
            trade_id=str(raw.get("t", "")),
        )

    def normalize_orderbook(self, raw: dict[str, Any], symbol: Symbol) -> OrderBookSnapshot:
        bids = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in raw.get("bids", raw.get("b", [])))
        asks = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in raw.get("asks", raw.get("a", [])))
        timestamp_ms = raw.get("E") or raw.get("lastUpdateId")
        return OrderBookSnapshot(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(timestamp_ms)) if timestamp_ms else Timestamp.now(),
            bids=bids,
            asks=asks,
            sequence=raw.get("lastUpdateId"),
            is_snapshot=True,
        )

    def normalize_funding(self, raw: dict[str, Any], symbol: Symbol) -> FundingEvent:
        # Spot never produces funding events; present only to satisfy the
        # abstract interface. Calling this directly (bypassing
        # subscribe_funding's guard) would be a programming error upstream.
        raise InvalidSymbolError(f"{symbol.canonical} is spot; funding rate is not applicable")
