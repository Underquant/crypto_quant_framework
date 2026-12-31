"""Cross-language P4 interop: Rust-written Parquet read by Python DuckDB/PyArrow.

`fixtures/p4/parquet_sample/` is produced by the Rust `quant-storage` example
(`cargo run -p quant-storage --example ingest -- --input fixtures/p4/sample_events.jsonl --root fixtures/p4/parquet_sample`)
from `fixtures/p4/sample_events.jsonl` (13 envelopes covering every event kind).
These tests verify that the Rust Arrow/Parquet layout is readable by the
existing Python query layer and that hive partitions, exact decimals, raw-layer
JSON and event ids line up.
"""
from __future__ import annotations

import json
from decimal import Decimal
from pathlib import Path
from typing import Any

import duckdb
import pytest

from storage.duckdb_query import DuckDBQueryEngine

SAMPLE_ROOT = Path(__file__).resolve().parents[1] / "fixtures" / "p4" / "parquet_sample"


def _std_glob(table: str) -> str:
    return str(
        SAMPLE_ROOT
        / "standardized"
        / table
        / "venue=*"
        / "market_type=*"
        / "symbol=*"
        / "date=*"
        / "hour=*"
        / "*.parquet"
    )


def _raw_glob() -> str:
    return str(
        SAMPLE_ROOT
        / "raw"
        / "venue=*"
        / "market_type=*"
        / "symbol=*"
        / "date=*"
        / "hour=*"
        / "*.parquet"
    )


@pytest.fixture(scope="module")
def con() -> Any:
    connection = duckdb.connect(":memory:")
    yield connection
    connection.close()


def test_sample_parquet_exists() -> None:
    assert SAMPLE_ROOT.is_dir()
    assert list((SAMPLE_ROOT / "standardized").iterdir()), "standardized layer missing"
    assert list((SAMPLE_ROOT / "raw").iterdir()), "raw layer missing"


def test_trades_hive_partitioned_and_exact_decimals(con: Any) -> None:
    rows = con.execute(
        """
        SELECT venue, market_type, symbol, CAST(date AS VARCHAR) AS date, hour, native_symbol,
               exchange_ts_ns, timestamp_ms, price, quantity, side, trade_id
        FROM read_parquet(?, hive_partitioning=true)
        ORDER BY exchange_ts_ns, trade_id
        """,
        [_std_glob("trades")],
    ).fetchall()
    assert len(rows) == 3

    first = rows[0]
    assert first[0] == "binance"
    assert first[1] == "LINEAR_PERPETUAL"
    assert first[2] == "BTC-USDT"
    assert first[3] == "2023-11-14"
    assert first[4] == "22"
    assert first[5] == "BTCUSDT"
    assert first[6] == 1_700_000_000_000_000_000
    assert first[7] == 1_700_000_000_000
    assert first[8] == Decimal("42000.50")
    assert first[9] == Decimal("0.0123")
    assert first[10] == "BUY"
    assert first[11] == "t-1"

    second = rows[1]  # 2023-11-15 00:00 UTC Binance trade
    assert second[2] == "BTC-USDT"
    assert second[3] == "2023-11-15"
    assert second[4] == "00"
    assert second[8] == Decimal("42100.00")

    third = rows[2]  # Hyperliquid BTC/USD trade on the next day
    assert third[0] == "hyperliquid"
    assert third[2] == "BTC-USD"
    assert third[3] == "2023-11-15"
    assert third[5] == "BTC"
    assert third[11] == "hl-1"


def test_time_window_query_engine_compatible() -> None:
    engine = DuckDBQueryEngine()
    try:
        rows = engine.query_time_window(
            _std_glob("trades"),
            1_700_000_000_000,
            1_700_000_000_001,
        )
        assert len(rows) == 1
        assert rows[0]["trade_id"] == "t-1"
        assert rows[0]["venue"] == "binance"
        assert rows[0]["symbol"] == "BTC-USDT"
        assert rows[0]["price"] == Decimal("42000.50")

        next_day = engine.query_time_window(
            _std_glob("trades"),
            1_700_006_400_000,
            1_700_006_460_001,
        )
        assert {row["trade_id"] for row in next_day} == {"t-2", "hl-1"}
    finally:
        engine.close()


def test_snapshot_levels_join_and_delta(con: Any) -> None:
    snapshot_rows = con.execute(
        """
        SELECT s.sequence, s.is_snapshot, s.bid_level_count, s.ask_level_count,
               l.side, l.level_index, l.price, l.quantity
        FROM read_parquet(?, hive_partitioning=true) AS s
        JOIN read_parquet(?, hive_partitioning=true) AS l
          ON s.event_id = l.event_id
        ORDER BY l.side, l.level_index
        """,
        [_std_glob("orderbook_snapshots"), _std_glob("orderbook_snapshot_levels")],
    ).fetchall()
    assert len(snapshot_rows) == 4
    assert all(row[0] == 100 and row[1] is True for row in snapshot_rows)
    assert all(row[2] == 2 and row[3] == 2 for row in snapshot_rows)
    asks = [row for row in snapshot_rows if row[4] == "ask"]
    bids = [row for row in snapshot_rows if row[4] == "bid"]
    assert [row[6] for row in bids] == [Decimal("42000.00"), Decimal("41999.90")]
    assert [row[6] for row in asks] == [Decimal("42000.10"), Decimal("42000.20")]
    assert [row[7] for row in bids] == [Decimal("1.5"), Decimal("2.0")]

    delta = con.execute(
        """
        SELECT d.first_update_id, d.last_update_id, d.prev_update_id, d.purge,
               l.side, l.price, l.quantity
        FROM read_parquet(?, hive_partitioning=true) AS d
        JOIN read_parquet(?, hive_partitioning=true) AS l
          ON d.event_id = l.event_id
        ORDER BY l.side, l.price
        """,
        [_std_glob("orderbook_deltas"), _std_glob("orderbook_delta_levels")],
    ).fetchall()
    assert len(delta) == 2
    assert delta[0][:4] == (101, 101, 100, False)
    assert {row[4] for row in delta} == {"ask", "bid"}
    ask_row = next(row for row in delta if row[4] == "ask")
    assert ask_row[6] == Decimal(0)  # ask removal delta


def test_all_event_tables_cover_every_kind(con: Any) -> None:
    expected_counts = {
        "orderbook_snapshots": 1,
        "orderbook_snapshot_levels": 4,
        "orderbook_deltas": 1,
        "orderbook_delta_levels": 2,
        "trades": 3,
        "funding": 1,
        "candles": 1,
        "open_interest": 1,
        "liquidations": 1,
        "instrument_metadata": 1,
        "connection_state": 2,
        "gaps": 1,
    }
    for table, expected in expected_counts.items():
        count = con.execute(
            "SELECT COUNT(*) FROM read_parquet(?, hive_partitioning=true)",
            [_std_glob(table)],
        ).fetchone()[0]
        assert count == expected, f"{table}: {count} != {expected}"

    connection_states = con.execute(
        """
        SELECT scope, state, reason, venue, symbol
        FROM read_parquet(?, hive_partitioning=true)
        ORDER BY state
        """,
        [_std_glob("connection_state")],
    ).fetchall()
    assert ("global", "CONNECTED", None, "_global", "_global") in connection_states
    assert (
        "symbol",
        "DEGRADED",
        "heartbeat delayed",
        "binance",
        "BTC-USDT",
    ) in connection_states

    metadata = con.execute(
        """
        SELECT status, tick_size, lot_size, contract_size, max_leverage, source
        FROM read_parquet(?, hive_partitioning=true)
        """,
        [_std_glob("instrument_metadata")],
    ).fetchone()
    assert metadata == (
        "TRADING",
        Decimal("0.10"),
        Decimal("0.001"),
        Decimal(1),
        Decimal(125),
        "binance_exchange_info",
    )

    oi = con.execute(
        "SELECT open_interest, open_interest_value FROM read_parquet(?, hive_partitioning=true)",
        [_std_glob("open_interest")],
    ).fetchone()
    assert oi == (Decimal("12345.678"), Decimal("512345678.9"))

    liq = con.execute(
        "SELECT side, price, quantity, liquidation_id FROM read_parquet(?, hive_partitioning=true)",
        [_std_glob("liquidations")],
    ).fetchone()
    assert liq == ("SELL", Decimal("41950.00"), Decimal("0.25"), "liq-1")

    candle = con.execute(
        "SELECT interval, is_closed, trade_count, quote_volume FROM read_parquet(?, hive_partitioning=true)",
        [_std_glob("candles")],
    ).fetchone()
    assert candle == ("1m", True, 42, Decimal(441000))

    gap = con.execute(
        "SELECT expected_sequence, received_sequence, missing_count FROM read_parquet(?, hive_partitioning=true)",
        [_std_glob("gaps")],
    ).fetchone()
    assert gap == (101, 105, 4)


def test_raw_layer_and_standardized_counts_match(con: Any) -> None:
    raw_rows = con.execute(
        "SELECT kind, envelope_json FROM read_parquet(?, hive_partitioning=true)",
        [_raw_glob()],
    ).fetchall()
    assert len(raw_rows) == 13
    kinds: dict[str, int] = {}
    for kind, _ in raw_rows:
        kinds[kind] = kinds.get(kind, 0) + 1
    assert kinds == {
        "TRADE_TICK": 3,
        "ORDER_BOOK_SNAPSHOT": 1,
        "ORDER_BOOK_DELTA": 1,
        "FUNDING_EVENT": 1,
        "CANDLE": 1,
        "CONNECTION_STATE": 2,
        "GAP": 1,
        "OPEN_INTEREST": 1,
        "LIQUIDATION": 1,
        "INSTRUMENT_METADATA": 1,
    }

    # The raw envelope JSON remains a lossless EventEnvelope representation.
    envelope_raw = next(
        json.loads(payload)
        for kind, payload in raw_rows
        if kind == "TRADE_TICK" and json.loads(payload)["sequence"] == 1
    )
    assert envelope_raw["schema_version"] == 1
    assert envelope_raw["sequence"] == 1
    assert envelope_raw["payload"]["TradeTick"]["price"] == "42000.50"
    assert envelope_raw["payload"]["TradeTick"]["side"] == "BUY"

    raw_distinct = con.execute(
        "SELECT COUNT(DISTINCT event_id) FROM read_parquet(?, hive_partitioning=true)",
        [_raw_glob()],
    ).fetchone()[0]
    assert raw_distinct == 13

    trade_distinct = con.execute(
        "SELECT COUNT(*), COUNT(DISTINCT event_id) FROM read_parquet(?, hive_partitioning=true)",
        [_std_glob("trades")],
    ).fetchone()
    assert trade_distinct == (3, 3)


def test_partition_pruning_by_physical_path() -> None:
    trades_dir = SAMPLE_ROOT / "standardized" / "trades"
    partitions = sorted(
        str(path.relative_to(trades_dir)) for path in trades_dir.rglob("*.parquet")
    )
    assert len(partitions) == 3
    assert any("date=2023-11-14" in part and "hour=22" in part for part in partitions)
    assert any("date=2023-11-15" in part and "hour=00" in part for part in partitions)
    assert any("symbol=BTC-USDT" in part for part in partitions)
    assert any("symbol=BTC-USD" in part for part in partitions)
