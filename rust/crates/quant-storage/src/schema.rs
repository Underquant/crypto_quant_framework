//! Arrow schemas for every storage table, table kinds and additive schema
//! evolution.
//!
//! # Table schema versions
//!
//! Every Parquet file carries two custom metadata entries:
//! - `quant.table`: the table name ([`TableKind::as_str`]),
//! - `quant.schema_version`: the table schema version ([`CURRENT_SCHEMA_VERSION`]).
//!
//! Writers always emit [`CURRENT_SCHEMA_VERSION`]. Readers accept files with a
//! version `<= CURRENT_SCHEMA_VERSION` (a missing key means
//! [`LEGACY_SCHEMA_VERSION`] = 1) and project them onto the current schema:
//! columns present in the file are kept (type-checked), columns added since
//! the file was written are filled with typed nulls. Files with a newer
//! version fail with [`StorageError::UnsupportedSchemaVersion`].
//!
//! Version 2 added the nullable `trades.trade_id` column to the version 1
//! layout (`common columns + price + quantity + side`).

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use arrow::array::new_null_array;
use arrow::datatypes::{DataType, Field, Schema, SchemaRef};
use arrow::record_batch::RecordBatch;
use quant_events::MarketEvent;

use crate::decimal::{DECIMAL_PRECISION, DECIMAL_SCALE};
use crate::error::{Result, StorageError};

/// Current table schema version written into `quant.schema_version`.
pub const CURRENT_SCHEMA_VERSION: u16 = 2;
/// Schema version assumed for Parquet files without `quant.schema_version`.
pub const LEGACY_SCHEMA_VERSION: u16 = 1;
/// Parquet key/value metadata key holding [`TableKind::as_str`].
pub const TABLE_METADATA_KEY: &str = "quant.table";
/// Parquet key/value metadata key holding the table schema version.
pub const SCHEMA_VERSION_METADATA_KEY: &str = "quant.schema_version";

/// Directory segment of the raw layer.
pub const RAW_LAYER_DIR: &str = "raw";
/// Directory segment of the standardized layer.
pub const STANDARDIZED_LAYER_DIR: &str = "standardized";

/// Logical tables of the storage layout (12 standardized tables + raw).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TableKind {
    /// L2 order book snapshots, one row per snapshot.
    OrderBookSnapshots,
    /// Price levels of snapshots, one row per level.
    OrderBookSnapshotLevels,
    /// L2 order book deltas, one row per delta.
    OrderBookDeltas,
    /// Price levels of deltas, one row per level.
    OrderBookDeltaLevels,
    /// Trade ticks.
    Trades,
    /// Funding rate events.
    Funding,
    /// OHLCV candles.
    Candles,
    /// Open interest updates.
    OpenInterest,
    /// Forced liquidation events.
    Liquidations,
    /// Instrument metadata snapshots.
    InstrumentMetadata,
    /// Connection state transitions (global or per symbol).
    ConnectionState,
    /// Detected sequence gaps.
    Gaps,
    /// Lossless raw layer (`EventEnvelope` JSON).
    Raw,
}

impl TableKind {
    /// Every table kind, raw last.
    pub const ALL: [TableKind; 13] = [
        TableKind::OrderBookSnapshots,
        TableKind::OrderBookSnapshotLevels,
        TableKind::OrderBookDeltas,
        TableKind::OrderBookDeltaLevels,
        TableKind::Trades,
        TableKind::Funding,
        TableKind::Candles,
        TableKind::OpenInterest,
        TableKind::Liquidations,
        TableKind::InstrumentMetadata,
        TableKind::ConnectionState,
        TableKind::Gaps,
        TableKind::Raw,
    ];

    /// Standardized table names (directories under `<root>/standardized/`).
    pub const STANDARDIZED: [TableKind; 12] = [
        TableKind::OrderBookSnapshots,
        TableKind::OrderBookSnapshotLevels,
        TableKind::OrderBookDeltas,
        TableKind::OrderBookDeltaLevels,
        TableKind::Trades,
        TableKind::Funding,
        TableKind::Candles,
        TableKind::OpenInterest,
        TableKind::Liquidations,
        TableKind::InstrumentMetadata,
        TableKind::ConnectionState,
        TableKind::Gaps,
    ];

    /// Snake-case table name used in directory paths and `quant.table`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OrderBookSnapshots => "orderbook_snapshots",
            Self::OrderBookSnapshotLevels => "orderbook_snapshot_levels",
            Self::OrderBookDeltas => "orderbook_deltas",
            Self::OrderBookDeltaLevels => "orderbook_delta_levels",
            Self::Trades => "trades",
            Self::Funding => "funding",
            Self::Candles => "candles",
            Self::OpenInterest => "open_interest",
            Self::Liquidations => "liquidations",
            Self::InstrumentMetadata => "instrument_metadata",
            Self::ConnectionState => "connection_state",
            Self::Gaps => "gaps",
            Self::Raw => "raw",
        }
    }

    /// Layer directory name: `raw` or `standardized`.
    #[must_use]
    pub const fn layer_dir(self) -> &'static str {
        match self {
            Self::Raw => RAW_LAYER_DIR,
            _ => STANDARDIZED_LAYER_DIR,
        }
    }

    /// Whether this is the raw layer table.
    #[must_use]
    pub const fn is_raw(self) -> bool {
        matches!(self, Self::Raw)
    }

    /// Whether this is a standardized-layer table.
    #[must_use]
    pub const fn is_standardized(self) -> bool {
        !self.is_raw()
    }

    /// Whether this table stores a row-level `timestamp_ms` column.
    ///
    /// Level tables only carry `event_id`/`side`/`level_index`/`price`/`quantity`,
    /// so they can only be filtered by partition (venue/market_type/symbol and
    /// date/hour) — never by a row-level time window.
    #[must_use]
    pub const fn has_timestamp_column(self) -> bool {
        !matches!(
            self,
            Self::OrderBookSnapshotLevels | Self::OrderBookDeltaLevels
        )
    }

    /// SCREAMING_SNAKE_CASE event kind that feeds this table, when there is a
    /// single one. `Raw` stores every kind and returns `None`; level tables
    /// share the event kind of their parent table.
    #[must_use]
    pub const fn source_event_kind(self) -> Option<&'static str> {
        match self {
            Self::OrderBookSnapshots | Self::OrderBookSnapshotLevels => Some("ORDER_BOOK_SNAPSHOT"),
            Self::OrderBookDeltas | Self::OrderBookDeltaLevels => Some("ORDER_BOOK_DELTA"),
            Self::Trades => Some("TRADE_TICK"),
            Self::Funding => Some("FUNDING_EVENT"),
            Self::Candles => Some("CANDLE"),
            Self::OpenInterest => Some("OPEN_INTEREST"),
            Self::Liquidations => Some("LIQUIDATION"),
            Self::InstrumentMetadata => Some("INSTRUMENT_METADATA"),
            Self::ConnectionState => Some("CONNECTION_STATE"),
            Self::Gaps => Some("GAP"),
            Self::Raw => None,
        }
    }

    /// Arrow schema of this table at [`CURRENT_SCHEMA_VERSION`].
    #[must_use]
    pub fn schema(self) -> Schema {
        Schema::new(self.fields())
    }

    /// Shared Arrow schema of this table at [`CURRENT_SCHEMA_VERSION`].
    #[must_use]
    pub fn schema_ref(self) -> SchemaRef {
        Arc::new(self.schema())
    }

    /// Fields of this table at [`CURRENT_SCHEMA_VERSION`].
    #[must_use]
    pub fn fields(self) -> Vec<Field> {
        match self {
            Self::Raw => vec![
                utf8("event_id", false),
                uint16("schema_version", false),
                utf8("kind", false),
                utf8("envelope_json", false),
            ],
            Self::OrderBookSnapshotLevels | Self::OrderBookDeltaLevels => level_fields(),
            Self::OrderBookSnapshots => with_common(vec![
                uint64("sequence", true),
                boolean("is_snapshot", false),
                uint32("bid_level_count", false),
                uint32("ask_level_count", false),
            ]),
            Self::OrderBookDeltas => with_common(vec![
                uint64("first_update_id", false),
                uint64("last_update_id", false),
                uint64("prev_update_id", false),
                boolean("purge", false),
                uint32("bid_level_count", false),
                uint32("ask_level_count", false),
            ]),
            Self::Trades => with_common(vec![
                decimal_field("price", false),
                decimal_field("quantity", false),
                utf8("side", false),
                // Added in schema version 2; nullable so v1 files need no backfill.
                utf8("trade_id", true),
            ]),
            Self::Funding => with_common(vec![
                decimal_field("funding_rate", false),
                boolean("is_settled", false),
                int64("next_funding_time_ns", true),
            ]),
            Self::Candles => with_common(vec![
                utf8("interval", false),
                int64("open_time_ns", false),
                int64("close_time_ns", false),
                decimal_field("open", false),
                decimal_field("high", false),
                decimal_field("low", false),
                decimal_field("close", false),
                decimal_field("volume", false),
                decimal_field("quote_volume", true),
                uint64("trade_count", true),
                boolean("is_closed", false),
            ]),
            Self::OpenInterest => with_common(vec![
                decimal_field("open_interest", false),
                decimal_field("open_interest_value", true),
            ]),
            Self::Liquidations => with_common(vec![
                utf8("side", false),
                decimal_field("price", false),
                decimal_field("quantity", false),
                utf8("liquidation_id", true),
            ]),
            Self::InstrumentMetadata => with_common(vec![
                utf8("status", false),
                decimal_field("tick_size", true),
                decimal_field("lot_size", true),
                decimal_field("contract_size", true),
                decimal_field("max_leverage", true),
                utf8("source", false),
            ]),
            Self::ConnectionState => with_common(vec![
                utf8("scope", false),
                utf8("state", false),
                utf8("reason", true),
            ]),
            Self::Gaps => with_common(vec![
                uint64("expected_sequence", false),
                uint64("received_sequence", false),
                uint64("missing_count", false),
                int64("detected_at_ns", false),
                utf8("action", false),
            ]),
        }
    }
}

impl fmt::Display for TableKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TableKind {
    type Err = StorageError;

    /// Parse a snake-case table name (`trades`, `orderbook_snapshots`, ...).
    ///
    /// The SCREAMING_SNAKE_CASE event kind names (`TRADE_TICK`,
    /// `ORDER_BOOK_SNAPSHOT`, ...) are accepted as aliases and map to the
    /// primary table of that event (snapshots/deltas without their level
    /// tables).
    fn from_str(value: &str) -> Result<Self> {
        let normalized = value.trim();
        match normalized {
            "orderbook_snapshots" => Ok(Self::OrderBookSnapshots),
            "orderbook_snapshot_levels" => Ok(Self::OrderBookSnapshotLevels),
            "orderbook_deltas" => Ok(Self::OrderBookDeltas),
            "orderbook_delta_levels" => Ok(Self::OrderBookDeltaLevels),
            "trades" => Ok(Self::Trades),
            "funding" => Ok(Self::Funding),
            "candles" => Ok(Self::Candles),
            "open_interest" => Ok(Self::OpenInterest),
            "liquidations" => Ok(Self::Liquidations),
            "instrument_metadata" => Ok(Self::InstrumentMetadata),
            "connection_state" => Ok(Self::ConnectionState),
            "gaps" => Ok(Self::Gaps),
            "raw" => Ok(Self::Raw),
            // Event-kind aliases (SCREAMING_SNAKE_CASE).
            "ORDER_BOOK_SNAPSHOT" => Ok(Self::OrderBookSnapshots),
            "ORDER_BOOK_DELTA" => Ok(Self::OrderBookDeltas),
            "TRADE_TICK" => Ok(Self::Trades),
            "FUNDING_EVENT" => Ok(Self::Funding),
            "CANDLE" => Ok(Self::Candles),
            "OPEN_INTEREST" => Ok(Self::OpenInterest),
            "LIQUIDATION" => Ok(Self::Liquidations),
            "INSTRUMENT_METADATA" => Ok(Self::InstrumentMetadata),
            "CONNECTION_STATE" => Ok(Self::ConnectionState),
            "GAP" => Ok(Self::Gaps),
            "RAW" => Ok(Self::Raw),
            other => Err(StorageError::InvalidQuery(format!(
                "unknown table kind {other:?}"
            ))),
        }
    }
}

/// SCREAMING_SNAKE_CASE kind tag stored in the raw layer's `kind` column.
///
/// Values: `ORDER_BOOK_SNAPSHOT`, `ORDER_BOOK_DELTA`, `TRADE_TICK`,
/// `FUNDING_EVENT`, `CANDLE`, `CONNECTION_STATE`, `GAP`, `OPEN_INTEREST`,
/// `LIQUIDATION`, `INSTRUMENT_METADATA`.
#[must_use]
pub fn event_kind_name(event: &MarketEvent) -> &'static str {
    match event {
        MarketEvent::OrderBookSnapshot(_) => "ORDER_BOOK_SNAPSHOT",
        MarketEvent::OrderBookDelta(_) => "ORDER_BOOK_DELTA",
        MarketEvent::TradeTick(_) => "TRADE_TICK",
        MarketEvent::FundingEvent(_) => "FUNDING_EVENT",
        MarketEvent::Candle(_) => "CANDLE",
        MarketEvent::ConnectionState(_) => "CONNECTION_STATE",
        MarketEvent::Gap(_) => "GAP",
        MarketEvent::OpenInterest(_) => "OPEN_INTEREST",
        MarketEvent::Liquidation(_) => "LIQUIDATION",
        MarketEvent::InstrumentMetadata(_) => "INSTRUMENT_METADATA",
    }
}

/// Arrow data type of every decimal column.
#[must_use]
pub const fn decimal_data_type() -> DataType {
    DataType::Decimal128(DECIMAL_PRECISION, DECIMAL_SCALE)
}

fn utf8(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::Utf8, nullable)
}

fn boolean(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::Boolean, nullable)
}

fn uint16(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::UInt16, nullable)
}

fn uint32(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::UInt32, nullable)
}

fn uint64(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::UInt64, nullable)
}

fn int64(name: &str, nullable: bool) -> Field {
    Field::new(name, DataType::Int64, nullable)
}

fn decimal_field(name: &str, nullable: bool) -> Field {
    Field::new(name, decimal_data_type(), nullable)
}

/// `event_id, schema_version, envelope_sequence, exchange_ts_ns, receive_ts_ns,
/// processing_ts_ns, monotonic_ns, timestamp_ms, native_symbol`.
///
/// `schema_version` is the event envelope's schema version
/// (`EventEnvelope::schema_version`); the *table* schema version lives in the
/// Parquet file metadata under `quant.schema_version`.
#[must_use]
pub fn common_fields() -> Vec<Field> {
    vec![
        utf8("event_id", false),
        uint16("schema_version", false),
        uint64("envelope_sequence", false),
        int64("exchange_ts_ns", true),
        int64("receive_ts_ns", false),
        int64("processing_ts_ns", false),
        uint64("monotonic_ns", false),
        int64("timestamp_ms", false),
        utf8("native_symbol", false),
    ]
}

fn with_common(extra: Vec<Field>) -> Vec<Field> {
    let mut fields = common_fields();
    fields.extend(extra);
    fields
}

fn level_fields() -> Vec<Field> {
    vec![
        utf8("event_id", false),
        utf8("side", false),
        uint32("level_index", false),
        decimal_field("price", false),
        decimal_field("quantity", false),
    ]
}

/// Check that a file schema can be projected onto the current table schema.
///
/// Existing columns must have exactly the expected Arrow type; missing
/// nullable columns are allowed (they are filled with nulls by
/// [`project_batch`]); missing non-nullable columns and type mismatches are
/// errors.
///
/// # Errors
///
/// - [`StorageError::IncompatibleSchema`] on a column with a different type.
/// - [`StorageError::MissingColumn`] when a non-nullable column is absent.
pub fn validate_compatible(table: TableKind, file_schema: &Schema, target: &Schema) -> Result<()> {
    for field in target.fields() {
        match file_schema.field_with_name(field.name()) {
            Ok(existing) => {
                if existing.data_type() != field.data_type() {
                    return Err(StorageError::IncompatibleSchema {
                        table: table.as_str().to_owned(),
                        column: field.name().clone(),
                        expected: format!("{:?}", field.data_type()),
                        found: format!("{:?}", existing.data_type()),
                    });
                }
            }
            Err(_) => {
                if !field.is_nullable() {
                    return Err(StorageError::MissingColumn {
                        table: table.as_str().to_owned(),
                        column: field.name().clone(),
                    });
                }
            }
        }
    }
    Ok(())
}

/// Project an Arrow batch in `file_schema` onto `target` (the current table
/// schema), preserving row order.
///
/// Columns present in both are taken as-is (types were checked by
/// [`validate_compatible`]); columns missing from the file are filled with
/// typed null arrays; columns only present in the file are dropped.
///
/// # Errors
///
/// - [`StorageError::IncompatibleSchema`] / [`StorageError::MissingColumn`] as
///   in [`validate_compatible`].
/// - [`StorageError::Arrow`] when the projected batch cannot be built.
pub fn project_batch(
    table: TableKind,
    file_schema: &Schema,
    target: &Schema,
    batch: &RecordBatch,
) -> Result<RecordBatch> {
    validate_compatible(table, file_schema, target)?;
    let row_count = batch.num_rows();
    let mut columns = Vec::with_capacity(target.fields().len());
    for field in target.fields() {
        match file_schema.index_of(field.name()) {
            Ok(index) => columns.push(Arc::clone(batch.column(index))),
            Err(_) => columns.push(new_null_array(field.data_type(), row_count)),
        }
    }
    Ok(RecordBatch::try_new(Arc::new(target.clone()), columns)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn table_kind_names_are_unique_and_roundtrip() {
        let mut names = BTreeSet::new();
        for table in TableKind::ALL {
            let name = table.as_str();
            assert!(names.insert(name), "duplicate table name {name}");
            assert_eq!(name.parse::<TableKind>().expect("roundtrip"), table);
            assert_eq!(table.to_string(), name);
        }
        assert_eq!(names.len(), 13);
        assert_eq!(TableKind::ALL.iter().filter(|t| t.is_raw()).count(), 1);
        assert_eq!(TableKind::STANDARDIZED.len(), 12);
        assert!(TableKind::Raw.is_raw());
        assert!(!TableKind::Trades.is_raw());
        assert_eq!(TableKind::Raw.layer_dir(), "raw");
        assert_eq!(TableKind::Trades.layer_dir(), "standardized");
    }

    #[test]
    fn event_kind_aliases_parse_to_primary_tables() {
        assert_eq!(
            "ORDER_BOOK_SNAPSHOT".parse::<TableKind>().expect("alias"),
            TableKind::OrderBookSnapshots
        );
        assert_eq!(
            "TRADE_TICK".parse::<TableKind>().expect("alias"),
            TableKind::Trades
        );
        assert_eq!(
            "CANDLE".parse::<TableKind>().expect("alias"),
            TableKind::Candles
        );
        assert!("not_a_table".parse::<TableKind>().is_err());
    }

    #[test]
    fn schema_shapes_match_documented_columns() {
        let expected: [(TableKind, usize); 13] = [
            (TableKind::OrderBookSnapshots, 13),
            (TableKind::OrderBookSnapshotLevels, 5),
            (TableKind::OrderBookDeltas, 15),
            (TableKind::OrderBookDeltaLevels, 5),
            (TableKind::Trades, 13),
            (TableKind::Funding, 12),
            (TableKind::Candles, 20),
            (TableKind::OpenInterest, 11),
            (TableKind::Liquidations, 13),
            (TableKind::InstrumentMetadata, 15),
            (TableKind::ConnectionState, 12),
            (TableKind::Gaps, 14),
            (TableKind::Raw, 4),
        ];
        for (table, columns) in expected {
            let schema = table.schema();
            assert_eq!(schema.fields().len(), columns, "column count of {table}");
            assert_eq!(schema.fields().len(), table.fields().len());
        }
        for table in TableKind::STANDARDIZED {
            let schema = table.schema();
            if table.has_timestamp_column() {
                let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
                assert_eq!(
                    &names[..9],
                    &[
                        "event_id",
                        "schema_version",
                        "envelope_sequence",
                        "exchange_ts_ns",
                        "receive_ts_ns",
                        "processing_ts_ns",
                        "monotonic_ns",
                        "timestamp_ms",
                        "native_symbol",
                    ],
                    "common column prefix of {table}"
                );
            }
        }
    }

    #[test]
    fn decimal_columns_are_decimal128_38_18() {
        for table in TableKind::ALL {
            for field in table.schema().fields() {
                if field.name() == "price"
                    || field.name() == "quantity"
                    || field.name() == "funding_rate"
                    || field.name() == "open_interest"
                {
                    assert_eq!(
                        *field.data_type(),
                        DataType::Decimal128(38, 18),
                        "{table}.{}",
                        field.name()
                    );
                }
            }
        }
    }

    #[test]
    fn exchange_ts_and_optional_columns_are_nullable() {
        let common = common_fields();
        let find = |name: &str| {
            common
                .iter()
                .find(|f| f.name() == name)
                .expect("common column present")
                .is_nullable()
        };
        assert!(find("exchange_ts_ns"));
        for name in [
            "event_id",
            "schema_version",
            "envelope_sequence",
            "receive_ts_ns",
            "processing_ts_ns",
            "monotonic_ns",
            "timestamp_ms",
            "native_symbol",
        ] {
            assert!(!find(name), "{name} must be non-nullable");
        }
        let trades = TableKind::Trades.schema();
        let trade_id = trades.field_with_name("trade_id").expect("trade_id column");
        assert!(trade_id.is_nullable());
        assert_eq!(trade_id.data_type(), &DataType::Utf8);
    }

    #[test]
    fn level_table_fields_are_minimal() {
        for table in [
            TableKind::OrderBookSnapshotLevels,
            TableKind::OrderBookDeltaLevels,
        ] {
            let schema = table.schema();
            let names: Vec<&str> = schema.fields().iter().map(|f| f.name().as_str()).collect();
            assert_eq!(
                names,
                vec!["event_id", "side", "level_index", "price", "quantity"]
            );
            assert!(!table.has_timestamp_column());
        }
    }

    #[test]
    fn event_kind_names_cover_every_variant() {
        // Exhaustive match in `event_kind_name` guarantees coverage; check the
        // exact strings here.
        assert_eq!(
            TableKind::ALL
                .iter()
                .filter_map(|t| t.source_event_kind())
                .collect::<BTreeSet<_>>()
                .len(),
            10
        );
        for kind in [
            "ORDER_BOOK_SNAPSHOT",
            "ORDER_BOOK_DELTA",
            "TRADE_TICK",
            "FUNDING_EVENT",
            "CANDLE",
            "CONNECTION_STATE",
            "GAP",
            "OPEN_INTEREST",
            "LIQUIDATION",
            "INSTRUMENT_METADATA",
        ] {
            assert!(kind.parse::<TableKind>().is_ok(), "alias {kind}");
        }
    }
}
