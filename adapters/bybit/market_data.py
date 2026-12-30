"""Bybit V5 market-data adapter (public WS streams: kline/trade/orderbook/tickers).

One instance is scoped to a single ``category`` ("spot" or "linear")
since Bybit's public websocket endpoints are split by category
(``/v5/public/spot`` vs ``/v5/public/linear``). Use
:class:`BybitSpotMarketData` / :class:`BybitLinearMarketData` (bottom of
this module) rather than the ``BybitMarketDataBase`` base class directly.

Funding rate (linear only): Bybit V5 has no standalone "funding" push
topic. Funding rate is carried on every ``tickers.<symbol>`` push
(``fundingRate`` / ``nextFundingTime`` fields); :meth:`subscribe_funding`
subscribes to the ticker stream and :meth:`normalize_funding` extracts
just those fields. Every ticker push is treated as a *prediction* of the
upcoming settlement (``is_settled=False``), not a settlement event,
because Bybit does not separately push "funding just settled" messages on
this stream; deriving an accurate settlement timestamp would require
polling ``/v5/market/funding/history`` separately (not implemented here
-- see README "known limitations").
"""
from __future__ import annotations

import asyncio
import logging
from collections.abc import Callable
from decimal import Decimal
from typing import Any

from adapters.bybit.config import BybitConfig
from adapters.bybit.instruments import fetch_contract_spec
from adapters.bybit.rest_client import BybitRestClient
from adapters.bybit.symbols import CATEGORY_LINEAR, CATEGORY_SPOT
from adapters.bybit.ws_client import BybitWebSocketClient
from core.contract import ContractSpec
from core.market_data import Candle, FundingEvent, OrderBookLevel, OrderBookSnapshot, Tick, TickSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import InvalidOrderParamsError, InvalidSymbolError
from exchange_interface.market_data_interface import (
    CandleCallback,
    ConnectionState,
    ConnectionStateCallback,
    FundingCallback,
    MarketDataInterface,
    OrderBookCallback,
    TickCallback,
)

logger = logging.getLogger(__name__)

# Bybit kline interval codes (V5) keyed by this framework's generic codes.
_INTERVAL_MAP: dict[str, str] = {
    "1m": "1", "3m": "3", "5m": "5", "15m": "15", "30m": "30",
    "1h": "60", "2h": "120", "4h": "240", "6h": "360", "12h": "720",
    "1d": "D", "1w": "W", "1M": "M",
}
_REVERSE_INTERVAL_MAP = {v: k for k, v in _INTERVAL_MAP.items()}

# Depth tiers Bybit's orderbook topic actually supports.
_SUPPORTED_DEPTHS = (1, 50, 200, 500)


def _bybit_interval(interval: str) -> str:
    if interval not in _INTERVAL_MAP:
        raise InvalidOrderParamsError(
            f"unsupported interval {interval!r} for Bybit; supported: {sorted(_INTERVAL_MAP)}"
        )
    return _INTERVAL_MAP[interval]


def _generic_interval(bybit_code: str) -> str:
    return _REVERSE_INTERVAL_MAP.get(bybit_code, bybit_code)


def _nearest_supported_depth(depth: int) -> int:
    for candidate in _SUPPORTED_DEPTHS:
        if depth <= candidate:
            return candidate
    return _SUPPORTED_DEPTHS[-1]


class BybitMarketDataBase(MarketDataInterface):
    """Shared implementation; concrete subclasses fix ``category`` and the WS URL."""

    category: str = ""
    _ws_url_attr: str = ""

    def __init__(self, config: BybitConfig | None = None, *, rest: BybitRestClient | None = None) -> None:
        if not self.category:
            raise NotImplementedError("subclass must set `category` (use BybitSpotMarketData/BybitLinearMarketData)")
        self._config = config or BybitConfig.from_env()
        self._rest = rest or BybitRestClient(self._config)
        ws_url = getattr(self._config.endpoints, self._ws_url_attr)
        self._ws = BybitWebSocketClient(ws_url)
        self._ws.add_message_handler(self._on_message)
        self._ws.add_state_handler(self._on_state_change)
        self._state_callbacks: list[ConnectionStateCallback] = []
        self._candle_subs: dict[tuple[str, str], list[CandleCallback]] = {}
        self._tick_subs: dict[str, list[TickCallback]] = {}
        self._orderbook_subs: dict[str, list[OrderBookCallback]] = {}
        self._funding_subs: dict[str, list[FundingCallback]] = {}
        self._symbol_registry: dict[str, Symbol] = {}

    async def connect(self) -> None:
        await self._ws.connect()

    async def disconnect(self) -> None:
        await self._ws.disconnect()
        await self._rest.close()

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._state_callbacks.append(callback)

    async def _on_state_change(self, state: ConnectionState) -> None:
        for cb in self._state_callbacks:
            result = cb(state)
            if asyncio.iscoroutine(result):
                await result

    # --- Subscriptions -----------------------------------------------------------

    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        self._check_symbol(symbol)
        native_interval = _bybit_interval(interval)
        key = (symbol.native_symbol, native_interval)
        is_new = key not in self._candle_subs
        self._candle_subs.setdefault(key, []).append(callback)
        self._symbol_registry[symbol.native_symbol] = symbol
        if is_new:
            await self._ws.subscribe([f"kline.{native_interval}.{symbol.native_symbol}"])

    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        self._check_symbol(symbol)
        is_new = symbol.native_symbol not in self._tick_subs
        self._tick_subs.setdefault(symbol.native_symbol, []).append(callback)
        self._symbol_registry[symbol.native_symbol] = symbol
        if is_new:
            await self._ws.subscribe([f"publicTrade.{symbol.native_symbol}"])

    async def subscribe_orderbook(self, symbol: Symbol, callback: OrderBookCallback, *, depth: int = 20) -> None:
        self._check_symbol(symbol)
        bybit_depth = _nearest_supported_depth(depth)
        is_new = symbol.native_symbol not in self._orderbook_subs
        self._orderbook_subs.setdefault(symbol.native_symbol, []).append(callback)
        self._symbol_registry[symbol.native_symbol] = symbol
        if is_new:
            await self._ws.subscribe([f"orderbook.{bybit_depth}.{symbol.native_symbol}"])

    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol; funding not applicable")
        self._check_symbol(symbol)
        is_new = symbol.native_symbol not in self._funding_subs
        self._funding_subs.setdefault(symbol.native_symbol, []).append(callback)
        self._symbol_registry[symbol.native_symbol] = symbol
        if is_new:
            await self._ws.subscribe([f"tickers.{symbol.native_symbol}"])

    async def unsubscribe(self, symbol: Symbol) -> None:
        native = symbol.native_symbol
        topics: list[str] = []
        for key in list(self._candle_subs):
            if key[0] == native:
                topics.append(f"kline.{key[1]}.{native}")
                del self._candle_subs[key]
        if native in self._tick_subs:
            topics.append(f"publicTrade.{native}")
            del self._tick_subs[native]
        if native in self._orderbook_subs:
            del self._orderbook_subs[native]
            # The exact depth tier subscribed is not tracked after the
            # fact; unsubscribe every supported tier defensively so a
            # stale subscription can never linger.
            topics.extend(f"orderbook.{d}.{native}" for d in _SUPPORTED_DEPTHS)
        if native in self._funding_subs:
            topics.append(f"tickers.{native}")
            del self._funding_subs[native]
        if topics:
            await self._ws.unsubscribe(topics)

    def _check_symbol(self, symbol: Symbol) -> None:
        if symbol.market_type != self._expected_market_type():
            raise InvalidSymbolError(f"{symbol.canonical} is not a {self.category} symbol for this adapter instance")

    def _expected_market_type(self) -> MarketType:
        return MarketType.SPOT if self.category == CATEGORY_SPOT else MarketType.LINEAR_PERPETUAL

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        """Convenience accessor (not part of MarketDataInterface) -- trading.py has the formal one."""
        self._check_symbol(symbol)
        return await fetch_contract_spec(self._rest, symbol)

    # --- WS dispatch ---------------------------------------------------------------

    async def _on_message(self, message: dict[str, Any]) -> None:
        topic = message.get("topic")
        if not topic:
            return  # control frames (subscribe ack, pong, auth) are handled by ws_client itself
        parts = topic.split(".")
        kind = parts[0]
        data = message.get("data")
        ts = message.get("ts") or message.get("cts")

        if kind == "kline":
            interval_code, native_symbol = parts[1], parts[2]
            symbol = self._symbol_registry.get(native_symbol)
            if symbol is None:
                return
            items = data if isinstance(data, list) else [data] if data else []
            callbacks = self._candle_subs.get((native_symbol, interval_code), [])
            generic_interval = _generic_interval(interval_code)
            for item in items:
                candle = self.normalize_candle(item, symbol, generic_interval)
                await self._deliver(callbacks, candle)

        elif kind == "publicTrade":
            native_symbol = parts[1]
            symbol = self._symbol_registry.get(native_symbol)
            if symbol is None:
                return
            items = data if isinstance(data, list) else [data] if data else []
            callbacks = self._tick_subs.get(native_symbol, [])
            for item in items:
                tick = self.normalize_tick(item, symbol)
                await self._deliver(callbacks, tick)

        elif kind == "orderbook":
            native_symbol = parts[2]
            symbol = self._symbol_registry.get(native_symbol)
            if symbol is None or not data:
                return
            merged = {**data, "ts": ts, "is_snapshot": message.get("type") == "snapshot"}
            snapshot = self.normalize_orderbook(merged, symbol)
            await self._deliver(self._orderbook_subs.get(native_symbol, []), snapshot)

        elif kind == "tickers":
            native_symbol = parts[1]
            symbol = self._symbol_registry.get(native_symbol)
            if symbol is None or not data or "fundingRate" not in data or not data.get("fundingRate"):
                return
            merged = {**data, "ts": ts}
            event = self.normalize_funding(merged, symbol)
            await self._deliver(self._funding_subs.get(native_symbol, []), event)

    @staticmethod
    async def _deliver(callbacks: list[Callable[[Any], Any]], message: Any) -> None:
        for cb in callbacks:
            result = cb(message)
            if asyncio.iscoroutine(result):
                await result

    # --- Normalization ----------------------------------------------------------------
    # Raw payloads are the "data" item(s) of a Bybit V5 public-channel push,
    # merged with the outer message's "ts" where the inner item has no
    # timestamp of its own (orderbook, tickers).

    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        return Candle(
            symbol=symbol,
            open_time=Timestamp.from_ms(int(raw["start"])),
            close_time=Timestamp.from_ms(int(raw["end"])),
            interval=interval,
            open=Decimal(str(raw["open"])),
            high=Decimal(str(raw["high"])),
            low=Decimal(str(raw["low"])),
            close=Decimal(str(raw["close"])),
            volume=Decimal(str(raw["volume"])),
            quote_volume=Decimal(str(raw["turnover"])) if "turnover" in raw else None,
            trade_count=None,
            is_closed=bool(raw.get("confirm", True)),
        )

    def normalize_tick(self, raw: dict[str, Any], symbol: Symbol) -> Tick:
        side_raw = raw.get("S") or raw.get("side") or "Buy"
        side = TickSide.BUY if str(side_raw).lower() == "buy" else TickSide.SELL
        timestamp = raw.get("T", raw.get("timestamp"))
        price = raw["p"] if "p" in raw else raw["price"]
        quantity = raw["v"] if "v" in raw else raw["quantity"]
        trade_id = raw.get("i", raw.get("trade_id"))
        return Tick(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(timestamp)),
            price=Decimal(str(price)),
            quantity=Decimal(str(quantity)),
            side=side,
            trade_id=str(trade_id),
        )

    def normalize_orderbook(self, raw: dict[str, Any], symbol: Symbol) -> OrderBookSnapshot:
        bids_raw = raw.get("b", raw.get("bids", []))
        asks_raw = raw.get("a", raw.get("asks", []))
        bids = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in bids_raw)
        asks = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in asks_raw)
        ts = raw.get("ts")
        return OrderBookSnapshot(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(ts)) if ts is not None else Timestamp.now(),
            bids=bids,
            asks=asks,
            sequence=raw.get("seq") or raw.get("u"),
            is_snapshot=bool(raw.get("is_snapshot", True)),
        )

    def normalize_funding(self, raw: dict[str, Any], symbol: Symbol) -> FundingEvent:
        ts = raw.get("ts") or raw.get("timestamp")
        next_funding = raw.get("nextFundingTime")
        return FundingEvent(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(ts)) if ts is not None else Timestamp.now(),
            funding_rate=Decimal(str(raw["fundingRate"])),
            # The `tickers` push carries the *current/predicted* rate for
            # the upcoming settlement, not a "funding just settled" event
            # -- see module docstring.
            is_settled=False,
            next_funding_time=Timestamp.from_ms(int(next_funding)) if next_funding else None,
        )


class BybitSpotMarketData(BybitMarketDataBase):
    """Spot market-data adapter (category=spot). ``subscribe_funding`` always raises."""

    category = CATEGORY_SPOT
    _ws_url_attr = "ws_public_spot_url"


class BybitLinearMarketData(BybitMarketDataBase):
    """USDT-margined Linear Perpetual market-data adapter (category=linear).

    Adds funding-rate support via the ``tickers`` stream -- see module
    docstring for why this is a prediction, not a settlement event.
    """

    category = CATEGORY_LINEAR
    _ws_url_attr = "ws_public_linear_url"
