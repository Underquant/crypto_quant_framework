//! Conversion of validated [`EventEnvelope`] values into typed storage rows
//! and Arrow record batches.
//!
//! [`convert_envelope`] turns one envelope into zero or more [`TableRecord`]s:
//! the raw row (`event_envelope` JSON) when the raw layer is enabled plus the
//! standardized table rows. [`build_batch`] materializes buffered rows of one
//! table into a [`RecordBatch`] matching [`TableKind::schema`].
//!
//! # Timestamp resolution
//!
//! - `exchange_ts_ns` column: the payload's own
//!   `EventTimestamps::exchange_ts_ns` when present, otherwise the envelope's
//!   `timestamps.exchange_ts_ns`, otherwise `NULL`. The receive clock is never
//!   substituted into this column.
//! - Effective timestamp for `timestamp_ms` and date/hour partitioning:
//!   the same exchange timestamp when present, otherwise
//!   `envelope.timestamps.receive_ts_ns` (this fallback is used by `Candle`
//!   and `Gap`, whose payloads carry no `EventTimestamps`).
//! - `Candle` and `Gap` payloads have no `EventTimestamps`, so their
//!   `exchange_ts_ns` column comes from the envelope only.
//! - Any timestamp that cannot be represented as `i64` nanoseconds fails with
//!   [`StorageError::TimestampOutOfRange`]; a non-positive effective timestamp
//!   is rejected the same way.

use std::sync::Arc;

use arrow::array::{
    ArrayRef, BooleanArray, Decimal128Array, Int64Array, StringArray, UInt16Array, UInt32Array,
    UInt64Array,
};
use arrow::record_batch::RecordBatch;
use quant_core::TimestampNs;
use quant_events::{
    ConnectionState, EventEnvelope, GapAction, MarketEvent, OrderBookDelta, OrderBookLevel,
    OrderBookSnapshot, TickSide,
};
use rust_decimal::Decimal;

use crate::decimal::{decimal_to_storage, DECIMAL_PRECISION, DECIMAL_SCALE};
use crate::error::{Result, StorageError};
use crate::partitioner::PartitionKey;
use crate::schema::{event_kind_name, TableKind};

/// Nanoseconds per millisecond.
const NS_PER_MS: i128 = 1_000_000;

/// Resolve the exchange timestamp of an envelope in nanoseconds.
///
/// Preference order: payload `EventTimestamps::exchange_ts_ns`, then envelope
/// `timestamps.exchange_ts_ns`. Never falls back to the local receive clock.
#[must_use]
pub fn resolve_exchange_ts_ns(envelope: &EventEnvelope) -> Option<i128> {
    envelope
        .payload
        .timestamps()
        .and_then(|timestamps| timestamps.exchange_ts_ns)
        .or(envelope.timestamps.exchange_ts_ns)
        .map(TimestampNs::epoch_ns)
}

/// Effective timestamp in nanoseconds used for `timestamp_ms` and UTC
/// date/hour partitioning: the resolved exchange timestamp when present,
/// otherwise `envelope.timestamps.receive_ts_ns`.
#[must_use]
pub fn resolve_effective_ts_ns(envelope: &EventEnvelope) -> i128 {
    resolve_exchange_ts_ns(envelope).unwrap_or_else(|| envelope.timestamps.receive_ts_ns.epoch_ns())
}

/// Compute the `timestamp_ms` column value (effective timestamp in epoch
/// milliseconds, floored) without building rows.
///
/// # Errors
///
/// [`StorageError::TimestampOutOfRange`] when the effective timestamp is
/// non-positive or does not fit `i64` milliseconds.
pub fn envelope_timestamp_ms(envelope: &EventEnvelope) -> Result<i64> {
    timestamp_ms_from_ns(resolve_effective_ts_ns(envelope))
}

fn timestamp_ms_from_ns(ns: i128) -> Result<i64> {
    if ns <= 0 {
        return Err(StorageError::TimestampOutOfRange {
            field: "effective_timestamp_ns",
            value: ns,
            target: "positive epoch milliseconds",
        });
    }
    let ms = ns / NS_PER_MS;
    i64::try_from(ms).map_err(|_| StorageError::TimestampOutOfRange {
        field: "timestamp_ms",
        value: ns,
        target: "i64 epoch milliseconds",
    })
}

fn timestamp_ns(field: &'static str, value: i128) -> Result<i64> {
    i64::try_from(value).map_err(|_| StorageError::TimestampOutOfRange {
        field,
        value,
        target: "i64 nanoseconds",
    })
}

fn monotonic_ns(value: u128) -> Result<u64> {
    u64::try_from(value).map_err(|_| StorageError::TimestampOutOfRange {
        field: "monotonic_ns",
        value: i128::try_from(value).unwrap_or(i128::MAX),
        target: "u64 nanoseconds",
    })
}

fn u32_count(field: &'static str, value: usize) -> Result<u32> {
    u32::try_from(value)
        .map_err(|_| StorageError::InvalidEvent(format!("{field} ({value}) exceeds u32::MAX")))
}

/// String form of a tick/liquidation side used in `trades.side` and
/// `liquidations.side`: `BUY` or `SELL`.
#[must_use]
pub const fn tick_side_str(side: TickSide) -> &'static str {
    match side {
        TickSide::Buy => "BUY",
        TickSide::Sell => "SELL",
    }
}

/// SCREAMING_SNAKE_CASE form of a connection state used in
/// `connection_state.state`: `CONNECTED`, `DISCONNECTED`, `RECONNECTING`,
/// `DEGRADED` or `STALE`.
#[must_use]
pub const fn connection_state_str(state: ConnectionState) -> &'static str {
    match state {
        ConnectionState::Connected => "CONNECTED",
        ConnectionState::Disconnected => "DISCONNECTED",
        ConnectionState::Reconnecting => "RECONNECTING",
        ConnectionState::Degraded => "DEGRADED",
        ConnectionState::Stale => "STALE",
    }
}

/// SCREAMING_SNAKE_CASE form of a gap action used in `gaps.action`.
#[must_use]
pub const fn gap_action_str(action: GapAction) -> &'static str {
    match action {
        GapAction::InvalidateBookAndSuspendSignals => "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS",
    }
}

/// Columns shared by every standardized table that has a `timestamp_ms`
/// column (`common columns`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommonRow {
    /// Deterministic event id (32 hex chars).
    pub event_id: String,
    /// `EventEnvelope::schema_version` (event schema, not table schema).
    pub schema_version: u16,
    /// `EventEnvelope::sequence`.
    pub envelope_sequence: u64,
    /// Resolved exchange timestamp column, `None` when absent.
    pub exchange_ts_ns: Option<i64>,
    /// Local receive timestamp.
    pub receive_ts_ns: i64,
    /// Local processing timestamp.
    pub processing_ts_ns: i64,
    /// Process-relative monotonic clock.
    pub monotonic_ns: u64,
    /// Effective timestamp in epoch milliseconds (floor).
    pub timestamp_ms: i64,
    /// Exchange-native symbol (`""` for global events).
    pub native_symbol: String,
}

/// Row of the `raw` table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RawRow {
    /// Deterministic event id.
    pub event_id: String,
    /// `EventEnvelope::schema_version`.
    pub schema_version: u16,
    /// SCREAMING_SNAKE_CASE event kind, e.g. `TRADE_TICK`.
    pub kind: String,
    /// Exact `serde_json::to_string(&EventEnvelope)` payload.
    pub envelope_json: String,
}

/// Row of `orderbook_snapshot_levels` / `orderbook_delta_levels`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LevelRow {
    /// Event id of the owning snapshot/delta.
    pub event_id: String,
    /// `bid` or `ask`.
    pub side: String,
    /// Zero-based level index in the venue's best-first order.
    pub level_index: u32,
    /// Level price.
    pub price: Decimal,
    /// Level quantity.
    pub quantity: Decimal,
}

/// Row of `orderbook_snapshots`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderBookSnapshotRow {
    /// Common columns.
    pub common: CommonRow,
    /// Venue sequence number, when provided.
    pub sequence: Option<u64>,
    /// Always `true` for validated snapshots.
    pub is_snapshot: bool,
    /// Number of bid levels (rows in `orderbook_snapshot_levels` with `side=bid`).
    pub bid_level_count: u32,
    /// Number of ask levels.
    pub ask_level_count: u32,
}

/// Row of `orderbook_deltas`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderBookDeltaRow {
    /// Common columns.
    pub common: CommonRow,
    /// First update id (`U`).
    pub first_update_id: u64,
    /// Last update id (`u`).
    pub last_update_id: u64,
    /// Previous update id (`pu`).
    pub prev_update_id: u64,
    /// Venue purge flag.
    pub purge: bool,
    /// Number of bid levels in this delta.
    pub bid_level_count: u32,
    /// Number of ask levels in this delta.
    pub ask_level_count: u32,
}

/// Row of `trades`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TradeRow {
    /// Common columns.
    pub common: CommonRow,
    /// Trade price.
    pub price: Decimal,
    /// Trade quantity.
    pub quantity: Decimal,
    /// Aggressor side: `BUY` or `SELL`.
    pub side: String,
    /// Venue trade id (schema version 2 column; nullable for v1 files).
    pub trade_id: String,
}

/// Row of `funding`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FundingRow {
    /// Common columns.
    pub common: CommonRow,
    /// Funding rate (may be negative).
    pub funding_rate: Decimal,
    /// Whether the funding rate has been settled.
    pub is_settled: bool,
    /// Next funding time in epoch nanoseconds.
    pub next_funding_time_ns: Option<i64>,
}

/// Row of `candles`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CandleRow {
    /// Common columns.
    pub common: CommonRow,
    /// Candle interval, e.g. `1m`.
    pub interval: String,
    /// Open time in epoch nanoseconds.
    pub open_time_ns: i64,
    /// Close time in epoch nanoseconds.
    pub close_time_ns: i64,
    /// Open price.
    pub open: Decimal,
    /// High price.
    pub high: Decimal,
    /// Low price.
    pub low: Decimal,
    /// Close price.
    pub close: Decimal,
    /// Base volume.
    pub volume: Decimal,
    /// Quote volume, when provided.
    pub quote_volume: Option<Decimal>,
    /// Number of trades in the candle, when provided.
    pub trade_count: Option<u64>,
    /// Whether the candle is final.
    pub is_closed: bool,
}

/// Row of `open_interest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenInterestRow {
    /// Common columns.
    pub common: CommonRow,
    /// Open interest in the venue's native unit.
    pub open_interest: Decimal,
    /// Optional quote-currency notional.
    pub open_interest_value: Option<Decimal>,
}

/// Row of `liquidations`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiquidationRow {
    /// Common columns.
    pub common: CommonRow,
    /// Liquidation order side: `BUY` or `SELL`.
    pub side: String,
    /// Liquidation price.
    pub price: Decimal,
    /// Liquidated quantity.
    pub quantity: Decimal,
    /// Venue liquidation id, when provided.
    pub liquidation_id: Option<String>,
}

/// Row of `instrument_metadata`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstrumentMetadataRow {
    /// Common columns.
    pub common: CommonRow,
    /// Venue-native listing status (e.g. `TRADING`).
    pub status: String,
    /// Tick size, when provided.
    pub tick_size: Option<Decimal>,
    /// Lot size, when provided.
    pub lot_size: Option<Decimal>,
    /// Contract size, when provided.
    pub contract_size: Option<Decimal>,
    /// Maximum leverage, when provided.
    pub max_leverage: Option<Decimal>,
    /// Metadata provenance (e.g. `binance_exchange_info`).
    pub source: String,
}

/// Row of `connection_state`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionStateRow {
    /// Common columns.
    pub common: CommonRow,
    /// `global` or `symbol`.
    pub scope: String,
    /// `CONNECTED`, `DISCONNECTED`, `RECONNECTING`, `DEGRADED` or `STALE`.
    pub state: String,
    /// Optional human-readable reason.
    pub reason: Option<String>,
}

/// Row of `gaps`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GapRow {
    /// Common columns.
    pub common: CommonRow,
    /// Expected sequence number.
    pub expected_sequence: u64,
    /// Received sequence number.
    pub received_sequence: u64,
    /// Number of missing updates.
    pub missing_count: u64,
    /// Detection time in epoch nanoseconds.
    pub detected_at_ns: i64,
    /// Required reaction, e.g. `INVALIDATE_BOOK_AND_SUSPEND_SIGNALS`.
    pub action: String,
}

/// One buffered storage row, tagged by its table shape.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    /// `raw`
    Raw(RawRow),
    /// `orderbook_snapshots`
    OrderBookSnapshot(OrderBookSnapshotRow),
    /// `orderbook_snapshot_levels`
    OrderBookSnapshotLevel(LevelRow),
    /// `orderbook_deltas`
    OrderBookDelta(OrderBookDeltaRow),
    /// `orderbook_delta_levels`
    OrderBookDeltaLevel(LevelRow),
    /// `trades`
    Trade(TradeRow),
    /// `funding`
    Funding(FundingRow),
    /// `candles`
    Candle(CandleRow),
    /// `open_interest`
    OpenInterest(OpenInterestRow),
    /// `liquidations`
    Liquidation(LiquidationRow),
    /// `instrument_metadata`
    InstrumentMetadata(InstrumentMetadataRow),
    /// `connection_state`
    ConnectionState(ConnectionStateRow),
    /// `gaps`
    Gap(GapRow),
}

impl Row {
    /// Table this row belongs to.
    #[must_use]
    pub const fn table(&self) -> TableKind {
        match self {
            Self::Raw(_) => TableKind::Raw,
            Self::OrderBookSnapshot(_) => TableKind::OrderBookSnapshots,
            Self::OrderBookSnapshotLevel(_) => TableKind::OrderBookSnapshotLevels,
            Self::OrderBookDelta(_) => TableKind::OrderBookDeltas,
            Self::OrderBookDeltaLevel(_) => TableKind::OrderBookDeltaLevels,
            Self::Trade(_) => TableKind::Trades,
            Self::Funding(_) => TableKind::Funding,
            Self::Candle(_) => TableKind::Candles,
            Self::OpenInterest(_) => TableKind::OpenInterest,
            Self::Liquidation(_) => TableKind::Liquidations,
            Self::InstrumentMetadata(_) => TableKind::InstrumentMetadata,
            Self::ConnectionState(_) => TableKind::ConnectionState,
            Self::Gap(_) => TableKind::Gaps,
        }
    }
}

/// A storage row together with the table and hive partition it belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TableRecord {
    /// Destination table.
    pub table: TableKind,
    /// Hive partition (venue/market_type/symbol/date/hour).
    pub partition: PartitionKey,
    /// Typed row values.
    pub row: Row,
}

/// Convert a validated envelope into storage records.
///
/// Returns the raw row first (when `include_raw` is `true`) followed by the
/// standardized rows in the order: main table row, then level rows (bids then
/// asks). Nothing is written here; the caller buffers the returned records.
///
/// # Errors
///
/// - [`StorageError::InvalidEvent`] when the envelope fails validation.
/// - [`StorageError::TimestampOutOfRange`] when any timestamp does not fit its
///   column or the effective timestamp is non-positive.
/// - [`StorageError::UnsupportedDecimalPrecision`] /
///   [`StorageError::DecimalOverflow`] for decimals that cannot be stored
///   exactly in `Decimal128(38, 18)`.
/// - [`StorageError::InvalidPartitionValue`] for instrument components that
///   are unsafe as path segments.
pub fn convert_envelope(
    envelope: &EventEnvelope,
    event_id: &str,
    include_raw: bool,
) -> Result<Vec<TableRecord>> {
    envelope
        .validate()
        .map_err(|err| StorageError::InvalidEvent(err.to_string()))?;
    ensure_storable_decimals(&envelope.payload)?;

    let exchange_ts_ns = resolve_exchange_ts_ns(envelope)
        .map(|ns| timestamp_ns("exchange_ts_ns", ns))
        .transpose()?;
    let effective_ns = resolve_effective_ts_ns(envelope);
    let effective_ts_ns = timestamp_ns("effective_timestamp_ns", effective_ns)?;
    if effective_ts_ns <= 0 {
        return Err(StorageError::TimestampOutOfRange {
            field: "effective_timestamp_ns",
            value: effective_ns,
            target: "positive UTC nanoseconds",
        });
    }
    let timestamp_ms = timestamp_ms_from_ns(effective_ns)?;
    let partition = PartitionKey::for_symbol(envelope.payload.symbol(), effective_ts_ns)?;

    let common = CommonRow {
        event_id: event_id.to_owned(),
        schema_version: envelope.schema_version,
        envelope_sequence: envelope.sequence,
        exchange_ts_ns,
        receive_ts_ns: timestamp_ns(
            "receive_ts_ns",
            envelope.timestamps.receive_ts_ns.epoch_ns(),
        )?,
        processing_ts_ns: timestamp_ns(
            "processing_ts_ns",
            envelope.timestamps.processing_ts_ns.epoch_ns(),
        )?,
        monotonic_ns: monotonic_ns(envelope.timestamps.monotonic_ns)?,
        timestamp_ms,
        native_symbol: envelope
            .payload
            .symbol()
            .map(|symbol| symbol.native_symbol.clone())
            .unwrap_or_default(),
    };

    let kind = event_kind_name(&envelope.payload);
    let mut records = Vec::new();
    if include_raw {
        records.push(TableRecord {
            table: TableKind::Raw,
            partition: partition.clone(),
            row: Row::Raw(RawRow {
                event_id: event_id.to_owned(),
                schema_version: envelope.schema_version,
                kind: kind.to_owned(),
                envelope_json: serde_json::to_string(envelope)?,
            }),
        });
    }

    let mut push = |table: TableKind, row: Row| {
        records.push(TableRecord {
            table,
            partition: partition.clone(),
            row,
        });
    };

    match &envelope.payload {
        MarketEvent::OrderBookSnapshot(snapshot) => {
            push_snapshot(&mut push, event_id, &common, snapshot)?;
        }
        MarketEvent::OrderBookDelta(delta) => {
            push_delta(&mut push, event_id, &common, delta)?;
        }
        MarketEvent::TradeTick(trade) => {
            push(
                TableKind::Trades,
                Row::Trade(TradeRow {
                    common,
                    price: trade.price.value(),
                    quantity: trade.quantity.value(),
                    side: tick_side_str(trade.side).to_owned(),
                    trade_id: trade.trade_id.clone(),
                }),
            );
        }
        MarketEvent::FundingEvent(funding) => {
            push(
                TableKind::Funding,
                Row::Funding(FundingRow {
                    common,
                    funding_rate: funding.funding_rate,
                    is_settled: funding.is_settled,
                    next_funding_time_ns: funding
                        .next_funding_time
                        .map(|ts| timestamp_ns("next_funding_time_ns", ts.epoch_ns()))
                        .transpose()?,
                }),
            );
        }
        MarketEvent::Candle(candle) => {
            push(
                TableKind::Candles,
                Row::Candle(CandleRow {
                    common,
                    interval: candle.interval.clone(),
                    open_time_ns: timestamp_ns("open_time_ns", candle.open_time.epoch_ns())?,
                    close_time_ns: timestamp_ns("close_time_ns", candle.close_time.epoch_ns())?,
                    open: candle.open.value(),
                    high: candle.high.value(),
                    low: candle.low.value(),
                    close: candle.close.value(),
                    volume: candle.volume.value(),
                    quote_volume: candle.quote_volume,
                    trade_count: candle.trade_count,
                    is_closed: candle.is_closed,
                }),
            );
        }
        MarketEvent::ConnectionState(state) => {
            push(
                TableKind::ConnectionState,
                Row::ConnectionState(ConnectionStateRow {
                    scope: if state.symbol.is_some() {
                        "symbol".to_owned()
                    } else {
                        "global".to_owned()
                    },
                    state: connection_state_str(state.state).to_owned(),
                    reason: state.reason.clone(),
                    common,
                }),
            );
        }
        MarketEvent::Gap(gap) => {
            push(
                TableKind::Gaps,
                Row::Gap(GapRow {
                    common,
                    expected_sequence: gap.expected_sequence,
                    received_sequence: gap.received_sequence,
                    missing_count: gap.missing_count,
                    detected_at_ns: timestamp_ns("detected_at_ns", gap.detected_at.epoch_ns())?,
                    action: gap_action_str(gap.action).to_owned(),
                }),
            );
        }
        MarketEvent::OpenInterest(open_interest) => {
            push(
                TableKind::OpenInterest,
                Row::OpenInterest(OpenInterestRow {
                    common,
                    open_interest: open_interest.open_interest,
                    open_interest_value: open_interest.open_interest_value,
                }),
            );
        }
        MarketEvent::Liquidation(liquidation) => {
            push(
                TableKind::Liquidations,
                Row::Liquidation(LiquidationRow {
                    common,
                    side: tick_side_str(liquidation.side).to_owned(),
                    price: liquidation.price.value(),
                    quantity: liquidation.quantity.value(),
                    liquidation_id: liquidation.liquidation_id.clone(),
                }),
            );
        }
        MarketEvent::InstrumentMetadata(metadata) => {
            push(
                TableKind::InstrumentMetadata,
                Row::InstrumentMetadata(InstrumentMetadataRow {
                    common,
                    status: metadata.status.clone(),
                    tick_size: metadata.tick_size.map(|price| price.value()),
                    lot_size: metadata.lot_size.map(|quantity| quantity.value()),
                    contract_size: metadata.contract_size.map(|quantity| quantity.value()),
                    max_leverage: metadata.max_leverage,
                    source: metadata.source.clone(),
                }),
            );
        }
    }
    Ok(records)
}

/// Check that every decimal carried by the payload is exactly representable in
/// `Decimal128(38, 18)` before any row is emitted or buffered.
fn ensure_storable_decimals(event: &MarketEvent) -> Result<()> {
    let check = |value: Decimal| -> Result<()> { decimal_to_storage(value).map(|_| ()) };
    let check_optional = |value: Option<Decimal>| -> Result<()> {
        match value {
            Some(inner) => check(inner),
            None => Ok(()),
        }
    };
    let check_levels = |bids: &[OrderBookLevel], asks: &[OrderBookLevel]| -> Result<()> {
        for level in bids.iter().chain(asks.iter()) {
            check(level.price.value())?;
            check(level.quantity.value())?;
        }
        Ok(())
    };
    match event {
        MarketEvent::OrderBookSnapshot(snapshot) => {
            check_levels(&snapshot.bids, &snapshot.asks)?;
        }
        MarketEvent::OrderBookDelta(delta) => {
            check_levels(&delta.bids, &delta.asks)?;
        }
        MarketEvent::TradeTick(trade) => {
            check(trade.price.value())?;
            check(trade.quantity.value())?;
        }
        MarketEvent::FundingEvent(funding) => check(funding.funding_rate)?,
        MarketEvent::Candle(candle) => {
            check(candle.open.value())?;
            check(candle.high.value())?;
            check(candle.low.value())?;
            check(candle.close.value())?;
            check(candle.volume.value())?;
            check_optional(candle.quote_volume)?;
        }
        MarketEvent::ConnectionState(_) | MarketEvent::Gap(_) => {}
        MarketEvent::OpenInterest(open_interest) => {
            check(open_interest.open_interest)?;
            check_optional(open_interest.open_interest_value)?;
        }
        MarketEvent::Liquidation(liquidation) => {
            check(liquidation.price.value())?;
            check(liquidation.quantity.value())?;
        }
        MarketEvent::InstrumentMetadata(metadata) => {
            check_optional(metadata.tick_size.map(|price| price.value()))?;
            check_optional(metadata.lot_size.map(|quantity| quantity.value()))?;
            check_optional(metadata.contract_size.map(|quantity| quantity.value()))?;
            check_optional(metadata.max_leverage)?;
        }
    }
    Ok(())
}

fn push_snapshot(
    push: &mut impl FnMut(TableKind, Row),
    event_id: &str,
    common: &CommonRow,
    snapshot: &OrderBookSnapshot,
) -> Result<()> {
    let bid_level_count = u32_count("bid_level_count", snapshot.bids.len())?;
    let ask_level_count = u32_count("ask_level_count", snapshot.asks.len())?;
    push(
        TableKind::OrderBookSnapshots,
        Row::OrderBookSnapshot(OrderBookSnapshotRow {
            common: common.clone(),
            sequence: snapshot.sequence,
            is_snapshot: snapshot.is_snapshot,
            bid_level_count,
            ask_level_count,
        }),
    );
    push_level_rows(
        push,
        TableKind::OrderBookSnapshotLevels,
        Row::OrderBookSnapshotLevel,
        event_id,
        &snapshot.bids,
        "bid",
    )?;
    push_level_rows(
        push,
        TableKind::OrderBookSnapshotLevels,
        Row::OrderBookSnapshotLevel,
        event_id,
        &snapshot.asks,
        "ask",
    )
}

fn push_delta(
    push: &mut impl FnMut(TableKind, Row),
    event_id: &str,
    common: &CommonRow,
    delta: &OrderBookDelta,
) -> Result<()> {
    let bid_level_count = u32_count("bid_level_count", delta.bids.len())?;
    let ask_level_count = u32_count("ask_level_count", delta.asks.len())?;
    push(
        TableKind::OrderBookDeltas,
        Row::OrderBookDelta(OrderBookDeltaRow {
            common: common.clone(),
            first_update_id: delta.first_update_id,
            last_update_id: delta.last_update_id,
            prev_update_id: delta.prev_update_id,
            purge: delta.purge,
            bid_level_count,
            ask_level_count,
        }),
    );
    push_level_rows(
        push,
        TableKind::OrderBookDeltaLevels,
        Row::OrderBookDeltaLevel,
        event_id,
        &delta.bids,
        "bid",
    )?;
    push_level_rows(
        push,
        TableKind::OrderBookDeltaLevels,
        Row::OrderBookDeltaLevel,
        event_id,
        &delta.asks,
        "ask",
    )
}

fn push_level_rows(
    push: &mut impl FnMut(TableKind, Row),
    table: TableKind,
    wrap: fn(LevelRow) -> Row,
    event_id: &str,
    levels: &[OrderBookLevel],
    side: &str,
) -> Result<()> {
    for (index, level) in levels.iter().enumerate() {
        let level_index = u32::try_from(index).map_err(|_| {
            StorageError::InvalidEvent(format!("order book level index {index} exceeds u32::MAX"))
        })?;
        push(
            table,
            wrap(LevelRow {
                event_id: event_id.to_owned(),
                side: side.to_owned(),
                level_index,
                price: level.price.value(),
                quantity: level.quantity.value(),
            }),
        );
    }
    Ok(())
}

/// Materialize rows of one table into an Arrow [`RecordBatch`] using the
/// current schema of `table`.
///
/// Rows keep their input order. Every row must belong to `table`.
///
/// # Errors
///
/// - [`StorageError::InvalidRow`] when a row variant does not match `table`.
/// - [`StorageError::UnsupportedDecimalPrecision`] /
///   [`StorageError::DecimalOverflow`] when a decimal cannot be stored.
/// - [`StorageError::Arrow`] when Arrow rejects the batch.
pub fn build_batch(table: TableKind, rows: &[Row]) -> Result<RecordBatch> {
    let schema = table.schema_ref();
    let capacity = rows.len();
    let columns: Vec<ArrayRef> = match table {
        TableKind::Raw => {
            let mut event_ids = Vec::with_capacity(capacity);
            let mut schema_versions = Vec::with_capacity(capacity);
            let mut kinds = Vec::with_capacity(capacity);
            let mut envelope_jsons = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Raw(raw) = row else {
                    return Err(invalid_row(table, "Raw"));
                };
                event_ids.push(raw.event_id.clone());
                schema_versions.push(raw.schema_version);
                kinds.push(raw.kind.clone());
                envelope_jsons.push(raw.envelope_json.clone());
            }
            vec![
                string_array(event_ids),
                Arc::new(UInt16Array::from(schema_versions)),
                string_array(kinds),
                string_array(envelope_jsons),
            ]
        }
        TableKind::OrderBookSnapshotLevels | TableKind::OrderBookDeltaLevels => {
            let mut event_ids = Vec::with_capacity(capacity);
            let mut sides = Vec::with_capacity(capacity);
            let mut indices = Vec::with_capacity(capacity);
            let mut prices = Vec::with_capacity(capacity);
            let mut quantities = Vec::with_capacity(capacity);
            for row in rows {
                let level = match row {
                    Row::OrderBookSnapshotLevel(level) | Row::OrderBookDeltaLevel(level) => level,
                    _ => return Err(invalid_row(table, "order book level")),
                };
                event_ids.push(level.event_id.clone());
                sides.push(level.side.clone());
                indices.push(level.level_index);
                prices.push(level.price);
                quantities.push(level.quantity);
            }
            vec![
                string_array(event_ids),
                string_array(sides),
                Arc::new(UInt32Array::from(indices)),
                decimal_array(&prices)?,
                decimal_array(&quantities)?,
            ]
        }
        TableKind::OrderBookSnapshots => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut sequences = Vec::with_capacity(capacity);
            let mut flags = Vec::with_capacity(capacity);
            let mut bid_counts = Vec::with_capacity(capacity);
            let mut ask_counts = Vec::with_capacity(capacity);
            for row in rows {
                let Row::OrderBookSnapshot(snapshot) = row else {
                    return Err(invalid_row(table, "order book snapshot"));
                };
                common.push(&snapshot.common);
                sequences.push(snapshot.sequence);
                flags.push(snapshot.is_snapshot);
                bid_counts.push(snapshot.bid_level_count);
                ask_counts.push(snapshot.ask_level_count);
            }
            let mut columns = common.into_arrays();
            columns.push(Arc::new(UInt64Array::from(sequences)));
            columns.push(Arc::new(BooleanArray::from(flags)));
            columns.push(Arc::new(UInt32Array::from(bid_counts)));
            columns.push(Arc::new(UInt32Array::from(ask_counts)));
            columns
        }
        TableKind::OrderBookDeltas => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut first_ids = Vec::with_capacity(capacity);
            let mut last_ids = Vec::with_capacity(capacity);
            let mut prev_ids = Vec::with_capacity(capacity);
            let mut purges = Vec::with_capacity(capacity);
            let mut bid_counts = Vec::with_capacity(capacity);
            let mut ask_counts = Vec::with_capacity(capacity);
            for row in rows {
                let Row::OrderBookDelta(delta) = row else {
                    return Err(invalid_row(table, "order book delta"));
                };
                common.push(&delta.common);
                first_ids.push(delta.first_update_id);
                last_ids.push(delta.last_update_id);
                prev_ids.push(delta.prev_update_id);
                purges.push(delta.purge);
                bid_counts.push(delta.bid_level_count);
                ask_counts.push(delta.ask_level_count);
            }
            let mut columns = common.into_arrays();
            columns.push(Arc::new(UInt64Array::from(first_ids)));
            columns.push(Arc::new(UInt64Array::from(last_ids)));
            columns.push(Arc::new(UInt64Array::from(prev_ids)));
            columns.push(Arc::new(BooleanArray::from(purges)));
            columns.push(Arc::new(UInt32Array::from(bid_counts)));
            columns.push(Arc::new(UInt32Array::from(ask_counts)));
            columns
        }
        TableKind::Trades => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut prices = Vec::with_capacity(capacity);
            let mut quantities = Vec::with_capacity(capacity);
            let mut sides = Vec::with_capacity(capacity);
            let mut trade_ids = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Trade(trade) = row else {
                    return Err(invalid_row(table, "trade"));
                };
                common.push(&trade.common);
                prices.push(trade.price);
                quantities.push(trade.quantity);
                sides.push(trade.side.clone());
                trade_ids.push(trade.trade_id.clone());
            }
            let mut columns = common.into_arrays();
            columns.push(decimal_array(&prices)?);
            columns.push(decimal_array(&quantities)?);
            columns.push(string_array(sides));
            columns.push(string_array(trade_ids));
            columns
        }
        TableKind::Funding => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut rates = Vec::with_capacity(capacity);
            let mut settled = Vec::with_capacity(capacity);
            let mut next_times = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Funding(funding) = row else {
                    return Err(invalid_row(table, "funding"));
                };
                common.push(&funding.common);
                rates.push(funding.funding_rate);
                settled.push(funding.is_settled);
                next_times.push(funding.next_funding_time_ns);
            }
            let mut columns = common.into_arrays();
            columns.push(decimal_array(&rates)?);
            columns.push(Arc::new(BooleanArray::from(settled)));
            columns.push(Arc::new(Int64Array::from(next_times)));
            columns
        }
        TableKind::Candles => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut intervals = Vec::with_capacity(capacity);
            let mut open_times = Vec::with_capacity(capacity);
            let mut close_times = Vec::with_capacity(capacity);
            let mut opens = Vec::with_capacity(capacity);
            let mut highs = Vec::with_capacity(capacity);
            let mut lows = Vec::with_capacity(capacity);
            let mut closes = Vec::with_capacity(capacity);
            let mut volumes = Vec::with_capacity(capacity);
            let mut quote_volumes = Vec::with_capacity(capacity);
            let mut trade_counts = Vec::with_capacity(capacity);
            let mut is_closed_flags = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Candle(candle) = row else {
                    return Err(invalid_row(table, "candle"));
                };
                common.push(&candle.common);
                intervals.push(candle.interval.clone());
                open_times.push(candle.open_time_ns);
                close_times.push(candle.close_time_ns);
                opens.push(candle.open);
                highs.push(candle.high);
                lows.push(candle.low);
                closes.push(candle.close);
                volumes.push(candle.volume);
                quote_volumes.push(candle.quote_volume);
                trade_counts.push(candle.trade_count);
                is_closed_flags.push(candle.is_closed);
            }
            let mut columns = common.into_arrays();
            columns.push(string_array(intervals));
            columns.push(Arc::new(Int64Array::from(open_times)));
            columns.push(Arc::new(Int64Array::from(close_times)));
            columns.push(decimal_array(&opens)?);
            columns.push(decimal_array(&highs)?);
            columns.push(decimal_array(&lows)?);
            columns.push(decimal_array(&closes)?);
            columns.push(decimal_array(&volumes)?);
            columns.push(optional_decimal_array(&quote_volumes)?);
            columns.push(Arc::new(UInt64Array::from(trade_counts)));
            columns.push(Arc::new(BooleanArray::from(is_closed_flags)));
            columns
        }
        TableKind::OpenInterest => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut interests = Vec::with_capacity(capacity);
            let mut values = Vec::with_capacity(capacity);
            for row in rows {
                let Row::OpenInterest(open_interest) = row else {
                    return Err(invalid_row(table, "open interest"));
                };
                common.push(&open_interest.common);
                interests.push(open_interest.open_interest);
                values.push(open_interest.open_interest_value);
            }
            let mut columns = common.into_arrays();
            columns.push(decimal_array(&interests)?);
            columns.push(optional_decimal_array(&values)?);
            columns
        }
        TableKind::Liquidations => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut sides = Vec::with_capacity(capacity);
            let mut prices = Vec::with_capacity(capacity);
            let mut quantities = Vec::with_capacity(capacity);
            let mut liquidation_ids = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Liquidation(liquidation) = row else {
                    return Err(invalid_row(table, "liquidation"));
                };
                common.push(&liquidation.common);
                sides.push(liquidation.side.clone());
                prices.push(liquidation.price);
                quantities.push(liquidation.quantity);
                liquidation_ids.push(liquidation.liquidation_id.clone());
            }
            let mut columns = common.into_arrays();
            columns.push(string_array(sides));
            columns.push(decimal_array(&prices)?);
            columns.push(decimal_array(&quantities)?);
            columns.push(optional_string_array(&liquidation_ids));
            columns
        }
        TableKind::InstrumentMetadata => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut statuses = Vec::with_capacity(capacity);
            let mut tick_sizes = Vec::with_capacity(capacity);
            let mut lot_sizes = Vec::with_capacity(capacity);
            let mut contract_sizes = Vec::with_capacity(capacity);
            let mut max_leverages = Vec::with_capacity(capacity);
            let mut sources = Vec::with_capacity(capacity);
            for row in rows {
                let Row::InstrumentMetadata(metadata) = row else {
                    return Err(invalid_row(table, "instrument metadata"));
                };
                common.push(&metadata.common);
                statuses.push(metadata.status.clone());
                tick_sizes.push(metadata.tick_size);
                lot_sizes.push(metadata.lot_size);
                contract_sizes.push(metadata.contract_size);
                max_leverages.push(metadata.max_leverage);
                sources.push(metadata.source.clone());
            }
            let mut columns = common.into_arrays();
            columns.push(string_array(statuses));
            columns.push(optional_decimal_array(&tick_sizes)?);
            columns.push(optional_decimal_array(&lot_sizes)?);
            columns.push(optional_decimal_array(&contract_sizes)?);
            columns.push(optional_decimal_array(&max_leverages)?);
            columns.push(string_array(sources));
            columns
        }
        TableKind::ConnectionState => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut scopes = Vec::with_capacity(capacity);
            let mut states = Vec::with_capacity(capacity);
            let mut reasons = Vec::with_capacity(capacity);
            for row in rows {
                let Row::ConnectionState(state) = row else {
                    return Err(invalid_row(table, "connection state"));
                };
                common.push(&state.common);
                scopes.push(state.scope.clone());
                states.push(state.state.clone());
                reasons.push(state.reason.clone());
            }
            let mut columns = common.into_arrays();
            columns.push(string_array(scopes));
            columns.push(string_array(states));
            columns.push(optional_string_array(&reasons));
            columns
        }
        TableKind::Gaps => {
            let mut common = CommonColumns::with_capacity(capacity);
            let mut expected = Vec::with_capacity(capacity);
            let mut received = Vec::with_capacity(capacity);
            let mut missing = Vec::with_capacity(capacity);
            let mut detected = Vec::with_capacity(capacity);
            let mut actions = Vec::with_capacity(capacity);
            for row in rows {
                let Row::Gap(gap) = row else {
                    return Err(invalid_row(table, "gap"));
                };
                common.push(&gap.common);
                expected.push(gap.expected_sequence);
                received.push(gap.received_sequence);
                missing.push(gap.missing_count);
                detected.push(gap.detected_at_ns);
                actions.push(gap.action.clone());
            }
            let mut columns = common.into_arrays();
            columns.push(Arc::new(UInt64Array::from(expected)));
            columns.push(Arc::new(UInt64Array::from(received)));
            columns.push(Arc::new(UInt64Array::from(missing)));
            columns.push(Arc::new(Int64Array::from(detected)));
            columns.push(string_array(actions));
            columns
        }
    };
    Ok(RecordBatch::try_new(schema, columns)?)
}

fn invalid_row(table: TableKind, expected: &str) -> StorageError {
    StorageError::InvalidRow {
        table: table.as_str().to_owned(),
        detail: format!("expected a {expected} row"),
    }
}

fn string_array(values: Vec<String>) -> ArrayRef {
    Arc::new(StringArray::from_iter_values(values))
}

fn optional_string_array(values: &[Option<String>]) -> ArrayRef {
    Arc::new(StringArray::from_iter(
        values.iter().map(|value| value.as_deref()),
    ))
}

fn decimal_array(values: &[Decimal]) -> Result<ArrayRef> {
    let scaled = values
        .iter()
        .map(|value| decimal_to_storage(*value))
        .collect::<Result<Vec<i128>>>()?;
    let array =
        Decimal128Array::from(scaled).with_precision_and_scale(DECIMAL_PRECISION, DECIMAL_SCALE)?;
    Ok(Arc::new(array))
}

fn optional_decimal_array(values: &[Option<Decimal>]) -> Result<ArrayRef> {
    let scaled = values
        .iter()
        .map(|value| value.map(decimal_to_storage).transpose())
        .collect::<Result<Vec<Option<i128>>>>()?;
    let array =
        Decimal128Array::from(scaled).with_precision_and_scale(DECIMAL_PRECISION, DECIMAL_SCALE)?;
    Ok(Arc::new(array))
}

/// Column builder for the nine `common columns`.
#[derive(Default)]
struct CommonColumns {
    event_id: Vec<String>,
    schema_version: Vec<u16>,
    envelope_sequence: Vec<u64>,
    exchange_ts_ns: Vec<Option<i64>>,
    receive_ts_ns: Vec<i64>,
    processing_ts_ns: Vec<i64>,
    monotonic_ns: Vec<u64>,
    timestamp_ms: Vec<i64>,
    native_symbol: Vec<String>,
}

impl CommonColumns {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            event_id: Vec::with_capacity(capacity),
            schema_version: Vec::with_capacity(capacity),
            envelope_sequence: Vec::with_capacity(capacity),
            exchange_ts_ns: Vec::with_capacity(capacity),
            receive_ts_ns: Vec::with_capacity(capacity),
            processing_ts_ns: Vec::with_capacity(capacity),
            monotonic_ns: Vec::with_capacity(capacity),
            timestamp_ms: Vec::with_capacity(capacity),
            native_symbol: Vec::with_capacity(capacity),
        }
    }

    fn push(&mut self, common: &CommonRow) {
        self.event_id.push(common.event_id.clone());
        self.schema_version.push(common.schema_version);
        self.envelope_sequence.push(common.envelope_sequence);
        self.exchange_ts_ns.push(common.exchange_ts_ns);
        self.receive_ts_ns.push(common.receive_ts_ns);
        self.processing_ts_ns.push(common.processing_ts_ns);
        self.monotonic_ns.push(common.monotonic_ns);
        self.timestamp_ms.push(common.timestamp_ms);
        self.native_symbol.push(common.native_symbol.clone());
    }

    fn into_arrays(self) -> Vec<ArrayRef> {
        vec![
            string_array(self.event_id),
            Arc::new(UInt16Array::from(self.schema_version)),
            Arc::new(UInt64Array::from(self.envelope_sequence)),
            Arc::new(Int64Array::from(self.exchange_ts_ns)),
            Arc::new(Int64Array::from(self.receive_ts_ns)),
            Arc::new(Int64Array::from(self.processing_ts_ns)),
            Arc::new(UInt64Array::from(self.monotonic_ns)),
            Arc::new(Int64Array::from(self.timestamp_ms)),
            string_array(self.native_symbol),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow::array::Array;
    use quant_core::{decimal_from_str, MarketType, Price, Quantity, VenueId};
    use quant_events::{
        Candle, ConnectionStateEvent, EventTimestamps, FundingEvent, GapEvent, InstrumentId,
        InstrumentMetadataEvent, LiquidationEvent, OpenInterestEvent,
        OrderBookSnapshot as Snapshot, TimestampNs, TradeTick,
    };

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid decimal")
    }

    fn instrument() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("instrument")
    }

    fn stamps() -> EventTimestamps {
        EventTimestamps::new(
            Some(TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts")),
            TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
            TimestampNs::from_epoch_ms(1_700_000_000_600).expect("ts"),
            123,
        )
    }

    fn trade_envelope() -> EventEnvelope {
        EventEnvelope::new(
            1,
            stamps(),
            MarketEvent::TradeTick(TradeTick {
                symbol: instrument(),
                timestamp: stamps(),
                price: Price::new(dec("42000.50")),
                quantity: Quantity::new(dec("0.0123")),
                side: TickSide::Sell,
                trade_id: "t-1".to_owned(),
            }),
        )
        .expect("valid envelope")
    }

    fn level(price: &str, qty: &str) -> OrderBookLevel {
        OrderBookLevel::new(Price::new(dec(price)), Quantity::new(dec(qty)))
    }

    #[test]
    fn envelope_timestamp_ms_uses_exchange_then_receive_fallback() {
        let trade = trade_envelope();
        assert_eq!(
            envelope_timestamp_ms(&trade).expect("ms"),
            1_700_000_000_000
        );

        // A candle has no payload timestamps: envelope exchange ts is used.
        let candle = EventEnvelope::new(
            2,
            EventTimestamps::new(
                Some(TimestampNs::from_epoch_ns(1_700_000_123_456_789)),
                TimestampNs::from_epoch_ms(1_700_000_999_000).expect("ts"),
                TimestampNs::from_epoch_ms(1_700_000_999_000).expect("ts"),
                1,
            ),
            MarketEvent::Candle(Candle {
                symbol: instrument(),
                open_time: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts"),
                close_time: TimestampNs::from_epoch_ms(1_700_000_059_999).expect("ts"),
                interval: "1m".to_owned(),
                open: Price::new(dec("1")),
                high: Price::new(dec("2")),
                low: Price::new(dec("0.5")),
                close: Price::new(dec("1.5")),
                volume: Quantity::new(dec("10")),
                quote_volume: None,
                trade_count: None,
                is_closed: true,
            }),
        )
        .expect("valid candle");
        assert_eq!(envelope_timestamp_ms(&candle).expect("ms"), 1_700_000_123);
        assert_eq!(resolve_exchange_ts_ns(&candle), Some(1_700_000_123_456_789));

        // Without any exchange timestamp the receive clock drives timestamp_ms,
        // but the exchange_ts_ns column stays NULL.
        let global = EventEnvelope::new(
            3,
            EventTimestamps::new(
                None,
                TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                0,
            ),
            MarketEvent::ConnectionState(ConnectionStateEvent {
                symbol: None,
                timestamp: EventTimestamps::new(
                    None,
                    TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                    TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                    0,
                ),
                state: ConnectionState::Connected,
                reason: None,
            }),
        )
        .expect("valid connection state");
        assert_eq!(
            envelope_timestamp_ms(&global).expect("ms"),
            1_700_000_000_500
        );
        assert_eq!(resolve_exchange_ts_ns(&global), None);
        let records = convert_envelope(&global, "id", false).expect("convert");
        assert_eq!(records.len(), 1);
        match &records[0].row {
            Row::ConnectionState(state) => {
                assert_eq!(state.common.exchange_ts_ns, None);
                assert_eq!(state.common.timestamp_ms, 1_700_000_000_500);
                assert_eq!(state.common.native_symbol, "");
                assert_eq!(state.scope, "global");
                assert_eq!(state.state, "CONNECTED");
            }
            other => panic!("unexpected row {other:?}"),
        }
        assert_eq!(records[0].partition.venue, "_global");
        assert_eq!(records[0].partition.market_type, "_none");
        assert_eq!(records[0].partition.symbol, "_global");
    }

    #[test]
    fn trade_conversion_emits_raw_and_standardized_rows() {
        let envelope = trade_envelope();
        let records = convert_envelope(&envelope, "abc", true).expect("convert");
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].table, TableKind::Raw);
        assert_eq!(records[1].table, TableKind::Trades);
        match &records[0].row {
            Row::Raw(raw) => {
                assert_eq!(raw.kind, "TRADE_TICK");
                let decoded: EventEnvelope =
                    serde_json::from_str(&raw.envelope_json).expect("json");
                assert_eq!(&decoded, &envelope);
            }
            other => panic!("unexpected row {other:?}"),
        }
        match &records[1].row {
            Row::Trade(trade) => {
                assert_eq!(trade.side, "SELL");
                assert_eq!(trade.trade_id, "t-1");
                assert_eq!(trade.price, dec("42000.50"));
                assert_eq!(trade.quantity, dec("0.0123"));
                assert_eq!(trade.common.timestamp_ms, 1_700_000_000_000);
                assert_eq!(trade.common.exchange_ts_ns, Some(1_700_000_000_000_000_000));
                assert_eq!(trade.common.receive_ts_ns, 1_700_000_000_500_000_000);
                assert_eq!(trade.common.native_symbol, "BTCUSDT");
                assert_eq!(trade.common.schema_version, 1);
                assert_eq!(trade.common.envelope_sequence, 1);
            }
            other => panic!("unexpected row {other:?}"),
        }
        assert_eq!(records[0].partition.symbol, "BTC-USDT");
        assert_eq!(records[0].partition.date, "2023-11-14");
        assert_eq!(records[0].partition.hour, "22");
    }

    #[test]
    fn without_raw_only_standardized_rows_are_emitted() {
        let records = convert_envelope(&trade_envelope(), "abc", false).expect("convert");
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].table, TableKind::Trades);
    }

    #[test]
    fn snapshot_and_delta_levels_are_expanded() {
        let snapshot: OrderBookSnapshot = Snapshot::new(
            instrument(),
            stamps(),
            vec![level("100", "1"), level("99", "2")],
            vec![level("101", "1.5")],
            Some(7),
        )
        .expect("snapshot");
        let envelope = EventEnvelope::new(4, stamps(), MarketEvent::OrderBookSnapshot(snapshot))
            .expect("envelope");
        let records = convert_envelope(&envelope, "snap", true).expect("convert");
        let tables: Vec<TableKind> = records.iter().map(|r| r.table).collect();
        assert_eq!(
            tables,
            vec![
                TableKind::Raw,
                TableKind::OrderBookSnapshots,
                TableKind::OrderBookSnapshotLevels,
                TableKind::OrderBookSnapshotLevels,
                TableKind::OrderBookSnapshotLevels,
            ]
        );
        let levels: Vec<&LevelRow> = records
            .iter()
            .filter_map(|r| match &r.row {
                Row::OrderBookSnapshotLevel(level) => Some(level),
                _ => None,
            })
            .collect();
        assert_eq!(
            levels
                .iter()
                .map(|l| (l.side.as_str(), l.level_index, l.price))
                .collect::<Vec<_>>(),
            vec![
                ("bid", 0, dec("100")),
                ("bid", 1, dec("99")),
                ("ask", 0, dec("101")),
            ]
        );

        let delta = OrderBookDelta {
            symbol: instrument(),
            timestamp: stamps(),
            bids: vec![level("100", "0")],
            asks: vec![],
            first_update_id: 8,
            last_update_id: 9,
            prev_update_id: 7,
            purge: true,
        };
        let envelope =
            EventEnvelope::new(5, stamps(), MarketEvent::OrderBookDelta(delta)).expect("envelope");
        let records = convert_envelope(&envelope, "delta", false).expect("convert");
        let tables: Vec<TableKind> = records.iter().map(|r| r.table).collect();
        assert_eq!(
            tables,
            vec![TableKind::OrderBookDeltas, TableKind::OrderBookDeltaLevels]
        );
        match &records[0].row {
            Row::OrderBookDelta(row) => {
                assert!(row.purge);
                assert_eq!(row.bid_level_count, 1);
                assert_eq!(row.ask_level_count, 0);
                assert_eq!(row.prev_update_id, 7);
            }
            other => panic!("unexpected row {other:?}"),
        }
    }

    #[test]
    fn every_event_kind_maps_to_a_standardized_table() {
        let cases: Vec<(MarketEvent, TableKind, &str)> = vec![
            (
                MarketEvent::FundingEvent(FundingEvent {
                    symbol: instrument(),
                    timestamp: stamps(),
                    funding_rate: dec("-0.0003"),
                    is_settled: true,
                    next_funding_time: Some(
                        TimestampNs::from_epoch_ms(1_700_028_800_000).expect("ts"),
                    ),
                }),
                TableKind::Funding,
                "FUNDING_EVENT",
            ),
            (
                MarketEvent::Candle(Candle {
                    symbol: instrument(),
                    open_time: TimestampNs::from_epoch_ms(1_699_999_980_000).expect("ts"),
                    close_time: TimestampNs::from_epoch_ms(1_700_000_039_999).expect("ts"),
                    interval: "1m".to_owned(),
                    open: Price::new(dec("1")),
                    high: Price::new(dec("2")),
                    low: Price::new(dec("0.5")),
                    close: Price::new(dec("1.5")),
                    volume: Quantity::new(dec("10")),
                    quote_volume: Some(dec("15")),
                    trade_count: Some(3),
                    is_closed: false,
                }),
                TableKind::Candles,
                "CANDLE",
            ),
            (
                MarketEvent::OpenInterest(OpenInterestEvent {
                    symbol: instrument(),
                    timestamp: stamps(),
                    open_interest: dec("12345.678"),
                    open_interest_value: Some(dec("512345678.9")),
                }),
                TableKind::OpenInterest,
                "OPEN_INTEREST",
            ),
            (
                MarketEvent::Liquidation(LiquidationEvent {
                    symbol: instrument(),
                    timestamp: stamps(),
                    side: TickSide::Buy,
                    price: Price::new(dec("42000.50")),
                    quantity: Quantity::new(dec("0.25")),
                    liquidation_id: Some("liq-1".to_owned()),
                }),
                TableKind::Liquidations,
                "LIQUIDATION",
            ),
            (
                MarketEvent::InstrumentMetadata(InstrumentMetadataEvent {
                    symbol: instrument(),
                    timestamp: stamps(),
                    status: "TRADING".to_owned(),
                    tick_size: Some(Price::new(dec("0.10"))),
                    lot_size: Some(Quantity::new(dec("0.001"))),
                    contract_size: None,
                    max_leverage: Some(dec("125")),
                    source: "binance_exchange_info".to_owned(),
                }),
                TableKind::InstrumentMetadata,
                "INSTRUMENT_METADATA",
            ),
            (
                MarketEvent::Gap(GapEvent {
                    symbol: instrument(),
                    expected_sequence: 10,
                    received_sequence: 13,
                    missing_count: 3,
                    detected_at: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts"),
                    action: GapAction::InvalidateBookAndSuspendSignals,
                }),
                TableKind::Gaps,
                "GAP",
            ),
        ];
        for (event, table, kind) in cases {
            let envelope = EventEnvelope::new(1, stamps(), event).expect("valid");
            let records = convert_envelope(&envelope, "id", true).expect("convert");
            assert_eq!(records.len(), 2);
            assert_eq!(records[0].table, TableKind::Raw);
            match &records[0].row {
                Row::Raw(raw) => assert_eq!(raw.kind, kind),
                other => panic!("unexpected row {other:?}"),
            }
            assert_eq!(records[1].table, table);
            assert_eq!(records[1].row.table(), table);
        }
    }

    #[test]
    fn rows_build_batches_with_current_schema() {
        let envelope = trade_envelope();
        let records = convert_envelope(&envelope, "abc", true).expect("convert");
        for record in &records {
            let batch =
                build_batch(record.table, std::slice::from_ref(&record.row)).expect("batch");
            assert_eq!(batch.num_rows(), 1);
            assert_eq!(batch.num_columns(), record.table.schema().fields().len());
            assert_eq!(batch.schema().as_ref(), &record.table.schema());
        }
        // Mismatched row/table pairs are rejected.
        let records = convert_envelope(&trade_envelope(), "abc", true).expect("convert");
        assert!(matches!(
            build_batch(TableKind::Funding, &[records[1].row.clone()]),
            Err(StorageError::InvalidRow { .. })
        ));
    }

    #[test]
    fn trades_batch_contains_exact_decimal_values() {
        let records = convert_envelope(&trade_envelope(), "abc", false).expect("convert");
        let batch = build_batch(TableKind::Trades, &[records[0].row.clone()]).expect("batch");
        let schema = batch.schema();
        let price_col = batch
            .column(schema.index_of("price").expect("price column"))
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .expect("decimal array");
        assert_eq!(price_col.precision(), 38);
        assert_eq!(price_col.scale(), 18);
        assert_eq!(price_col.value(0), 42_000_500_000_000_000_000_000_i128);
        let side_col = batch
            .column(schema.index_of("side").expect("side column"))
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("string array");
        assert_eq!(side_col.value(0), "SELL");
        let trade_id_col = batch
            .column(schema.index_of("trade_id").expect("trade_id column"))
            .as_any()
            .downcast_ref::<StringArray>()
            .expect("string array");
        assert_eq!(trade_id_col.value(0), "t-1");
        // exchange_ts_ns is populated, not null, for events with an exchange ts.
        let exchange_col = batch
            .column(schema.index_of("exchange_ts_ns").expect("exchange column"))
            .as_any()
            .downcast_ref::<Int64Array>()
            .expect("int64 array");
        assert!(!exchange_col.is_null(0));
        assert_eq!(exchange_col.value(0), 1_700_000_000_000_000_000);
    }

    #[test]
    fn invalid_envelope_is_rejected_by_conversion() {
        let mut envelope = trade_envelope();
        envelope.sequence = 0; // invalid: sequences start at 1
        assert!(matches!(
            convert_envelope(&envelope, "abc", true),
            Err(StorageError::InvalidEvent(_))
        ));
    }

    #[test]
    fn unstorable_decimal_precision_is_rejected_before_any_row_is_built() {
        let envelope = EventEnvelope::new(
            1,
            stamps(),
            MarketEvent::TradeTick(TradeTick {
                symbol: instrument(),
                timestamp: stamps(),
                price: Price::new(dec("0.0000000000000000001")),
                quantity: Quantity::new(dec("1")),
                side: TickSide::Buy,
                trade_id: "t-precision".to_owned(),
            }),
        )
        .expect("valid envelope");
        assert!(matches!(
            convert_envelope(&envelope, "abc", true),
            Err(StorageError::UnsupportedDecimalPrecision { .. })
        ));
        // And the batch builder refuses it too.
        let records = convert_envelope(&trade_envelope(), "abc", false).expect("convert");
        let mut row = records[0].row.clone();
        if let Row::Trade(trade) = &mut row {
            trade.price = dec("0.0000000000000000001");
        }
        assert!(matches!(
            build_batch(TableKind::Trades, &[row]),
            Err(StorageError::UnsupportedDecimalPrecision { .. })
        ));
    }

    #[test]
    fn string_mappers_match_documented_conventions() {
        assert_eq!(tick_side_str(TickSide::Buy), "BUY");
        assert_eq!(tick_side_str(TickSide::Sell), "SELL");
        assert_eq!(
            connection_state_str(ConnectionState::Connected),
            "CONNECTED"
        );
        assert_eq!(
            connection_state_str(ConnectionState::Disconnected),
            "DISCONNECTED"
        );
        assert_eq!(
            connection_state_str(ConnectionState::Reconnecting),
            "RECONNECTING"
        );
        assert_eq!(connection_state_str(ConnectionState::Degraded), "DEGRADED");
        assert_eq!(connection_state_str(ConnectionState::Stale), "STALE");
        assert_eq!(
            gap_action_str(GapAction::InvalidateBookAndSuspendSignals),
            "INVALIDATE_BOOK_AND_SUSPEND_SIGNALS"
        );
    }
}
