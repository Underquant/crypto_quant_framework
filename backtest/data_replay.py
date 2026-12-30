"""Historical data replay: feeds candles from the Parquet/DuckDB store to the backtest
engine in strict chronological order, and merges multiple symbols' candle streams into
one single globally time-ordered event stream.

No-lookahead guarantee
-----------------------
The only way the backtest engine (``backtest/engine.py``) ever sees market data is by
iterating the :class:`MultiSymbolEvent` stream produced by :func:`merge_chronological`
and handing each event's *single* candle to the strategy as that call's
``MarketSnapshot.latest_candle`` -- never a list, never a lookup into "the full
series". Two invariants make this safe against future-data leakage:

1. :meth:`HistoricalCandleReplay.load_candles` always returns one symbol's candles
   sorted ascending by ``open_time`` -- a caller iterating that list in order never
   sees bar N+1 before bar N.
2. :func:`merge_chronological` interleaves *multiple* symbols' already-sorted lists by
   always yielding whichever available candle has the smallest ``open_time`` next
   (ties broken by ``Symbol.canonical`` for determinism) -- so for any two symbols A
   and B, a bar of B is never handed to the strategy before an earlier-or-equal-time
   bar of A that hasn't been delivered yet. This specifically protects
   multi-symbol/cross-sectional strategies (e.g.
   ``strategy.momentum_rotation_strategy.MomentumRotationStrategy``) which keep their
   own rolling per-symbol history and rank across symbols on every call: the ranking
   computed when processing symbol A's bar at time T can only ever be informed by
   symbol B's bars with ``open_time <= T`` that have already been delivered, never a
   later B bar.

Neither of these mechanisms re-sorts or buffers "the whole backtest window" in a way
that could accidentally let a consumer peek ahead -- see
``tests/test_backtest_no_lookahead.py`` for a constructed scenario that would fail if
either invariant were violated.
"""
from __future__ import annotations

import heapq
from dataclasses import dataclass
from decimal import Decimal
from typing import Iterator

from core.market_data import Candle
from core.symbol import Symbol
from core.timestamp import Timestamp
from storage.duckdb_query import DuckDBQueryEngine
from storage.parquet_store import ParquetMarketDataStore


def _row_to_candle(row: dict, symbol: Symbol, interval: str) -> Candle:
    """Convert one DuckDB result row (as returned by
    ``storage.duckdb_query.DuckDBQueryEngine.query_time_window``) into a
    :class:`~core.market_data.Candle`.

    Assumes the Parquet rows were written with the column names
    ``storage/parquet_store.py`` documents (``timestamp_ms`` for the row's primary
    time key, plus ``open``/``high``/``low``/``close``/``volume`` and the optional
    ``close_time_ms``/``quote_volume``/``trade_count``). A row missing an optional
    column degrades gracefully (``None``/``0``) rather than raising.
    """
    open_time = Timestamp.from_ms(int(row["timestamp_ms"]))
    close_time_ms = row.get("close_time_ms")
    close_time = Timestamp.from_ms(int(close_time_ms)) if close_time_ms is not None else open_time
    return Candle(
        symbol=symbol,
        open_time=open_time,
        close_time=close_time,
        interval=interval,
        open=Decimal(str(row["open"])),
        high=Decimal(str(row["high"])),
        low=Decimal(str(row["low"])),
        close=Decimal(str(row["close"])),
        volume=Decimal(str(row.get("volume", "0") or "0")),
        quote_volume=Decimal(str(row["quote_volume"])) if row.get("quote_volume") is not None else None,
        trade_count=int(row["trade_count"]) if row.get("trade_count") is not None else None,
        is_closed=True,
    )


@dataclass
class HistoricalCandleReplay:
    """Reads one symbol's candles for a time window from the Parquet store via DuckDB,
    strictly ordered ascending by ``open_time``."""

    store: ParquetMarketDataStore
    query_engine: DuckDBQueryEngine
    exchange: str
    interval: str = "1m"

    def load_candles(self, symbol: Symbol, start_ms: int, end_ms: int) -> list[Candle]:
        pattern = self.store.glob_pattern(exchange=self.exchange, symbol=symbol)
        rows = self.query_engine.query_time_window(pattern, start_ms, end_ms)
        rows.sort(key=lambda r: r["timestamp_ms"])
        return [_row_to_candle(row, symbol, self.interval) for row in rows]


@dataclass(frozen=True, slots=True)
class MultiSymbolEvent:
    """One (symbol, candle) delivery in the globally chronological replay stream."""

    symbol: Symbol
    candle: Candle


def merge_chronological(streams: dict[Symbol, list[Candle]]) -> Iterator[MultiSymbolEvent]:
    """Merge each symbol's already time-sorted candle list into one global, strictly
    chronological event stream (see module docstring for the no-lookahead argument).

    Each input list in ``streams`` MUST already be sorted ascending by ``open_time``
    (``HistoricalCandleReplay.load_candles`` guarantees this) -- this function does
    not re-sort within a symbol, it only interleaves across symbols, using a min-heap
    keyed on ``(open_time_ms, symbol.canonical)`` so output order is deterministic even
    when two symbols share the exact same bar timestamp.
    """
    heap: list[tuple[int, str, int, Symbol]] = []
    indices: dict[Symbol, int] = {}
    for symbol, candles in streams.items():
        indices[symbol] = 0
        if candles:
            heapq.heappush(heap, (candles[0].open_time.epoch_ms, symbol.canonical, 0, symbol))

    while heap:
        _, _, idx, symbol = heapq.heappop(heap)
        candle = streams[symbol][idx]
        yield MultiSymbolEvent(symbol=symbol, candle=candle)
        next_idx = idx + 1
        if next_idx < len(streams[symbol]):
            next_candle = streams[symbol][next_idx]
            heapq.heappush(heap, (next_candle.open_time.epoch_ms, symbol.canonical, next_idx, symbol))
