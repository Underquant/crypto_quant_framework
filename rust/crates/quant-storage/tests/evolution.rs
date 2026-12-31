//! Schema evolution tests: legacy v1 files get new nullable columns filled
//! with nulls, newer versions are rejected, and incompatible files fail with
//! typed errors.

mod common;

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow::array::{Array, Decimal128Array, Int64Array, StringArray, UInt16Array, UInt64Array};
use arrow::datatypes::{DataType, Field, Schema};
use arrow::record_batch::RecordBatch;
use common::{dec, dec_at, dec_col, i64_col, single_batch, str_col, u16_col, u64_col};
use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use quant_storage::{
    common_fields, decimal_to_storage, ParquetStore, QueryFilter, StorageConfig, StorageError,
    TableKind, CURRENT_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION, SCHEMA_VERSION_METADATA_KEY,
    TABLE_METADATA_KEY,
};

const EVENT_ID_V1: &str = "0123456789abcdef0123456789abcdef";

fn trade_partition_dir(root: &Path) -> std::path::PathBuf {
    root.join("standardized/trades")
        .join("venue=binance/market_type=LINEAR_PERPETUAL/symbol=BTC-USDT/date=2023-11-14/hour=22")
}

fn decimal_column(values: &[i128]) -> Decimal128Array {
    Decimal128Array::from(values.to_vec())
        .with_precision_and_scale(38, 18)
        .expect("decimal128(38,18)")
}

/// Common columns + price + quantity + side: the version 1 trades layout.
fn trades_v1_fields() -> Vec<Field> {
    let mut fields = common_fields();
    fields.push(Field::new("price", DataType::Decimal128(38, 18), false));
    fields.push(Field::new("quantity", DataType::Decimal128(38, 18), false));
    fields.push(Field::new("side", DataType::Utf8, false));
    fields
}

fn trades_v1_batch(fields: Vec<Field>) -> RecordBatch {
    let schema = Arc::new(Schema::new(fields));
    let price = decimal_to_storage(dec("42000.50")).expect("price");
    let quantity = decimal_to_storage(dec("0.0123")).expect("quantity");
    let columns: Vec<arrow::array::ArrayRef> = vec![
        Arc::new(StringArray::from(vec![EVENT_ID_V1])),
        Arc::new(UInt16Array::from(vec![1u16])),
        Arc::new(UInt64Array::from(vec![7u64])),
        Arc::new(Int64Array::from(vec![1_700_000_000_000_000_000i64])),
        Arc::new(Int64Array::from(vec![1_700_000_000_005_000_000i64])),
        Arc::new(Int64Array::from(vec![1_700_000_000_007_000_000i64])),
        Arc::new(UInt64Array::from(vec![555u64])),
        Arc::new(Int64Array::from(vec![1_700_000_000_000i64])),
        Arc::new(StringArray::from(vec!["BTCUSDT"])),
        Arc::new(decimal_column(&[price])),
        Arc::new(decimal_column(&[quantity])),
        Arc::new(StringArray::from(vec!["BUY"])),
    ];
    RecordBatch::try_new(schema, columns).expect("v1 batch")
}

/// Write `batch` to `path` with optional `quant.*` metadata.
fn write_file(
    path: &Path,
    batch: &RecordBatch,
    table_meta: Option<&str>,
    schema_version_meta: Option<u16>,
) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("partition dir");
    }
    let mut entries = Vec::new();
    if let Some(table) = table_meta {
        entries.push(KeyValue::new(
            TABLE_METADATA_KEY.to_owned(),
            table.to_owned(),
        ));
    }
    if let Some(version) = schema_version_meta {
        entries.push(KeyValue::new(
            SCHEMA_VERSION_METADATA_KEY.to_owned(),
            version.to_string(),
        ));
    }
    let metadata = if entries.is_empty() {
        None
    } else {
        Some(entries)
    };
    let properties = WriterProperties::builder()
        .set_key_value_metadata(metadata)
        .build();
    let file = File::create(path).expect("create file");
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(properties)).expect("writer");
    writer.write(batch).expect("write");
    writer.close().expect("close");
}

fn v1_batch() -> RecordBatch {
    trades_v1_batch(trades_v1_fields())
}

#[test]
fn v1_trades_file_is_projected_with_null_trade_id() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = trade_partition_dir(dir.path()).join("part-v1.parquet");
    write_file(&path, &v1_batch(), Some("trades"), Some(1));

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let stored = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("read v1");
    assert_eq!(stored.rows, 1);
    assert_eq!(stored.files, vec![path]);
    let batch = single_batch(&stored);
    // The current schema includes the v2 column...
    assert!(batch.schema().index_of("trade_id").is_ok());
    assert_eq!(
        batch.num_columns(),
        TableKind::Trades.schema_ref().fields().len()
    );
    // ...filled with a typed null.
    let trade_ids = str_col(batch, "trade_id");
    assert!(trade_ids.is_null(0));
    // All v1 columns are preserved exactly.
    assert_eq!(str_col(batch, "event_id").value(0), EVENT_ID_V1);
    assert_eq!(u16_col(batch, "schema_version").value(0), 1);
    assert_eq!(u64_col(batch, "envelope_sequence").value(0), 7);
    assert_eq!(
        i64_col(batch, "exchange_ts_ns").value(0),
        1_700_000_000_000_000_000
    );
    assert_eq!(i64_col(batch, "timestamp_ms").value(0), 1_700_000_000_000);
    assert_eq!(u64_col(batch, "monotonic_ns").value(0), 555);
    assert_eq!(str_col(batch, "native_symbol").value(0), "BTCUSDT");
    assert_eq!(dec_at(dec_col(batch, "price"), 0), dec("42000.50"));
    assert_eq!(dec_at(dec_col(batch, "quantity"), 0), dec("0.0123"));
    assert_eq!(str_col(batch, "side").value(0), "BUY");
}

#[test]
fn legacy_file_without_metadata_is_treated_as_v1() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = trade_partition_dir(dir.path()).join("part-legacy.parquet");
    write_file(&path, &v1_batch(), None, None);

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let stored = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("legacy read");
    assert_eq!(stored.rows, 1);
    let batch = single_batch(&stored);
    assert!(str_col(batch, "trade_id").is_null(0));
    assert_eq!(dec_at(dec_col(batch, "price"), 0), dec("42000.50"));
    assert_eq!(LEGACY_SCHEMA_VERSION, 1);
}

#[test]
fn v1_and_current_files_are_merged_in_file_order() {
    let dir = tempfile::tempdir().expect("tempdir");
    let partition_dir = trade_partition_dir(dir.path());
    // Legacy v1 file whose name sorts before the current part file.
    write_file(
        &partition_dir.join("part-000-legacy.parquet"),
        &v1_batch(),
        Some("trades"),
        Some(1),
    );

    let mut store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let mut trade = common::sample_envelopes().remove(0);
    if let quant_events::MarketEvent::TradeTick(t) = &mut trade.payload {
        t.trade_id = "t-v2".to_owned();
    }
    let report = store.append_envelopes(&[trade]).expect("append v2");
    assert_eq!(report.events_stored, 1);

    let stored = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("read merged");
    assert_eq!(stored.rows, 2);
    assert_eq!(stored.files.len(), 2);
    // Legacy file first (name sorts first): null trade_id, then the v2 row.
    assert!(str_col(&stored.batches[0], "trade_id").is_null(0));
    assert_eq!(str_col(&stored.batches[1], "trade_id").value(0), "t-v2");
    assert_eq!(stored.batches[0].schema(), stored.batches[1].schema());
}

#[test]
fn unknown_columns_in_newer_files_are_dropped_by_projection() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut fields = trades_v1_fields();
    fields.push(Field::new("legacy_tag", DataType::Utf8, true));
    let mut batch = {
        let schema = Arc::new(Schema::new(fields.clone()));
        let base = trades_v1_batch(trades_v1_fields());
        let mut columns: Vec<arrow::array::ArrayRef> = base.columns().to_vec();
        columns.push(Arc::new(StringArray::from(vec![Some("ignored")])));
        RecordBatch::try_new(schema, columns).expect("batch with extra column")
    };
    // Give the file a v2 version: the extra column is not in the current schema.
    batch = RecordBatch::try_new(batch.schema(), batch.columns().to_vec()).expect("rebuild");
    let path = trade_partition_dir(dir.path()).join("part-extra.parquet");
    write_file(&path, &batch, Some("trades"), Some(CURRENT_SCHEMA_VERSION));

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let stored = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect("read");
    assert_eq!(stored.rows, 1);
    let projected = single_batch(&stored);
    assert!(projected.schema().index_of("legacy_tag").is_err());
    assert_eq!(
        projected.num_columns(),
        TableKind::Trades.schema_ref().fields().len()
    );
    assert_eq!(str_col(projected, "event_id").value(0), EVENT_ID_V1);
}

#[test]
fn newer_schema_version_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = trade_partition_dir(dir.path()).join("part-v99.parquet");
    write_file(&path, &v1_batch(), Some("trades"), Some(99));

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let err = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect_err("v99 must be rejected");
    match err {
        StorageError::UnsupportedSchemaVersion {
            table,
            found,
            supported,
        } => {
            assert_eq!(table, "trades");
            assert_eq!(found, 99);
            assert_eq!(supported, CURRENT_SCHEMA_VERSION);
        }
        other => panic!("unexpected error: {other}"),
    }
    // The failure is deterministic when read again.
    assert!(store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .is_err());
}

#[test]
fn file_declaring_a_different_table_is_rejected() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = trade_partition_dir(dir.path()).join("part-misplaced.parquet");
    write_file(
        &path,
        &v1_batch(),
        Some("funding"),
        Some(CURRENT_SCHEMA_VERSION),
    );

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let err = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect_err("wrong quant.table must fail");
    assert!(
        matches!(err, StorageError::CorruptData(_)),
        "unexpected: {err}"
    );
}

#[test]
fn missing_non_nullable_column_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    // v1 layout without the `side` column: `side` is non-nullable in v1 too.
    let mut fields = trades_v1_fields();
    fields.retain(|f| f.name() != "side");
    let schema = Arc::new(Schema::new(fields.clone()));
    let base = trades_v1_batch(trades_v1_fields());
    let columns: Vec<arrow::array::ArrayRef> = base
        .columns()
        .iter()
        .zip(trades_v1_fields().iter())
        .filter(|(_, f)| f.name() != "side")
        .map(|(c, _)| Arc::clone(c))
        .collect();
    let batch = RecordBatch::try_new(schema, columns).expect("batch without side");
    let path = trade_partition_dir(dir.path()).join("part-missing.parquet");
    write_file(&path, &batch, Some("trades"), Some(1));

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let err = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect_err("missing non-nullable column must fail");
    match err {
        StorageError::MissingColumn { table, column } => {
            assert_eq!(table, "trades");
            assert_eq!(column, "side");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn column_type_mismatch_is_reported() {
    let dir = tempfile::tempdir().expect("tempdir");
    let mut fields = trades_v1_fields();
    fields.retain(|f| f.name() != "side");
    fields.push(Field::new("side", DataType::Int64, true));
    let schema = Arc::new(Schema::new(fields));
    let base = trades_v1_batch(trades_v1_fields());
    let columns: Vec<arrow::array::ArrayRef> = base
        .columns()
        .iter()
        .zip(trades_v1_fields().iter())
        .filter(|(_, f)| f.name() != "side")
        .map(|(c, _)| Arc::clone(c))
        .chain(std::iter::once(
            Arc::new(Int64Array::from(vec![1i64])) as arrow::array::ArrayRef
        ))
        .collect();
    let batch = RecordBatch::try_new(schema, columns).expect("batch with wrong side type");
    let path = trade_partition_dir(dir.path()).join("part-wrong-type.parquet");
    write_file(&path, &batch, Some("trades"), Some(1));

    let store = ParquetStore::open(StorageConfig::new(dir.path())).expect("open");
    let err = store
        .read_table(TableKind::Trades, &QueryFilter::new())
        .expect_err("type mismatch must fail");
    match err {
        StorageError::IncompatibleSchema { table, column, .. } => {
            assert_eq!(table, "trades");
            assert_eq!(column, "side");
        }
        other => panic!("unexpected error: {other}"),
    }
}
