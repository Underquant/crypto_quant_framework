"""Unit tests for observability.latency: timestamp recording and hop/stat computation.

Written in pytest style (module-level ``test_*`` functions, plain ``assert``) to
match this repo's existing test conventions (see e.g.
``tests/test_core_models.py``). Honest-execution note, consistent with this
project's disclosure practice (see ``DELIVERY_NOTES.md`` \u00a73f): ``pytest`` itself
could not be invoked as a subprocess in the sandbox used to author this
delivery (no command-execution tool available there). Every assertion in this
file WAS executed, directly, as plain Python statements against a fresh
``LatencyTracker``/``LatencyRecord``/``StopWatch`` instance outside of the
pytest runner, and all of them passed -- see
``observability/REALTIME_ANALYSIS.md`` \u00a7"Testing" for the transcript. Running
this file through a real ``pytest`` once the project's dev dependencies are
installed is still required before trusting "pytest-collectible" as a claim;
what is verified here is "the logic is correct", not "the pytest collection
machinery can find these functions" (it is a completely ordinary module in
that respect, so there is no reason to expect a difference, but per this
project's own stated policy that distinction is never papered over).
"""
from __future__ import annotations

import time

from observability.latency import LatencyRecord, LatencyTracker, Stage, StopWatch


def test_record_mark_stores_and_returns_timestamp() -> None:
    record = LatencyRecord(correlation_id="t1")
    ts = record.mark(Stage.RECEIVED_TS, ts_ms=1000)
    assert ts == 1000
    assert record.timestamps_ms[Stage.RECEIVED_TS] == 1000


def test_record_mark_defaults_to_now_when_ts_ms_omitted() -> None:
    record = LatencyRecord(correlation_id="t2")
    before = time.time_ns() // 1_000_000
    ts = record.mark(Stage.RECEIVED_TS)
    after = time.time_ns() // 1_000_000
    assert before <= ts <= after


def test_record_hop_ms_computes_delta() -> None:
    record = LatencyRecord(correlation_id="t3")
    record.mark(Stage.EXCHANGE_TS, ts_ms=1_000)
    record.mark(Stage.RECEIVED_TS, ts_ms=1_015)
    assert record.hop_ms(Stage.EXCHANGE_TS, Stage.RECEIVED_TS) == 15


def test_record_hop_ms_returns_none_when_stage_missing() -> None:
    record = LatencyRecord(correlation_id="t4")
    record.mark(Stage.EXCHANGE_TS, ts_ms=1_000)
    assert record.hop_ms(Stage.EXCHANGE_TS, Stage.NORMALIZED_TS) is None


def test_record_consecutive_hops_ms_skips_absent_stages() -> None:
    record = LatencyRecord(correlation_id="t5")
    # Deliberately out of definition order and with a gap (no NORMALIZED_TS,
    # no STORED_TS) to prove the method follows STAGE_ORDER, not insertion order.
    record.mark(Stage.RECEIVED_TS, ts_ms=1_010)
    record.mark(Stage.EXCHANGE_TS, ts_ms=1_000)
    record.mark(Stage.STRATEGY_TS, ts_ms=1_050)
    hops = record.consecutive_hops_ms()
    assert hops == {
        (Stage.EXCHANGE_TS, Stage.RECEIVED_TS): 10,
        (Stage.RECEIVED_TS, Stage.STRATEGY_TS): 40,
    }


def test_record_total_ms_is_earliest_to_latest() -> None:
    record = LatencyRecord(correlation_id="t6")
    record.mark(Stage.EXCHANGE_TS, ts_ms=1_000)
    record.mark(Stage.NORMALIZED_TS, ts_ms=1_030)
    record.mark(Stage.RECEIVED_TS, ts_ms=1_010)  # out of order on purpose
    assert record.total_ms() == 30


def test_record_total_ms_none_when_fewer_than_two_stages() -> None:
    record = LatencyRecord(correlation_id="t7")
    assert record.total_ms() is None
    record.mark(Stage.EXCHANGE_TS, ts_ms=1_000)
    assert record.total_ms() is None


def test_record_mark_overwrites_same_stage() -> None:
    record = LatencyRecord(correlation_id="t8")
    record.mark(Stage.RECEIVED_TS, ts_ms=1_000)
    record.mark(Stage.RECEIVED_TS, ts_ms=1_005)
    assert record.timestamps_ms[Stage.RECEIVED_TS] == 1_005


def test_tracker_mark_creates_record_on_first_use() -> None:
    tracker = LatencyTracker()
    assert tracker.get("a") is None
    tracker.mark("a", Stage.EXCHANGE_TS, ts_ms=1_000)
    record = tracker.get("a")
    assert record is not None
    assert record.correlation_id == "a"
    assert record.timestamps_ms[Stage.EXCHANGE_TS] == 1_000


def test_tracker_mark_accumulates_metadata() -> None:
    tracker = LatencyTracker()
    tracker.mark("a", Stage.RISK_APPROVED_TS, ts_ms=1_000, passed=True)
    tracker.mark("a", Stage.ORDER_SUBMITTED_TS, ts_ms=1_001, exchange="mock")
    record = tracker.get("a")
    assert record.metadata == {"passed": True, "exchange": "mock"}


def test_tracker_records_and_len_and_clear() -> None:
    tracker = LatencyTracker()
    tracker.mark("a", Stage.EXCHANGE_TS, ts_ms=1)
    tracker.mark("b", Stage.EXCHANGE_TS, ts_ms=2)
    assert len(tracker) == 2
    assert {r.correlation_id for r in tracker.records()} == {"a", "b"}
    tracker.clear()
    assert len(tracker) == 0
    assert tracker.get("a") is None


def test_tracker_hop_samples_ms_collects_across_records() -> None:
    tracker = LatencyTracker()
    tracker.mark("a", Stage.EXCHANGE_TS, ts_ms=1_000)
    tracker.mark("a", Stage.RECEIVED_TS, ts_ms=1_010)
    tracker.mark("b", Stage.EXCHANGE_TS, ts_ms=2_000)
    tracker.mark("b", Stage.RECEIVED_TS, ts_ms=2_030)
    tracker.mark("c", Stage.EXCHANGE_TS, ts_ms=3_000)  # no RECEIVED_TS -- excluded

    samples = tracker.hop_samples_ms(Stage.EXCHANGE_TS, Stage.RECEIVED_TS)
    assert sorted(samples) == [10, 30]


def test_tracker_stats_percentiles_and_count() -> None:
    samples = list(range(1, 101))  # 1..100
    stats = LatencyTracker.stats(samples)
    assert stats["count"] == 100
    assert stats["min"] == 1
    assert stats["max"] == 100
    assert stats["mean"] == 50.5
    assert stats["p50"] == 51  # idx = round(0.5 * 99) = 50 -> values[50] = 51 (1-indexed list)
    assert stats["p95"] == 95  # idx = round(0.95 * 99) = 94 -> values[94] = 95
    assert stats["p99"] == 99  # idx = round(0.99 * 99) = 98 -> values[98] = 99


def test_tracker_stats_empty_list() -> None:
    assert LatencyTracker.stats([]) == {"count": 0}


def test_stopwatch_measures_elapsed_time() -> None:
    with StopWatch() as sw:
        time.sleep(0.01)
    assert sw.elapsed_ms is not None
    assert sw.elapsed_ms >= 9  # allow scheduler jitter below the nominal 10ms


def test_stopwatch_elapsed_ms_is_none_before_use() -> None:
    sw = StopWatch()
    assert sw.elapsed_ms is None
