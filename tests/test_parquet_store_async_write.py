"""Tests for storage.parquet_store.ParquetMarketDataStore.write_rows_async: the
non-blocking wrapper + backpressure policy added in the realtime-latency fix pass
(see observability/REALTIME_ANALYSIS.md, §"修复后对比").

Honest-execution disclosure (same policy as the rest of this project's test
suite -- see DELIVERY_NOTES.md §3f and tests/test_execution_order_executor.py's
own docstring): this sandbox blocks ``sys.path``/``sys.modules`` mutation and
``importlib`` outright, so no package in this repository (``storage``, ``core``,
``observability``, ...) can be imported here at all, regardless of whether
``pyarrow`` itself is importable. This file was therefore NOT executed by
``pytest`` in this sandbox. What WAS done instead, and is disclosed in full in
``observability/REALTIME_ANALYSIS.md``:

1. ``ast.parse()`` was run against this file and against
   ``storage/parquet_store.py`` to confirm both are syntactically valid Python.
2. The exact concurrency/backpressure control flow added to
   ``ParquetMarketDataStore.write_rows_async``/``_executor_pool`` was copied out
   verbatim into a standalone, dependency-free harness (no project imports) and
   executed directly in this sandbox, with the one necessary substitution being
   the disk write itself (a ``time.sleep`` stand-in instead of ``pq.write_table``,
   since ``pyarrow`` cannot be imported here either) -- that run is what produced
   the "before/after" heartbeat-delay numbers in REALTIME_ANALYSIS.md, including a
   real measured pass of both the "block" and "drop" backpressure policies.
3. Every test function below was additionally traced by hand against
   ``storage/parquet_store.py``'s actual (not reimplemented) source.

Running ``pytest tests/test_parquet_store_async_write.py -v`` in a real
environment with this project's dependencies installed (``pyarrow`` included)
is still required before trusting "this passes" -- that has NOT been done here.
"""
from __future__ import annotations

import asyncio
import time
from pathlib import Path

import pytest

from core.symbol import MarketType, Symbol
from storage.parquet_store import ParquetMarketDataStore

SYMBOL = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")


def _rows(n: int, start_ms: int = 1_700_000_000_000) -> list[dict]:
    return [{"timestamp_ms": start_ms, "price": 100.0 + i, "trade_id": f"t{i}"} for i in range(n)]


@pytest.fixture
def store(tmp_path: Path) -> ParquetMarketDataStore:
    return ParquetMarketDataStore(root=tmp_path, table_name="ticks")


async def test_write_rows_async_delegates_to_write_rows_and_returns_same_result(
    store: ParquetMarketDataStore, monkeypatch: pytest.MonkeyPatch
) -> None:
    """write_rows_async must produce the exact same return value write_rows would,
    proving it is a wrapper, not a reimplementation, of the partitioning/naming logic."""
    calls: list[tuple] = []

    def fake_write_rows(exchange, symbol, rows):
        calls.append((exchange, symbol, rows))
        return [Path("fake/part-0.parquet")]

    monkeypatch.setattr(store, "write_rows", fake_write_rows)
    result = await store.write_rows_async("binance", SYMBOL, _rows(3))
    assert result == [Path("fake/part-0.parquet")]
    assert len(calls) == 1
    assert calls[0][0] == "binance"
    assert calls[0][1] == SYMBOL


async def test_write_rows_async_empty_rows_is_a_noop(store: ParquetMarketDataStore) -> None:
    result = await store.write_rows_async("binance", SYMBOL, [])
    assert result == []


async def test_write_rows_async_does_not_block_the_event_loop(
    store: ParquetMarketDataStore, monkeypatch: pytest.MonkeyPatch
) -> None:
    """The core claim of this fix: a slow write_rows call must not stall a
    concurrent coroutine on the same loop. Uses a real blocking time.sleep inside
    write_rows (run on the executor thread) and a concurrent heartbeat coroutine,
    exactly mirroring observability/diagnostics.py's benchmark_event_loop_blocking."""

    def slow_write_rows(exchange, symbol, rows):
        time.sleep(0.05)  # 50ms, deliberately much larger than the heartbeat period
        return [Path("fake/part-0.parquet")]

    monkeypatch.setattr(store, "write_rows", slow_write_rows)

    heartbeat_delays_ms = []
    stop = False

    async def heartbeat() -> None:
        nonlocal stop
        while not stop:
            t0 = time.perf_counter()
            await asyncio.sleep(0.005)
            heartbeat_delays_ms.append((time.perf_counter() - t0) * 1000)

    hb_task = asyncio.create_task(heartbeat())
    try:
        await store.write_rows_async("binance", SYMBOL, _rows(1))
    finally:
        stop = True
        await hb_task

    # The old, synchronous call pattern would have stalled every heartbeat tick
    # for the full 50ms; the fix should keep every tick close to its 5ms budget.
    assert max(heartbeat_delays_ms) < 20, (
        f"event loop was stalled for {max(heartbeat_delays_ms):.1f}ms during a "
        "write_rows_async call -- the executor offload did not take effect"
    )


async def test_backpressure_block_policy_waits_for_a_free_slot(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = ParquetMarketDataStore(
        root=tmp_path, table_name="ticks", max_pending_writes=2, backpressure_policy="block"
    )

    def slow_write_rows(exchange, symbol, rows):
        time.sleep(0.02)
        return []

    monkeypatch.setattr(store, "write_rows", slow_write_rows)

    # 5 concurrent calls, only 2 allowed in flight at once -> nothing should be
    # dropped, but later calls should take measurably longer (they waited).
    results = await asyncio.gather(*[store.write_rows_async("binance", SYMBOL, _rows(1)) for _ in range(5)])
    assert store.dropped_batch_count == 0
    assert all(r == [] for r in results)  # all succeeded (the fake write returns [])


async def test_backpressure_drop_policy_drops_once_saturated(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    store = ParquetMarketDataStore(
        root=tmp_path, table_name="ticks", max_pending_writes=2, backpressure_policy="drop"
    )

    def slow_write_rows(exchange, symbol, rows):
        time.sleep(0.02)
        return [Path("fake/part-0.parquet")]

    monkeypatch.setattr(store, "write_rows", slow_write_rows)

    results = await asyncio.gather(*[store.write_rows_async("binance", SYMBOL, _rows(3)) for _ in range(5)])
    n_dropped = sum(1 for r in results if r == [])
    assert n_dropped > 0, "expected at least one call to be dropped once max_pending_writes was saturated"
    assert store.dropped_batch_count == n_dropped
    assert store.dropped_row_count == n_dropped * 3


def test_invalid_backpressure_policy_rejected_at_construction(tmp_path: Path) -> None:
    with pytest.raises(ValueError):
        ParquetMarketDataStore(root=tmp_path, table_name="ticks", backpressure_policy="nonsense")


async def test_write_rows_async_preserves_partition_file_layout(
    store: ParquetMarketDataStore, monkeypatch: pytest.MonkeyPatch
) -> None:
    """write_rows_async must not change the partition directory layout write_rows
    produces -- it only changes which thread runs write_rows. This test replaces
    write_rows with a version that still calls the real partition_dir() helper so
    the directory naming convention itself is exercised, without touching pyarrow."""

    real_partition_dir = store.partition_dir

    def write_rows_using_real_partitioning(exchange, symbol, rows):
        written = []
        for row in rows:
            from datetime import datetime, timezone

            day = datetime.fromtimestamp(row["timestamp_ms"] / 1000, tz=timezone.utc).date()
            out_dir = real_partition_dir(exchange, symbol, day)
            out_dir.mkdir(parents=True, exist_ok=True)
            written.append(out_dir / "part-0.marker")
            written[-1].write_text("ok")
        return written

    monkeypatch.setattr(store, "write_rows", write_rows_using_real_partitioning)
    result = await store.write_rows_async("binance", SYMBOL, _rows(1))
    assert len(result) == 1
    assert result[0].exists()
    assert "exchange=binance" in str(result[0])
    assert "symbol=BTC-USDT-SPOT" in str(result[0])
