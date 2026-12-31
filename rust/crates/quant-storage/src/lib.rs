//! `quant-storage` — P4 data foundation for the Rust quant engine.
//!
//! Arrow/Parquet storage for standardized market data with a lossless raw
//! layer, hive partitioning, deterministic `event_id` deduplication, additive
//! schema evolution and DuckDB query helpers.
//!
//! # Layout
//!
//! ```text
//! <root>/
//! ├── raw/venue=<venue>/market_type=<MT>/symbol=<BASE>-<QUOTE>/date=<YYYY-MM-DD>/hour=<HH>/part-*.parquet
//! └── standardized/
//!     ├── orderbook_snapshots/venue=.../.../part-*.parquet
//!     ├── orderbook_snapshot_levels/...
//!     ├── orderbook_deltas/...
//!     ├── orderbook_delta_levels/...
//!     ├── trades/...
//!     ├── funding/...
//!     ├── candles/...
//!     ├── open_interest/...
//!     ├── liquidations/...
//!     ├── instrument_metadata/...
//!     ├── connection_state/...
//!     └── gaps/...
//! ```
//!
//! Partition columns (`venue`, `market_type`, `symbol`, `date`, `hour`) live
//! only in directory names so DuckDB `read_parquet(..., hive_partitioning=true)`
//! exposes them without clashing with file columns. Global events
//! (`ConnectionState` without a symbol) use `venue=_global/market_type=_none/symbol=_global`.
//!
//! # Quick start
//!
//! ```
//! use quant_storage::{AppendOutcome, ParquetStore, QueryFilter, StorageConfig, TableKind};
//! # fn demo(envelopes: &[quant_events::EventEnvelope], root: &std::path::Path) -> quant_storage::Result<()> {
//! let mut store = ParquetStore::open(StorageConfig::new(root))?;
//! for envelope in envelopes {
//!     match store.append_envelope(envelope)? {
//!         AppendOutcome::Stored { .. } => {}
//!         AppendOutcome::Duplicate { .. } => {}
//!     }
//! }
//! let report = store.flush()?;
//! let trades = store.read_table(TableKind::Trades, &QueryFilter::new().with_venue("binance"))?;
//! assert_eq!(trades.rows, report.rows_for(TableKind::Trades) as usize);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

pub mod config;
pub mod convert;
pub mod decimal;
pub mod duckdb;
pub mod error;
pub mod event_id;
pub mod partitioner;
pub mod reader;
pub mod schema;
pub mod writer;

pub use config::{Compression, StorageConfig};
pub use convert::{
    build_batch, convert_envelope, envelope_timestamp_ms, resolve_effective_ts_ns,
    resolve_exchange_ts_ns, CandleRow, CommonRow, ConnectionStateRow, FundingRow, GapRow,
    InstrumentMetadataRow, LevelRow, LiquidationRow, OpenInterestRow, OrderBookDeltaRow,
    OrderBookSnapshotRow, RawRow, Row, TableRecord, TradeRow,
};
pub use decimal::{decimal_from_storage, decimal_to_storage, DECIMAL_PRECISION, DECIMAL_SCALE};
pub use duckdb::{glob, DuckDbEngine, StorageLayer};
pub use error::{Result, StorageError};
pub use event_id::event_id;
pub use partitioner::{
    utc_date_hour, PartitionKey, QueryFilter, GLOBAL_MARKET_TYPE, GLOBAL_SYMBOL, GLOBAL_VENUE,
    NS_PER_HOUR, NS_PER_MS,
};
pub use reader::{table_dir, StoredTable};
pub use schema::{
    common_fields, decimal_data_type, event_kind_name, TableKind, CURRENT_SCHEMA_VERSION,
    LEGACY_SCHEMA_VERSION, RAW_LAYER_DIR, SCHEMA_VERSION_METADATA_KEY, STANDARDIZED_LAYER_DIR,
    TABLE_METADATA_KEY,
};
pub use writer::{relative_partition_dir, AppendOutcome, ParquetStore, WriteReport};
