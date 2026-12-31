//! Shared helpers for `quant-storage` integration tests.
#![allow(dead_code)]

use std::path::PathBuf;

use arrow::array::{
    Array, BooleanArray, Decimal128Array, Int64Array, StringArray, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::record_batch::RecordBatch;
use quant_events::EventEnvelope;
use quant_storage::{decimal_from_storage, StoredTable};
use rust_decimal::Decimal;

/// The committed 13-envelope fixture covering every event kind.
pub const SAMPLE_JSONL: &str = include_str!("../../../../../fixtures/p4/sample_events.jsonl");

/// Parse the committed sample fixture into envelopes.
pub fn sample_envelopes() -> Vec<EventEnvelope> {
    SAMPLE_JSONL
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let envelope: EventEnvelope =
                serde_json::from_str(line).expect("fixture line is a valid EventEnvelope");
            envelope.validate().expect("fixture envelope validates");
            envelope
        })
        .collect()
}

/// Workspace-relative path helper (`fixtures/p4/...`).
pub fn workspace_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../..")
        .join(relative)
}

/// Exact decimal from a literal string (test helper).
pub fn dec(text: &str) -> Decimal {
    text.parse::<Decimal>().expect("valid decimal literal")
}

/// Exact decimal stored in a `Decimal128(38, 18)` column at `row`.
pub fn dec_at(array: &Decimal128Array, row: usize) -> Decimal {
    decimal_from_storage(array.value(row)).expect("stored decimal fits rust_decimal")
}

pub fn str_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a StringArray {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<StringArray>()
        .unwrap_or_else(|| panic!("column {name} is not Utf8"))
}

pub fn bool_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a BooleanArray {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<BooleanArray>()
        .unwrap_or_else(|| panic!("column {name} is not Boolean"))
}

pub fn i64_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a Int64Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<Int64Array>()
        .unwrap_or_else(|| panic!("column {name} is not Int64"))
}

pub fn u64_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a UInt64Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<UInt64Array>()
        .unwrap_or_else(|| panic!("column {name} is not UInt64"))
}

pub fn u32_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a UInt32Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<UInt32Array>()
        .unwrap_or_else(|| panic!("column {name} is not UInt32"))
}

pub fn u16_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a UInt16Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<UInt16Array>()
        .unwrap_or_else(|| panic!("column {name} is not UInt16"))
}

pub fn dec_col<'a>(batch: &'a RecordBatch, name: &str) -> &'a Decimal128Array {
    batch
        .column_by_name(name)
        .unwrap_or_else(|| panic!("missing column {name}"))
        .as_any()
        .downcast_ref::<Decimal128Array>()
        .unwrap_or_else(|| panic!("column {name} is not Decimal128"))
}

/// Flatten a stored table into string rows (column values in schema order),
/// handy for whole-table comparisons and sorting.
pub fn table_rows_as_strings(stored: &StoredTable) -> Vec<Vec<String>> {
    let mut rows = Vec::with_capacity(stored.rows);
    for batch in &stored.batches {
        for row in 0..batch.num_rows() {
            let mut cells = Vec::with_capacity(batch.num_columns());
            for column in batch.columns() {
                let text = arrow::util::display::array_value_to_string(column.as_ref(), row)
                    .expect("cell formats as string");
                cells.push(text);
            }
            rows.push(cells);
        }
    }
    rows
}

/// Single-row convenience accessor for tests that store exactly one row.
pub fn single_batch(stored: &StoredTable) -> &RecordBatch {
    assert_eq!(stored.batches.len(), 1, "expected exactly one batch");
    assert_eq!(stored.batches[0].num_rows(), 1, "expected exactly one row");
    &stored.batches[0]
}
