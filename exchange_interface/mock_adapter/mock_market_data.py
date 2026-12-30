"""Mock market-data adapter: implements MarketDataInterface with fault injection.

Used both as (a) a runnable stand-in exchange for local dev/testing of
strategy/execution code, and (b) the reference contract-test target that
every real adapter's own contract-test run should also pass conceptually
(see tests/test_mock_adapter_contract.py and README "Testing requirements").
"""
from __future__ import annotations

import asyncio
from collections.abc import Awaitable, Callable
from decimal import Decimal
from typing import Any

from core.market_data import (
    Candle,
    FundingEvent,
    OrderBookLevel,
    OrderBookSnapshot,
    Tick,
    TickSide,
)
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import InvalidSymbolError
from observability.latency import Stage, default_tracker
from exchange_interface.market_data_interface import (
    CandleCallback,
    ConnectionState,
    ConnectionStateCallback,
    FundingCallback,
    MarketDataInterface,
    OrderBookCallback,
    TickCallback,
)
from exchange_interface.mock_adapter.mock_state import MockExchangeState


class MockMarketDataAdapter(MarketDataInterface):
    """In-memory, loop-driven mock of a streaming market-data feed."""

    def __init__(self, state: MockExchangeState) -> None:
        self._state = state
        self._connection_state = ConnectionState.DISCONNECTED
        self._state_callbacks: list[ConnectionStateCallback] = []
        self._candle_subs: dict[str, list[CandleCallback]] = {}
        self._tick_subs: dict[str, list[TickCallback]] = {}
        self._orderbook_subs: dict[str, list[OrderBookCallback]] = {}
        self._funding_subs: dict[str, list[FundingCallback]] = {}
        self._tasks: list[asyncio.Task[None]] = []

    async def connect(self) -> None:
        await self._set_connection_state(ConnectionState.CONNECTING)
        await asyncio.sleep(0)
        await self._set_connection_state(ConnectionState.CONNECTED)

    async def disconnect(self) -> None:
        for task in self._tasks:
            task.cancel()
        self._tasks.clear()
        await self._set_connection_state(ConnectionState.DISCONNECTED)

    async def _set_connection_state(self, state: ConnectionState) -> None:
        self._connection_state = state
        for cb in self._state_callbacks:
            result = cb(state)
            if asyncio.iscoroutine(result):
                await result

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._state_callbacks.append(callback)

    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        self._candle_subs.setdefault(symbol.canonical, []).append(callback)

    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        self._tick_subs.setdefault(symbol.canonical, []).append(callback)

    async def subscribe_orderbook(self, symbol: Symbol, callback: OrderBookCallback, *, depth: int = 20) -> None:
        self._orderbook_subs.setdefault(symbol.canonical, []).append(callback)

    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol; funding not applicable")
        self._funding_subs.setdefault(symbol.canonical, []).append(callback)

    async def unsubscribe(self, symbol: Symbol) -> None:
        self._candle_subs.pop(symbol.canonical, None)
        self._tick_subs.pop(symbol.canonical, None)
        self._orderbook_subs.pop(symbol.canonical, None)
        self._funding_subs.pop(symbol.canonical, None)

    # --- Test-driver helpers: push synthetic data through the normal path ---

    async def push_raw_candle(self, symbol: Symbol, interval: str, raw: dict[str, Any]) -> None:
        # Latency checkpoints: see observability/latency.py and
        # REALTIME_ANALYSIS.md. Correlation id has no natural per-message id
        # for candles (the same bar is re-pushed while it is open), so the
        # (symbol, interval, open_time) triple stands in for one.
        corr_id = f"{symbol.canonical}:{interval}:{raw.get('open_time')}"
        default_tracker.mark(corr_id, Stage.EXCHANGE_TS, ts_ms=raw.get("close_time", raw.get("open_time")))
        default_tracker.mark(corr_id, Stage.RECEIVED_TS)
        candle = self.normalize_candle(raw, symbol, interval)
        default_tracker.mark(corr_id, Stage.NORMALIZED_TS)
        await self._deliver(self._candle_subs.get(symbol.canonical, []), candle)

    async def push_raw_tick(self, symbol: Symbol, raw: dict[str, Any]) -> None:
        # trade_id is the natural correlation id here -- unique per print.
        corr_id = str(raw.get("trade_id", f"{symbol.canonical}:{raw.get('timestamp')}"))
        default_tracker.mark(corr_id, Stage.EXCHANGE_TS, ts_ms=raw.get("timestamp"))
        default_tracker.mark(corr_id, Stage.RECEIVED_TS)
        tick = self.normalize_tick(raw, symbol)
        default_tracker.mark(corr_id, Stage.NORMALIZED_TS)
        await self._deliver(self._tick_subs.get(symbol.canonical, []), tick)

    async def push_raw_orderbook(self, symbol: Symbol, raw: dict[str, Any]) -> None:
        corr_id = f"{symbol.canonical}:{raw.get('timestamp')}:{raw.get('sequence')}"
        default_tracker.mark(corr_id, Stage.EXCHANGE_TS, ts_ms=raw.get("timestamp"))
        default_tracker.mark(corr_id, Stage.RECEIVED_TS)
        snapshot = self.normalize_orderbook(raw, symbol)
        default_tracker.mark(corr_id, Stage.NORMALIZED_TS)
        await self._deliver(self._orderbook_subs.get(symbol.canonical, []), snapshot)

    async def push_raw_funding(self, symbol: Symbol, raw: dict[str, Any]) -> None:
        event = self.normalize_funding(raw, symbol)
        await self._deliver(self._funding_subs.get(symbol.canonical, []), event)

    async def _deliver(self, callbacks: list[Callable[[Any], Awaitable[None] | None]], message: Any) -> None:
        """Deliver ``message`` to all callbacks, honoring fault-injection config.

        Simulates duplicate delivery and periodic disconnect/reconnect per
        :class:`~exchange_interface.mock_adapter.mock_state.FaultInjectionConfig`.
        """
        cfg = self._state.fault_config
        idx = self._state.next_message_index()

        if cfg.disconnect_after_n_messages and idx % cfg.disconnect_after_n_messages == 0:
            await self._set_connection_state(ConnectionState.RECONNECTING)
            await asyncio.sleep(0)
            await self._set_connection_state(ConnectionState.CONNECTED)

        deliveries = 1
        if cfg.duplicate_message_every_n and idx % cfg.duplicate_message_every_n == 0:
            deliveries = 2

        for _ in range(deliveries):
            for cb in callbacks:
                result = cb(message)
                if asyncio.iscoroutine(result):
                    await result

    # --- Normalization -------------------------------------------------------
    # The mock's "raw" format is already dict-of-primitives shaped like a
    # simplified exchange payload, exercising the same normalize_* contract
    # real adapters must implement.

    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        return Candle(
            symbol=symbol,
            open_time=Timestamp.from_ms(raw["open_time"]),
            close_time=Timestamp.from_ms(raw["close_time"]),
            interval=interval,
            open=Decimal(str(raw["open"])),
            high=Decimal(str(raw["high"])),
            low=Decimal(str(raw["low"])),
            close=Decimal(str(raw["close"])),
            volume=Decimal(str(raw["volume"])),
            quote_volume=Decimal(str(raw["quote_volume"])) if "quote_volume" in raw else None,
            trade_count=raw.get("trade_count"),
            is_closed=raw.get("is_closed", True),
        )

    def normalize_tick(self, raw: dict[str, Any], symbol: Symbol) -> Tick:
        return Tick(
            symbol=symbol,
            timestamp=Timestamp.from_ms(raw["timestamp"]),
            price=Decimal(str(raw["price"])),
            quantity=Decimal(str(raw["quantity"])),
            side=TickSide(raw["side"]),
            trade_id=str(raw["trade_id"]),
        )

    def normalize_orderbook(self, raw: dict[str, Any], symbol: Symbol) -> OrderBookSnapshot:
        bids = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in raw["bids"])
        asks = tuple(OrderBookLevel(Decimal(str(p)), Decimal(str(q))) for p, q in raw["asks"])
        return OrderBookSnapshot(
            symbol=symbol,
            timestamp=Timestamp.from_ms(raw["timestamp"]),
            bids=bids,
            asks=asks,
            sequence=raw.get("sequence"),
            is_snapshot=raw.get("is_snapshot", True),
        )

    def normalize_funding(self, raw: dict[str, Any], symbol: Symbol) -> FundingEvent:
        return FundingEvent(
            symbol=symbol,
            timestamp=Timestamp.from_ms(raw["timestamp"]),
            funding_rate=Decimal(str(raw["funding_rate"])),
            is_settled=raw.get("is_settled", True),
            next_funding_time=Timestamp.from_ms(raw["next_funding_time"]) if "next_funding_time" in raw else None,
        )
