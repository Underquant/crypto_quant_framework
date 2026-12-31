//! `ParquetStore`: raw + standardized dual write, deterministic `event_id`
//! dedup, in-memory buffering and atomic Parquet part-file flush.
//!
//! # Write path
//!
//! 1. [`ParquetStore::append_envelope`] computes the deterministic `event_id`
//!    ([`crate::event_id`]), rejects duplicates when dedup is enabled, then
//!    validates and converts the envelope into typed rows
//!    ([`crate::convert::convert_envelope`]). All fallible work happens before
//!    any buffer or seen-set is mutated, so a rejected event leaves no partial
//!    state behind.
//! 2. Rows are buffered per `(table, partition)` until `flush()` or until
//!    `max_buffered_events` is reached.
//! 3. `flush()` writes one `part-<unix_nanos>-<counter>.parquet` per non-empty
//!    group: the file is written under a temporary name in the destination
//!    directory and atomically renamed, so readers never observe half files.
//!
//! Every file carries `quant.table` and `quant.schema_version` metadata (see
//! [`crate::schema`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use parquet::arrow::ArrowWriter;
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;
use quant_events::EventEnvelope;

use crate::config::StorageConfig;
use crate::convert::{build_batch, convert_envelope, Row};
use crate::error::{Result, StorageError};
use crate::event_id::event_id;
use crate::partitioner::PartitionKey;
use crate::reader::{scan_event_ids, table_dir};
use crate::schema::{
    TableKind, CURRENT_SCHEMA_VERSION, SCHEMA_VERSION_METADATA_KEY, TABLE_METADATA_KEY,
};

/// Outcome of [`ParquetStore::append_envelope`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppendOutcome {
    /// Event was buffered for writing (and marked as seen when dedup is on).
    Stored {
        /// Deterministic event id.
        event_id: String,
        /// Number of rows buffered (raw row when enabled + standardized rows,
        /// including one row per order book level).
        rows_buffered: usize,
    },
    /// Event was already stored (dedup enabled and `event_id` already seen);
    /// nothing was buffered.
    Duplicate {
        /// Deterministic event id that collided.
        event_id: String,
    },
}

impl AppendOutcome {
    /// Deterministic id of the event that was processed.
    #[must_use]
    pub fn event_id(&self) -> &str {
        match self {
            Self::Stored { event_id, .. } | Self::Duplicate { event_id } => event_id,
        }
    }

    /// Whether the event was buffered for writing.
    #[must_use]
    pub const fn is_stored(&self) -> bool {
        matches!(self, Self::Stored { .. })
    }

    /// Whether the event was skipped as a duplicate.
    #[must_use]
    pub const fn is_duplicate(&self) -> bool {
        matches!(self, Self::Duplicate { .. })
    }
}

/// Summary of rows/files written by `append_*` + `flush`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteReport {
    /// Events accepted (new rows buffered) since the last report take.
    pub events_stored: usize,
    /// Events skipped because their `event_id` was already seen.
    pub duplicates_skipped: usize,
    /// Rows written to the `raw` table.
    pub raw_rows_written: u64,
    /// Rows written to standardized tables (header rows + level rows).
    pub rows_written: u64,
    /// Parquet files written (one per non-empty `(table, partition)` group).
    pub files_written: usize,
    /// Rows written per table name ([`TableKind::as_str`]); includes `raw`
    /// and `orderbook_*_levels`.
    pub tables: BTreeMap<String, u64>,
}

impl WriteReport {
    /// Merge another report into this one (counters add, `tables` sums per key).
    pub fn merge(&mut self, other: Self) {
        self.events_stored += other.events_stored;
        self.duplicates_skipped += other.duplicates_skipped;
        self.raw_rows_written += other.raw_rows_written;
        self.rows_written += other.rows_written;
        self.files_written += other.files_written;
        for (table, rows) in other.tables {
            *self.tables.entry(table).or_insert(0) += rows;
        }
    }

    /// Rows written to `table` (0 when nothing was written).
    #[must_use]
    pub fn rows_for(&self, table: TableKind) -> u64 {
        self.tables.get(table.as_str()).copied().unwrap_or(0)
    }

    /// `raw_rows_written + rows_written`.
    #[must_use]
    pub const fn total_rows_written(&self) -> u64 {
        self.raw_rows_written + self.rows_written
    }

    /// Whether nothing was written and nothing was skipped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.events_stored == 0
            && self.duplicates_skipped == 0
            && self.files_written == 0
            && self.tables.is_empty()
    }
}

/// Buffered, single-writer Parquet store owning one root directory.
///
/// The store is single-threaded and single-writer: one instance corresponds
/// to one root. Dedup state (when enabled) is restored in [`ParquetStore::open`]
/// from the `event_id` column of existing Parquet files.
#[derive(Debug)]
pub struct ParquetStore {
    pub(crate) config: StorageConfig,
    /// `event_id`s already persisted or buffered (only populated with dedup on).
    seen: HashSet<String>,
    /// Buffered rows keyed by `(table, partition)`.
    buffers: HashMap<(TableKind, PartitionKey), Vec<Row>>,
    /// Events currently buffered (drives auto-flush).
    buffered_events: usize,
    /// Accumulated report since the last `flush()` take.
    report: WriteReport,
    /// Disambiguates part files written within the same nanosecond.
    file_counter: u64,
}

impl ParquetStore {
    /// Open (or initialize) a store at `config.root`.
    ///
    /// Creates the root directory when missing. With dedup enabled, existing
    /// Parquet files are scanned for stored `event_id`s so duplicates are
    /// skipped across process restarts: the `raw` table is scanned when the
    /// raw layer is enabled and non-empty, otherwise the ten standardized
    /// primary tables are scanned.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidConfig`] for an empty root or zero
    ///   `max_buffered_events`.
    /// - [`StorageError::Io`] when the root cannot be created or scanned.
    /// - Read/decoding errors from the dedup restore scan.
    pub fn open(config: StorageConfig) -> Result<Self> {
        config.validate()?;
        fs::create_dir_all(&config.root)?;
        let mut seen = HashSet::new();
        if config.dedup {
            // The raw layer holds exactly one row per stored event, so it is
            // the cheapest complete dedup index. When it is disabled or holds
            // no files (e.g. a root first written with `raw_enabled = false`),
            // fall back to the ten standardized primary tables (level tables
            // only repeat their parent's event_id).
            if config.raw_enabled {
                seen = scan_event_ids(&config.root, TableKind::Raw)?;
            }
            if seen.is_empty() {
                for table in TableKind::STANDARDIZED {
                    if !is_level_table(table) {
                        seen.extend(scan_event_ids(&config.root, table)?);
                    }
                }
            }
        }
        Ok(Self {
            config,
            seen,
            buffers: HashMap::new(),
            buffered_events: 0,
            report: WriteReport::default(),
            file_counter: 0,
        })
    }

    /// Effective configuration.
    #[must_use]
    pub fn config(&self) -> &StorageConfig {
        &self.config
    }

    /// Storage root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.config.root
    }

    /// Number of events currently buffered and not yet flushed.
    #[must_use]
    pub fn buffered_events(&self) -> usize {
        self.buffered_events
    }

    /// Number of distinct `event_id`s known to the dedup index (restored +
    /// buffered). Always 0 when dedup is disabled.
    #[must_use]
    pub fn seen_event_count(&self) -> usize {
        self.seen.len()
    }

    /// Whether `event_id` is known to the dedup index.
    #[must_use]
    pub fn is_seen(&self, event_id: &str) -> bool {
        self.seen.contains(event_id)
    }

    /// Validate, deduplicate and buffer one envelope. When the buffered event
    /// count reaches `max_buffered_events` the buffer is flushed automatically
    /// (its file/row statistics are folded into the next [`ParquetStore::flush`]
    /// report).
    ///
    /// Returns [`AppendOutcome::Duplicate`] (without error) when dedup is
    /// enabled and the deterministic `event_id` was already stored or buffered.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidEvent`] when the envelope fails validation.
    /// - [`StorageError::TimestampOutOfRange`],
    ///   [`StorageError::UnsupportedDecimalPrecision`],
    ///   [`StorageError::DecimalOverflow`],
    ///   [`StorageError::InvalidPartitionValue`] when conversion fails.
    /// - Flush errors from an automatic flush.
    ///
    /// On any error nothing is buffered and the `event_id` stays unseen.
    pub fn append_envelope(&mut self, envelope: &EventEnvelope) -> Result<AppendOutcome> {
        let id = event_id(envelope);
        if self.config.dedup && self.seen.contains(&id) {
            self.report.duplicates_skipped += 1;
            return Ok(AppendOutcome::Duplicate { event_id: id });
        }
        // All fallible conversion happens before any state mutation.
        let records = convert_envelope(envelope, &id, self.config.raw_enabled)?;
        let rows_buffered = records.len();
        for record in records {
            self.buffers
                .entry((record.table, record.partition))
                .or_default()
                .push(record.row);
        }
        if self.config.dedup {
            self.seen.insert(id.clone());
        }
        self.buffered_events += 1;
        self.report.events_stored += 1;
        if self.buffered_events >= self.config.max_buffered_events {
            self.flush_all()?;
        }
        Ok(AppendOutcome::Stored {
            event_id: id,
            rows_buffered,
        })
    }

    /// Append every envelope in order, then flush and return the report.
    ///
    /// Equivalent to calling [`ParquetStore::append_envelope`] for each item
    /// followed by [`ParquetStore::flush`]; the first error aborts and is
    /// returned (already buffered rows stay buffered).
    ///
    /// # Errors
    ///
    /// Same as [`ParquetStore::append_envelope`] and [`ParquetStore::flush`].
    pub fn append_envelopes(&mut self, envelopes: &[EventEnvelope]) -> Result<WriteReport> {
        for envelope in envelopes {
            self.append_envelope(envelope)?;
        }
        self.flush()
    }

    /// Flush every buffered row group to Parquet and return the accumulated
    /// report (event/duplicate counters since the previous `flush` plus the
    /// files and rows written by this flush and any preceding auto-flush).
    ///
    /// Flushing an empty buffer returns a zero report and writes no file.
    ///
    /// # Errors
    ///
    /// - [`StorageError::Arrow`] / [`StorageError::InvalidRow`] when a batch
    ///   cannot be built from buffered rows.
    /// - [`StorageError::Io`] / [`StorageError::Parquet`] on write failures.
    ///
    /// If writing one group fails, that group stays buffered (retry is safe;
    /// files are written under temporary names and renamed only on success)
    /// and statistics of already-written groups remain recorded.
    pub fn flush(&mut self) -> Result<WriteReport> {
        self.flush_all()?;
        Ok(std::mem::take(&mut self.report))
    }

    /// Write all buffered groups in deterministic `(table, partition)` order,
    /// folding file/row statistics into `self.report`.
    fn flush_all(&mut self) -> Result<()> {
        if self.buffers.is_empty() {
            self.buffered_events = 0;
            return Ok(());
        }
        let mut keys: Vec<(TableKind, PartitionKey)> = self.buffers.keys().cloned().collect();
        keys.sort();
        for key in keys {
            let Some(rows) = self.buffers.remove(&key) else {
                continue;
            };
            if rows.is_empty() {
                continue;
            }
            match self.write_group(key.0, &key.1, &rows) {
                Ok(rows_written) => {
                    self.report.files_written += 1;
                    if key.0.is_raw() {
                        self.report.raw_rows_written += rows_written;
                    } else {
                        self.report.rows_written += rows_written;
                    }
                    *self
                        .report
                        .tables
                        .entry(key.0.as_str().to_owned())
                        .or_insert(0) += rows_written;
                }
                Err(err) => {
                    // Keep the unwritten group buffered so a retry can succeed.
                    self.buffers.insert(key, rows);
                    return Err(err);
                }
            }
        }
        self.buffered_events = 0;
        Ok(())
    }

    /// Write one `(table, partition)` group as a single Parquet part file.
    fn write_group(
        &mut self,
        table: TableKind,
        partition: &PartitionKey,
        rows: &[Row],
    ) -> Result<u64> {
        let started = std::time::Instant::now();
        partition.validate()?;
        let batch = build_batch(table, rows)?;
        let row_count = batch.num_rows() as u64;
        if row_count == 0 {
            return Ok(0);
        }

        let dir = table_dir(&self.config.root, table).join(partition.hive_path());
        fs::create_dir_all(&dir)?;

        self.file_counter += 1;
        let unix_nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let file_name = format!("part-{unix_nanos:020}-{:06}.parquet", self.file_counter);
        let final_path = dir.join(&file_name);
        let tmp_path = dir.join(format!(".{file_name}.tmp"));

        let result = write_parquet_file(&tmp_path, &batch, table, &self.config);
        if let Err(err) = result {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, &final_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(StorageError::Io(err));
        }

        tracing::debug!(
            table = table.as_str(),
            partition = %partition.hive_path().display(),
            path = %final_path.display(),
            rows = row_count,
            elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "quant-storage wrote parquet part file"
        );
        Ok(row_count)
    }
}

/// Whether `table` is one of the two level tables (rows are keyed by the
/// parent event's `event_id` and carry no envelope columns of their own).
fn is_level_table(table: TableKind) -> bool {
    matches!(
        table,
        TableKind::OrderBookSnapshotLevels | TableKind::OrderBookDeltaLevels
    )
}

/// Write `batch` to `path` (temporary file) with table metadata and compression.
fn write_parquet_file(
    path: &Path,
    batch: &arrow::record_batch::RecordBatch,
    table: TableKind,
    config: &StorageConfig,
) -> Result<()> {
    let properties = WriterProperties::builder()
        .set_compression(config.compression.parquet_compression())
        .set_key_value_metadata(Some(vec![
            KeyValue::new(TABLE_METADATA_KEY.to_owned(), table.as_str().to_owned()),
            KeyValue::new(
                SCHEMA_VERSION_METADATA_KEY.to_owned(),
                CURRENT_SCHEMA_VERSION.to_string(),
            ),
        ]))
        .set_created_by(format!("quant-storage {}", env!("CARGO_PKG_VERSION")))
        .build();
    let file = File::create(path)?;
    let mut writer = ArrowWriter::try_new(file, batch.schema(), Some(properties))?;
    writer.write(batch)?;
    writer.close()?;
    Ok(())
}

/// Suggested root-relative path for a part file, exposed for tooling that
/// wants to predict or inspect layout: `<layer>/<table?>/<hive path>`.
#[must_use]
pub fn relative_partition_dir(table: TableKind, partition: &PartitionKey) -> PathBuf {
    table_dir(Path::new(""), table).join(partition.hive_path())
}
