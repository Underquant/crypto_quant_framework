//! DuckDB query tests over the Rust-written Parquet layout: hive partition
//! columns, exact decimals, time windows, snapshot/level joins, dedup counts
//! and raw-layer kind counts.

mod common;

use common::{dec, sample_envelopes};
use duckdb::params;
use quant_storage::{
    DuckDbEngine, ParquetStore, StorageConfig, StorageError, StorageLayer, TableKind,
};

fn seeded_store() -> (tempfile::TempDir, ParquetStore) {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let report = store.append_envelopes(&sample_envelopes()).expect("append");
    assert_eq!(report.events_stored, 13);
    (dir, store)
}

#[test]
fn hive_partition_columns_and_exact_decimals_are_visible_to_duckdb() {
    let (dir, _store) = seeded_store();
    let engine = DuckDbEngine::in_memory().expect("duckdb");
    let trades_glob = DuckDbEngine::glob(dir.path(), StorageLayer::Standardized, TableKind::Trades)
        .expect("glob");
    assert!(trades_glob
        .ends_with("standardized/trades/venue=*/market_type=*/symbol=*/date=*/hour=*/*.parquet"));

    // Direct read_parquet with parameters (no view), exercising positional binds.
    let rows = engine
        .query_rows(
            // DuckDB auto-detects the hive `date=` component as DATE; cast it
            // (and decimals) back to VARCHAR so the test compares exact text.
            "SELECT venue, market_type, symbol, CAST(date AS VARCHAR), hour, native_symbol, \
                    exchange_ts_ns, timestamp_ms, CAST(price AS VARCHAR), \
                    CAST(quantity AS VARCHAR), side, trade_id \
             FROM read_parquet(?, hive_partitioning=true) \
             ORDER BY exchange_ts_ns, trade_id",
            params![trades_glob],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, String>(10)?,
                    row.get::<_, String>(11)?,
                ))
            },
        )
        .expect("trades query");
    assert_eq!(rows.len(), 3);

    let first = &rows[0];
    assert_eq!(first.0, "binance");
    assert_eq!(first.1, "LINEAR_PERPETUAL");
    assert_eq!(first.2, "BTC-USDT");
    assert_eq!(first.3, "2023-11-14");
    assert_eq!(first.4, "22");
    assert_eq!(first.5, "BTCUSDT");
    assert_eq!(first.6, 1_700_000_000_000_000_000);
    assert_eq!(first.7, 1_700_000_000_000);
    assert_eq!(dec(&first.8), dec("42000.50"));
    assert_eq!(dec(&first.9), dec("0.0123"));
    assert_eq!(first.10, "BUY");
    assert_eq!(first.11, "t-1");

    let second = &rows[1];
    assert_eq!(second.2, "BTC-USDT");
    assert_eq!(second.3, "2023-11-15");
    assert_eq!(second.4, "00");
    assert_eq!(dec(&second.8), dec("42100.00"));
    assert_eq!(second.11, "t-2");

    let third = &rows[2];
    assert_eq!(third.0, "hyperliquid");
    assert_eq!(third.2, "BTC-USD");
    assert_eq!(third.3, "2023-11-15");
    assert_eq!(third.5, "BTC");
    assert_eq!(third.11, "hl-1");
}

#[test]
fn time_window_queries_match_ms_column_bounds() {
    let (dir, _store) = seeded_store();
    let engine = DuckDbEngine::in_memory().expect("duckdb");
    let glob = DuckDbEngine::glob(dir.path(), StorageLayer::Standardized, TableKind::Trades)
        .expect("glob");
    engine
        .execute(&format!(
            "CREATE VIEW trades AS SELECT * FROM read_parquet('{glob}', hive_partitioning=true)"
        ))
        .expect("create view");

    let in_window = engine
        .scalar_i64_with_params(
            "SELECT COUNT(*) FROM trades WHERE timestamp_ms >= ? AND timestamp_ms < ?",
            &[1_700_000_000_000, 1_700_000_000_001],
        )
        .expect("count");
    assert_eq!(in_window, 1);
    let ids = engine
        .query_rows(
            "SELECT trade_id FROM trades WHERE timestamp_ms >= ? AND timestamp_ms < ?",
            params![1_700_000_000_000i64, 1_700_000_000_001i64],
            |row| row.get::<_, String>(0),
        )
        .expect("ids");
    assert_eq!(ids, vec!["t-1".to_owned()]);

    let next_day = engine
        .scalar_i64_with_params(
            "SELECT COUNT(*) FROM trades WHERE timestamp_ms >= ? AND timestamp_ms < ?",
            &[1_700_006_400_000, 1_700_006_460_001],
        )
        .expect("count");
    assert_eq!(next_day, 2);
    let next_ids = engine
        .query_rows(
            "SELECT trade_id FROM trades WHERE timestamp_ms >= ? AND timestamp_ms < ? ORDER BY trade_id",
            params![1_700_006_400_000i64, 1_700_006_460_001i64],
            |row| row.get::<_, String>(0),
        )
        .expect("ids");
    assert_eq!(next_ids, vec!["hl-1".to_owned(), "t-2".to_owned()]);

    // String parameters bind through `query_strings_with_params`.
    assert_eq!(
        engine
            .query_strings_with_params(
                "SELECT trade_id FROM trades WHERE venue = ? ORDER BY trade_id",
                &["hyperliquid"],
            )
            .expect("venue param"),
        vec!["hl-1".to_owned()]
    );

    // Parameterless helpers agree.
    assert_eq!(
        engine
            .scalar_i64("SELECT COUNT(*) FROM trades WHERE venue = 'hyperliquid'")
            .expect("scalar"),
        1
    );
    assert_eq!(
        engine
            .query_strings("SELECT DISTINCT symbol FROM trades ORDER BY symbol")
            .expect("symbols"),
        vec!["BTC-USD".to_owned(), "BTC-USDT".to_owned()]
    );
    assert_eq!(
        engine
            .scalar_string("SELECT CAST(MIN(date) AS VARCHAR) FROM trades")
            .expect("min date"),
        "2023-11-14"
    );
}

#[test]
fn snapshot_and_levels_join_like_the_python_interop_test() {
    let (dir, _store) = seeded_store();
    let engine = DuckDbEngine::in_memory().expect("duckdb");
    let snapshots = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::OrderBookSnapshots,
    )
    .expect("glob");
    let levels = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::OrderBookSnapshotLevels,
    )
    .expect("glob");

    let rows = engine
        .query_rows(
            "SELECT CAST(s.sequence AS BIGINT), s.is_snapshot, CAST(s.bid_level_count AS BIGINT), \
                    CAST(s.ask_level_count AS BIGINT), l.side, CAST(l.level_index AS BIGINT), \
                    CAST(l.price AS VARCHAR), CAST(l.quantity AS VARCHAR) \
             FROM read_parquet(?, hive_partitioning=true) AS s \
             JOIN read_parquet(?, hive_partitioning=true) AS l ON s.event_id = l.event_id \
             ORDER BY l.side, l.level_index",
            params![snapshots, levels],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                ))
            },
        )
        .expect("join query");
    assert_eq!(rows.len(), 4);
    for row in &rows {
        assert_eq!(row.0, 100);
        assert!(row.1);
        assert_eq!(row.2, 2);
        assert_eq!(row.3, 2);
    }
    let asks: Vec<_> = rows.iter().filter(|r| r.4 == "ask").collect();
    let bids: Vec<_> = rows.iter().filter(|r| r.4 == "bid").collect();
    assert_eq!(asks.len(), 2);
    assert_eq!(bids.len(), 2);
    assert_eq!(dec(&bids[0].6), dec("42000.00"));
    assert_eq!(dec(&bids[1].6), dec("41999.90"));
    assert_eq!(dec(&asks[0].6), dec("42000.10"));
    assert_eq!(dec(&asks[1].6), dec("42000.20"));
    assert_eq!(dec(&bids[0].7), dec("1.5"));
    assert_eq!(dec(&bids[1].7), dec("2.0"));

    // Delta + levels join.
    let deltas = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::OrderBookDeltas,
    )
    .expect("glob");
    let delta_levels = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::OrderBookDeltaLevels,
    )
    .expect("glob");
    let delta_rows = engine
        .query_rows(
            "SELECT CAST(d.first_update_id AS BIGINT), CAST(d.last_update_id AS BIGINT), \
                    CAST(d.prev_update_id AS BIGINT), d.purge, l.side, CAST(l.price AS VARCHAR), \
                    CAST(l.quantity AS VARCHAR) \
             FROM read_parquet(?, hive_partitioning=true) AS d \
             JOIN read_parquet(?, hive_partitioning=true) AS l ON d.event_id = l.event_id \
             ORDER BY l.side, l.price",
            params![deltas, delta_levels],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .expect("delta join");
    assert_eq!(delta_rows.len(), 2);
    assert_eq!(
        (
            delta_rows[0].0,
            delta_rows[0].1,
            delta_rows[0].2,
            delta_rows[0].3
        ),
        (101, 101, 100, false)
    );
    let ask_row = delta_rows.iter().find(|r| r.4 == "ask").expect("ask row");
    assert_eq!(
        dec(&ask_row.6),
        dec("0"),
        "ask removal delta keeps exact zero"
    );
    let bid_row = delta_rows.iter().find(|r| r.4 == "bid").expect("bid row");
    assert_eq!(dec(&bid_row.6), dec("1.75"));
}

#[test]
fn every_standardized_table_and_raw_layer_are_queryable_with_expected_counts() {
    let (dir, _store) = seeded_store();
    let engine = DuckDbEngine::in_memory().expect("duckdb");

    let expected_counts = [
        (TableKind::OrderBookSnapshots, 1),
        (TableKind::OrderBookSnapshotLevels, 4),
        (TableKind::OrderBookDeltas, 1),
        (TableKind::OrderBookDeltaLevels, 2),
        (TableKind::Trades, 3),
        (TableKind::Funding, 1),
        (TableKind::Candles, 1),
        (TableKind::OpenInterest, 1),
        (TableKind::Liquidations, 1),
        (TableKind::InstrumentMetadata, 1),
        (TableKind::ConnectionState, 2),
        (TableKind::Gaps, 1),
    ];
    for (table, expected) in expected_counts {
        let glob = DuckDbEngine::glob(dir.path(), StorageLayer::Standardized, table).expect("glob");
        let count = engine
            .scalar_i64(&format!(
                "SELECT COUNT(*) FROM read_parquet('{glob}', hive_partitioning=true)"
            ))
            .expect("count");
        assert_eq!(count, expected, "table {}", table.as_str());
    }

    // Scalar columns that Python reads from the same tables.
    let meta_glob = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::InstrumentMetadata,
    )
    .expect("glob");
    let metadata = engine
        .query_rows(
            &format!(
                "SELECT status, CAST(tick_size AS VARCHAR), CAST(lot_size AS VARCHAR), \
                        CAST(contract_size AS VARCHAR), CAST(max_leverage AS VARCHAR), source \
                 FROM read_parquet('{meta_glob}', hive_partitioning=true)"
            ),
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .expect("metadata");
    assert_eq!(metadata.len(), 1);
    assert_eq!(metadata[0].0, "TRADING");
    assert_eq!(dec(&metadata[0].1), dec("0.10"));
    assert_eq!(dec(&metadata[0].2), dec("0.001"));
    assert_eq!(dec(&metadata[0].3), dec("1"));
    assert_eq!(dec(&metadata[0].4), dec("125"));
    assert_eq!(metadata[0].5, "binance_exchange_info");

    // Connection state global row uses the _global hive partition.
    let cs_glob = DuckDbEngine::glob(
        dir.path(),
        StorageLayer::Standardized,
        TableKind::ConnectionState,
    )
    .expect("glob");
    let states = engine
        .query_rows(
            &format!(
                "SELECT scope, state, reason, venue, market_type, symbol \
                 FROM read_parquet('{cs_glob}', hive_partitioning=true) ORDER BY state"
            ),
            [],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            },
        )
        .expect("connection states");
    assert_eq!(states.len(), 2);
    // ORDER BY state: CONNECTED (global) before DEGRADED (per symbol).
    assert_eq!(
        states[0],
        (
            "global".to_owned(),
            "CONNECTED".to_owned(),
            None,
            "_global".to_owned(),
            "_none".to_owned(),
            "_global".to_owned(),
        )
    );
    assert_eq!(
        states[1],
        (
            "symbol".to_owned(),
            "DEGRADED".to_owned(),
            Some("heartbeat delayed".to_owned()),
            "binance".to_owned(),
            "LINEAR_PERPETUAL".to_owned(),
            "BTC-USDT".to_owned(),
        )
    );

    // Raw layer: 13 rows, 10 kinds, 13 distinct event ids.
    let raw_glob = DuckDbEngine::glob(dir.path(), StorageLayer::Raw, TableKind::Raw).expect("glob");
    assert_eq!(
        engine
            .scalar_i64(&format!(
                "SELECT COUNT(*) FROM read_parquet('{raw_glob}', hive_partitioning=true)"
            ))
            .expect("raw count"),
        13
    );
    assert_eq!(
        engine
            .scalar_i64(&format!(
                "SELECT COUNT(DISTINCT event_id) FROM read_parquet('{raw_glob}', hive_partitioning=true)"
            ))
            .expect("distinct raw"),
        13
    );
    let kinds = engine
        .query_rows(
            &format!(
                "SELECT kind, COUNT(*) FROM read_parquet('{raw_glob}', hive_partitioning=true) \
                 GROUP BY kind ORDER BY kind"
            ),
            [],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)),
        )
        .expect("kinds");
    let expected_kinds = [
        ("CANDLE", 1),
        ("CONNECTION_STATE", 2),
        ("FUNDING_EVENT", 1),
        ("GAP", 1),
        ("INSTRUMENT_METADATA", 1),
        ("LIQUIDATION", 1),
        ("OPEN_INTEREST", 1),
        ("ORDER_BOOK_DELTA", 1),
        ("ORDER_BOOK_SNAPSHOT", 1),
        ("TRADE_TICK", 3),
    ];
    let expected_kinds: Vec<(String, i64)> = expected_kinds
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
    assert_eq!(kinds, expected_kinds);

    // The raw envelope JSON stays a lossless EventEnvelope representation.
    let payloads = engine
        .query_strings(&format!(
            "SELECT envelope_json FROM read_parquet('{raw_glob}', hive_partitioning=true) \
             WHERE kind = 'TRADE_TICK' ORDER BY envelope_json"
        ))
        .expect("raw payloads");
    assert_eq!(payloads.len(), 3);
    let mut decoded: Vec<quant_events::EventEnvelope> = payloads
        .iter()
        .map(|payload| serde_json::from_str(payload).expect("decode raw envelope"))
        .collect();
    for envelope in &decoded {
        envelope.validate().expect("validate raw");
    }
    decoded.sort_by_key(|envelope| envelope.sequence);
    assert_eq!(
        decoded.iter().map(|e| e.sequence).collect::<Vec<_>>(),
        vec![1, 11, 12]
    );
    match &decoded[0].payload {
        quant_events::MarketEvent::TradeTick(trade) => {
            assert_eq!(trade.price.to_string(), "42000.50");
            assert_eq!(trade.side, quant_events::TickSide::Buy);
            assert_eq!(trade.trade_id, "t-1");
        }
        other => panic!("unexpected payload {other:?}"),
    }
    // Trades table: 3 rows, 3 distinct event ids.
    let trades_glob = DuckDbEngine::glob(dir.path(), StorageLayer::Standardized, TableKind::Trades)
        .expect("glob");
    assert_eq!(
        engine
            .scalar_i64(&format!(
                "SELECT COUNT(DISTINCT event_id) FROM read_parquet('{trades_glob}', hive_partitioning=true)"
            ))
            .expect("distinct trades"),
        3
    );
}

#[test]
fn file_backed_engine_glob_validation_and_error_paths() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db_path = dir.path().join("queries.duckdb");
    {
        let engine = DuckDbEngine::open(&db_path).expect("open file db");
        assert_eq!(engine.scalar_i64("SELECT 40 + 2").expect("math"), 42);
        engine
            .execute("CREATE TABLE notes (id INTEGER, body VARCHAR)")
            .expect("create table");
        engine
            .execute("INSERT INTO notes VALUES (1, 'hello')")
            .expect("insert");
        assert_eq!(
            engine
                .query_strings("SELECT body FROM notes")
                .expect("select"),
            vec!["hello".to_owned()]
        );
    }
    let reopened = DuckDbEngine::open(&db_path).expect("reopen");
    assert_eq!(
        reopened
            .scalar_i64("SELECT COUNT(*) FROM notes")
            .expect("count"),
        1
    );

    // Query helpers validate degenerate SQL results.
    let engine = DuckDbEngine::in_memory().expect("memory");
    assert!(matches!(
        engine.scalar_i64("SELECT 1 WHERE FALSE"),
        Err(StorageError::InvalidQuery(_))
    ));
    assert!(engine
        .query_strings("SELECT * FROM does_not_exist")
        .is_err());
    assert!(matches!(
        engine.scalar_i64("SELEC broken"),
        Err(StorageError::DuckDb(_))
    ));

    // glob rejects tables that do not belong to the requested layer.
    let root = tempfile::tempdir().expect("root");
    assert!(matches!(
        DuckDbEngine::glob(root.path(), StorageLayer::Standardized, TableKind::Raw),
        Err(StorageError::InvalidQuery(_))
    ));
    assert!(matches!(
        DuckDbEngine::glob(root.path(), StorageLayer::Raw, TableKind::Trades),
        Err(StorageError::InvalidQuery(_))
    ));
    let raw_glob = DuckDbEngine::glob(root.path(), StorageLayer::Raw, TableKind::Raw).expect("raw");
    assert!(raw_glob.starts_with('/'), "glob is absolute: {raw_glob}");
    assert!(raw_glob.contains("/raw/venue=*/market_type=*/symbol=*/date=*/hour=*/*.parquet"));

    // Querying an empty root fails at the DuckDB layer (no files matched).
    let err = engine
        .scalar_i64(&format!(
            "SELECT COUNT(*) FROM read_parquet('{raw_glob}', hive_partitioning=true)"
        ))
        .expect_err("no files yet");
    assert!(matches!(err, StorageError::DuckDb(_)), "unexpected: {err}");
}
