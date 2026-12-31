//! API-surface and edge-case tests: config validation, table-name aliases,
//! nullable columns, empty order books, raw-disabled mode, nested roots.

mod common;

use arrow::array::Array;
use common::{bool_col, dec_at, dec_col, str_col, u16_col, u32_col, u64_col};
use quant_core::{InstrumentId, MarketType, TimestampNs, VenueId};
use quant_events::{
    Candle, EventEnvelope, EventTimestamps, FundingEvent, InstrumentMetadataEvent,
    LiquidationEvent, MarketEvent, OpenInterestEvent, OrderBookDelta, OrderBookSnapshot, Price,
    Quantity, TradeTick,
};
use quant_storage::{
    AppendOutcome, Compression, ParquetStore, QueryFilter, StorageConfig, StorageError, TableKind,
};

fn instrument() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::Spot,
        "BTCUSDT",
    )
    .expect("instrument")
}

fn ts(ms: i64) -> EventTimestamps {
    let ns = ms * 1_000_000;
    EventTimestamps::new(
        Some(TimestampNs::from_epoch_ns(i128::from(ns))),
        TimestampNs::from_epoch_ns(i128::from(ns) + 5_000),
        TimestampNs::from_epoch_ns(i128::from(ns) + 7_000),
        42,
    )
}

fn wrap(sequence: u64, timestamps: EventTimestamps, payload: MarketEvent) -> EventEnvelope {
    EventEnvelope::new(sequence, timestamps, payload).expect("valid envelope")
}

fn price(text: &str) -> Price {
    Price::from_str_exact(text).expect("price")
}

fn qty(text: &str) -> Quantity {
    Quantity::from_str_exact(text).expect("quantity")
}

#[test]
fn config_validation_and_constructors() {
    // Empty root and zero buffer threshold are rejected at open().
    let err = ParquetStore::open(StorageConfig::new("")).expect_err("empty root");
    assert!(
        matches!(err, StorageError::InvalidConfig(_)),
        "unexpected: {err}"
    );
    let dir = tempfile::tempdir().expect("tempdir");
    let err = ParquetStore::open(StorageConfig::new(dir.path()).with_max_buffered_events(0))
        .expect_err("zero buffer");
    assert!(
        matches!(err, StorageError::InvalidConfig(_)),
        "unexpected: {err}"
    );

    // Defaults documented in the design.
    let config = StorageConfig::new(dir.path());
    assert_eq!(config.compression, Compression::Snappy);
    assert!(config.dedup);
    assert!(config.raw_enabled);
    assert_eq!(config.max_buffered_events, 1024);
    assert_eq!(Compression::default(), Compression::Snappy);

    // Compression names round-trip; aliases accepted; unknown rejected.
    for (text, expected) in [
        ("snappy", Compression::Snappy),
        ("ZSTD", Compression::Zstd),
        ("uncompressed", Compression::Uncompressed),
        ("none", Compression::Uncompressed),
    ] {
        assert_eq!(text.parse::<Compression>().expect("parse"), expected);
        assert_eq!(expected.to_string(), expected.as_str());
    }
    assert!("lz4".parse::<Compression>().is_err());

    // Nested root that does not exist yet is created by open()/flush.
    let nested = dir.path().join("deep/nested/store");
    let mut store = ParquetStore::open(
        StorageConfig::new(&nested)
            .with_compression(Compression::Zstd)
            .with_max_buffered_events(2),
    )
    .expect("nested root");
    assert!(nested.is_dir());
    assert_eq!(store.root(), nested.as_path());
    assert_eq!(store.config().compression, Compression::Zstd);
    let envelopes = common::sample_envelopes();
    let report = store.append_envelopes(&envelopes[..1]).expect("append");
    assert_eq!(report.events_stored, 1);
    assert!(nested.join("raw").is_dir());
    assert!(nested.join("standardized/trades").is_dir());
}

#[test]
fn table_kind_names_display_and_aliases() {
    let expected = [
        "orderbook_snapshots",
        "orderbook_snapshot_levels",
        "orderbook_deltas",
        "orderbook_delta_levels",
        "trades",
        "funding",
        "candles",
        "open_interest",
        "liquidations",
        "instrument_metadata",
        "connection_state",
        "gaps",
        "raw",
    ];
    assert_eq!(TableKind::ALL.len(), 13);
    for (table, name) in TableKind::ALL.iter().zip(expected) {
        assert_eq!(table.as_str(), name);
        assert_eq!(table.to_string(), name);
        assert_eq!(name.parse::<TableKind>().expect("parse"), *table);
    }
    // SCREAMING_SNAKE_CASE event-kind aliases map to the primary table.
    for (alias, table) in [
        ("ORDER_BOOK_SNAPSHOT", TableKind::OrderBookSnapshots),
        ("ORDER_BOOK_DELTA", TableKind::OrderBookDeltas),
        ("TRADE_TICK", TableKind::Trades),
        ("FUNDING_EVENT", TableKind::Funding),
        ("CANDLE", TableKind::Candles),
        ("OPEN_INTEREST", TableKind::OpenInterest),
        ("LIQUIDATION", TableKind::Liquidations),
        ("INSTRUMENT_METADATA", TableKind::InstrumentMetadata),
        ("CONNECTION_STATE", TableKind::ConnectionState),
        ("GAP", TableKind::Gaps),
        ("RAW", TableKind::Raw),
    ] {
        assert_eq!(alias.parse::<TableKind>().expect(alias), table, "{alias}");
    }
    assert!("not_a_table".parse::<TableKind>().is_err());
    assert_eq!(TableKind::Raw.layer_dir(), "raw");
    assert_eq!(TableKind::Trades.layer_dir(), "standardized");
    assert!(TableKind::Raw.is_raw());
    assert!(!TableKind::OrderBookSnapshotLevels.has_timestamp_column());
    assert!(TableKind::Trades.has_timestamp_column());
    assert_eq!(TableKind::Trades.source_event_kind(), Some("TRADE_TICK"));
    assert_eq!(TableKind::Raw.source_event_kind(), None);
}

#[test]
fn nullable_columns_and_empty_order_books_roundtrip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let t = ts(1_700_000_000_000);

    let envelopes = vec![
        // Funding with no next funding time, negative rate and settled flag.
        wrap(
            1,
            t,
            MarketEvent::FundingEvent(FundingEvent {
                symbol: instrument(),
                timestamp: t,
                funding_rate: "-0.0003".parse().expect("rate"),
                is_settled: true,
                next_funding_time: None,
            }),
        ),
        // Candle without quote volume / trade count.
        wrap(
            2,
            t,
            MarketEvent::Candle(Candle {
                symbol: instrument(),
                open_time: TimestampNs::from_epoch_ms(1_699_999_940_000).expect("open"),
                close_time: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("close"),
                interval: "5m".to_owned(),
                open: price("1"),
                high: price("2"),
                low: price("0.5"),
                close: price("1.5"),
                volume: qty("10"),
                quote_volume: None,
                trade_count: None,
                is_closed: false,
            }),
        ),
        // Metadata with every optional decimal absent.
        wrap(
            3,
            t,
            MarketEvent::InstrumentMetadata(InstrumentMetadataEvent {
                symbol: instrument(),
                timestamp: t,
                status: "BREAK".to_owned(),
                tick_size: None,
                lot_size: None,
                contract_size: None,
                max_leverage: None,
                source: "manual".to_owned(),
            }),
        ),
        // Liquidation without an id.
        wrap(
            4,
            t,
            MarketEvent::Liquidation(LiquidationEvent {
                symbol: instrument(),
                timestamp: t,
                side: quant_events::TickSide::Buy,
                price: price("41950.00"),
                quantity: qty("0.25"),
                liquidation_id: None,
            }),
        ),
        // Open interest without the quote-currency value.
        wrap(
            5,
            t,
            MarketEvent::OpenInterest(OpenInterestEvent {
                symbol: instrument(),
                timestamp: t,
                open_interest: "100".parse().expect("oi"),
                open_interest_value: None,
            }),
        ),
        // Empty snapshot: header row only, null sequence, no level rows.
        wrap(
            6,
            t,
            MarketEvent::OrderBookSnapshot(
                OrderBookSnapshot::new(instrument(), t, vec![], vec![], None).expect("empty book"),
            ),
        ),
        // Empty delta with purge=true: header row only.
        wrap(
            7,
            t,
            MarketEvent::OrderBookDelta(
                OrderBookDelta::new(instrument(), t, vec![], vec![], 10, 12, 9)
                    .expect("delta")
                    .with_purge(true),
            ),
        ),
        // Trade with a null-able (v2) trade id filled.
        wrap(
            8,
            t,
            MarketEvent::TradeTick(TradeTick {
                symbol: instrument(),
                timestamp: t,
                price: price("0.1"),
                quantity: qty("1"),
                side: quant_events::TickSide::Sell,
                trade_id: "spot-1".to_owned(),
            }),
        ),
    ];

    let report = store.append_envelopes(&envelopes).expect("append");
    assert_eq!(report.events_stored, 8);
    // raw 8 + funding 1 + candle 1 + metadata 1 + liquidation 1 + OI 1 +
    // snapshot header 1 + delta header 1 + trade 1 = 16; no level rows.
    assert_eq!(report.raw_rows_written, 8);
    assert_eq!(report.rows_written, 8);
    assert_eq!(report.rows_for(TableKind::OrderBookSnapshotLevels), 0);
    assert_eq!(report.rows_for(TableKind::OrderBookDeltaLevels), 0);
    assert!(!report.tables.contains_key("orderbook_snapshot_levels"));
    assert!(!report.tables.contains_key("orderbook_delta_levels"));

    let all = QueryFilter::new();
    let single = |table: TableKind| {
        let stored = store.read_table(table, &all).expect("read");
        assert_eq!(stored.rows, 1, "{}", table.as_str());
        assert_eq!(stored.batches.len(), 1);
        assert_eq!(stored.batches[0].num_rows(), 1);
        stored
    };

    // Funding.
    let funding = single(TableKind::Funding);
    let b = &funding.batches[0];
    assert_eq!(
        dec_at(dec_col(b, "funding_rate"), 0),
        "-0.0003".parse().expect("dec")
    );
    assert!(b
        .column_by_name("next_funding_time_ns")
        .expect("col")
        .is_null(0));
    assert!(bool_col(b, "is_settled").value(0));

    // Candle: optional columns are typed nulls.
    let candles = single(TableKind::Candles);
    let b = &candles.batches[0];
    assert_eq!(str_col(b, "interval").value(0), "5m");
    assert!(!bool_col(b, "is_closed").value(0));
    assert!(b.column_by_name("quote_volume").expect("col").is_null(0));
    assert!(b.column_by_name("trade_count").expect("col").is_null(0));

    // Metadata: all optional decimals null.
    let meta = single(TableKind::InstrumentMetadata);
    let b = &meta.batches[0];
    for column in ["tick_size", "lot_size", "contract_size", "max_leverage"] {
        assert!(
            b.column_by_name(column).expect("col").is_null(0),
            "{column}"
        );
    }
    assert_eq!(str_col(b, "status").value(0), "BREAK");

    // Liquidation / OI nullables.
    let liq = single(TableKind::Liquidations);
    assert!(liq.batches[0]
        .column_by_name("liquidation_id")
        .expect("col")
        .is_null(0));
    let oi = single(TableKind::OpenInterest);
    assert!(oi.batches[0]
        .column_by_name("open_interest_value")
        .expect("col")
        .is_null(0));

    // Empty snapshot header: sequence NULL, counts 0.
    let snap = single(TableKind::OrderBookSnapshots);
    let b = &snap.batches[0];
    assert!(b.column_by_name("sequence").expect("col").is_null(0));
    assert_eq!(u32_col(b, "bid_level_count").value(0), 0);
    assert_eq!(u32_col(b, "ask_level_count").value(0), 0);
    assert!(bool_col(b, "is_snapshot").value(0));

    // Empty delta header: purge true, counts 0, update ids preserved.
    let deltas = single(TableKind::OrderBookDeltas);
    let b = &deltas.batches[0];
    assert!(bool_col(b, "purge").value(0));
    assert_eq!(u64_col(b, "first_update_id").value(0), 10);
    assert_eq!(u64_col(b, "last_update_id").value(0), 12);
    assert_eq!(u64_col(b, "prev_update_id").value(0), 9);
    assert_eq!(u32_col(b, "bid_level_count").value(0), 0);
    assert_eq!(u32_col(b, "ask_level_count").value(0), 0);

    // SPOT market type partitions separately from LINEAR_PERPETUAL.
    let trades = store
        .read_table(
            TableKind::Trades,
            &QueryFilter::new().with_market_type("SPOT"),
        )
        .expect("spot trades");
    assert_eq!(trades.rows, 1);
    let file = trades.files[0].to_string_lossy().to_string();
    assert!(file.contains("market_type=SPOT"));
    assert!(file.contains("venue=binance"));
    assert!(file.contains("symbol=BTC-USDT"));
    let b = &trades.batches[0];
    assert_eq!(str_col(b, "trade_id").value(0), "spot-1");
    assert_eq!(u16_col(b, "schema_version").value(0), 1);

    // Raw layer round-trips all eight envelopes.
    let mut raw = store.read_raw_envelopes(&all).expect("raw");
    let mut expected = envelopes.clone();
    raw.sort_by_key(|e| e.sequence);
    expected.sort_by_key(|e| e.sequence);
    assert_eq!(raw, expected);
}

#[test]
fn raw_disabled_mode_still_writes_standardized_tables() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = common::sample_envelopes();
    let mut store =
        ParquetStore::open(StorageConfig::new(dir.path()).with_raw_enabled(false)).expect("open");
    let report = store.append_envelopes(&envelopes).expect("append");
    assert_eq!(report.events_stored, 13);
    assert_eq!(report.raw_rows_written, 0);
    assert_eq!(report.rows_written, 19);
    assert_eq!(report.rows_for(TableKind::Raw), 0);
    assert!(!report.tables.contains_key("raw"));
    assert!(!dir.path().join("raw").exists());
    assert!(store
        .read_raw_envelopes(&QueryFilter::new())
        .expect("raw")
        .is_empty());
    assert_eq!(
        store
            .read_table(TableKind::Trades, &QueryFilter::new())
            .expect("trades")
            .rows,
        3
    );

    // A normal store can still be opened on the same root without duplicates
    // being re-stored (the standardized tables are scanned for event ids).
    let mut with_raw = ParquetStore::open(StorageConfig::new(dir.path())).expect("open raw");
    assert_eq!(with_raw.seen_event_count(), 13);
    let replay = with_raw.append_envelopes(&envelopes).expect("replay");
    assert_eq!(replay.events_stored, 0);
    assert_eq!(replay.duplicates_skipped, 13);
}

#[test]
fn append_outcome_helpers_and_seen_accessors() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = common::sample_envelopes();
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");

    let stored = store.append_envelope(&envelopes[0]).expect("stored");
    assert_eq!(stored.event_id().len(), 32);
    assert!(stored.is_stored());
    assert!(!stored.is_duplicate());
    assert_eq!(store.buffered_events(), 1);
    assert_eq!(store.seen_event_count(), 1);
    assert!(store.is_seen(stored.event_id()));
    assert!(!store.is_seen("00000000000000000000000000000000"));

    let duplicate = store.append_envelope(&envelopes[0]).expect("duplicate");
    assert!(matches!(&duplicate, AppendOutcome::Duplicate { .. }));
    assert_eq!(duplicate.event_id(), stored.event_id());
    assert!(duplicate.is_duplicate());
    assert!(!duplicate.is_stored());
    assert_eq!(store.buffered_events(), 1);

    // Flushing a single event then reading back through every accessor.
    let report = store.flush().expect("flush");
    assert_eq!(report.events_stored, 1);
    assert_eq!(report.duplicates_skipped, 1);
    assert_eq!(report.files_written, 2);
    assert_eq!(report.rows_for(TableKind::Trades), 1);
    assert_eq!(report.rows_for(TableKind::Raw), 1);
    assert_eq!(store.buffered_events(), 0);
    assert_eq!(store.seen_event_count(), 1);
}
