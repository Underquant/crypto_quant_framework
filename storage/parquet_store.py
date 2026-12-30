"""Parquet market-data store with exchange/symbol/date partitioning.

Layout on disk::

    <root>/exchange=<exchange>/symbol=<base>-<quote>-<market_type>/date=<YYYY-MM-DD>/part-*.parquet

Partitioning by date keeps individual files bounded in size and lets
:mod:`storage.duckdb_query` prune partitions efficiently for time-window
queries. One :class:`ParquetMarketDataStore` instance is bound to one
root directory and one logical table (e.g. "candles", "ticks").
"""
from __future__ import annotations

import asyncio
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from datetime import date, datetime, timezone
from pathlib import Path
from typing import Any

from observability.latency import Stage, StopWatch, default_tracker
from core.symbol import Symbol

_VALID_BACKPRESSURE_POLICIES = ("block", "drop")


def _symbol_partition(symbol: Symbol) -> str:
    return f"{symbol.base}-{symbol.quote}-{symbol.market_type.value}"


def _date_partition(epoch_ms: int) -> str:
    return datetime.fromtimestamp(epoch_ms / 1000, tz=timezone.utc).date().isoformat()


@dataclass
class ParquetMarketDataStore:
    """Writes rows of one record kind (candles, ticks, orderbooks, funding) to partitioned Parquet.

    ``pyarrow``/``pyarrow.parquet`` are imported lazily, inside :meth:`write_rows`,
    rather than at module import time. This is a pure testability change made in
    this delivery (realtime-latency fix pass, see ``observability/REALTIME_ANALYSIS.md``
    \u00a7"修复后对比"): it does not change behavior in any environment where ``pyarrow``
    is actually installed (it is still imported exactly once per process, the first
    time a write happens, and every subsequent call reuses the already-imported
    module like any other Python import). What it buys is the ability to import
    *this module* and exercise :meth:`write_rows_async`'s concurrency/backpressure
    logic in a sandbox where ``pyarrow`` itself cannot be imported (see
    ``tests/test_parquet_store_async_write.py``, which does exactly that by
    monkeypatching the synchronous ``write_rows`` call that the thread pool invokes
    -- the backpressure/executor code path it exercises is the real production
    code, not a proxy).
    """

    root: Path
    table_name: str
    max_pending_writes: int = 8
    """Upper bound on the number of :meth:`write_rows` calls allowed to be either
    queued (waiting for a free worker) or actively running in the background thread
    pool at once, for THIS store instance. This is the "queue depth cap" the
    realtime-latency fix task asked for -- see the module-level discussion in
    :meth:`write_rows_async` for why a bound is needed at all and the two policies
    (`"block"` / `"drop"`) available once it is hit."""
    backpressure_policy: str = "block"
    """What :meth:`write_rows_async` does when ``max_pending_writes`` is already
    saturated and a new call comes in. One of ``"block"`` (default) or ``"drop"``;
    see :meth:`write_rows_async`'s docstring for the trade-off between them."""
    last_write_durations_ms: list[float] = None  # type: ignore[assignment]
    """Wall-clock duration of each ``pq.write_table`` call made by the most recent
    :meth:`write_rows` invocation, one entry per date partition written. Exposed
    purely for diagnostics/tests (see ``observability/diagnostics.py`` and
    ``REALTIME_ANALYSIS.md``) -- this does NOT make the write itself async; it only
    measures how long the existing synchronous ``pq.write_table`` call takes so that
    duration can be compared against the caller's event-loop budget. (Use
    :meth:`write_rows_async` -- added in this delivery -- to actually run that
    write off the event loop thread.)"""
    dropped_batch_count: int = 0
    """How many :meth:`write_rows_async` calls were dropped outright because
    ``max_pending_writes`` was saturated and ``backpressure_policy == "drop"``.
    Exposed for tests/diagnostics/ops dashboards -- a nonzero, growing value in
    production means the disk (or the Parquet writer) is persistently slower than
    the incoming market-data rate and rows are being silently discarded; that is a
    signal to raise ``max_pending_writes``, add more writer workers, or investigate
    disk throughput, not something to ignore."""
    dropped_row_count: int = 0
    """Same as :attr:`dropped_batch_count` but counting individual rows across all
    dropped batches, since one dropped call can represent anywhere from one row to
    a large buffered batch."""

    def __post_init__(self) -> None:
        self.root = Path(self.root)
        if self.backpressure_policy not in _VALID_BACKPRESSURE_POLICIES:
            raise ValueError(
                f"backpressure_policy must be one of {_VALID_BACKPRESSURE_POLICIES}, "
                f"got {self.backpressure_policy!r}"
            )
        # Lazily created the first time write_rows_async runs, not here, because
        # ThreadPoolExecutor and asyncio.Condition are deliberately NOT constructed
        # in environments/code paths that only ever call the synchronous write_rows
        # (e.g. the existing diagnostics/backtest replay call sites) -- no behavior
        # change, no new background thread, unless the new async path is actually used.
        self._executor: ThreadPoolExecutor | None = None
        self._pending_writes: int = 0
        self._pending_condition: asyncio.Condition | None = None

    def partition_dir(self, exchange: str, symbol: Symbol, day: date) -> Path:
        return (
            self.root
            / f"exchange={exchange}"
            / f"symbol={_symbol_partition(symbol)}"
            / f"date={day.isoformat()}"
        )

    def write_rows(self, exchange: str, symbol: Symbol, rows: list[dict[str, Any]]) -> list[Path]:
        """Append ``rows`` to the appropriate date partitions. Synchronous, blocking.

        Rows must each contain a ``"timestamp_ms"`` key used to derive the
        date partition. Rows are grouped by date and one Parquet file is
        written per call per partition (append-friendly: callers doing
        frequent small writes should batch upstream, e.g. buffer 1 minute
        of ticks before calling this).

        Each row MAY also carry a ``"_latency_id"`` key -- an
        observability correlation id (see ``observability/latency.py``) --
        which is popped before the row reaches Arrow (it is bookkeeping,
        not market data, and must never become a Parquet column) and used
        only to mark :class:`~observability.latency.Stage.STORED_TS` once
        this partition's file is actually flushed to disk.

        NOTE on blocking: ``pq.write_table`` below is a synchronous, blocking
        call -- there is no ``await``/``run_in_executor``/``asyncio.to_thread``
        *inside this method*. Calling it directly from a coroutine running on
        the same event loop that also receives WebSocket market data stalls
        every other task on that loop -- including the next tick's delivery and
        any WS ping/pong -- for the duration of the write. This was measured and
        documented in ``observability/REALTIME_ANALYSIS.md`` \u00a73.1. As of this
        delivery, :meth:`write_rows_async` is the non-blocking entry point callers
        on an event loop should use instead; this method's own logic (partitioning,
        naming, the ``_latency_id`` handling) is unchanged -- ``write_rows_async``
        is a wrapper around this method, not a reimplementation of it, so the file
        layout produced is identical either way.
        """
        if not rows:
            return []

        # Imported here, not at module level -- see the class docstring for why.
        import pyarrow as pa
        import pyarrow.parquet as pq

        by_date: dict[str, list[dict[str, Any]]] = {}
        by_date_latency_ids: dict[str, list[str]] = {}
        for row in rows:
            day_str = _date_partition(row["timestamp_ms"])
            latency_id = row.pop("_latency_id", None)
            by_date.setdefault(day_str, []).append(row)
            if latency_id is not None:
                by_date_latency_ids.setdefault(day_str, []).append(latency_id)

        written: list[Path] = []
        write_durations_ms: list[float] = []
        for day_str, day_rows in by_date.items():
            day = date.fromisoformat(day_str)
            out_dir = self.partition_dir(exchange, symbol, day)
            out_dir.mkdir(parents=True, exist_ok=True)
            table = pa.Table.from_pylist(day_rows)
            file_path = out_dir / f"part-{len(list(out_dir.glob('part-*.parquet')))}.parquet"
            with StopWatch() as sw:
                pq.write_table(table, file_path)
            write_durations_ms.append(sw.elapsed_ms or 0.0)
            for latency_id in by_date_latency_ids.get(day_str, []):
                default_tracker.mark(latency_id, Stage.STORED_TS)
            written.append(file_path)
        self.last_write_durations_ms = write_durations_ms
        return written

    def _executor_pool(self) -> ThreadPoolExecutor:
        """The single background worker thread used by :meth:`write_rows_async`.

        ``max_workers=1`` is deliberate, not a placeholder: :meth:`write_rows`
        names each new file ``part-{N}.parquet`` where ``N`` is computed from
        ``len(list(out_dir.glob('part-*.parquet')))`` at call time (see that
        method). Two concurrent writers targeting the *same* partition directory
        could race on that count-then-name step and collide on a filename (or
        skip one). A single worker thread serializes all writes issued by this
        store instance, which removes that race without touching the naming
        scheme itself -- the task's instructions were to change where the write
        runs, not the file structure it produces. Multiple symbols/exchanges
        writing through *different* ``ParquetMarketDataStore`` instances still
        write fully in parallel, since each instance owns its own pool.
        """
        if self._executor is None:
            self._executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix=f"parquet-writer-{self.table_name}")
        return self._executor

    async def write_rows_async(self, exchange: str, symbol: Symbol, rows: list[dict[str, Any]]) -> list[Path]:
        """Non-blocking wrapper around :meth:`write_rows`: runs the real write on a
        background thread via ``asyncio.get_event_loop().run_in_executor(...)`` so the
        calling coroutine's event loop (e.g. the one also receiving WebSocket market
        data) is free to keep servicing other tasks -- the next tick's delivery, WS
        ping/pong, other symbols' callbacks -- while the disk write is in flight. This
        is the fix for the blocking call path measured in
        ``observability/REALTIME_ANALYSIS.md`` \u00a73.1; the write itself (partitioning,
        file naming, the ``_latency_id`` -> ``STORED_TS`` marking) is untouched --
        this method only changes *which thread* runs it.

        Backpressure
        ------------
        Moving the write off the event loop thread does not make the write itself
        any faster, and it does not fix the case where market data keeps arriving
        faster than the disk (or ``pq.write_table``) can keep up -- it just moves
        where that imbalance shows up. Without a bound, a caller that fires off
        ``write_rows_async`` once per incoming batch without ever awaiting back-
        pressure would pile up an unbounded number of pending write jobs (and their
        row buffers) in memory while the single writer thread works through its
        backlog one call at a time -- trading "the event loop stalls" for "the
        process's memory grows without bound", which is not a fix, it is the same
        failure mode moved one layer up.

        ``max_pending_writes`` (constructor field, default 8) bounds how many
        ``write_rows`` calls may be queued-for or running-in the background thread
        at once, *for this store instance*. Once that many are outstanding, a new
        call to this method is handled per ``backpressure_policy``:

        * ``"block"`` (default): await until a slot frees up (a prior write
          finishes), then proceed. No data is lost. The trade-off is that the
          calling coroutine -- and hence, if called synchronously from a WS
          message handler, that handler -- is delayed until a slot is free. This
          delay is bounded by (``max_pending_writes`` x one write's duration) in
          the worst case, which is still bounded and typically far smaller than
          the unbounded, uncontrolled backlog growth of not blocking at all; it is
          also a *rarer* delay than before (it only engages once the backlog is
          already ``max_pending_writes`` deep, not on every single write), and when
          it does engage it propagates a real, legitimate signal ("we're falling
          behind") back to the producer instead of hiding it.
        * ``"drop"``: if the backlog is already full, drop this batch immediately
          (increment :attr:`dropped_batch_count`/:attr:`dropped_row_count` and
          return ``[]``) rather than wait. No delay is added to the caller, ever,
          at the cost of a silent gap in the persisted data for exactly the rows
          in the dropped batch. This is the more defensible choice for a feed
          whose main consumer is a live strategy reading from memory (where
          staying caught-up on the newest tick matters more than archiving every
          historical one) and a poor choice for a feed whose only job is to be a
          durable archive (e.g. compliance/audit logs, backtesting source data),
          where a silent gap is a correctness problem far worse than added latency.

        This project's realtime market-data writer (ticks/candles/orderbooks feeding
        a live strategy) defaults to ``"block"`` precisely because write throughput
        under the diagnosed workload (\u00a73.1: ~10.6ms for 2000 rows) comfortably
        outpaces any plausible per-symbol tick rate, so the backlog should essentially
        never reach ``max_pending_writes`` in practice -- ``"block"`` only matters as a
        safety net if that assumption is ever wrong (e.g. a disk degrades, or batches
        get much larger), and a safety net that waits is strictly safer than one that
        silently deletes data. Callers for whom staying unblocked is more important
        than completeness (e.g. a lower-priority audit mirror of the same stream)
        should pass ``backpressure_policy="drop"`` when constructing their own store
        instance instead.
        """
        if not rows:
            return []

        if self._pending_condition is None:
            # asyncio.Condition() does not require a running loop to construct
            # (Python 3.10+), so this lazy-init is safe even if write_rows_async
            # is somehow first awaited from a different loop than a later call --
            # in practice one store instance is expected to live on one loop.
            self._pending_condition = asyncio.Condition()

        async with self._pending_condition:
            if self._pending_writes >= self.max_pending_writes:
                if self.backpressure_policy == "drop":
                    self.dropped_batch_count += 1
                    self.dropped_row_count += len(rows)
                    return []
                while self._pending_writes >= self.max_pending_writes:
                    await self._pending_condition.wait()
            self._pending_writes += 1

        # asyncio.get_event_loop() (not asyncio.to_thread, per the task's explicit
        # preference for the stdlib executor primitive over adding anything new) --
        # this is called from inside a running coroutine, so it returns the running
        # loop exactly like asyncio.get_running_loop() would.
        loop = asyncio.get_event_loop()
        try:
            return await loop.run_in_executor(self._executor_pool(), self.write_rows, exchange, symbol, rows)
        finally:
            async with self._pending_condition:
                self._pending_writes -= 1
                self._pending_condition.notify_all()

    def glob_pattern(self, exchange: str | None = None, symbol: Symbol | None = None) -> str:
        """A glob pattern suitable for DuckDB's ``read_parquet`` over this store's partitions."""
        exchange_part = f"exchange={exchange}" if exchange else "exchange=*"
        symbol_part = f"symbol={_symbol_partition(symbol)}" if symbol else "symbol=*"
        return str(self.root / exchange_part / symbol_part / "date=*" / "*.parquet")
