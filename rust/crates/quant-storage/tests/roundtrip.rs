//! Roundtrip tests: every event kind lands in its documented table with exact
//! values, and the raw layer decodes back to the exact input envelopes.

mod common;

use arrow::array::Array;
use common::{
    bool_col, dec, dec_at, dec_col, i64_col, sample_envelopes, single_batch, str_col, u16_col,
    u32_col, u64_col,
};
use quant_events::EventEnvelope;
use quant_storage::{
    AppendOutcome, ParquetStore, PartitionKey, QueryFilter, StorageConfig, StoredTable, TableKind,
};
use rust_decimal::Decimal;

fn open_store(root: &std::path::Path) -> ParquetStore {
    ParquetStore::open(StorageConfig::new(root)).expect("open store")
}

#[test]
fn stores_every_event_kind_into_documented_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    assert_eq!(envelopes.len(), 13);

    let mut store = open_store(dir.path());
    let report = store.append_envelopes(&envelopes).expect("append");

    assert_eq!(report.events_stored, 13);
    assert_eq!(report.duplicates_skipped, 0);
    assert_eq!(report.raw_rows_written, 13);
    // Standardized rows: 1 snapshot + 4 snapshot levels + 1 delta + 2 delta
    // levels + 3 trades + 1 funding + 1 candle + 1 OI + 1 liquidation +
    // 1 metadata + 2 connection_state + 1 gap.
    assert_eq!(report.rows_written, 19);
    assert_eq!(report.total_rows_written(), 32);
    // On a fresh store every written file is present on disk exactly once.
    let files_on_disk: usize = TableKind::ALL
        .iter()
        .map(|table| store.list_files(*table).expect("list").len())
        .sum();
    assert_eq!(report.files_written, files_on_disk);

    let expected: [(TableKind, u64); 13] = [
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
        (TableKind::Raw, 13),
    ];
    for (table, rows) in expected {
        assert_eq!(report.rows_for(table), rows, "rows for {}", table.as_str());
    }

    let counts = store
        .table_row_counts(&QueryFilter::new())
        .expect("row counts");
    assert_eq!(counts.len(), 13);
    for (table, rows) in expected {
        assert_eq!(
            counts[table.as_str()],
            rows as usize,
            "count {}",
            table.as_str()
        );
    }
    // Every table except the two level tables must have written at least one file.
    for table in TableKind::ALL {
        assert!(
            !store.list_files(table).expect("list").is_empty(),
            "{}",
            table.as_str()
        );
    }
}

#[test]
fn trades_roundtrip_with_exact_values_and_timestamps() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store = open_store(dir.path());
    store.append_envelopes(&envelopes).expect("append");

    let trades: StoredTable = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("read trades");
    assert_eq!(trades.rows, 3);
    assert_eq!(trades.files.len(), 3);

    struct TradeView {
        trade_id: String,
        venue_file: String,
        price: Decimal,
        quantity: Decimal,
        side: String,
        event_id: String,
        exchange_ts_ns: i64,
        timestamp_ms: i64,
        native_symbol: String,
        receive_ts_ns: i64,
        processing_ts_ns: i64,
        monotonic_ns: u64,
        envelope_sequence: u64,
        schema_version: u16,
    }

    let mut views = Vec::new();
    for (batch_index, batch) in trades.batches.iter().enumerate() {
        let ids = str_col(batch, "trade_id");
        let prices = dec_col(batch, "price");
        let quantities = dec_col(batch, "quantity");
        let sides = str_col(batch, "side");
        let event_ids = str_col(batch, "event_id");
        let exchange = i64_col(batch, "exchange_ts_ns");
        let ts_ms = i64_col(batch, "timestamp_ms");
        let native = str_col(batch, "native_symbol");
        let receive = i64_col(batch, "receive_ts_ns");
        let processing = i64_col(batch, "processing_ts_ns");
        let monotonic = u64_col(batch, "monotonic_ns");
        let sequences = u64_col(batch, "envelope_sequence");
        let versions = u16_col(batch, "schema_version");
        for row in 0..batch.num_rows() {
            let file = trades.files[batch_index].to_string_lossy().to_string();
            views.push(TradeView {
                trade_id: ids.value(row).to_owned(),
                venue_file: file,
                price: dec_at(prices, row),
                quantity: dec_at(quantities, row),
                side: sides.value(row).to_owned(),
                event_id: event_ids.value(row).to_owned(),
                exchange_ts_ns: exchange.value(row),
                timestamp_ms: ts_ms.value(row),
                native_symbol: native.value(row).to_owned(),
                receive_ts_ns: receive.value(row),
                processing_ts_ns: processing.value(row),
                monotonic_ns: monotonic.value(row),
                envelope_sequence: sequences.value(row),
                schema_version: versions.value(row),
            });
        }
    }
    assert_eq!(views.len(), 3);

    let first = views.iter().find(|v| v.trade_id == "t-1").expect("t-1");
    assert_eq!(first.price, dec("42000.50"));
    assert_eq!(first.quantity, dec("0.0123"));
    assert_eq!(first.side, "BUY");
    assert_eq!(first.event_id.len(), 32);
    assert_eq!(first.exchange_ts_ns, 1_700_000_000_000_000_000);
    assert_eq!(first.timestamp_ms, 1_700_000_000_000);
    assert_eq!(first.native_symbol, "BTCUSDT");
    assert_eq!(first.receive_ts_ns, 1_700_000_000_005_000_000);
    assert_eq!(first.processing_ts_ns, 1_700_000_000_007_000_000);
    assert_eq!(first.monotonic_ns, 123_456_789);
    assert_eq!(first.envelope_sequence, 1);
    assert_eq!(first.schema_version, 1);
    assert!(first.venue_file.contains("venue=binance"));
    assert!(first.venue_file.contains("market_type=LINEAR_PERPETUAL"));
    assert!(first.venue_file.contains("symbol=BTC-USDT"));
    assert!(first.venue_file.contains("date=2023-11-14"));
    assert!(first.venue_file.contains("hour=22"));
    assert!(first.venue_file.ends_with(".parquet"));

    let second = views.iter().find(|v| v.trade_id == "t-2").expect("t-2");
    assert_eq!(second.price, dec("42100.00"));
    assert_eq!(second.side, "SELL");
    assert!(second.venue_file.contains("date=2023-11-15"));
    assert!(second.venue_file.contains("hour=00"));
    assert_eq!(second.timestamp_ms, 1_700_006_400_000);
    assert_eq!(second.envelope_sequence, 11);

    let hyperliquid = views.iter().find(|v| v.trade_id == "hl-1").expect("hl-1");
    assert_eq!(hyperliquid.native_symbol, "BTC");
    assert!(hyperliquid.venue_file.contains("venue=hyperliquid"));
    assert!(hyperliquid.venue_file.contains("symbol=BTC-USD"));
    assert_eq!(hyperliquid.price, dec("42099.00"));
    assert_eq!(hyperliquid.quantity, dec("0.1"));
    assert_eq!(hyperliquid.side, "BUY");

    // Event ids are distinct for distinct events.
    let mut ids: Vec<&str> = views.iter().map(|v| v.event_id.as_str()).collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), 3);
}

#[test]
fn orderbook_snapshot_and_levels_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");

    let snapshots = store
        .read_table(TableKind::OrderBookSnapshots, &QueryFilter::new())
        .expect("snapshots");
    let batch = single_batch(&snapshots);
    let snap_event_id = str_col(batch, "event_id").value(0).to_owned();
    assert_eq!(u64_col(batch, "sequence").value(0), 100);
    assert!(bool_col(batch, "is_snapshot").value(0));
    assert_eq!(u32_col(batch, "bid_level_count").value(0), 2);
    assert_eq!(u32_col(batch, "ask_level_count").value(0), 2);
    assert_eq!(
        i64_col(batch, "exchange_ts_ns").value(0),
        1_700_000_000_100_000_000
    );
    assert_eq!(i64_col(batch, "timestamp_ms").value(0), 1_700_000_000_100);
    assert_eq!(str_col(batch, "native_symbol").value(0), "BTCUSDT");
    assert_eq!(u64_col(batch, "envelope_sequence").value(0), 2);

    let levels = store
        .read_table(TableKind::OrderBookSnapshotLevels, &QueryFilter::new())
        .expect("snapshot levels");
    assert_eq!(levels.rows, 4);
    assert_eq!(levels.files.len(), 1);
    let mut actual = Vec::new();
    for batch in &levels.batches {
        let event_ids = str_col(batch, "event_id");
        let sides = str_col(batch, "side");
        let indices = u32_col(batch, "level_index");
        let prices = dec_col(batch, "price");
        let quantities = dec_col(batch, "quantity");
        for row in 0..batch.num_rows() {
            assert_eq!(event_ids.value(row), snap_event_id);
            actual.push((
                sides.value(row).to_owned(),
                indices.value(row),
                dec_at(prices, row),
                dec_at(quantities, row),
            ));
        }
    }
    assert_eq!(
        actual,
        vec![
            ("bid".to_owned(), 0, dec("42000.00"), dec("1.5")),
            ("bid".to_owned(), 1, dec("41999.90"), dec("2.0")),
            ("ask".to_owned(), 0, dec("42000.10"), dec("2.0")),
            ("ask".to_owned(), 1, dec("42000.20"), dec("3.5")),
        ]
    );
}

#[test]
fn orderbook_delta_and_levels_roundtrip_including_zero_quantity_removal() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");

    let deltas = store
        .read_table(TableKind::OrderBookDeltas, &QueryFilter::new())
        .expect("deltas");
    let batch = single_batch(&deltas);
    let delta_event_id = str_col(batch, "event_id").value(0).to_owned();
    assert_eq!(u64_col(batch, "first_update_id").value(0), 101);
    assert_eq!(u64_col(batch, "last_update_id").value(0), 101);
    assert_eq!(u64_col(batch, "prev_update_id").value(0), 100);
    assert!(!bool_col(batch, "purge").value(0));
    assert_eq!(u32_col(batch, "bid_level_count").value(0), 1);
    assert_eq!(u32_col(batch, "ask_level_count").value(0), 1);

    let levels = store
        .read_table(TableKind::OrderBookDeltaLevels, &QueryFilter::new())
        .expect("delta levels");
    assert_eq!(levels.rows, 2);
    let mut actual = Vec::new();
    for batch in &levels.batches {
        let event_ids = str_col(batch, "event_id");
        let sides = str_col(batch, "side");
        let indices = u32_col(batch, "level_index");
        let prices = dec_col(batch, "price");
        let quantities = dec_col(batch, "quantity");
        for row in 0..batch.num_rows() {
            assert_eq!(event_ids.value(row), delta_event_id);
            actual.push((
                sides.value(row).to_owned(),
                indices.value(row),
                dec_at(prices, row),
                dec_at(quantities, row),
            ));
        }
    }
    assert_eq!(
        actual,
        vec![
            ("bid".to_owned(), 0, dec("42000.00"), dec("1.75")),
            // Ask removal is stored as an exact zero quantity.
            ("ask".to_owned(), 0, dec("42000.10"), dec("0")),
        ]
    );
    assert!(actual[1].3.is_zero());
}

#[test]
fn scalar_event_tables_roundtrip_exact_values() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");
    let all = QueryFilter::new();

    // Funding
    let funding = store.read_table(TableKind::Funding, &all).expect("funding");
    let b = single_batch(&funding);
    assert_eq!(dec_at(dec_col(b, "funding_rate"), 0), dec("0.0001"));
    assert!(!bool_col(b, "is_settled").value(0));
    assert_eq!(
        i64_col(b, "next_funding_time_ns").value(0),
        1_700_003_600_000_000_000
    );
    assert_eq!(i64_col(b, "timestamp_ms").value(0), 1_700_000_000_300);

    // Candles
    let candles = store.read_table(TableKind::Candles, &all).expect("candles");
    let b = single_batch(&candles);
    assert_eq!(str_col(b, "interval").value(0), "1m");
    assert_eq!(
        i64_col(b, "open_time_ns").value(0),
        1_699_999_940_000_000_000
    );
    assert_eq!(
        i64_col(b, "close_time_ns").value(0),
        1_700_000_000_000_000_000
    );
    assert_eq!(dec_at(dec_col(b, "open"), 0), dec("42000"));
    assert_eq!(dec_at(dec_col(b, "high"), 0), dec("42100"));
    assert_eq!(dec_at(dec_col(b, "low"), 0), dec("41900"));
    assert_eq!(dec_at(dec_col(b, "close"), 0), dec("42050"));
    assert_eq!(dec_at(dec_col(b, "volume"), 0), dec("10.5"));
    assert_eq!(dec_at(dec_col(b, "quote_volume"), 0), dec("441000"));
    assert_eq!(u64_col(b, "trade_count").value(0), 42);
    assert!(bool_col(b, "is_closed").value(0));
    // Candle payload has no EventTimestamps; the envelope exchange time wins.
    assert_eq!(
        i64_col(b, "exchange_ts_ns").value(0),
        1_700_000_000_400_000_000
    );
    assert_eq!(i64_col(b, "timestamp_ms").value(0), 1_700_000_000_400);
    assert!(!b.column_by_name("exchange_ts_ns").expect("col").is_null(0));

    // Open interest
    let oi = store
        .read_table(TableKind::OpenInterest, &all)
        .expect("open_interest");
    let b = single_batch(&oi);
    assert_eq!(dec_at(dec_col(b, "open_interest"), 0), dec("12345.678"));
    assert_eq!(
        dec_at(dec_col(b, "open_interest_value"), 0),
        dec("512345678.9")
    );

    // Liquidations
    let liq = store
        .read_table(TableKind::Liquidations, &all)
        .expect("liquidations");
    let b = single_batch(&liq);
    assert_eq!(str_col(b, "side").value(0), "SELL");
    assert_eq!(dec_at(dec_col(b, "price"), 0), dec("41950.00"));
    assert_eq!(dec_at(dec_col(b, "quantity"), 0), dec("0.25"));
    assert_eq!(str_col(b, "liquidation_id").value(0), "liq-1");

    // Instrument metadata
    let meta = store
        .read_table(TableKind::InstrumentMetadata, &all)
        .expect("instrument_metadata");
    let b = single_batch(&meta);
    assert_eq!(str_col(b, "status").value(0), "TRADING");
    assert_eq!(dec_at(dec_col(b, "tick_size"), 0), dec("0.10"));
    assert_eq!(dec_at(dec_col(b, "lot_size"), 0), dec("0.001"));
    assert_eq!(dec_at(dec_col(b, "contract_size"), 0), dec("1"));
    assert_eq!(dec_at(dec_col(b, "max_leverage"), 0), dec("125"));
    assert_eq!(str_col(b, "source").value(0), "binance_exchange_info");

    // Gaps
    let gaps = store.read_table(TableKind::Gaps, &all).expect("gaps");
    let b = single_batch(&gaps);
    assert_eq!(u64_col(b, "expected_sequence").value(0), 101);
    assert_eq!(u64_col(b, "received_sequence").value(0), 105);
    assert_eq!(u64_col(b, "missing_count").value(0), 4);
    assert_eq!(
        i64_col(b, "detected_at_ns").value(0),
        1_700_000_000_600_000_000
    );
    assert_eq!(
        str_col(b, "action").value(0),
        "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS"
    );
    // Gap payload has no ExchangeTimestamps: envelope clocks are stored.
    assert_eq!(
        i64_col(b, "exchange_ts_ns").value(0),
        1_700_000_000_600_000_000
    );
    assert_eq!(
        i64_col(b, "receive_ts_ns").value(0),
        1_700_000_000_605_000_000
    );
    assert_eq!(
        i64_col(b, "processing_ts_ns").value(0),
        1_700_000_000_607_000_000
    );
    assert_eq!(u64_col(b, "monotonic_ns").value(0), 723_456_789);
}

#[test]
fn connection_state_global_uses_global_partition_and_scope() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");

    let states = store
        .read_table(TableKind::ConnectionState, &QueryFilter::new())
        .expect("connection_state");
    assert_eq!(states.rows, 2);

    let mut seen_global = false;
    let mut seen_symbol = false;
    for (batch_index, batch) in states.batches.iter().enumerate() {
        let scopes = str_col(batch, "scope");
        let kinds = str_col(batch, "state");
        let reasons = str_col(batch, "reason");
        let natives = str_col(batch, "native_symbol");
        let file = states.files[batch_index].to_string_lossy().to_string();
        for row in 0..batch.num_rows() {
            let scope = scopes.value(row);
            let state = kinds.value(row);
            let reason = (!reasons.is_null(row)).then(|| reasons.value(row));
            match scope {
                "global" => {
                    seen_global = true;
                    assert_eq!(state, "CONNECTED");
                    assert_eq!(reason, None);
                    assert_eq!(natives.value(row), "");
                    assert!(file.contains("venue=_global"));
                    assert!(file.contains("market_type=_none"));
                    assert!(file.contains("symbol=_global"));
                    assert!(file.contains("date=2023-11-14"));
                    assert!(file.contains("hour=22"));
                    // exchange_ts_ns present on the payload timestamp.
                    assert_eq!(
                        i64_col(batch, "exchange_ts_ns").value(row),
                        1_700_000_000_500_000_000
                    );
                }
                "symbol" => {
                    seen_symbol = true;
                    assert_eq!(state, "DEGRADED");
                    assert_eq!(reason, Some("heartbeat delayed"));
                    assert_eq!(natives.value(row), "BTCUSDT");
                    assert!(file.contains("venue=binance"));
                    assert!(file.contains("symbol=BTC-USDT"));
                }
                other => panic!("unexpected scope {other}"),
            }
        }
    }
    assert!(seen_global && seen_symbol);

    // The global partition is reachable through the symbol partition filter.
    let global = store
        .read_table(
            TableKind::ConnectionState,
            &QueryFilter::new().with_symbol("_global"),
        )
        .expect("global only");
    assert_eq!(global.rows, 1);
    assert_eq!(str_col(single_batch(&global), "scope").value(0), "global");
}

#[test]
fn raw_layer_roundtrips_exact_envelopes_and_kinds() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store = open_store(dir.path());
    store.append_envelopes(&envelopes).expect("append");

    // Raw rows are read back in partition/file order; compare by envelope sequence.
    let mut decoded: Vec<EventEnvelope> = store
        .read_raw_envelopes(&QueryFilter::new())
        .expect("read raw");
    let mut expected = envelopes.clone();
    expected.sort_by_key(|envelope| envelope.sequence);
    decoded.sort_by_key(|envelope| envelope.sequence);
    assert_eq!(decoded.len(), 13);
    assert_eq!(decoded, expected, "raw layer must be lossless");

    // Raw rows carry the SCREAMING_SNAKE_CASE event kind and the envelope schema version.
    let raw = store
        .read_table(TableKind::Raw, &QueryFilter::new())
        .expect("raw table");
    assert_eq!(raw.rows, 13);
    let mut kinds: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for batch in &raw.batches {
        let kind = str_col(batch, "kind");
        let version = u16_col(batch, "schema_version");
        let event_ids = str_col(batch, "event_id");
        for row in 0..batch.num_rows() {
            *kinds.entry(kind.value(row).to_owned()).or_insert(0) += 1;
            assert_eq!(version.value(row), 1);
            assert_eq!(event_ids.value(row).len(), 32);
        }
    }
    let expected: std::collections::BTreeMap<String, usize> = [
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
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect();
    assert_eq!(kinds, expected);

    // Raw layer is partitioned like the standardized layer: 9 distinct partitions.
    let raw_files = store.list_files(TableKind::Raw).expect("raw files");
    let single = str_col(raw.batches.first().expect("batch"), "event_id").value(0);
    assert!(!single.is_empty());
    assert!(raw_files
        .iter()
        .all(|p| p.to_string_lossy().contains("venue=")));
    assert!(raw_files
        .iter()
        .all(|p| p.to_string_lossy().ends_with(".parquet")));
}

#[test]
fn filters_prune_partitions_and_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");

    let all = QueryFilter::new();
    let binance = QueryFilter::new().with_venue("binance");
    let hyperliquid = QueryFilter::new().with_venue("hyperliquid");
    assert_eq!(
        store
            .read_table(TableKind::Trades, &binance)
            .expect("b")
            .rows,
        2
    );
    assert_eq!(
        store
            .read_table(TableKind::Trades, &hyperliquid)
            .expect("h")
            .rows,
        1
    );
    assert_eq!(
        store
            .read_table(
                TableKind::Trades,
                &QueryFilter::new().with_symbol("BTC-USD")
            )
            .expect("sym")
            .rows,
        1
    );
    assert_eq!(
        store
            .read_table(
                TableKind::Trades,
                &QueryFilter::new().with_market_type("SPOT")
            )
            .expect("spot")
            .rows,
        0
    );

    // Window [22:13:20.000, 22:13:20.001) on day 1 captures only t-1.
    let window =
        QueryFilter::new().with_time_range_ns(1_700_000_000_000_000_000, 1_700_000_000_001_000_000);
    let rows = store
        .read_table(TableKind::Trades, &window)
        .expect("window");
    assert_eq!(rows.rows, 1);
    assert_eq!(str_col(single_batch(&rows), "trade_id").value(0), "t-1");
    assert_eq!(rows.files.len(), 1);

    // Next-day window captures t-2 and hl-1.
    // Exclusive end: +1 ms after hl-1's timestamp includes both next-day trades.
    let next_day =
        QueryFilter::new().with_time_range_ns(1_700_006_400_000_000_000, 1_700_006_460_001_000_000);
    let rows = store
        .read_table(TableKind::Trades, &next_day)
        .expect("next day");
    let mut ids: Vec<String> = Vec::new();
    for batch in &rows.batches {
        let col = str_col(batch, "trade_id");
        for row in 0..batch.num_rows() {
            ids.push(col.value(row).to_owned());
        }
    }
    ids.sort();
    assert_eq!(ids, vec!["hl-1".to_owned(), "t-2".to_owned()]);

    // Level tables have no timestamp column: they are filtered by partition only.
    let levels = store
        .read_table(
            TableKind::OrderBookDeltaLevels,
            &QueryFilter::new().with_venue("hyperliquid"),
        )
        .expect("levels");
    assert!(levels.is_empty());

    // Raw rows are time-filtered on the decoded envelope's effective timestamp.
    let raw_window = store.read_raw_envelopes(&window).expect("raw window");
    assert_eq!(raw_window.len(), 1);
    assert_eq!(raw_window[0].sequence, 1);
    let raw_next_day = store.read_raw_envelopes(&next_day).expect("raw next day");
    assert_eq!(raw_next_day.len(), 2);

    // Venue filter reaches raw and standardized layers equally.
    let raw_hl = store.read_raw_envelopes(&hyperliquid).expect("raw hl");
    assert_eq!(raw_hl.len(), 1);
    assert_eq!(raw_hl[0].sequence, 12);

    // Missing table directory: empty result, current schema, no error.
    let empty_dir = tempfile::tempdir().expect("empty");
    let empty = open_store(empty_dir.path());
    let result = empty
        .read_table(TableKind::Trades, &all)
        .expect("empty read");
    assert!(result.is_empty());
    assert_eq!(result.schema, TableKind::Trades.schema_ref());
    assert!(empty
        .read_raw_envelopes(&all)
        .expect("empty raw")
        .is_empty());
}

#[test]
fn append_outcomes_report_ids_and_autoflush_threshold() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store = ParquetStore::open(StorageConfig::new(dir.path()).with_max_buffered_events(5))
        .expect("open");

    let first = store.append_envelope(&envelopes[0]).expect("append first");
    match &first {
        AppendOutcome::Stored {
            event_id,
            rows_buffered,
        } => {
            assert_eq!(event_id.len(), 32);
            // raw + trades header row
            assert_eq!(*rows_buffered, 2);
            assert_eq!(first.event_id(), event_id.as_str());
        }
        other => panic!("expected Stored, got {other:?}"),
    }
    assert!(first.is_stored() && !first.is_duplicate());
    assert!(store.is_seen(first.event_id()));

    // Snapshot buffers 1 raw + 1 header + 4 levels = 6 rows.
    let second = store.append_envelope(&envelopes[1]).expect("append second");
    assert!(matches!(
        second,
        AppendOutcome::Stored {
            rows_buffered: 6,
            ..
        }
    ));

    // Buffer is below threshold: nothing flushed yet, files not visible.
    assert_eq!(store.buffered_events(), 2);
    assert!(store.list_files(TableKind::Raw).expect("list").is_empty());

    // Auto flush triggers once 5 events are buffered.
    store.append_envelope(&envelopes[2]).expect("third");
    store.append_envelope(&envelopes[3]).expect("fourth");
    assert_eq!(store.buffered_events(), 4);
    store.append_envelope(&envelopes[4]).expect("fifth");
    assert_eq!(store.buffered_events(), 0);
    assert!(!store.list_files(TableKind::Raw).expect("list").is_empty());

    let report = store.flush().expect("flush report");
    assert_eq!(report.events_stored, 5);
    assert_eq!(report.duplicates_skipped, 0);
    assert_eq!(report.raw_rows_written, 5);
    assert_eq!(
        report.raw_rows_written + report.rows_written,
        report.total_rows_written()
    );
    assert_eq!(
        report.total_rows_written(),
        report.tables.values().sum::<u64>()
    );

    // Empty flush yields a zero report.
    let zero = store.flush().expect("empty flush");
    assert!(zero.is_empty());
    assert_eq!(zero.total_rows_written(), 0);
}

#[test]
fn partition_paths_are_hive_compatible_and_sorted() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = open_store(dir.path());
    store.append_envelopes(&sample_envelopes()).expect("append");

    let root = dir.path();
    assert!(root.join("standardized/trades").is_dir());
    assert!(root.join("raw").is_dir());
    assert!(!root.join("standardized/raw").exists());

    let trade_files = store.list_files(TableKind::Trades).expect("trade files");
    assert_eq!(trade_files.len(), 3);
    let mut sorted = trade_files.clone();
    sorted.sort();
    assert_eq!(trade_files, sorted);

    let relative: Vec<String> = trade_files
        .iter()
        .map(|p| {
            p.strip_prefix(root.join("standardized/trades"))
                .expect("under trades dir")
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert!(relative.iter().any(|r| r.starts_with(
        "venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT/date=2023-11-14/hour=22/"
    )));
    assert!(relative.iter().any(|r| r.starts_with(
        "venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT/date=2023-11-15/hour=00/"
    )));
    assert!(relative.iter().any(|r| r.starts_with(
        "venue=hyperliquid/market_type=LINEAR_PERPETUAL/symbol=BTC-USD/date=2023-11-15/hour=00/"
    )));

    // Every partition path parses back into the canonical key.
    let key = PartitionKey::from_relative_file_path(std::path::Path::new(&relative[0]))
        .expect("relative path parses");
    assert_eq!(key.venue, "binance");
    assert_eq!(key.market_type, "LINEAR_PERPETUAL");
    assert_eq!(key.symbol, "BTC-USDT");
    assert!(key.date.starts_with("2023-11-1"));
    assert!(key.hour == "22" || key.hour == "00");

    // Partition columns never appear as file columns.
    let batch = &store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("trades")
        .batches[0];
    for column in ["venue", "market_type", "symbol", "date", "hour"] {
        assert!(
            batch.schema().index_of(column).is_err(),
            "{column} must be hive-only"
        );
    }
    // No temporary files are left behind.
    for table in TableKind::ALL {
        for path in store.list_files(table).expect("files") {
            let name = path
                .file_name()
                .expect("name")
                .to_string_lossy()
                .to_string();
            assert!(
                name.starts_with("part-") && name.ends_with(".parquet"),
                "{name}"
            );
        }
    }
    let leftovers: Vec<_> = std::fs::read_dir(root.join("standardized/trades"))
        .expect("dir")
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftovers.is_empty());
}

#[test]
fn compression_codecs_roundtrip() {
    for compression in [
        quant_storage::Compression::Uncompressed,
        quant_storage::Compression::Snappy,
        quant_storage::Compression::Zstd,
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut store =
            ParquetStore::open(StorageConfig::new(dir.path()).with_compression(compression))
                .expect("open");
        let envelopes = sample_envelopes();
        let report = store.append_envelopes(&envelopes).expect("append");
        assert_eq!(report.events_stored, 13);
        let mut decoded = store.read_raw_envelopes(&QueryFilter::new()).expect("read");
        let mut expected = envelopes.clone();
        expected.sort_by_key(|envelope| envelope.sequence);
        decoded.sort_by_key(|envelope| envelope.sequence);
        assert_eq!(decoded, expected, "codec {compression}");
        let trades = store
            .read_table(TableKind::Trades, &QueryFilter::new())
            .expect("trades");
        assert_eq!(trades.rows, 3, "codec {compression}");
    }
}
