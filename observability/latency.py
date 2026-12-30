"""Dependency-free latency instrumentation for the full market-data -> order
pipeline: exchange message -> local receipt -> normalize -> persist -> strategy
-> risk approval -> order submit -> exchange confirmation.

Design rationale (why this shape, not an APM/tracing framework)
-----------------------------------------------------------------
* No new third-party dependency. ``pyproject.toml`` already lists everything
  this project needs; pulling in OpenTelemetry (or similar) to answer "how
  slow is hop X" would add an SDK, exporters, a collector story, and a config
  surface entirely out of proportion to the actual ask here, which is "measure
  8 named checkpoints and compute the deltas between them". A tracing SDK is
  the right tool when you need distributed context propagation across process
  boundaries, sampling policies, and a backend UI; nothing in this pipeline
  currently crosses a process boundary between the checkpoints being measured.
* Core models stay frozen/slots dataclasses. ``core.market_data.Candle`` /
  ``Tick`` / ``OrderBookSnapshot`` and ``core.order.Order`` are all
  ``@dataclass(frozen=True, slots=True)`` (or ``slots=True`` for ``Order``) on
  purpose elsewhere in this codebase -- see their own docstrings. That means
  there is no spare ``__dict__`` to bolt a ``timing`` attribute onto without
  changing those models' shape (and in some cases breaking immutability).
  Rather than touch every core model's definition for this one concern, this
  module keys timing data by a *correlation id* the caller already has for
  free: a tick's ``trade_id``, an order's ``client_order_id``, or a
  deterministically-derived key for messages that don't carry a natural id
  (e.g. a candle update, keyed by ``f"{symbol}:{interval}:{open_time_ms}"``).
  This is the "simple event-bus-like record keyed by id" option named in the
  task description, chosen over "attach a field to the model" specifically
  because it requires zero changes to existing frozen models.
* Single process, in-memory, dict-based. There is no persistence, no network
  call, and no background thread here. ``LatencyTracker`` is a plain dict
  guarded by a ``threading.Lock`` (harmless belt-and-suspenders; everything in
  this codebase that would call it today is single-threaded asyncio) wrapped
  in a few helper methods. This is intentionally closer to "a logging
  statement with structure" than to a profiler: cheap enough to leave on in
  production call paths without measuring its own overhead becoming a
  concern, and small enough that the whole module is read in one sitting.

What this module is NOT:
* Not a sampler -- every call records unconditionally. If call volume ever
  makes the in-memory dict a memory concern, add eviction/sampling on top of
  this, don't rewrite it as a tracing SDK integration.
* Not a persistence layer -- ``LatencyTracker`` does not write anywhere.
  Exporting collected records (e.g. to Parquet/CSV for offline analysis) is a
  few lines on top using ``LatencyTracker.records()`` -- see
  ``observability/diagnostics.py`` for an example that does exactly that for
  this task's own measurements.
"""
from __future__ import annotations

import statistics
import time
from dataclasses import dataclass, field
from enum import Enum
from threading import Lock
from typing import Iterable


class Stage(str, Enum):
    """Named checkpoints along the pipeline, in the order they occur for a
    message that travels all the way from exchange market data to a
    confirmed order (a given correlation id will usually only pass through a
    subset of these -- e.g. a pure market-data tick never reaches
    ORDER_SUBMITTED_TS/EXCHANGE_CONFIRMED_TS, and an order's correlation id
    never has EXCHANGE_TS/RECEIVED_TS/NORMALIZED_TS/STORED_TS in this
    module's own bookkeeping since those stages belong to the *market data*
    that triggered the decision, not the order itself).
    """

    EXCHANGE_TS = "exchange_ts"
    """Timestamp the exchange itself attached to the message (already present
    in the raw payload, e.g. a trade's ``timestamp`` field) -- NOT a local
    clock reading. Used as the baseline for "how far behind the exchange are
    we" measurements (network + exchange-internal latency)."""

    RECEIVED_TS = "received_ts"
    """Local wall-clock time the raw message was received by this process,
    before any parsing/normalization."""

    NORMALIZED_TS = "normalized_ts"
    """Local wall-clock time ``normalize_*`` finished converting the raw
    payload into a core model instance."""

    STORED_TS = "stored_ts"
    """Local wall-clock time the message was durably written (e.g. Parquet
    flushed to disk)."""

    STRATEGY_TS = "strategy_ts"
    """Local wall-clock time a strategy finished computing a decision from
    this message (defined for future use; see REALTIME_ANALYSIS.md -- no
    strategy call site is instrumented in this delivery because no concrete
    integration point was in scope, but the stage name is reserved here so a
    later change only needs one ``default_tracker.mark(...)`` call, not a
    schema change)."""

    RISK_APPROVED_TS = "risk_approved_ts"
    """Local wall-clock time risk approval finished for an order (pass or
    reject)."""

    ORDER_SUBMITTED_TS = "order_submitted_ts"
    """Local wall-clock time this process sent ``place_order`` to the
    exchange adapter."""

    EXCHANGE_CONFIRMED_TS = "exchange_confirmed_ts"
    """Local wall-clock time this process received the exchange's
    acknowledgement of that order (``place_order`` returning normally)."""


STAGE_ORDER: tuple[Stage, ...] = (
    Stage.EXCHANGE_TS,
    Stage.RECEIVED_TS,
    Stage.NORMALIZED_TS,
    Stage.STORED_TS,
    Stage.STRATEGY_TS,
    Stage.RISK_APPROVED_TS,
    Stage.ORDER_SUBMITTED_TS,
    Stage.EXCHANGE_CONFIRMED_TS,
)
"""Canonical pipeline order, used to derive "consecutive hop" pairs for any
one correlation id's record, whichever subset of stages it actually has."""


def _now_ms() -> int:
    return time.time_ns() // 1_000_000


@dataclass
class LatencyRecord:
    """All recorded stage timestamps (epoch ms) for one correlation id."""

    correlation_id: str
    timestamps_ms: dict[Stage, int] = field(default_factory=dict)
    metadata: dict[str, object] = field(default_factory=dict)

    def mark(self, stage: Stage, ts_ms: int | None = None) -> int:
        """Record ``stage`` at ``ts_ms`` (default: now). Returns the timestamp used.

        Calling this twice for the same stage overwrites the first value --
        callers that need the first-seen time only (e.g. a duplicate-delivery
        fault injection re-triggering the same code path) must check
        ``stage in timestamps_ms`` themselves before calling.
        """
        ts = ts_ms if ts_ms is not None else _now_ms()
        self.timestamps_ms[stage] = ts
        return ts

    def hop_ms(self, from_stage: Stage, to_stage: Stage) -> int | None:
        """Milliseconds between two recorded stages, or ``None`` if either is missing."""
        a = self.timestamps_ms.get(from_stage)
        b = self.timestamps_ms.get(to_stage)
        if a is None or b is None:
            return None
        return b - a

    def consecutive_hops_ms(self) -> dict[tuple[Stage, Stage], int]:
        """Every consecutive pair of recorded stages (per :data:`STAGE_ORDER`) and its delta.

        E.g. if only EXCHANGE_TS, RECEIVED_TS and NORMALIZED_TS are present,
        returns ``{(EXCHANGE_TS, RECEIVED_TS): .., (RECEIVED_TS, NORMALIZED_TS): ..}``.
        """
        present = [s for s in STAGE_ORDER if s in self.timestamps_ms]
        return {
            (a, b): self.timestamps_ms[b] - self.timestamps_ms[a]
            for a, b in zip(present, present[1:])
        }

    def total_ms(self) -> int | None:
        """Delta between the earliest and latest recorded stage, or ``None`` if fewer than 2."""
        present = [s for s in STAGE_ORDER if s in self.timestamps_ms]
        if len(present) < 2:
            return None
        return self.timestamps_ms[present[-1]] - self.timestamps_ms[present[0]]


class LatencyTracker:
    """In-memory registry of :class:`LatencyRecord`\\ s keyed by caller-chosen correlation id.

    One process-wide instance (:data:`default_tracker`) is what production
    call sites use; tests construct their own instance to avoid cross-test
    pollution.
    """

    def __init__(self) -> None:
        self._records: dict[str, LatencyRecord] = {}
        self._lock = Lock()

    def mark(self, correlation_id: str, stage: Stage, ts_ms: int | None = None, **metadata: object) -> int:
        """Record ``stage`` for ``correlation_id``, creating the record on first use."""
        with self._lock:
            record = self._records.get(correlation_id)
            if record is None:
                record = LatencyRecord(correlation_id=correlation_id)
                self._records[correlation_id] = record
            if metadata:
                record.metadata.update(metadata)
            return record.mark(stage, ts_ms)

    def get(self, correlation_id: str) -> LatencyRecord | None:
        return self._records.get(correlation_id)

    def records(self) -> list[LatencyRecord]:
        return list(self._records.values())

    def clear(self) -> None:
        with self._lock:
            self._records.clear()

    def __len__(self) -> int:
        return len(self._records)

    def hop_samples_ms(self, from_stage: Stage, to_stage: Stage) -> list[int]:
        """Every recorded delta between ``from_stage`` and ``to_stage`` across all records."""
        samples = []
        for record in self._records.values():
            value = record.hop_ms(from_stage, to_stage)
            if value is not None:
                samples.append(value)
        return samples

    @staticmethod
    def stats(samples: Iterable[int]) -> dict[str, float | int]:
        """Summary statistics (count/min/max/mean/p50/p95/p99) for a list of millisecond samples."""
        values = sorted(samples)
        if not values:
            return {"count": 0}

        def percentile(p: float) -> float:
            idx = min(len(values) - 1, max(0, round(p * (len(values) - 1))))
            return values[idx]

        return {
            "count": len(values),
            "min": values[0],
            "max": values[-1],
            "mean": statistics.fmean(values),
            "p50": percentile(0.50),
            "p95": percentile(0.95),
            "p99": percentile(0.99),
        }


default_tracker = LatencyTracker()
"""Process-wide tracker used by the production call sites instrumented in this
delivery (mock market-data adapter, Parquet store, order executor). Import
and call ``default_tracker.mark(...)`` from new call sites; import a fresh
``LatencyTracker()`` instance in tests instead of relying on this singleton
so tests don't see each other's records."""


class StopWatch:
    """Context manager measuring wall-clock elapsed time in milliseconds.

    Distinct from :class:`LatencyTracker`: this measures the duration of one
    isolated operation (e.g. "how long did this one disk write take") rather
    than a delta between two named pipeline checkpoints on a correlation id.
    Used by ``observability/diagnostics.py`` to benchmark operations in
    isolation.
    """

    def __init__(self) -> None:
        self.elapsed_ms: float | None = None
        self._start: float | None = None

    def __enter__(self) -> "StopWatch":
        self._start = time.perf_counter()
        return self

    def __exit__(self, *exc_info: object) -> bool:
        assert self._start is not None
        self.elapsed_ms = (time.perf_counter() - self._start) * 1000
        return False
