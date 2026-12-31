//! Error type shared by every `quant-storage` module.
//!
//! Library code never panics: invalid configuration, invalid events, decimal
//! precision problems, unsupported schema versions and I/O failures are all
//! reported as typed [`StorageError`] variants.

use thiserror::Error;

/// Result alias used throughout `quant-storage`.
pub type Result<T> = std::result::Result<T, StorageError>;

/// Errors raised by the storage engine.
#[derive(Debug, Error)]
pub enum StorageError {
    /// Invalid [`crate::StorageConfig`] (empty root, zero buffer size, ...).
    #[error("invalid storage configuration: {0}")]
    InvalidConfig(String),

    /// The event envelope failed [`quant_events::EventEnvelope::validate`].
    #[error("invalid event: {0}")]
    InvalidEvent(String),

    /// A timestamp does not fit the physical column type (`Int64` nanoseconds
    /// or `UInt64` monotonic nanoseconds) or cannot be represented as a UTC
    /// datetime.
    #[error("timestamp out of range for {field}: {value} cannot be represented as {target}")]
    TimestampOutOfRange {
        /// Column or logical field that overflowed.
        field: &'static str,
        /// Offending value in nanoseconds.
        value: i128,
        /// Target representation that was attempted.
        target: &'static str,
    },

    /// A decimal carries more fractional digits than the storage scale
    /// (`Decimal128(38, 18)` supports at most 18 fractional digits).
    #[error("decimal value {value:?} has {scale} fractional digits; storage scale is {max_scale}")]
    UnsupportedDecimalPrecision {
        /// Original value formatted as a decimal string.
        value: String,
        /// Scale (fractional digit count) after normalization.
        scale: u32,
        /// Maximum supported scale (`18`).
        max_scale: u8,
    },

    /// A decimal does not fit `Decimal128(38, 18)` (larger than `10^38 - 1`
    /// scaled by `10^18`).
    #[error("decimal value {value:?} overflows Decimal128({precision}, {scale})")]
    DecimalOverflow {
        /// Original value formatted as a decimal string.
        value: String,
        /// Arrow decimal precision.
        precision: u8,
        /// Arrow decimal scale.
        scale: i8,
    },

    /// A partition component is empty or contains path metacharacters
    /// (`/`, `\`, `=`, NUL, control characters, `.` or `..`).
    #[error("invalid partition value for {field}: {value:?}")]
    InvalidPartitionValue {
        /// Partition field name (`venue`, `market_type`, `symbol`, `date`, `hour`).
        field: &'static str,
        /// Rejected value.
        value: String,
    },

    /// A file was written with a newer table schema version than this build
    /// understands.
    #[error(
        "unsupported schema version {found} for table {table:?} (supported up to {supported})"
    )]
    UnsupportedSchemaVersion {
        /// Table name as stored in `quant.table` / the directory layout.
        table: String,
        /// Version read from the file's `quant.schema_version` metadata.
        found: u16,
        /// Newest version understood by this build.
        supported: u16,
    },

    /// A column present in the file has a different Arrow type than the
    /// current schema expects.
    #[error(
        "incompatible column {column:?} in table {table:?}: expected {expected}, found {found}"
    )]
    IncompatibleSchema {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
        /// Type required by the current schema.
        expected: String,
        /// Type found in the file.
        found: String,
    },

    /// A non-nullable column of the current schema is absent from a file and
    /// therefore cannot be filled with nulls.
    #[error("required non-nullable column {column:?} is missing from table {table:?}")]
    MissingColumn {
        /// Table name.
        table: String,
        /// Column name.
        column: String,
    },

    /// A row passed to [`crate::build_batch`] does not belong to the target
    /// table (internal consistency error).
    #[error("row does not match table {table:?}: {detail}")]
    InvalidRow {
        /// Target table name.
        table: String,
        /// What kind of row was expected.
        detail: String,
    },

    /// A [`crate::QueryFilter`] or SQL helper argument is invalid.
    #[error("invalid query: {0}")]
    InvalidQuery(String),

    /// Stored bytes could not be decoded into the expected representation
    /// (corrupt raw envelope JSON, unreadable metadata, ...).
    #[error("corrupt stored data: {0}")]
    CorruptData(String),

    /// Arrow array/batch construction failure.
    #[error("arrow error: {0}")]
    Arrow(#[from] arrow::error::ArrowError),

    /// Parquet reader/writer failure.
    #[error("parquet error: {0}")]
    Parquet(#[from] parquet::errors::ParquetError),

    /// Filesystem failure.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// Envelope JSON serialization failure.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// DuckDB failure (SQL syntax, missing file, type conversion, ...).
    #[error("duckdb error: {0}")]
    DuckDb(String),
}

impl From<quant_core::QuantError> for StorageError {
    fn from(err: quant_core::QuantError) -> Self {
        Self::InvalidEvent(err.to_string())
    }
}
