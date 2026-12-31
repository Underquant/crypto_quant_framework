//! Dedup tests: deterministic `event_id`, within-batch duplicates, replay
//! duplicates, dedup across restarts, dedup disabled, and "failed events leave
//! no partial state".

mod common;

use common::{dec, sample_envelopes};
use quant_core::{InstrumentId, MarketType, TimestampNs, VenueId};
use quant_events::{
    EventEnvelope, EventTimestamps, MarketEvent, OrderBookLevel, OrderBookSnapshot, Price,
    Quantity, TickSide, TradeTick,
};
use quant_storage::{
    event_id, AppendOutcome, ParquetStore, QueryFilter, StorageConfig, StorageError, TableKind,
};

#[test]
fn event_id_ignores_local_clocks_and_sequence_but_tracks_business_fields() {
    let envelopes = sample_envelopes();
    for envelope in &envelopes {
        let id = event_id(envelope);
        assert_eq!(id.len(), 32, "event id is 32 hex chars");
        assert!(id
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

        // Different local clocks (receive / processing / monotonic) and a
        // different envelope sequence must not change the event id.
        let mut moved = envelope.clone();
        moved.sequence += 1_000;
        moved.timestamps.receive_ts_ns =
            TimestampNs::from_epoch_ns(moved.timestamps.receive_ts_ns.epoch_ns() + 987_654_321_000);
        moved.timestamps.processing_ts_ns =
            TimestampNs::from_epoch_ns(moved.timestamps.processing_ts_ns.epoch_ns() + 123_456_789);
        moved.timestamps.monotonic_ns += 42;
        assert_eq!(
            event_id(&moved),
            id,
            "local clocks must not affect event_id"
        );

        // Same content hashed twice is stable.
        assert_eq!(event_id(envelope), id);
    }

    // All 13 fixture events have distinct ids.
    let mut ids: Vec<String> = envelopes.iter().map(event_id).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 13);

    // Changing a business field changes the id.
    let original = envelopes
        .iter()
        .find(|e| matches!(e.payload, MarketEvent::TradeTick(_)))
        .expect("trade");
    let mut changed = original.clone();
    if let MarketEvent::TradeTick(trade) = &mut changed.payload {
        trade.price = Price::from_str_exact("42000.51").expect("price");
    }
    assert_ne!(event_id(&changed), event_id(original));
}

#[test]
fn duplicate_envelopes_are_skipped_and_leave_tables_unchanged() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");

    let first = store.append_envelopes(&envelopes).expect("first pass");
    assert_eq!(first.events_stored, 13);
    assert_eq!(first.duplicates_skipped, 0);
    let rows_after_first = store.table_row_counts(&QueryFilter::new()).expect("counts");

    // Same events, same store: everything is a duplicate.
    let second = store.append_envelopes(&envelopes).expect("second pass");
    assert_eq!(second.events_stored, 0);
    assert_eq!(second.duplicates_skipped, 13);
    assert_eq!(second.files_written, 0);
    assert_eq!(second.total_rows_written(), 0);
    assert!(second.tables.is_empty());

    let rows_after_second = store.table_row_counts(&QueryFilter::new()).expect("counts");
    assert_eq!(rows_after_first, rows_after_second);
    assert_eq!(rows_after_second["trades"], 3);

    // One by one outcome check.
    let outcome = store.append_envelope(&envelopes[0]).expect("third");
    assert!(matches!(outcome, AppendOutcome::Duplicate { .. }));
    assert!(outcome.is_duplicate());
    let report = store.flush().expect("flush");
    assert_eq!(report.events_stored, 0);
    assert_eq!(report.duplicates_skipped, 1);
}

#[test]
fn duplicates_within_one_batch_are_stored_once() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelope = sample_envelopes().remove(0); // trade
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");

    let batch = vec![envelope.clone(), envelope.clone(), envelope.clone()];
    let report = store.append_envelopes(&batch).expect("append batch");
    assert_eq!(report.events_stored, 1);
    assert_eq!(report.duplicates_skipped, 2);
    assert_eq!(report.rows_written, 1);
    assert_eq!(report.raw_rows_written, 1);
    assert_eq!(
        store.table_row_counts(&QueryFilter::new()).expect("counts")["trades"],
        1
    );
}

#[test]
fn dedup_survives_restart_by_scanning_existing_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();

    {
        let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
        let report = store.append_envelopes(&envelopes).expect("append");
        assert_eq!(report.events_stored, 13);
    }

    // Reopen: seen set is restored from the persisted raw layer.
    let mut reopened = ParquetStore::open(StorageConfig::new(dir.path())).expect("reopen");
    assert_eq!(reopened.seen_event_count(), 13);
    assert!(reopened.is_seen(&event_id(&envelopes[0])));

    let replay = reopened.append_envelopes(&envelopes).expect("replay");
    assert_eq!(replay.events_stored, 0);
    assert_eq!(replay.duplicates_skipped, 13);
    assert_eq!(replay.files_written, 0);

    // A new event after restart is still stored.
    let mut fresh = envelopes[0].clone();
    fresh.sequence = 99_999;
    if let MarketEvent::TradeTick(trade) = &mut fresh.payload {
        trade.trade_id = "t-new".to_owned();
    }
    let outcome = reopened.append_envelope(&fresh).expect("fresh");
    assert!(outcome.is_stored());
    let report = reopened.flush().expect("flush");
    assert_eq!(report.events_stored, 1);
    assert_eq!(report.rows_written, 1);
    assert_eq!(
        reopened
            .read_table(TableKind::Trades, &QueryFilter::new())
            .expect("trades")
            .rows,
        4
    );
}

#[test]
fn dedup_survives_restart_without_raw_layer() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();

    {
        let mut store = ParquetStore::open(StorageConfig::new(dir.path()).with_raw_enabled(false))
            .expect("open");
        let report = store.append_envelopes(&envelopes).expect("append");
        assert_eq!(report.raw_rows_written, 0);
        assert_eq!(report.rows_written, 19);
        assert!(!dir.path().join("raw").exists());
    }

    let mut reopened =
        ParquetStore::open(StorageConfig::new(dir.path()).with_raw_enabled(false)).expect("reopen");
    assert_eq!(reopened.seen_event_count(), 13);
    let replay = reopened.append_envelopes(&envelopes).expect("replay");
    assert_eq!(replay.events_stored, 0);
    assert_eq!(replay.duplicates_skipped, 13);
}

#[test]
fn dedup_disabled_stores_duplicates() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store =
        ParquetStore::open(StorageConfig::new(dir.path()).with_dedup(false)).expect("open");

    let first = store.append_envelopes(&envelopes).expect("first");
    assert_eq!(first.events_stored, 13);
    assert_eq!(store.seen_event_count(), 0);

    let second = store.append_envelopes(&envelopes).expect("second");
    assert_eq!(second.events_stored, 13);
    assert_eq!(second.duplicates_skipped, 0);
    assert_eq!(second.rows_written, 19);
    assert_eq!(second.raw_rows_written, 13);

    let counts = store.table_row_counts(&QueryFilter::new()).expect("counts");
    assert_eq!(counts["trades"], 6);
    assert_eq!(counts["raw"], 26);
    assert_eq!(counts["orderbook_snapshot_levels"], 8);
}

#[test]
fn invalid_event_fails_before_any_state_is_buffered() {
    let dir = tempfile::tempdir().expect("tempdir");
    let envelopes = sample_envelopes();
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");

    // Sequence 0 fails `EventEnvelope::validate`. The trade id is changed so
    // the event id is unique and dedup cannot mask the validation failure.
    let mut invalid = envelopes[0].clone();
    invalid.sequence = 0;
    if let MarketEvent::TradeTick(trade) = &mut invalid.payload {
        trade.trade_id = "t-invalid".to_owned();
    }
    let err = store.append_envelope(&invalid).expect_err("must reject");
    assert!(
        matches!(err, StorageError::InvalidEvent(_)),
        "unexpected error: {err}"
    );
    assert_eq!(store.buffered_events(), 0);
    assert_eq!(store.seen_event_count(), 0);
    assert!(!store.is_seen(&event_id(&invalid)));

    // Failure on a second event of a batch: the first one stays buffered, the
    // batch returns an error, no duplicate counters were incremented.
    let mut batch = vec![envelopes[0].clone(), invalid.clone()];
    let err = store
        .append_envelopes(&batch)
        .expect_err("must reject batch");
    assert!(matches!(err, StorageError::InvalidEvent(_)));
    assert_eq!(store.buffered_events(), 1);
    assert_eq!(store.seen_event_count(), 1);
    assert!(store.is_seen(&event_id(&envelopes[0])));
    assert!(!store.is_seen(&event_id(&invalid)));
    assert!(store.list_files(TableKind::Raw).expect("list").is_empty());

    // The buffered valid event is unaffected and a retry of the invalid one
    // still fails without touching state.
    let err = store.append_envelope(&invalid).expect_err("still invalid");
    assert!(matches!(err, StorageError::InvalidEvent(_)));
    assert_eq!(store.buffered_events(), 1);
    let report = store.flush().expect("flush");
    assert_eq!(report.events_stored, 1);
    assert_eq!(report.raw_rows_written, 1);
    assert_eq!(report.rows_written, 1);

    // Invalid event in an otherwise empty store writes nothing on flush.
    let dir2 = tempfile::tempdir().expect("tempdir2");
    let mut clean = ParquetStore::open(StorageConfig::new(dir2.path())).expect("open");
    assert!(clean.append_envelope(&invalid).is_err());
    let report = clean.flush().expect("empty flush");
    assert!(report.is_empty());
    assert!(clean
        .table_row_counts(&QueryFilter::new())
        .expect("counts")
        .values()
        .all(|v| *v == 0));
    assert_eq!(std::fs::read_dir(dir2.path()).expect("root dir").count(), 0);
    batch.clear();
}

#[test]
fn conversion_failures_leave_no_partial_state() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");

    // A price with 19 fractional digits cannot be stored exactly.
    let instrument = InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("instrument");
    let ts = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts");
    let timestamps = EventTimestamps::new(Some(ts), ts, ts, 1);
    let bad_trade = EventEnvelope::new(
        1,
        timestamps,
        MarketEvent::TradeTick(TradeTick {
            symbol: instrument.clone(),
            timestamp: timestamps,
            price: Price::from_str_exact("0.0000000000000000001").expect("price"),
            quantity: Quantity::from_str_exact("1").expect("quantity"),
            side: TickSide::Buy,
            trade_id: "tiny".to_owned(),
        }),
    )
    .expect("envelope is schema-valid");
    assert!(bad_trade.validate().is_ok());

    let err = store
        .append_envelope(&bad_trade)
        .expect_err("decimal must be rejected");
    assert!(
        matches!(err, StorageError::UnsupportedDecimalPrecision { .. }),
        "unexpected: {err}"
    );
    assert_eq!(store.buffered_events(), 0);
    assert_eq!(store.seen_event_count(), 0);
    let report = store.flush().expect("flush");
    assert!(report.is_empty());

    // A valid trade with the same shape is stored afterwards.
    let good_trade = EventEnvelope::new(
        2,
        timestamps,
        MarketEvent::TradeTick(TradeTick {
            symbol: instrument.clone(),
            timestamp: timestamps,
            price: Price::from_str_exact("42000.50").expect("price"),
            quantity: Quantity::from_str_exact("1").expect("quantity"),
            side: TickSide::Buy,
            trade_id: "good".to_owned(),
        }),
    )
    .expect("valid");
    let outcome = store.append_envelope(&good_trade).expect("good trade");
    assert!(outcome.is_stored());
    let report = store.flush().expect("flush good");
    assert_eq!(report.events_stored, 1);
    assert_eq!(report.rows_written, 1);
    assert_eq!(report.raw_rows_written, 1);

    // Struct-literal snapshot with unsorted levels fails validation (not just conversion).
    let bad_snapshot = EventEnvelope {
        schema_version: 1,
        sequence: 3,
        timestamps,
        payload: MarketEvent::OrderBookSnapshot(OrderBookSnapshot {
            symbol: instrument,
            timestamp: timestamps,
            bids: vec![
                OrderBookLevel::new(
                    Price::from_str_exact("41999.90").expect("p"),
                    Quantity::from_str_exact("1").expect("q"),
                ),
                OrderBookLevel::new(
                    Price::from_str_exact("42000.00").expect("p"),
                    Quantity::from_str_exact("1").expect("q"),
                ),
            ],
            asks: vec![],
            sequence: Some(1),
            is_snapshot: true,
        }),
    };
    let err = store
        .append_envelope(&bad_snapshot)
        .expect_err("unsorted levels");
    assert!(
        matches!(err, StorageError::InvalidEvent(_)),
        "unexpected: {err}"
    );
    assert_eq!(store.buffered_events(), 0);
    assert_eq!(store.seen_event_count(), 1);
    let _ = dec("0");
}
