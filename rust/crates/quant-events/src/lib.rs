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
        let snapshot = Self {
            symbol,
            timestamp,
            bids,
            asks,
            sequence,
            is_snapshot: true,
        };
        snapshot.validate()?;
        Ok(snapshot)
    }

    /// Validate invariants even when fields were populated via struct literal or serde.
    pub fn validate(&self) -> Result<()> {
        if !self.is_snapshot {
            return Err(QuantError::InvalidEvent(
                "full snapshot must have is_snapshot=true".into(),
            ));
        }
        self.symbol.validate()?;
        self.timestamp.validate()?;
        ensure_sorted_and_positive(&self.bids, true)?;
        ensure_sorted_and_positive(&self.asks, false)?;
        Ok(())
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
        let delta = Self {
            symbol,
            timestamp,
            bids,
            asks,
            first_update_id,
            last_update_id,
            prev_update_id,
            purge: false,
        };
        delta.validate()?;
        Ok(delta)
    }

    /// Return this delta with the venue purge flag set or cleared.
    #[must_use]
    pub const fn with_purge(mut self, purge: bool) -> Self {
        self.purge = purge;
        self
    }

    /// Validate invariants even when fields were populated via struct literal or serde.
    pub fn validate(&self) -> Result<()> {
        self.symbol.validate()?;
        self.timestamp.validate()?;
        if self.first_update_id == 0 || self.last_update_id < self.first_update_id {
            return Err(QuantError::InvalidEvent(format!(
                "invalid update id range U={}, u={}",
                self.first_update_id, self.last_update_id
            )));
        }
        for level in self.bids.iter().chain(self.asks.iter()) {
            if !level.price.is_positive() {
                return Err(QuantError::InvalidEvent(
                    "order book delta price must be positive".into(),
                ));
            }
            if level.quantity.is_negative() {
                return Err(QuantError::InvalidEvent(
                    "order book delta quantity cannot be negative".into(),
                ));
            }
        }
        Ok(())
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

/// Open interest update for a derivative instrument.
///
/// `open_interest` is expressed in the venue's native unit (base quantity or
/// contracts); `open_interest_value` is the optional quote-currency notional.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenInterestEvent {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub open_interest: Decimal,
    pub open_interest_value: Option<Decimal>,
}

impl OpenInterestEvent {
    pub fn validate(&self) -> Result<()> {
        self.symbol.validate()?;
        self.timestamp.validate()?;
        if self.open_interest.is_sign_negative() {
            return Err(QuantError::InvalidEvent(
                "open interest cannot be negative".into(),
            ));
        }
        if let Some(value) = self.open_interest_value {
            if value.is_sign_negative() {
                return Err(QuantError::InvalidEvent(
                    "open interest value cannot be negative".into(),
                ));
            }
        }
        Ok(())
    }
}

/// Forced liquidation event from a derivatives venue.
///
/// `side` is the side of the liquidation order (`Buy` = forced buy / short
/// liquidation, `Sell` = forced sell / long liquidation).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiquidationEvent {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    pub side: TickSide,
    pub price: Price,
    pub quantity: Quantity,
    pub liquidation_id: Option<String>,
}

impl LiquidationEvent {
    pub fn validate(&self) -> Result<()> {
        self.symbol.validate()?;
        self.timestamp.validate()?;
        if !self.price.is_positive() {
            return Err(QuantError::InvalidEvent(
                "liquidation price must be positive".into(),
            ));
        }
        if !self.quantity.is_positive() {
            return Err(QuantError::InvalidEvent(
                "liquidation quantity must be positive".into(),
            ));
        }
        Ok(())
    }
}

/// Instrument metadata / contract-specification snapshot.
///
/// New optional fields may be added over time; readers must treat them as
/// nullable and ignore unknown serialized fields (see P4 schema evolution).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstrumentMetadataEvent {
    pub symbol: InstrumentId,
    pub timestamp: EventTimestamps,
    /// Venue-native listing status, e.g. `"TRADING"` or `"active"`.
    pub status: String,
    pub tick_size: Option<Price>,
    pub lot_size: Option<Quantity>,
    pub contract_size: Option<Quantity>,
    pub max_leverage: Option<Decimal>,
    /// Where this metadata came from, e.g. `"binance_exchange_info"`.
    pub source: String,
}

impl InstrumentMetadataEvent {
    pub fn validate(&self) -> Result<()> {
        self.symbol.validate()?;
        self.timestamp.validate()?;
        if self.status.trim().is_empty() {
            return Err(QuantError::InvalidEvent(
                "instrument metadata status must not be empty".into(),
            ));
        }
        if self.source.trim().is_empty() {
            return Err(QuantError::InvalidEvent(
                "instrument metadata source must not be empty".into(),
            ));
        }
        if let Some(tick_size) = self.tick_size {
            if !tick_size.is_positive() {
                return Err(QuantError::InvalidEvent(
                    "instrument metadata tick_size must be positive".into(),
                ));
            }
        }
        if let Some(lot_size) = self.lot_size {
            if !lot_size.is_positive() {
                return Err(QuantError::InvalidEvent(
                    "instrument metadata lot_size must be positive".into(),
                ));
            }
        }
        if let Some(contract_size) = self.contract_size {
            if !contract_size.is_positive() {
                return Err(QuantError::InvalidEvent(
                    "instrument metadata contract_size must be positive".into(),
                ));
            }
        }
        if let Some(max_leverage) = self.max_leverage {
            if max_leverage.is_sign_negative() {
                return Err(QuantError::InvalidEvent(
                    "instrument metadata max_leverage cannot be negative".into(),
                ));
            }
        }
        Ok(())
    }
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

/// Sequence discontinuity or chain-link (`pu`) mismatch on one instrument stream.
///
/// For a forward gap (`U > last + 1`), `expected_sequence` is `last + 1` and
/// `received_sequence` is the received `U`; `missing_count` counts skipped update ids.
/// For a `pu` mismatch, `expected_sequence` is our last applied `u` and
/// `received_sequence` is the received `pu`; `missing_count` is their absolute difference.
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
    OpenInterest(OpenInterestEvent),
    Liquidation(LiquidationEvent),
    InstrumentMetadata(InstrumentMetadataEvent),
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
            Self::OpenInterest(e) => Some(&e.symbol),
            Self::Liquidation(e) => Some(&e.symbol),
            Self::InstrumentMetadata(e) => Some(&e.symbol),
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
            Self::OpenInterest(e) => Some(&e.timestamp),
            Self::Liquidation(e) => Some(&e.timestamp),
            Self::InstrumentMetadata(e) => Some(&e.timestamp),
            // Candle carries domain open/close times and Gap carries detected_at;
            // the four-basis envelope timestamps live on `EventEnvelope::timestamps`.
            Self::Candle(_) | Self::Gap(_) => None,
        }
    }

    /// Validate the wrapped event after deserialization or field mutation.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::OrderBookSnapshot(e) => e.validate(),
            Self::OrderBookDelta(e) => e.validate(),
            Self::TradeTick(e) => {
                e.symbol.validate()?;
                e.timestamp.validate()
            }
            Self::FundingEvent(e) => {
                e.symbol.validate()?;
                e.timestamp.validate()
            }
            Self::ConnectionState(e) => {
                if let Some(symbol) = &e.symbol {
                    symbol.validate()?;
                }
                e.timestamp.validate()
            }
            Self::Candle(e) => {
                e.symbol.validate()?;
                if e.open_time > e.close_time {
                    return Err(QuantError::InvalidEvent(
                        "candle open_time must not exceed close_time".into(),
                    ));
                }
                Ok(())
            }
            Self::Gap(e) => {
                e.symbol.validate()?;
                if e.detected_at.epoch_ns() <= 0 {
                    return Err(QuantError::InvalidTimestamp(
                        "gap detected_at must be positive".into(),
                    ));
                }
                Ok(())
            }
            Self::OpenInterest(e) => e.validate(),
            Self::Liquidation(e) => e.validate(),
            Self::InstrumentMetadata(e) => e.validate(),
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
        let envelope = Self {
            schema_version: SCHEMA_VERSION,
            sequence,
            timestamps,
            payload,
        };
        envelope.validate()?;
        Ok(envelope)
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
        self.timestamps.validate()?;
        self.payload.validate()
    }
}

fn ensure_sorted_and_positive(levels: &[OrderBookLevel], descending: bool) -> Result<()> {
    for (i, level) in levels.iter().enumerate() {
        if !level.price.is_positive() {
            return Err(QuantError::InvalidEvent(
                "snapshot level price must be positive".into(),
            ));
        }
        if !level.quantity.is_positive() {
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

    #[test]
    fn snapshot_and_delta_reject_non_positive_prices_and_snapshot_false() {
        let neg_price = level("-1", "1");
        assert!(OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![neg_price.clone()],
            vec![],
            Some(1),
        )
        .is_err());
        assert!(OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("100", "0")],
            vec![],
            2,
            2,
            1,
        )
        .is_ok());
        assert!(OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("0", "1")],
            vec![],
            2,
            2,
            1,
        )
        .is_err());

        let mut raw: OrderBookSnapshot = serde_json::from_value(serde_json::json!({
            "symbol": instrument(),
            "timestamp": stamps(),
            "bids": [neg_price],
            "asks": [],
            "sequence": 1,
            "is_snapshot": false,
        }))
        .expect("serde bypasses constructor");
        assert!(raw.validate().is_err());
        raw.is_snapshot = true;
        raw.bids[0].price = Price::new(dec("10"));
        assert!(raw.validate().is_ok());
    }

    fn level(price: &str, qty: &str) -> OrderBookLevel {
        OrderBookLevel::new(Price::new(dec(price)), Quantity::new(dec(qty)))
    }

    #[test]
    fn open_interest_liquidation_and_metadata_roundtrip_and_validate() {
        let oi = MarketEvent::OpenInterest(OpenInterestEvent {
            symbol: instrument(),
            timestamp: stamps(),
            open_interest: dec("12345.678"),
            open_interest_value: Some(dec("512345678.9")),
        });
        let liq = MarketEvent::Liquidation(LiquidationEvent {
            symbol: instrument(),
            timestamp: stamps(),
            side: TickSide::Sell,
            price: Price::new(dec("42000.50")),
            quantity: Quantity::new(dec("0.25")),
            liquidation_id: Some("liq-1".into()),
        });
        let meta = MarketEvent::InstrumentMetadata(InstrumentMetadataEvent {
            symbol: instrument(),
            timestamp: stamps(),
            status: "TRADING".into(),
            tick_size: Some(Price::new(dec("0.10"))),
            lot_size: Some(Quantity::new(dec("0.001"))),
            contract_size: Some(Quantity::new(dec("1"))),
            max_leverage: Some(dec("125")),
            source: "binance_exchange_info".into(),
        });

        for event in [oi, liq, meta] {
            event.validate().expect("valid event");
            let envelope = EventEnvelope::new(1, stamps(), event).expect("valid envelope");
            let json = serde_json::to_string(&envelope).expect("serialize");
            let decoded: EventEnvelope = serde_json::from_str(&json).expect("deserialize");
            decoded.validate().expect("valid decoded");
            assert_eq!(decoded, envelope);
        }
    }

    #[test]
    fn new_events_reject_invalid_fields() {
        let bad_oi = OpenInterestEvent {
            symbol: instrument(),
            timestamp: stamps(),
            open_interest: dec("-1"),
            open_interest_value: None,
        };
        assert!(bad_oi.validate().is_err());

        let bad_liq = LiquidationEvent {
            symbol: instrument(),
            timestamp: stamps(),
            side: TickSide::Buy,
            price: Price::new(dec("0")),
            quantity: Quantity::new(dec("1")),
            liquidation_id: None,
        };
        assert!(bad_liq.validate().is_err());

        let bad_meta = InstrumentMetadataEvent {
            symbol: instrument(),
            timestamp: stamps(),
            status: " ".into(),
            tick_size: None,
            lot_size: None,
            contract_size: None,
            max_leverage: None,
            source: "binance_exchange_info".into(),
        };
        assert!(bad_meta.validate().is_err());
    }
}
