//! Replay consistency: the same events written to independent roots (or in a
//! different order, or with different local clocks) produce identical logical
//! query results and identical deterministic event ids.

mod common;

use common::{sample_envelopes, table_rows_as_strings};
use quant_core::TimestampNs;
use quant_storage::{event_id, ParquetStore, QueryFilter, StorageConfig, StoredTable, TableKind};

fn ingest(root: &std::path::Path, envelopes: &[quant_events::EventEnvelope]) -> ParquetStore {
    let mut store = ParquetStore::open(StorageConfig::new(root)).expect("open");
    let report = store.append_envelopes(envelopes).expect("append");
    assert_eq!(report.events_stored, envelopes.len());
    store
}

fn sorted_rows(store: &ParquetStore, table: TableKind) -> Vec<Vec<String>> {
    let stored: StoredTable = store
        .read_table(table, &QueryFilter::new())
        .unwrap_or_else(|err| panic!("read {}: {err}", table.as_str()));
    let mut rows = table_rows_as_strings(&stored);
    rows.sort();
    rows
}

#[test]
fn same_events_in_two_roots_produce_identical_query_results() {
    let envelopes = sample_envelopes();
    let dir_a = tempfile::tempdir().expect("root a");
    let dir_b = tempfile::tempdir().expect("root b");
    let store_a = ingest(dir_a.path(), &envelopes);
    let store_b = ingest(dir_b.path(), &envelopes);

    for table in TableKind::ALL {
        let rows_a = sorted_rows(&store_a, table);
        let rows_b = sorted_rows(&store_b, table);
        assert_eq!(
            rows_a.len(),
            rows_b.len(),
            "row count for {}",
            table.as_str()
        );
        assert_eq!(rows_a, rows_b, "rows differ for {}", table.as_str());
    }

    // Raw layers decode to exactly the input envelopes on both roots (raw
    // rows are read back in partition/file order, so compare by sequence).
    let mut raw_a = store_a
        .read_raw_envelopes(&QueryFilter::new())
        .expect("raw a");
    let mut raw_b = store_b
        .read_raw_envelopes(&QueryFilter::new())
        .expect("raw b");
    let mut expected = envelopes.clone();
    expected.sort_by_key(|envelope| envelope.sequence);
    raw_a.sort_by_key(|envelope| envelope.sequence);
    raw_b.sort_by_key(|envelope| envelope.sequence);
    assert_eq!(raw_a, expected);
    assert_eq!(raw_b, expected);

    // The only difference between runs is the physical file name (timestamp).
    let files_a: Vec<String> = store_a
        .list_files(TableKind::Trades)
        .expect("files a")
        .iter()
        .map(|p| {
            p.strip_prefix(dir_a.path())
                .expect("rel")
                .to_string_lossy()
                .to_string()
        })
        .collect();
    let files_b: Vec<String> = store_b
        .list_files(TableKind::Trades)
        .expect("files b")
        .iter()
        .map(|p| {
            p.strip_prefix(dir_b.path())
                .expect("rel")
                .to_string_lossy()
                .to_string()
        })
        .collect();
    assert_eq!(files_a.len(), 3);
    assert_eq!(files_b.len(), 3);
}

#[test]
fn replay_in_a_different_order_yields_the_same_logical_tables() {
    let envelopes = sample_envelopes();
    let mut reversed = envelopes.clone();
    reversed.reverse();

    let dir_a = tempfile::tempdir().expect("root a");
    let dir_b = tempfile::tempdir().expect("root b");
    let store_a = ingest(dir_a.path(), &envelopes);
    let store_b = ingest(dir_b.path(), &reversed);

    for table in TableKind::ALL {
        assert_eq!(
            sorted_rows(&store_a, table),
            sorted_rows(&store_b, table),
            "rows differ for {} after reordering",
            table.as_str()
        );
    }
}

#[test]
fn event_ids_are_stable_under_local_clock_skew_and_dedup_catches_the_replay() {
    let envelopes = sample_envelopes();
    let mut skewed = envelopes.clone();
    for envelope in &mut skewed {
        envelope.timestamps.receive_ts_ns = TimestampNs::from_epoch_ns(
            envelope.timestamps.receive_ts_ns.epoch_ns() + 5_000_000_000,
        );
        envelope.timestamps.processing_ts_ns = TimestampNs::from_epoch_ns(
            envelope.timestamps.processing_ts_ns.epoch_ns() + 7_000_000_000,
        );
        envelope.timestamps.monotonic_ns += 987_654_321;
    }
    for (original, moved) in envelopes.iter().zip(&skewed) {
        assert_eq!(event_id(original), event_id(moved));
    }

    let dir = tempfile::tempdir().expect("root");
    let mut store = ingest(dir.path(), &envelopes);
    let counts_before = store.table_row_counts(&QueryFilter::new()).expect("counts");

    // Replaying with different local clocks dedups entirely: no row changes.
    let replay = store.append_envelopes(&skewed).expect("skewed replay");
    assert_eq!(replay.events_stored, 0);
    assert_eq!(replay.duplicates_skipped, 13);
    assert_eq!(replay.files_written, 0);
    let counts_after = store.table_row_counts(&QueryFilter::new()).expect("counts");
    assert_eq!(counts_before, counts_after);
}
