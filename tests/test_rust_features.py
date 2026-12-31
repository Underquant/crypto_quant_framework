"""P5 tests for the Rust feature engine PyO3 bindings (`crypto_quant_core`).

Build the extension with `uv run maturin develop -m rust/crates/quant-py/Cargo.toml`
before running pytest.
"""

from __future__ import annotations

import json
from decimal import Decimal
from pathlib import Path
from typing import Any, cast

import crypto_quant_core as rust_core
import pytest

BASE_NS = 1_700_000_100_000_000_000
MS = 1_000_000
SEC = 1_000_000_000
FIXTURE_PATH = Path(__file__).resolve().parents[1] / "fixtures" / "p5" / "sample_events.jsonl"

DECIMAL_FIELDS = (
    "ofi",
    "multi_level_ofi",
    "obi",
    "depth_imbalance",
    "microprice",
    "spread",
    "cvd",
    "cvd_delta",
    "trade_imbalance",
    "realized_vol",
    "slope",
    "liquidity_withdrawal",
    "cross_venue_lead_lag",
    "funding_zscore",
    "oi_delta",
    "oi_delta_pct",
    "mid_price",
    "last_trade_price",
    "volume",
)


def timestamps(ts_ns: int) -> dict[str, Any]:
    return {
        "exchange_ts_ns": ts_ns,
        "receive_ts_ns": ts_ns,
        "processing_ts_ns": ts_ns,
        "monotonic_ns": 1,
    }


def symbol_dict(
    venue: str = "binance",
    base: str = "BTC",
    quote: str = "USDT",
    native: str = "BTCUSDT",
) -> dict[str, Any]:
    return {
        "venue": venue,
        "base": base,
        "quote": quote,
        "market_type": "LINEAR_PERPETUAL",
        "native_symbol": native,
    }


def envelope(seq: int, ts_ns: int, payload: dict[str, Any]) -> dict[str, Any]:
    return {
        "schema_version": 1,
        "sequence": seq,
        "timestamps": timestamps(ts_ns),
        "payload": payload,
    }


def trade_payload(
    ts_ns: int,
    price: str,
    quantity: str,
    side: str = "BUY",
    trade_id: str = "t-1",
    sym: dict[str, Any] | None = None,
) -> dict[str, Any]:
    return {
        "TradeTick": {
            "symbol": sym or symbol_dict(),
            "timestamp": timestamps(ts_ns),
            "price": price,
            "quantity": quantity,
            "side": side,
            "trade_id": trade_id,
        }
    }


def snapshot_payload(
    ts_ns: int,
    bids: list[tuple[str, str]],
    asks: list[tuple[str, str]],
    sequence: int | None,
    sym: dict[str, Any] | None = None,
) -> dict[str, Any]:
    return {
        "OrderBookSnapshot": {
            "symbol": sym or symbol_dict(),
            "timestamp": timestamps(ts_ns),
            "bids": [{"price": p, "quantity": q} for p, q in bids],
            "asks": [{"price": p, "quantity": q} for p, q in asks],
            "sequence": sequence,
            "is_snapshot": True,
        }
    }


def delta_payload(
    ts_ns: int,
    bids: list[tuple[str, str]],
    asks: list[tuple[str, str]],
    first_update_id: int,
    last_update_id: int,
    prev_update_id: int,
    sym: dict[str, Any] | None = None,
) -> dict[str, Any]:
    return {
        "OrderBookDelta": {
            "symbol": sym or symbol_dict(),
            "timestamp": timestamps(ts_ns),
            "bids": [{"price": p, "quantity": q} for p, q in bids],
            "asks": [{"price": p, "quantity": q} for p, q in asks],
            "first_update_id": first_update_id,
            "last_update_id": last_update_id,
            "prev_update_id": prev_update_id,
            "purge": False,
        }
    }


def bar_dicts(bars: list[rust_core.PyFeatureBar]) -> list[dict[str, Any]]:
    return [bar.to_dict() for bar in bars]


def test_feature_intervals_exposed() -> None:
    labels = rust_core.feature_intervals()
    assert labels == [
        "100ms",
        "250ms",
        "500ms",
        "1s",
        "5s",
        "15s",
        "1m",
        "5m",
        "15m",
    ]
    durations_ms = [100, 250, 500, 1_000, 5_000, 15_000, 60_000, 300_000, 900_000]
    all_intervals = rust_core.PyFeatureInterval.all()
    assert len(all_intervals) == 9
    for label, duration_ms in zip(labels, durations_ms, strict=True):
        interval = rust_core.PyFeatureInterval.parse(label)
        assert interval.value == label
        assert str(interval) == label
        assert interval.duration_ms == duration_ms
        assert interval.duration_ns == duration_ms * MS
    with pytest.raises(ValueError, match="invalid feature interval"):
        rust_core.PyFeatureInterval.parse("2h")


def test_trade_stream_exact_math_and_online_batch_parity() -> None:
    events = [
        envelope(
            1,
            BASE_NS + 100 * MS,
            trade_payload(BASE_NS + 100 * MS, "100.21", "2.0", "BUY", "t1"),
        ),
        envelope(
            2,
            BASE_NS + 200 * MS,
            trade_payload(BASE_NS + 200 * MS, "100.20", "0.5", "SELL", "t2"),
        ),
    ]

    engine = rust_core.PyFeatureEngine("1s", depth_levels=2)
    assert engine.interval.value == "1s"
    assert engine.depth_levels == 2
    assert engine.funding_window == 30
    assert engine.cross_venue_window == 20
    assert engine.cross_venue_lag == 1
    assert engine.last_ts_ns is None

    emitted: list[rust_core.PyFeatureBar] = []
    for item in events:
        assert engine.on_event_json(json.dumps(item)) == []
    assert engine.last_ts_ns == BASE_NS + 200 * MS
    emitted.extend(engine.finish())
    assert len(emitted) == 1
    assert engine.finish() == []

    bar = emitted[0]
    assert bar.symbol == "binance:BTC/USDT:LINEAR_PERPETUAL"
    assert bar.interval.value == "1s"
    assert bar.window_open_ns == BASE_NS
    assert bar.window_close_ns == BASE_NS + SEC
    assert bar.duration_ns == SEC

    values = bar.values
    assert Decimal(values.cvd) == Decimal("1.5")
    assert Decimal(values.cvd_delta) == Decimal("1.5")
    assert Decimal(values.trade_imbalance) == Decimal("0.6")
    assert Decimal(values.slope) == Decimal("-0.0001")
    assert Decimal(values.volume) == Decimal("2.5")
    assert Decimal(values.last_trade_price) == Decimal("100.20")
    assert values.trade_count == 2
    assert values.book_usable is False
    assert Decimal(values.ofi) == Decimal(0)
    assert Decimal(values.microprice) == Decimal(0)
    expected_vol = abs((Decimal("100.20") / Decimal("100.21")).ln())
    assert abs(Decimal(values.realized_vol) - expected_vol) < Decimal("1e-12")

    payload = bar.to_dict()
    assert payload["symbol"] == "binance:BTC/USDT:LINEAR_PERPETUAL"
    assert payload["interval"] == "1s"
    values_payload = cast("dict[str, Any]", payload["values"])
    assert values_payload["trade_count"] == 2
    assert values_payload["book_usable"] is False
    assert values_payload["cvd"] == "1.5"
    for field in DECIMAL_FIELDS:
        assert isinstance(values_payload[field], str), field
        Decimal(values_payload[field])

    # Online incremental vs JSON-array incremental vs offline batch.
    engine_array = rust_core.PyFeatureEngine("1s", depth_levels=2)
    array_bars = engine_array.on_events_json(json.dumps(events))
    array_bars.extend(engine_array.finish())
    assert bar_dicts(array_bars) == bar_dicts(emitted)

    batch = rust_core.compute_features_batch_json(
        json.dumps(events), "1s", depth_levels=2
    )
    assert bar_dicts(batch) == bar_dicts(emitted)


def test_book_features_and_snapshot_only_policy_argument() -> None:
    events = [
        envelope(
            1,
            BASE_NS,
            snapshot_payload(
                BASE_NS,
                [("100.0", "2.0")],
                [("100.5", "1.0")],
                sequence=1,
            ),
        ),
        envelope(
            2,
            BASE_NS + 100 * MS,
            delta_payload(
                BASE_NS + 100 * MS,
                [("100.0", "3.0")],
                [],
                2,
                2,
                1,
            ),
        ),
    ]
    engine = rust_core.PyFeatureEngine("1s", depth_levels=5)
    bars = engine.on_events_json(json.dumps(events))
    bars.extend(engine.finish())
    assert len(bars) == 1
    values = bars[0].values
    assert Decimal(values.ofi) == Decimal(1)
    assert Decimal(values.multi_level_ofi) == Decimal(1)
    assert Decimal(values.obi) == Decimal("0.5")
    assert Decimal(values.depth_imbalance) == Decimal("0.5")
    assert Decimal(values.microprice) == Decimal("100.375")
    assert Decimal(values.spread) == Decimal("0.5")
    assert Decimal(values.mid_price) == Decimal("100.25")
    assert Decimal(values.liquidity_withdrawal) == Decimal(0)
    assert values.book_usable is True

    hyper_symbol = symbol_dict("hyperliquid", "BTC", "USD", "BTC")
    snapshot_env = envelope(
        1,
        BASE_NS,
        snapshot_payload(
            BASE_NS,
            [("100.0", "1.0")],
            [("100.4", "1.0")],
            sequence=None,
            sym=hyper_symbol,
        ),
    )

    default_engine = rust_core.PyFeatureEngine("1s", depth_levels=1)
    default_bars = default_engine.on_events_json(json.dumps([snapshot_env]))
    default_bars.extend(default_engine.finish())
    assert default_bars[0].values.book_usable is False
    assert Decimal(default_bars[0].values.microprice) == Decimal(0)

    hyper_id = rust_core.PyInstrumentId(
        "hyperliquid", "BTC", "USD", rust_core.PyMarketType.LINEAR_PERPETUAL, "BTC"
    )
    snapshot_engine = rust_core.PyFeatureEngine(
        "1s",
        depth_levels=1,
        symbol_policies=[(hyper_id, "hyperliquid_snapshot_only")],
    )
    snapshot_bars = snapshot_engine.on_events_json(json.dumps([snapshot_env]))
    snapshot_bars.extend(snapshot_engine.finish())
    assert snapshot_bars[0].values.book_usable is True
    assert Decimal(snapshot_bars[0].values.microprice) == Decimal("100.2")
    assert Decimal(snapshot_bars[0].values.spread) == Decimal("0.4")

    # Cross-venue pair arguments extract and configure the engine.
    leader = rust_core.PyInstrumentId(
        "binance", "BTC", "USDT", rust_core.PyMarketType.LINEAR_PERPETUAL, "BTCUSDT"
    )
    follower = rust_core.PyInstrumentId(
        "bybit", "BTC", "USDT", rust_core.PyMarketType.LINEAR_PERPETUAL, "BTCUSDT"
    )
    paired = rust_core.PyFeatureEngine(
        "1s",
        cross_venue_window=6,
        cross_venue_lag=2,
        cross_venue_pairs=[(leader, follower)],
    )
    assert paired.cross_venue_window == 6
    assert paired.cross_venue_lag == 2
    with pytest.raises(ValueError, match="invalid feature config"):
        rust_core.PyFeatureEngine("1s", cross_venue_window=2)


def test_fixture_stream_matches_batch() -> None:
    lines = [
        line
        for line in FIXTURE_PATH.read_text(encoding="utf-8").splitlines()
        if line.strip()
    ]
    assert len(lines) == 13
    engine = rust_core.PyFeatureEngine("1s", depth_levels=5)
    bars: list[rust_core.PyFeatureBar] = []
    for line in lines:
        bars.extend(engine.on_event_json(line))
    bars.extend(engine.finish())
    assert len(bars) == 4
    symbols = {bar.symbol for bar in bars}
    assert "binance:BTC/USDT:LINEAR_PERPETUAL" in symbols
    assert "hyperliquid:BTC/USD:LINEAR_PERPETUAL" in symbols
    for bar in bars:
        payload = bar.to_dict()
        values_payload = cast("dict[str, Any]", payload["values"])
        for field in DECIMAL_FIELDS:
            Decimal(values_payload[field])

    envelope_objects = [cast("dict[str, Any]", json.loads(line)) for line in lines]
    batch = rust_core.compute_features_batch_json(
        json.dumps(envelope_objects), "1s", depth_levels=5
    )
    assert bar_dicts(batch) == bar_dicts(bars)


def test_errors_and_reset() -> None:
    with pytest.raises(ValueError, match="invalid feature interval"):
        rust_core.PyFeatureEngine("2h")
    with pytest.raises(ValueError, match="invalid feature config"):
        rust_core.PyFeatureEngine("1s", depth_levels=0)
    with pytest.raises(ValueError, match="invalid feature config"):
        rust_core.PyFeatureEngine("1s", funding_window=2)
    with pytest.raises(ValueError, match="invalid feature config"):
        rust_core.PyFeatureEngine("1s", cross_venue_lag=0)
    with pytest.raises(ValueError, match="unknown sequence policy"):
        hyper_id = rust_core.PyInstrumentId(
            "hyperliquid", "BTC", "USD", rust_core.PyMarketType.LINEAR_PERPETUAL, "BTC"
        )
        rust_core.PyFeatureEngine("1s", symbol_policies=[(hyper_id, "not-a-policy")])

    engine = rust_core.PyFeatureEngine("1s")
    later = envelope(
        1,
        BASE_NS + SEC,
        trade_payload(BASE_NS + SEC, "100", "1", "BUY", "t1"),
    )
    earlier = envelope(
        2,
        BASE_NS + 500 * MS,
        trade_payload(BASE_NS + 500 * MS, "100", "1", "BUY", "t2"),
    )
    assert engine.on_event_json(json.dumps(later)) == []
    with pytest.raises(ValueError, match="out-of-order event timestamp"):
        engine.on_event_json(json.dumps(earlier))
    with pytest.raises(RuntimeError, match="invalid envelope json"):
        engine.on_event_json("{not json")

    engine.reset()
    assert engine.last_ts_ns is None
    bars = engine.on_event_json(json.dumps(later))
    bars.extend(engine.finish())
    assert len(bars) == 1
    assert Decimal(bars[0].values.cvd_delta) == Decimal(1)
    assert Decimal(bars[0].values.cvd) == Decimal(1)
