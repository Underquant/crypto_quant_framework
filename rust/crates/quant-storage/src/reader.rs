//! Parquet reader: table reads, partition pruning, time filtering, schema
//! evolution projection and raw-envelope replay.
//!
//! Reads go directly through `ParquetStore`:
//! - [`ParquetStore::read_table`] reads one table into a [`StoredTable`],
//! - [`ParquetStore::read_raw_envelopes`] decodes and validates the raw layer
//!   back into [`EventEnvelope`] values,
//! - [`ParquetStore::list_files`] / [`ParquetStore::table_row_counts`] support
//!   integrity checks.

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};

use arrow::array::{Array, BooleanArray, Int64Array, StringArray};
use arrow::compute::filter_record_batch;
use arrow::datatypes::SchemaRef;
use arrow::record_batch::RecordBatch;
use parquet::arrow::arrow_reader::ParquetRecordBatchReaderBuilder;
use parquet::arrow::ProjectionMask;
use parquet::file::metadata::ParquetMetaData;
use quant_events::EventEnvelope;

use crate::convert::envelope_timestamp_ms;
use crate::error::{Result, StorageError};
use crate::partitioner::{PartitionKey, QueryFilter};
use crate::schema::{
    project_batch, validate_compatible, TableKind, CURRENT_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION,
    SCHEMA_VERSION_METADATA_KEY, TABLE_METADATA_KEY,
};
use crate::writer::ParquetStore;

/// Rows fetched per Arrow record batch while reading Parquet files.
const READ_BATCH_SIZE: usize = 8192;

/// Result of reading one table: current schema, materialized batches and the
/// files that contributed rows.
#[derive(Debug)]
pub struct StoredTable {
    /// Table that was read.
    pub table: TableKind,
    /// Current Arrow schema of `table` (all batches share it).
    pub schema: SchemaRef,
    /// Record batches projected onto `schema`, in file order.
    pub batches: Vec<RecordBatch>,
    /// Parquet files considered for this read (after partition pruning).
    pub files: Vec<PathBuf>,
    /// Total number of rows across `batches`.
    pub rows: usize,
}

impl StoredTable {
    /// Whether no row matched the filter.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows == 0
    }
}

/// Directory holding every Parquet file of `table` under `root`.
///
/// Raw files live in `<root>/raw/...`; standardized files live in
/// `<root>/standardized/<table>/...`.
#[must_use]
pub fn table_dir(root: &Path, table: TableKind) -> PathBuf {
    if table.is_raw() {
        root.join(table.layer_dir())
    } else {
        root.join(table.layer_dir()).join(table.as_str())
    }
}

fn is_parquet_file(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext == "parquet")
        && !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'))
}

fn collect_parquet_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(StorageError::Io(err)),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            collect_parquet_files(&path, out)?;
        } else if file_type.is_file() && is_parquet_file(&path) {
            out.push(path);
        }
    }
    Ok(())
}

/// Enumerate Parquet files of `table` that can contain rows matching `filter`.
///
/// Partition pruning is done on the relative hive path
/// (`venue=.../market_type=.../symbol=.../date=.../hour=...`); files that do
/// not follow the canonical layout are kept and filtered at row level.
/// Results are sorted by path for deterministic read order.
pub(crate) fn table_files(
    root: &Path,
    table: TableKind,
    filter: &QueryFilter,
) -> Result<Vec<PathBuf>> {
    let base = table_dir(root, table);
    let mut files = Vec::new();
    collect_parquet_files(&base, &mut files)?;
    let mut selected = Vec::with_capacity(files.len());
    for path in files {
        let relative = path.strip_prefix(&base).unwrap_or(path.as_path());
        match PartitionKey::from_relative_file_path(relative) {
            Some(partition) => {
                if filter.matches_partition(&partition) {
                    selected.push(path);
                }
            }
            None => selected.push(path),
        }
    }
    selected.sort();
    Ok(selected)
}

/// Metadata extracted from one Parquet file.
#[derive(Clone, Debug, PartialEq, Eq)]
struct FileSchemaMeta {
    table: Option<String>,
    version: u16,
}

fn read_schema_meta(metadata: &ParquetMetaData) -> Result<FileSchemaMeta> {
    let mut table = None;
    let mut version = LEGACY_SCHEMA_VERSION;
    if let Some(entries) = metadata.file_metadata().key_value_metadata() {
        for entry in entries {
            match entry.key.as_str() {
                TABLE_METADATA_KEY => table = entry.value.clone(),
                SCHEMA_VERSION_METADATA_KEY => {
                    if let Some(raw) = &entry.value {
                        version = raw.trim().parse::<u16>().map_err(|_| {
                            StorageError::CorruptData(format!(
                                "invalid {SCHEMA_VERSION_METADATA_KEY} value {raw:?}"
                            ))
                        })?;
                    }
                }
                _ => {}
            }
        }
    }
    Ok(FileSchemaMeta { table, version })
}

/// Check that a file's declared table and schema version are readable by this
/// build. Legacy files without metadata are treated as version 1.
fn check_file_compatible(table: TableKind, path: &Path, meta: &FileSchemaMeta) -> Result<()> {
    if let Some(declared) = &meta.table {
        if declared != table.as_str() {
            return Err(StorageError::CorruptData(format!(
                "file {} declares table {declared:?} but was read as table {:?}",
                path.display(),
                table.as_str()
            )));
        }
    }
    if meta.version > CURRENT_SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchemaVersion {
            table: meta
                .table
                .clone()
                .unwrap_or_else(|| table.as_str().to_owned()),
            found: meta.version,
            supported: CURRENT_SCHEMA_VERSION,
        });
    }
    Ok(())
}

/// Read one Parquet file of `table`, applying schema evolution projection onto
/// the current table schema. Row-level filters are applied by the caller.
pub(crate) fn read_file_batches(table: TableKind, path: &Path) -> Result<Vec<RecordBatch>> {
    let file = File::open(path).map_err(StorageError::Io)?;
    let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
    let meta = read_schema_meta(builder.metadata())?;
    check_file_compatible(table, path, &meta)?;

    let target = table.schema_ref();
    let file_schema = builder.schema().clone();
    validate_compatible(table, file_schema.as_ref(), target.as_ref())?;

    let reader = builder.with_batch_size(READ_BATCH_SIZE).build()?;
    let mut batches = Vec::new();
    for batch in reader {
        let batch = batch?;
        let projected = project_batch(table, file_schema.as_ref(), target.as_ref(), &batch)?;
        if projected.num_rows() > 0 {
            batches.push(projected);
        }
    }
    Ok(batches)
}

fn timestamp_ms_mask(batch: &RecordBatch, filter: &QueryFilter) -> Option<BooleanArray> {
    if filter.start_ns.is_none() && filter.end_ns.is_none() {
        return None;
    }
    let index = batch.schema().index_of("timestamp_ms").ok()?;
    let column = batch
        .column(index)
        .as_any()
        .downcast_ref::<Int64Array>()
        .expect("timestamp_ms column is Int64 by schema");
    let mask: BooleanArray = (0..column.len())
        .map(|row| filter.matches_timestamp_ms(column.value(row)))
        .collect();
    Some(mask)
}

/// Row-level time filter on the `timestamp_ms` column (tables that have one).
fn filter_batch_by_time(batch: RecordBatch, filter: &QueryFilter) -> Result<RecordBatch> {
    match timestamp_ms_mask(&batch, filter) {
        Some(mask) => Ok(filter_record_batch(&batch, &mask)?),
        None => Ok(batch),
    }
}

/// Raw rows do not carry `timestamp_ms`; time filtering decodes each envelope
/// and compares its effective timestamp (same millisecond rule as other
/// tables).
fn filter_raw_batch_by_time(
    batch: RecordBatch,
    path: &Path,
    filter: &QueryFilter,
) -> Result<RecordBatch> {
    if filter.start_ns.is_none() && filter.end_ns.is_none() {
        return Ok(batch);
    }
    let json_index = batch
        .schema()
        .index_of("envelope_json")
        .map_err(|err| StorageError::CorruptData(format!("raw file {}: {err}", path.display())))?;
    let json_column = batch
        .column(json_index)
        .as_any()
        .downcast_ref::<StringArray>()
        .ok_or_else(|| {
            StorageError::CorruptData(format!(
                "raw file {} has a non-Utf8 envelope_json column",
                path.display()
            ))
        })?;
    let mut keep = Vec::with_capacity(batch.num_rows());
    for row in 0..batch.num_rows() {
        let envelope: EventEnvelope =
            serde_json::from_str(json_column.value(row)).map_err(|err| {
                StorageError::CorruptData(format!(
                    "raw file {} row {row}: invalid envelope JSON: {err}",
                    path.display()
                ))
            })?;
        let timestamp_ms = envelope_timestamp_ms(&envelope)?;
        keep.push(filter.matches_timestamp_ms(timestamp_ms));
    }
    let mask = BooleanArray::from(keep);
    Ok(filter_record_batch(&batch, &mask)?)
}

/// Scan one table for already-stored `event_id` values so dedup survives
/// process restarts. Only the `event_id` column is read.
pub(crate) fn scan_event_ids(root: &Path, table: TableKind) -> Result<HashSet<String>> {
    let files = table_files(root, table, &QueryFilter::new())?;
    let mut ids = HashSet::new();
    for path in files {
        let file = File::open(&path).map_err(StorageError::Io)?;
        let builder = ParquetRecordBatchReaderBuilder::try_new(file)?;
        let schema = builder.schema().clone();
        let Ok(index) = schema.index_of("event_id") else {
            return Err(StorageError::CorruptData(format!(
                "file {} of table {} has no event_id column",
                path.display(),
                table.as_str()
            )));
        };
        let mask = ProjectionMask::roots(builder.parquet_schema(), [index]);
        let reader = builder
            .with_projection(mask)
            .with_batch_size(READ_BATCH_SIZE)
            .build()?;
        for batch in reader {
            let batch = batch?;
            let column = batch
                .column(0)
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| {
                    StorageError::CorruptData(format!(
                        "file {} of table {} has a non-Utf8 event_id column",
                        path.display(),
                        table.as_str()
                    ))
                })?;
            for row in 0..column.len() {
                ids.insert(column.value(row).to_owned());
            }
        }
    }
    Ok(ids)
}

impl ParquetStore {
    /// Read one table with partition pruning, row-level time filtering and
    /// schema evolution projection.
    ///
    /// A missing table directory yields an empty [`StoredTable`] carrying the
    /// current schema. `batches` preserve file order (files sorted by path) and
    /// row order within each file. Tables without a `timestamp_ms` column
    /// (the two level tables) are filtered by partition only; the raw table
    /// filters on the decoded envelope's effective timestamp.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidQuery`] when `filter.start_ns > filter.end_ns`.
    /// - [`StorageError::UnsupportedSchemaVersion`] for files newer than
    ///   [`CURRENT_SCHEMA_VERSION`].
    /// - [`StorageError::IncompatibleSchema`] / [`StorageError::MissingColumn`]
    ///   for files that cannot be projected onto the current schema.
    /// - [`StorageError::Io`] / [`StorageError::Parquet`] / [`StorageError::Arrow`]
    ///   for filesystem or decoding failures.
    pub fn read_table(&self, table: TableKind, filter: &QueryFilter) -> Result<StoredTable> {
        filter.validate()?;
        let schema = table.schema_ref();
        let files = table_files(&self.config.root, table, filter)?;
        let mut batches = Vec::new();
        let mut rows = 0usize;
        for path in &files {
            let file_batches = read_file_batches(table, path)?;
            for batch in file_batches {
                let filtered = if table.is_raw() {
                    filter_raw_batch_by_time(batch, path, filter)?
                } else if table.has_timestamp_column() {
                    filter_batch_by_time(batch, filter)?
                } else {
                    batch
                };
                if filtered.num_rows() > 0 {
                    rows += filtered.num_rows();
                    batches.push(filtered);
                }
            }
        }
        Ok(StoredTable {
            table,
            schema,
            batches,
            files,
            rows,
        })
    }

    /// Decode and validate every raw envelope matching `filter`, in file order.
    ///
    /// The returned envelopes equal the values passed to
    /// [`ParquetStore::append_envelope`] (raw layer is a lossless
    /// `EventEnvelope` JSON representation).
    ///
    /// # Errors
    ///
    /// Same read errors as [`ParquetStore::read_table`], plus
    /// [`StorageError::CorruptData`] when a raw row cannot be decoded into a
    /// valid [`EventEnvelope`].
    pub fn read_raw_envelopes(&self, filter: &QueryFilter) -> Result<Vec<EventEnvelope>> {
        let stored = self.read_table(TableKind::Raw, filter)?;
        let mut envelopes = Vec::with_capacity(stored.rows);
        for (batch_index, batch) in stored.batches.iter().enumerate() {
            let column = batch
                .column_by_name("envelope_json")
                .and_then(|column| column.as_any().downcast_ref::<StringArray>())
                .ok_or_else(|| {
                    StorageError::CorruptData(format!(
                        "raw batch {batch_index} has no Utf8 envelope_json column"
                    ))
                })?;
            for row in 0..column.len() {
                let json = column.value(row);
                let envelope: EventEnvelope = serde_json::from_str(json).map_err(|err| {
                    StorageError::CorruptData(format!(
                        "raw batch {batch_index} row {row}: invalid envelope JSON: {err}"
                    ))
                })?;
                envelope.validate().map_err(|err| {
                    StorageError::CorruptData(format!(
                        "raw batch {batch_index} row {row}: invalid envelope: {err}"
                    ))
                })?;
                envelopes.push(envelope);
            }
        }
        Ok(envelopes)
    }

    /// Every Parquet file currently stored for `table`, sorted by path.
    ///
    /// # Errors
    ///
    /// [`StorageError::Io`] when the table directory cannot be traversed.
    pub fn list_files(&self, table: TableKind) -> Result<Vec<PathBuf>> {
        table_files(&self.config.root, table, &QueryFilter::new())
    }

    /// Row count per table (all 13 tables, keyed by [`TableKind::as_str`])
    /// matching `filter`. Raw rows are counted by `read_table(Raw, filter)`.
    ///
    /// # Errors
    ///
    /// Same read errors as [`ParquetStore::read_table`].
    pub fn table_row_counts(&self, filter: &QueryFilter) -> Result<BTreeMap<String, usize>> {
        let mut counts = BTreeMap::new();
        for table in TableKind::ALL {
            let stored = self.read_table(table, filter)?;
            counts.insert(table.as_str().to_owned(), stored.rows);
        }
        Ok(counts)
    }
}
