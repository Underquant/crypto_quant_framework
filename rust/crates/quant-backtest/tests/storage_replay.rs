//! Integration tests for the `quant-storage` Parquet replay adapter (P6-TODO-08).
#![cfg(feature = "storage")]

use std::path::{Path, PathBuf};
use std::process::Command;

use quant_backtest::{load_storage_envelopes, QueryFilter, Scenario};
use quant_events::{EventEnvelope, MarketEvent};
use quant_storage::{ParquetStore, StorageConfig};

const HOUR_MS: i64 = 3_600_000;
const BASE_MS: i64 = 1_728_000_000_000;
const MS_NS: i128 = 1_000_000;

fn fixtures_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures")
}

fn hour_ns(hours: i64) -> i64 {
    i64::try_from(i128::from(BASE_MS + hours * HOUR_MS) * MS_NS).expect("timestamp")
}

fn write_store(root: &Path, events: &[EventEnvelope]) {
    let mut store = ParquetStore::open(StorageConfig::new(root)).expect("open store");
    store.append_envelopes(events).expect("append events");
}

#[test]
fn storage_replay_reproduces_golden_replay_hash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::from_json_file(fixtures_dir().join("p6/scenario.json"))
        .expect("scenario")
        .with_events_jsonl_file(fixtures_dir().join("p6/events.jsonl"))
        .expect("events");
    let expected = scenario.run().expect("baseline run");

    // Write events in reverse order: the loader must re-sort them by canonical
    // timestamp instead of relying on Parquet row order.
    let mut reversed = scenario.events.clone();
    reversed.reverse();
    write_store(dir.path(), &reversed);

    let loaded = load_storage_envelopes(dir.path(), &QueryFilter::new()).expect("load");
    assert_eq!(loaded.len(), scenario.events.len());

    let replayed = scenario
        .clone()
        .with_storage_events(dir.path(), &QueryFilter::new())
        .expect("scenario from storage")
        .run()
        .expect("replay");
    assert_eq!(replayed.replay_hash, expected.replay_hash);
    assert_eq!(replayed.replay_hash, "c6370382d9acc7d3d5ec07cffec6d9b8");
    assert_eq!(replayed.events_processed, 5);
    assert_eq!(replayed.final_equity, expected.final_equity);
}

#[test]
fn storage_query_filter_prunes_by_venue_symbol_and_time() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::from_json_file(fixtures_dir().join("p6/scenario.json"))
        .expect("scenario")
        .with_events_jsonl_file(fixtures_dir().join("p6/events.jsonl"))
        .expect("events");
    write_store(dir.path(), &scenario.events);

    let binance = load_storage_envelopes(dir.path(), &QueryFilter::new().with_venue("binance"))
        .expect("venue filter");
    assert_eq!(binance.len(), 5);
    let other = load_storage_envelopes(dir.path(), &QueryFilter::new().with_venue("bybit"))
        .expect("other venue");
    assert!(other.is_empty());

    let symbol = load_storage_envelopes(dir.path(), &QueryFilter::new().with_symbol("BTC-USDT"))
        .expect("symbol filter");
    assert_eq!(symbol.len(), 5);

    // [09:00, 11:00) covers the 09:00 candle and 10:00 trade, excluding 11:00.
    let window = QueryFilter::new()
        .with_start_ns(hour_ns(9))
        .with_end_ns(hour_ns(11));
    let ranged = load_storage_envelopes(dir.path(), &window).expect("time filter");
    assert_eq!(ranged.len(), 2);

    let partial = scenario
        .clone()
        .with_storage_events(dir.path(), &window)
        .expect("filtered scenario")
        .run()
        .expect("filtered run");
    assert_eq!(partial.events_processed, 2);
    assert_ne!(
        partial.replay_hash,
        scenario.run().expect("full").replay_hash
    );
}

fn effective_ts_ns(envelope: &EventEnvelope) -> i128 {
    match &envelope.payload {
        MarketEvent::Candle(candle) => candle.close_time.epoch_ns(),
        MarketEvent::Gap(gap) => gap.detected_at.epoch_ns(),
        payload => payload
            .timestamps()
            .unwrap_or(&envelope.timestamps)
            .exchange_ts_ns
            .map_or_else(
                || {
                    payload
                        .timestamps()
                        .unwrap_or(&envelope.timestamps)
                        .receive_ts_ns
                        .epoch_ns()
                },
                quant_core::TimestampNs::epoch_ns,
            ),
    }
}

#[test]
fn storage_loader_reads_committed_p4_parquet_sample() {
    let root = fixtures_dir().join("p4/parquet_sample");
    let events = load_storage_envelopes(&root, &QueryFilter::new()).expect("p4 sample");
    assert_eq!(events.len(), 13);
    // Events must come back in non-decreasing effective exchange timestamp order.
    let mut previous: Option<i128> = None;
    for envelope in &events {
        let ts = effective_ts_ns(envelope);
        if let Some(last) = previous {
            assert!(ts >= last, "events not sorted: {ts} < {last}");
        }
        previous = Some(ts);
    }
    // Venue partition pruning works on the raw layer too.
    let binance = load_storage_envelopes(&root, &QueryFilter::new().with_venue("binance"))
        .expect("binance only");
    assert!(!binance.is_empty());
    assert!(binance.len() < events.len());
}

#[test]
fn storage_loader_rejects_missing_root() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing = dir.path().join("does-not-exist");
    let error = Scenario::default()
        .with_storage_events(&missing, &QueryFilter::new())
        .expect_err("must fail");
    assert!(error.to_string().contains("does not exist"), "{error}");
}

#[test]
fn cli_replays_storage_root_with_filters_and_checks_hash() {
    let dir = tempfile::tempdir().expect("tempdir");
    let scenario = Scenario::from_json_file(fixtures_dir().join("p6/scenario.json"))
        .expect("scenario")
        .with_events_jsonl_file(fixtures_dir().join("p6/events.jsonl"))
        .expect("events");
    write_store(dir.path(), &scenario.events);
    let output_path = dir.path().join("out/result.json");
    let output = Command::new(env!("CARGO_BIN_EXE_quant-backtest"))
        .arg("--scenario")
        .arg(fixtures_dir().join("p6/scenario.json"))
        .arg("--storage-root")
        .arg(dir.path())
        .arg("--venue")
        .arg("binance")
        .arg("--symbol")
        .arg("BTC-USDT")
        .arg("--output")
        .arg(&output_path)
        .arg("--expect-hash")
        .arg("c6370382d9acc7d3d5ec07cffec6d9b8")
        .output()
        .expect("run binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&output_path).expect("read output"))
            .expect("parse output");
    assert_eq!(result["events_processed"], 5);
    assert_eq!(result["replay_hash"], "c6370382d9acc7d3d5ec07cffec6d9b8");
}
