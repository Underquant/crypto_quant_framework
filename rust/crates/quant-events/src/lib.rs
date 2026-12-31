//! Versioned market event schema for the Rust quant engine.
//!
//! Every event carries [`EventTimestamps`] with separate exchange, receive,
//! processing, and monotonic clocks. [`GapEvent`] and [`ConnectionStateEvent`]
//! are first-class events so downstream consumers can invalidate state and
//! suspend strategy signals instead of acting on incomplete data.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

pub use quant_core::{
    EventTimestamps, InstrumentId, Price, QuantError, Quantity, Result, TimestampNs, SCHEMA_VERSION,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBookLevel {
    pub price: Price,
    pub quantity: Quantity,
}

impl OrderBookLevel {
    #[must_use]
    pub const fn new(price: Price, quantity: Quantity) -> Self {
        Self { price, quantity }
    }
}

/// Point-in-time L2 order book snapshot (or incremental diff in legacy Python).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBookSnapshot {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub bids: Vec<OrderBookLevel>,
    pub asks: Vec<OrderBookLevel>,
    pub sequence: Option<u64>,
    pub is_snapshot: bool,
}

impl OrderBookSnapshot {
    /// Construct a validated full snapshot. Levels must already be sorted best-first.
    pub fn new(
        symbol: InstrumentId,
        timestamp: EventTimestamps,
        bids: Vec<OrderBookLevel>,
        asks: Vec<OrderBookLevel>,
        sequence: Option<u64>,
    ) -> Result<Self> {
        timestamp.validate()?;
        ensure_sorted_and_positive(&bids, true)?;
        ensure_sorted_and_positive(&asks, false)?;
        Ok(Self {
            symbol,
            timestamp,
            bids,
            asks,
            sequence,
            is_snapshot: true,
        })
    }

    #[must_use]
    pub fn best_bid(&self) -> Option<&OrderBookLevel> {
        self.bids.first()
    }

    #[must_use]
    pub fn best_ask(&self) -> Option<&OrderBookLevel> {
        self.asks.first()
    }
}

/// Incremental L2 update with Binance-compatible U/u/pu sequence semantics.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBookDelta {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub bids: Vec<OrderBookLevel>,
    pub asks: Vec<OrderBookLevel>,
    /// First update id in the event (`U` on Binance USD-M Futures).
    pub first_update_id: u64,
    /// Final update id in the event (`u` on Binance USD-M Futures).
    pub last_update_id: u64,
    /// Previous final update id (`pu` on Binance USD-M Futures; 0 when absent).
    pub prev_update_id: u64,
    /// Whether the venue instructs the consumer to purge the book before applying.
    pub purge: bool,
}

impl OrderBookDelta {
    /// Validate ordering and sequence consistency.
    pub fn new(
        symbol: InstrumentId,
        timestamp: EventTimestamps,
        bids: Vec<OrderBookLevel>,
        asks: Vec<OrderBookLevel>,
        first_update_id: u64,
        last_update_id: u64,
        prev_update_id: u64,
    ) -> Result<Self> {
        timestamp.validate()?;
        if first_update_id == 0 || last_update_id < first_update_id {
            return Err(QuantError::InvalidEvent(format!(
                "invalid update id range U={first_update_id}, u={last_update_id}"
            )));
        }
        for level in bids.iter().chain(asks.iter()) {
            if level.quantity.value().is_sign_negative() {
                return Err(QuantError::InvalidEvent(
                    "order book delta quantity cannot be negative".into(),
                ));
            }
        }
        Ok(Self {
            symbol,
            timestamp,
            bids,
            asks,
            first_update_id,
            last_update_id,
            prev_update_id,
            purge: false,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TickSide {
    Buy,
    Sell,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeTick {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub price: Price,
    pub quantity: Quantity,
    pub side: TickSide,
    pub trade_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FundingEvent {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub funding_rate: Decimal,
    pub is_settled: bool,
    pub next_funding_time: Option<TimestampNs>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candle {
    pub symbol: InstrumentId,
    pub open_time: TimestampNs,
    pub close_time: TimestampNs,
    pub interval: String,
    pub open: Price,
    pub high: Price,
    pub low: Price,
    pub close: Price,
    pub volume: Quantity,
    pub quote_volume: Option<Decimal>,
    pub trade_count: Option<u64>,
    pub is_closed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ConnectionState {
    Connected,
    Disconnected,
    Reconnecting,
    Degraded,
    Stale,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionStateEvent {
    pub symbol: Option<InstrumentId>,
    pub timestamp: EventTimestamps,
    pub state: ConnectionState,
    pub reason: Option<String>,
}

/// Required reaction when a sequence gap is detected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GapAction {
    #[default]
    InvalidateBookAndSuspendSignals,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapEvent {
    pub symbol: InstrumentId,
    pub expected_sequence: u64,
    pub received_sequence: u64,
    pub missing_count: u64,
    pub detected_at: TimestampNs,
    pub action: GapAction,
}

/// Tagged union of every market event in the engine.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MarketEvent {
    OrderBookSnapshot(OrderBookSnapshot),
    OrderBookDelta(OrderBookDelta),
    TradeTick(TradeTick),
    FundingEvent(FundingEvent),
    Candle(Candle),
    ConnectionState(ConnectionStateEvent),
    Gap(GapEvent),
}

impl MarketEvent {
    #[must_use]
    pub fn symbol(&self) -> Option<&InstrumentId> {
        match self {
            Self::OrderBookSnapshot(e) => Some(&e.symbol),
            Self::OrderBookDelta(e) => Some(&e.symbol),
            Self::TradeTick(e) => Some(&e.symbol),
            Self::FundingEvent(e) => Some(&e.symbol),
            Self::Candle(e) => Some(&e.symbol),
            Self::ConnectionState(e) => e.symbol.as_ref(),
            Self::Gap(e) => Some(&e.symbol),
        }
    }

    #[must_use]
    pub fn timestamps(&self) -> Option<&EventTimestamps> {
        match self {
            Self::OrderBookSnapshot(e) => Some(&e.timestamp),
            Self::OrderBookDelta(e) => Some(&e.timestamp),
            Self::TradeTick(e) => Some(&e.timestamp),
            Self::FundingEvent(e) => Some(&e.timestamp),
            Self::ConnectionState(e) => Some(&e.timestamp),
            Self::Candle(_) | Self::Gap(_) => None,
        }
    }
}

/// Wire/IPC envelope with schema version and per-stream sequence number.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub schema_version: u16,
    pub sequence: u64,
    pub timestamps: EventTimestamps,
    pub payload: MarketEvent,
}

impl EventEnvelope {
    pub fn new(sequence: u64, timestamps: EventTimestamps, payload: MarketEvent) -> Result<Self> {
        timestamps.validate()?;
        Ok(Self {
            schema_version: SCHEMA_VERSION,
            sequence,
            timestamps,
            payload,
        })
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(QuantError::UnsupportedSchemaVersion(self.schema_version));
        }
        if self.sequence == 0 {
            return Err(QuantError::InvalidEvent(
                "envelope sequence starts at 1".into(),
            ));
        }
        self.timestamps.validate()
    }
}

fn ensure_sorted_and_positive(levels: &[OrderBookLevel], descending: bool) -> Result<()> {
    for (i, level) in levels.iter().enumerate() {
        if level.quantity.value().is_zero() || !level.quantity.value().is_sign_positive() {
            return Err(QuantError::InvalidEvent(
                "snapshot level quantity must be positive".into(),
            ));
        }
        if i > 0 {
            let prev = levels[i - 1].price;
            let curr = level.price;
            let ordered = if descending { prev > curr } else { prev < curr };
            if !ordered {
                return Err(QuantError::InvalidEvent(
                    "snapshot levels must be sorted best-first without duplicates".into(),
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{decimal_from_str, MarketType, VenueId};

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid")
    }

    fn instrument() -> InstrumentId {
        InstrumentId::new(
            VenueId::new("binance").expect("valid"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            "BTCUSDT",
        )
        .expect("valid")
    }

    fn stamps() -> EventTimestamps {
        EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("capture")
    }

    fn snapshot() -> OrderBookSnapshot {
        OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![OrderBookLevel::new(
                Price::new(dec("60000.00")),
                Quantity::new(dec("1.5")),
            )],
            vec![OrderBookLevel::new(
                Price::new(dec("60000.10")),
                Quantity::new(dec("2.0")),
            )],
            Some(42),
        )
        .expect("valid")
    }

    #[test]
    fn snapshot_rejects_unsorted_or_zero_quantity_levels() {
        let bad = OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![
                OrderBookLevel::new(Price::new(dec("100")), Quantity::new(dec("1"))),
                OrderBookLevel::new(Price::new(dec("101")), Quantity::new(dec("1"))),
            ],
            vec![],
            None,
        );
        assert!(bad.is_err());

        let zero_qty = OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![OrderBookLevel::new(
                Price::new(dec("100")),
                Quantity::new(dec("0")),
            )],
            vec![],
            None,
        );
        assert!(zero_qty.is_err());
    }

    #[test]
    fn envelope_json_roundtrip() {
        let envelope = EventEnvelope::new(7, stamps(), MarketEvent::OrderBookSnapshot(snapshot()))
            .expect("valid");
        envelope.validate().expect("valid");
        let json = serde_json::to_string(&envelope).expect("serialize");
        let decoded: EventEnvelope = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(decoded, envelope);
    }

    #[test]
    fn delta_rejects_invalid_sequence_range() {
        let delta = OrderBookDelta::new(instrument(), stamps(), vec![], vec![], 20, 10, 0);
        assert!(delta.is_err());
    }
}
