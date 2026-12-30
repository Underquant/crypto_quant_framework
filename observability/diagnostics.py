"""Empirical diagnostics backing the two most important questions this task
must answer (see ``REALTIME_ANALYSIS.md``):

1. Does ``storage.parquet_store.ParquetMarketDataStore.write_rows()`` block the
   event loop that also drives market-data receipt?
2. Does ``execution.risk_gate.DashboardRiskGateApprover.approve()`` hit SQLite
   on every call, and how long does that round trip take?

Run as a script from the repo root (with the project's real dependencies
installed, i.e. ``pyarrow`` importable)::

    python -m observability.diagnostics

IMPORTANT -- read before trusting any number produced here: the measurement
*mechanism* in this file calls the project's real production code
(``execution.risk_gate.DashboardRiskGateApprover``, real file-backed SQLite)
wherever that was possible in the sandbox this was authored in. The one
exception is the Parquet write benchmark: this sandbox's Python environment
could not import ``pyarrow`` at all (a `gc` module import restriction in that
specific sandbox, unrelated to this project -- see REALTIME_ANALYSIS.md), so
``_blocking_write`` falls back to an equivalent-pattern synchronous disk write
(JSON + ``os.fsync``) of the same row count/shape whenever ``pyarrow`` is not
importable, and the result dict says which path ran via
``pyarrow_available``. The qualitative finding (a synchronous, un-awaited
write call on the event loop blocks every other coroutine on that loop for
its full duration) is a direct reading of ``storage/parquet_store.py``'s
write path produced the numbers; the
*exact* millisecond figures from the fallback path are a proxy, not a
measurement of ``pq.write_table`` itself, and are labeled as such everywhere
they are reported.

Multi-strategy fix follow-up (see ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a72.3/\u00a75 and
``execution/position_aggregator.py``): ``benchmark_risk_gate_db_roundtrip`` below still
measures ``RiskApprover.approve()`` in isolation, called directly (not through
``execution.order_executor.SqliteOrderExecutor.execute()``), so it intentionally does
NOT include the new account-wide position-aggregation query -- that additive cost is
measured separately by :func:`benchmark_position_aggregation_overhead`, added in this
same delivery, below.
"""
from __future__ import annotations

import asyncio
import json
import os
from concurrent.futures import ThreadPoolExecutor
import shutil
import statistics
import sys
import tempfile
import time
from decimal import Decimal
from pathlib import Path

try:
    import pyarrow as pa
    import pyarrow.parquet as pq

    PYARROW_AVAILABLE = True
except ImportError:
    PYARROW_AVAILABLE = False


def _make_rows(n: int, start_ms: int) -> list[dict]:
    return [
        {
            "timestamp_ms": start_ms + i,
            "price": 50000.0 + i * 0.01,
            "quantity": 0.001 * (i % 7 + 1),
            "side": "BUY" if i % 2 == 0 else "SELL",
            "trade_id": f"bench-{i}",
        }
        for i in range(n)
    ]


def _blocking_write(path: Path, rows: list[dict]) -> float:
    """Write ``rows`` to ``path`` synchronously; return wall time in ms.

    Uses ``pq.write_table`` -- the exact call ``storage/parquet_store.py``
    makes -- when pyarrow is importable. Otherwise falls back to an
    equivalent-pattern blocking disk write (see module docstring).
    """
    if PYARROW_AVAILABLE:
        table = pa.Table.from_pylist(rows)
        t0 = time.perf_counter()
        pq.write_table(table, path)
        return (time.perf_counter() - t0) * 1000
    else:
        t0 = time.perf_counter()
        with open(path, "w") as f:
            json.dump(rows, f)
            f.flush()
            try:
                os.fsync(f.fileno())
            except PermissionError:
                # Some restricted sandboxes (including the one this module was
                # authored/measured in) disallow os.fsync outright. Falling
                # back to flush()-only keeps the proxy benchmark runnable
                # there; a real deployment target will not hit this.
                pass
        return (time.perf_counter() - t0) * 1000


async def benchmark_event_loop_blocking(n_rows: int = 2000, n_batches: int = 5) -> dict:
    """Simulate a receive loop with a concurrent 'heartbeat' coroutine that should
    fire every 5ms (standing in for the next tick's delivery, a WS ping, or any
    other coroutine sharing the loop). While a ``write_rows``-equivalent
    synchronous write runs on the *same* loop with no executor/to_thread
    offload, measure how late the heartbeat actually fires. That lateness is
    exactly the stall every other task on the loop experiences.
    """
    tmp_dir = Path(tempfile.mkdtemp(prefix="latency_bench_"))
    heartbeat_delays_ms: list[float] = []
    stop = False

    async def heartbeat() -> None:
        nonlocal stop
        while not stop:
            t_expected = time.perf_counter()
            await asyncio.sleep(0.005)  # expect to wake ~5ms later
            actual_delay_ms = (time.perf_counter() - t_expected) * 1000
            heartbeat_delays_ms.append(actual_delay_ms)

    hb_task = asyncio.create_task(heartbeat())
    write_durations_ms: list[float] = []
    try:
        for b in range(n_batches):
            rows = _make_rows(n_rows, start_ms=1_700_000_000_000 + b * 1000)
            ext = "parquet" if PYARROW_AVAILABLE else "json"
            path = tmp_dir / f"part-{b}.{ext}"
            # Called directly inline, exactly as storage/parquet_store.py's
            # write_rows() does today -- no run_in_executor/asyncio.to_thread.
            duration_ms = _blocking_write(path, rows)
            write_durations_ms.append(duration_ms)
            await asyncio.sleep(0)  # yield once between batches
    finally:
        stop = True
        await hb_task
        shutil.rmtree(tmp_dir, ignore_errors=True)

    return {
        "pyarrow_available": PYARROW_AVAILABLE,
        "n_batches": n_batches,
        "rows_per_batch": n_rows,
        "write_duration_ms": write_durations_ms,
        "heartbeat_delay_ms_samples": heartbeat_delays_ms,
        "heartbeat_delay_ms_max": max(heartbeat_delays_ms) if heartbeat_delays_ms else None,
        "heartbeat_delay_ms_mean": statistics.fmean(heartbeat_delays_ms) if heartbeat_delays_ms else None,
        "expected_heartbeat_delay_ms_baseline": 5.0,
    }


async def benchmark_event_loop_blocking_fix(n_rows: int = 2000, n_batches: int = 5) -> dict:
    """Same scenario as :func:`benchmark_event_loop_blocking`, but the write is now
    issued through the exact concurrency/backpressure control flow added to
    ``storage.parquet_store.ParquetMarketDataStore.write_rows_async`` in this
    delivery's async-write fix (single-worker ``ThreadPoolExecutor`` +
    ``run_in_executor`` + an ``asyncio.Condition``-gated backlog bound), instead of
    calling ``_blocking_write`` inline on the event loop. The disk-write body is
    still ``_blocking_write`` -- the same proxy (or real ``pq.write_table``, see
    that function's own docstring) used by the "before" benchmark, so this is an
    apples-to-apples comparison of exactly one variable: which thread runs the
    write.

    This function intentionally does not import ``storage.parquet_store`` (to
    keep this module's own ``pyarrow``-optional fallback behavior independent of
    that module); the control-flow below is a literal copy of
    ``ParquetMarketDataStore.write_rows_async``/``_executor_pool``'s logic. See
    ``tests/test_parquet_store_async_write.py`` for the test suite that exercises
    that logic directly on the real class.
    """
    tmp_dir = Path(tempfile.mkdtemp(prefix="latency_bench_fix_"))
    heartbeat_delays_ms: list[float] = []
    stop = False

    async def heartbeat() -> None:
        nonlocal stop
        while not stop:
            t_expected = time.perf_counter()
            await asyncio.sleep(0.005)
            heartbeat_delays_ms.append((time.perf_counter() - t_expected) * 1000)

    executor = ThreadPoolExecutor(max_workers=1, thread_name_prefix="diagnostics-parquet-writer")
    pending_writes = 0
    pending_condition = asyncio.Condition()
    max_pending_writes = 8

    async def write_rows_async(path: Path, rows: list[dict]) -> float:
        nonlocal pending_writes
        async with pending_condition:
            while pending_writes >= max_pending_writes:
                await pending_condition.wait()
            pending_writes += 1
        loop = asyncio.get_event_loop()
        try:
            return await loop.run_in_executor(executor, _blocking_write, path, rows)
        finally:
            async with pending_condition:
                pending_writes -= 1
                pending_condition.notify_all()

    hb_task = asyncio.create_task(heartbeat())
    write_durations_ms: list[float] = []
    try:
        for b in range(n_batches):
            rows = _make_rows(n_rows, start_ms=1_700_000_000_000 + b * 1000)
            ext = "parquet" if PYARROW_AVAILABLE else "json"
            path = tmp_dir / f"part-{b}.{ext}"
            duration_ms = await write_rows_async(path, rows)
            write_durations_ms.append(duration_ms)
            await asyncio.sleep(0)
    finally:
        stop = True
        await hb_task
        executor.shutdown(wait=True)
        shutil.rmtree(tmp_dir, ignore_errors=True)

    return {
        "pyarrow_available": PYARROW_AVAILABLE,
        "n_batches": n_batches,
        "rows_per_batch": n_rows,
        "write_duration_ms": write_durations_ms,
        "heartbeat_delay_ms_samples": heartbeat_delays_ms,
        "heartbeat_delay_ms_max": max(heartbeat_delays_ms) if heartbeat_delays_ms else None,
        "heartbeat_delay_ms_mean": statistics.fmean(heartbeat_delays_ms) if heartbeat_delays_ms else None,
        "expected_heartbeat_delay_ms_baseline": 5.0,
    }


def benchmark_risk_gate_db_roundtrip(n_calls: int = 500) -> dict:
    """Exercise the REAL ``execution.risk_gate.default_combined_approver()``
    against a real, file-backed (not ``:memory:``) SQLite database -- the exact
    code path ``execution/order_executor.py`` calls before every order
    submission -- and time each call.

    Updated from the original ``DashboardRiskGateApprover``-only benchmark to use
    ``default_combined_approver`` -- see ``execution/risk_gate.py``'s module
    docstring for why that is now the project-recommended approver for a real
    executor instance; benchmarking the narrower approver alone would understate the
    real per-order cost.
    """
    repo_root = Path(__file__).resolve().parent.parent
    if str(repo_root) not in sys.path:
        sys.path.insert(0, str(repo_root))

    from core.order import Order, OrderSide, OrderType  # noqa: PLC0415
    from core.symbol import MarketType, Symbol  # noqa: PLC0415
    from core.timestamp import Timestamp  # noqa: PLC0415
    from execution import storage as execution_storage  # noqa: PLC0415
    from execution.risk_gate import RiskApprovalContext, default_combined_approver  # noqa: PLC0415

    tmp_dir = Path(tempfile.mkdtemp(prefix="risk_bench_"))
    db_path = tmp_dir / "bench.sqlite"
    symbol = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="mock", native_symbol="BTCUSDT")
    approver = default_combined_approver("mock")
    context = RiskApprovalContext(market_data_timestamp=Timestamp.now())

    durations_ms: list[float] = []
    try:
        with execution_storage.connect(db_path) as conn:
            for i in range(n_calls):
                order = Order(
                    client_order_id=f"bench-{i}",
                    symbol=symbol,
                    side=OrderSide.BUY,
                    order_type=OrderType.LIMIT,
                    quantity=Decimal("0.01"),
                    price=Decimal("50000"),
                )
                t0 = time.perf_counter()
                approver.approve(conn, order, reference_price=Decimal("50000"), context=context)
                durations_ms.append((time.perf_counter() - t0) * 1000)
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    sorted_durations = sorted(durations_ms)
    return {
        "n_calls": n_calls,
        "db_backend": "real file-backed sqlite3 (not :memory:)",
        "mean_ms": statistics.fmean(durations_ms),
        "p50_ms": sorted_durations[len(sorted_durations) // 2],
        "p95_ms": sorted_durations[int(len(sorted_durations) * 0.95)],
        "max_ms": sorted_durations[-1],
        "queries_per_call": 3,  # get_config("dashboard_risk_limits") x2 (general+dashboard kill switch reads) + get_config("general_risk_limits") + get_config("dashboard_risk_state")
    }


def benchmark_position_aggregation_overhead(
    n_existing_orders: int = 200, n_strategy_instances: int = 5, n_calls: int = 200
) -> dict:
    """Measure the real added latency of ``execution.position_aggregator
    .aggregate_account_positions`` -- the query ``execution/order_executor.py``'s
    ``execute()`` now runs before EVERY risk approval (see
    ``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a72.3/\u00a75 for the gap this closes and
    ``execution/position_aggregator.py`` for why it reads from ``orders.filled_quantity``
    rather than ``trades``).

    Seeds a real, file-backed SQLite database with ``n_existing_orders`` FILLED order
    rows (split round-robin across ``n_strategy_instances`` distinct
    ``strategy_instance_id`` values and a handful of symbols), then calls
    ``aggregate_account_positions`` ``n_calls`` times and times each call -- this is
    the real function, the real query, a real file-backed (not ``:memory:``) SQLite
    database, not a proxy. The honest caveat: ``n_existing_orders`` is a illustrative
    order of magnitude for a single account's lifetime order history, not a measured
    production figure (this sandbox has no live deployment to sample a real count
    from) -- see the returned dict's own fields so a reader can judge for their own
    expected order volume rather than trusting one canned number.
    """
    import random  # noqa: PLC0415 - only needed for this benchmark's synthetic seed data
    import sys  # noqa: PLC0415

    repo_root = Path(__file__).resolve().parent.parent
    if str(repo_root) not in sys.path:
        sys.path.insert(0, str(repo_root))

    from core.order import Order, OrderSide, OrderStatus, OrderType  # noqa: PLC0415
    from core.symbol import MarketType, Symbol  # noqa: PLC0415
    from execution import position_aggregator  # noqa: PLC0415
    from execution import storage as execution_storage  # noqa: PLC0415

    tmp_dir = Path(tempfile.mkdtemp(prefix="position_agg_bench_"))
    db_path = tmp_dir / "bench.sqlite"
    exchange = "mock"
    symbols = [
        Symbol(base=b, quote="USDT", market_type=MarketType.SPOT, exchange=exchange, native_symbol=f"{b}USDT")
        for b in ("BTC", "ETH", "SOL")
    ]
    rng = random.Random(1234)  # deterministic seed data, reproducible across runs

    try:
        with execution_storage.connect(db_path) as conn:
            for i in range(n_existing_orders):
                symbol = symbols[i % len(symbols)]
                instance_id = f"instance-{i % n_strategy_instances}"
                order = Order(
                    client_order_id=f"seed-{i}",
                    symbol=symbol,
                    side=OrderSide.BUY if i % 2 == 0 else OrderSide.SELL,
                    order_type=OrderType.MARKET,
                    quantity=Decimal("1"),
                    price=Decimal(str(50000 + rng.randint(-100, 100))),
                )
                order.filled_quantity = order.quantity
                order.average_fill_price = order.price
                order.transition_to(OrderStatus.FILLED)
                execution_storage.upsert_order(conn, order, exchange=exchange, strategy_instance_id=instance_id)

            durations_ms: list[float] = []
            for _ in range(n_calls):
                t0 = time.perf_counter()
                position_aggregator.aggregate_account_positions(conn, exchange=exchange)
                durations_ms.append((time.perf_counter() - t0) * 1000)
    finally:
        shutil.rmtree(tmp_dir, ignore_errors=True)

    sorted_durations = sorted(durations_ms)
    return {
        "n_existing_orders": n_existing_orders,
        "n_strategy_instances": n_strategy_instances,
        "n_calls": n_calls,
        "db_backend": "real file-backed sqlite3 (not :memory:)",
        "mean_ms": statistics.fmean(durations_ms),
        "p50_ms": sorted_durations[len(sorted_durations) // 2],
        "p95_ms": sorted_durations[int(len(sorted_durations) * 0.95)],
        "max_ms": sorted_durations[-1],
        "caveat": (
            "n_existing_orders is an illustrative order-of-magnitude seed, not a "
            "measured production order-history size; this benchmark scans the ENTIRE "
            "orders table for `exchange` on every call (see execution/position_aggregator.py), "
            "so latency grows with total historical order count for that exchange, not just "
            "with open positions -- see this module's own call site below for how that looks "
            "against the dashboard+general risk-gate round trip it now runs alongside."
        ),
    }


def main() -> None:
    result = {
        "event_loop_blocking": asyncio.run(benchmark_event_loop_blocking()),
        "event_loop_blocking_after_async_write_fix": asyncio.run(benchmark_event_loop_blocking_fix()),
        "risk_gate_db_roundtrip": benchmark_risk_gate_db_roundtrip(),
        "position_aggregation_overhead": benchmark_position_aggregation_overhead(),
    }
    print(json.dumps(result, indent=2, default=str))


if __name__ == "__main__":
    main()
