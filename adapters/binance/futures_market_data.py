"""Binance USDT-M Futures market-data adapter.

Reuses the same combined-stream WebSocket client and exchangeInfo-driven
symbol mapping as the spot adapter (see ``spot_market_data.py``); the
genuinely new capability here is funding-rate streaming via futures'
``<symbol>@markPrice`` stream, which spot has no equivalent of.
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
    ConnectionStateCallback,
    FundingCallback,
    MarketDataInterface,
    OrderBookCallback,
    TickCallback,
)

EXCHANGE_ID = "binance"


class BinanceFuturesMarketDataAdapter(MarketDataInterface):
    """USDT-M perpetual futures market data: REST exchangeInfo + WebSocket feeds."""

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
            endpoints.rest_base_url, self._auth, server_time_path="/fapi/v1/time", session=session
        )
        self._ws = BinanceWebSocketClient(endpoints.ws_base_url)
        self._symbols = SymbolMapper(EXCHANGE_ID, MarketType.LINEAR_PERPETUAL)
        self._candle_subs: dict[str, list[CandleCallback]] = {}
        self._tick_subs: dict[str, list[TickCallback]] = {}
        self._orderbook_subs: dict[str, list[OrderBookCallback]] = {}
        self._funding_subs: dict[str, list[FundingCallback]] = {}
        self._stream_index: dict[str, tuple[str, str, str | None]] = {}
        self._ws.set_message_handler(self._on_ws_message)

    async def close(self) -> None:
        await self._rest.close()

    async def connect(self) -> None:
        await self._load_exchange_info()
        await self._ws.connect()

    async def disconnect(self) -> None:
        await self._ws.disconnect()

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._ws.add_connection_state_callback(callback)

    async def _load_exchange_info(self) -> None:
        payload = await self._rest.request("GET", "/fapi/v1/exchangeInfo", signed=False)
        self._symbols.load_from_exchange_info(payload.get("symbols", []))

    def _native(self, symbol: Symbol) -> str:
        return self._symbols.to_native(symbol).lower()

    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        self._candle_subs.setdefault(symbol.canonical, []).append(callback)
        stream = f"{self._native(symbol)}@kline_{interval}"
        self._stream_index[stream] = ("candle", symbol.canonical, interval)
        await self._ws.add_stream(stream)

    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        self._tick_subs.setdefault(symbol.canonical, []).append(callback)
        # Futures streams raw trades as "aggTrade" (spot's "@trade" exists
        # too, but aggTrade is the recommended/lower-overhead one for
        # futures tick data and is what Binance documents as primary).
        stream = f"{self._native(symbol)}@aggTrade"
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
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol; funding not applicable")
        self._funding_subs.setdefault(symbol.canonical, []).append(callback)
        # markPrice@1s carries the current funding rate + next funding
        # time once per second; this is Binance's standard way to stream
        # funding without waiting for an actual 8h settlement event.
        stream = f"{self._native(symbol)}@markPrice@1s"
        self._stream_index[stream] = ("funding", symbol.canonical, None)
        await self._ws.add_stream(stream)

    async def unsubscribe(self, symbol: Symbol) -> None:
        self._candle_subs.pop(symbol.canonical, None)
        self._tick_subs.pop(symbol.canonical, None)
        self._orderbook_subs.pop(symbol.canonical, None)
        self._funding_subs.pop(symbol.canonical, None)
        dead_streams = [s for s, (_, canon, _) in self._stream_index.items() if canon == symbol.canonical]
        for stream in dead_streams:
            del self._stream_index[stream]
            await self._ws.remove_stream(stream)

    async def _on_ws_message(self, payload: dict[str, Any]) -> None:
        stream = payload.get("stream")
        data = payload.get("data")
        if stream is None or data is None:
            return
        route = self._stream_index.get(stream)
        if route is None:
            return
        kind, canonical, interval = route
        native_symbol = data.get("s", "")
        symbol = self._symbols.to_symbol(native_symbol) if native_symbol else self._symbols.to_symbol("")

        if kind == "candle" and interval is not None:
            await self._deliver(self._candle_subs.get(canonical, []), self.normalize_candle(data, symbol, interval))
        elif kind == "tick":
            await self._deliver(self._tick_subs.get(canonical, []), self.normalize_tick(data, symbol))
        elif kind == "orderbook":
            await self._deliver(self._orderbook_subs.get(canonical, []), self.normalize_orderbook(data, symbol))
        elif kind == "funding":
            await self._deliver(self._funding_subs.get(canonical, []), self.normalize_funding(data, symbol))

    async def _deliver(self, callbacks: list[Callable[[Any], Awaitable[None] | None]], message: Any) -> None:
        for cb in callbacks:
            result = cb(message)
            if asyncio.iscoroutine(result):
                await result

    # --- normalization -------------------------------------------------------
    # aggTrade: {"e":"aggTrade","E":...,"s":"BTCUSDT","a":123,"p":"...","q":"...","T":...,"m":true/false}
    # markPrice: {"e":"markPriceUpdate","E":...,"s":"BTCUSDT","p":"mark_price","r":"funding_rate","T":next_funding_time}

    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        k = raw.get("k", raw)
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
        is_buyer_maker = bool(raw.get("m", False))
        side = TickSide.SELL if is_buyer_maker else TickSide.BUY
        return Tick(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(raw.get("T") or raw.get("E"))),
            price=Decimal(str(raw["p"])),
            quantity=Decimal(str(raw["q"])),
            side=side,
            trade_id=str(raw.get("a", "")),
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
        timestamp_ms = raw.get("E") or raw.get("T")
        next_funding = raw.get("T")
        return FundingEvent(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(timestamp_ms)) if timestamp_ms else Timestamp.now(),
            funding_rate=Decimal(str(raw["r"])),
            is_settled=False,  # markPrice stream reports the *current/predicted* rate, not a settlement event
            next_funding_time=Timestamp.from_ms(int(next_funding)) if next_funding else None,
        )
