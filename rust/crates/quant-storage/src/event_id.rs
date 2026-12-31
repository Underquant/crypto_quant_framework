//! Deterministic `event_id` derivation.
//!
//! `event_id` is the 32-character lower-case hex encoding of a 128-bit FNV-1a
//! hash over the **deterministic business content** of an envelope:
//!
//! 1. event kind tag (`ORDER_BOOK_SNAPSHOT`, `TRADE_TICK`, ...),
//! 2. instrument canonical id (`binance:BTC/USDT:LINEAR_PERPETUAL`) or
//!    `_global` for events without an instrument,
//! 3. exchange timestamp in nanoseconds (`none` when absent),
//! 4. every payload field (levels, update ids, prices/quantities as normalized
//!    decimal strings, sides, reasons, status/source, ...).
//!
//! Local runtime clocks — `receive_ts_ns`, `processing_ts_ns`, `monotonic_ns` —
//! and the envelope `sequence` are deliberately excluded, so replaying the same
//! fixture event (or receiving the same venue event twice at different wall
//! clock times) yields the same `event_id` and is deduplicated. Every field is
//! length-prefixed or tag-prefixed, so concatenation is unambiguous.

use quant_events::{
    Candle, ConnectionStateEvent, EventEnvelope, FundingEvent, GapEvent, InstrumentMetadataEvent,
    LiquidationEvent, MarketEvent, OpenInterestEvent, OrderBookDelta, OrderBookSnapshot, TickSide,
    TradeTick,
};
use rust_decimal::Decimal;

use crate::convert::{connection_state_str, gap_action_str, resolve_exchange_ts_ns, tick_side_str};
use crate::partitioner::GLOBAL_SYMBOL;
use crate::schema::event_kind_name;

const FNV1A_128_OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
const FNV1A_128_PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;

/// Streaming 128-bit FNV-1a hasher with unambiguous field framing.
struct Fnv1a128 {
    state: u128,
}

impl Fnv1a128 {
    fn new() -> Self {
        Self {
            state: FNV1A_128_OFFSET_BASIS,
        }
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u128::from(*byte);
            self.state = self.state.wrapping_mul(FNV1A_128_PRIME);
        }
    }

    /// Length-prefixed byte field (64-bit big-endian length + payload).
    fn field(&mut self, bytes: &[u8]) {
        self.bytes(&(bytes.len() as u64).to_be_bytes());
        self.bytes(bytes);
    }

    fn tag(&mut self, tag: u8) {
        self.bytes(&[tag]);
    }

    fn str(&mut self, value: &str) {
        self.field(value.as_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.field(&value.to_be_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.field(&[u8::from(value)]);
    }

    fn i128(&mut self, value: i128) {
        self.field(&value.to_be_bytes());
    }

    fn opt_str(&mut self, value: Option<&str>) {
        match value {
            Some(text) => {
                self.tag(1);
                self.str(text);
            }
            None => self.tag(0),
        }
    }

    fn opt_u64(&mut self, value: Option<u64>) {
        match value {
            Some(number) => {
                self.tag(1);
                self.u64(number);
            }
            None => self.tag(0),
        }
    }

    fn opt_i128(&mut self, value: Option<i128>) {
        match value {
            Some(number) => {
                self.tag(1);
                self.i128(number);
            }
            None => self.tag(0),
        }
    }

    /// Decimals are framed as their normalized base-10 string, so
    /// `42000.50` and `42000.5` (same value, different scale) hash identically.
    fn decimal(&mut self, value: Decimal) {
        self.str(&value.normalize().to_string());
    }

    fn opt_decimal(&mut self, value: Option<Decimal>) {
        match value {
            Some(number) => {
                self.tag(1);
                self.decimal(number);
            }
            None => self.tag(0),
        }
    }

    fn levels(&mut self, levels: &[quant_events::OrderBookLevel]) {
        self.u64(levels.len() as u64);
        for level in levels {
            self.decimal(level.price.value());
            self.decimal(level.quantity.value());
        }
    }

    fn finish(self) -> String {
        format!("{:032x}", self.state)
    }
}

/// Compute the deterministic identifier of an envelope.
///
/// The result is always 32 lower-case hexadecimal characters. The function is
/// infallible: it hashes whatever fields the envelope currently carries, so it
/// should be called on validated envelopes.
#[must_use]
pub fn event_id(envelope: &EventEnvelope) -> String {
    let mut hasher = Fnv1a128::new();
    let payload = &envelope.payload;
    hasher.str(event_kind_name(payload));
    match payload.symbol() {
        Some(instrument) => hasher.str(&instrument.canonical()),
        None => hasher.str(GLOBAL_SYMBOL),
    }
    hasher.opt_i128(resolve_exchange_ts_ns(envelope));
    match payload {
        MarketEvent::OrderBookSnapshot(event) => hash_snapshot(&mut hasher, event),
        MarketEvent::OrderBookDelta(event) => hash_delta(&mut hasher, event),
        MarketEvent::TradeTick(event) => hash_trade(&mut hasher, event),
        MarketEvent::FundingEvent(event) => hash_funding(&mut hasher, event),
        MarketEvent::Candle(event) => hash_candle(&mut hasher, event),
        MarketEvent::ConnectionState(event) => hash_connection_state(&mut hasher, event),
        MarketEvent::Gap(event) => hash_gap(&mut hasher, event),
        MarketEvent::OpenInterest(event) => hash_open_interest(&mut hasher, event),
        MarketEvent::Liquidation(event) => hash_liquidation(&mut hasher, event),
        MarketEvent::InstrumentMetadata(event) => hash_instrument_metadata(&mut hasher, event),
    }
    hasher.finish()
}

fn hash_snapshot(hasher: &mut Fnv1a128, event: &OrderBookSnapshot) {
    hasher.opt_u64(event.sequence);
    hasher.bool(event.is_snapshot);
    hasher.levels(&event.bids);
    hasher.levels(&event.asks);
}

fn hash_delta(hasher: &mut Fnv1a128, event: &OrderBookDelta) {
    hasher.u64(event.first_update_id);
    hasher.u64(event.last_update_id);
    hasher.u64(event.prev_update_id);
    hasher.bool(event.purge);
    hasher.levels(&event.bids);
    hasher.levels(&event.asks);
}

fn hash_trade(hasher: &mut Fnv1a128, event: &TradeTick) {
    hasher.str(&event.trade_id);
    hasher.str(tick_side_str(event.side));
    hasher.decimal(event.price.value());
    hasher.decimal(event.quantity.value());
}

fn hash_funding(hasher: &mut Fnv1a128, event: &FundingEvent) {
    hasher.decimal(event.funding_rate);
    hasher.bool(event.is_settled);
    hasher.opt_i128(event.next_funding_time.map(|ts| ts.epoch_ns()));
}

fn hash_candle(hasher: &mut Fnv1a128, event: &Candle) {
    hasher.str(&event.interval);
    hasher.i128(event.open_time.epoch_ns());
    hasher.i128(event.close_time.epoch_ns());
    hasher.decimal(event.open.value());
    hasher.decimal(event.high.value());
    hasher.decimal(event.low.value());
    hasher.decimal(event.close.value());
    hasher.decimal(event.volume.value());
    hasher.opt_decimal(event.quote_volume);
    hasher.opt_u64(event.trade_count);
    hasher.bool(event.is_closed);
}

fn hash_connection_state(hasher: &mut Fnv1a128, event: &ConnectionStateEvent) {
    hasher.str(connection_state_str(event.state));
    hasher.opt_str(event.reason.as_deref());
}

fn hash_gap(hasher: &mut Fnv1a128, event: &GapEvent) {
    hasher.u64(event.expected_sequence);
    hasher.u64(event.received_sequence);
    hasher.u64(event.missing_count);
    hasher.i128(event.detected_at.epoch_ns());
    hasher.str(gap_action_str(event.action));
}

fn hash_open_interest(hasher: &mut Fnv1a128, event: &OpenInterestEvent) {
    hasher.decimal(event.open_interest);
    hasher.opt_decimal(event.open_interest_value);
}

fn hash_liquidation(hasher: &mut Fnv1a128, event: &LiquidationEvent) {
    hasher.str(tick_side_str(event.side));
    hasher.decimal(event.price.value());
    hasher.decimal(event.quantity.value());
    hasher.opt_str(event.liquidation_id.as_deref());
}

fn hash_instrument_metadata(hasher: &mut Fnv1a128, event: &InstrumentMetadataEvent) {
    hasher.str(&event.status);
    hasher.opt_decimal(event.tick_size.map(|price| price.value()));
    hasher.opt_decimal(event.lot_size.map(|quantity| quantity.value()));
    hasher.opt_decimal(event.contract_size.map(|quantity| quantity.value()));
    hasher.opt_decimal(event.max_leverage);
    hasher.str(&event.source);
}

/// Whether a tick side is buy or sell (re-exported helper for canonical text).
#[must_use]
pub fn tick_side_name(side: TickSide) -> &'static str {
    tick_side_str(side)
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{decimal_from_str, MarketType, VenueId};
    use quant_events::{
        ConnectionState, ConnectionStateEvent, EventTimestamps, GapAction, OrderBookLevel, Price,
        Quantity, TimestampNs,
    };

    fn dec(value: &str) -> Decimal {
        decimal_from_str(value).expect("valid decimal")
    }

    fn instrument(venue: &str, native: &str) -> quant_events::InstrumentId {
        quant_events::InstrumentId::new(
            VenueId::new(venue).expect("venue"),
            "BTC",
            "USDT",
            MarketType::LinearPerpetual,
            native,
        )
        .expect("instrument")
    }

    fn stamps(exchange_ms: Option<i64>, receive_ms: i64) -> EventTimestamps {
        let receive = TimestampNs::from_epoch_ms(receive_ms).expect("receive ts");
        EventTimestamps::new(
            exchange_ms.map(|ms| TimestampNs::from_epoch_ms(ms).expect("exchange ts")),
            receive,
            receive,
            42,
        )
    }

    fn trade(price: &str, qty: &str, side: TickSide, trade_id: &str) -> MarketEvent {
        MarketEvent::TradeTick(TradeTick {
            symbol: instrument("binance", "BTCUSDT"),
            timestamp: stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            price: Price::new(dec(price)),
            quantity: Quantity::new(dec(qty)),
            side,
            trade_id: trade_id.to_owned(),
        })
    }

    fn envelope(sequence: u64, timestamps: EventTimestamps, payload: MarketEvent) -> EventEnvelope {
        EventEnvelope::new(sequence, timestamps, payload).expect("valid envelope")
    }

    #[test]
    fn event_id_is_32_lower_hex_chars() {
        let event = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.25", TickSide::Buy, "t-1"),
        );
        let id = event_id(&event);
        assert_eq!(id.len(), 32);
        assert!(id
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c)));
    }

    #[test]
    fn local_runtime_timestamps_do_not_change_event_id() {
        let payload = trade("42000.5", "1.25", TickSide::Buy, "t-1");
        let first = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            payload.clone(),
        );
        let second = EventEnvelope {
            schema_version: first.schema_version,
            sequence: 99,
            timestamps: EventTimestamps::new(
                first.timestamps.exchange_ts_ns,
                TimestampNs::from_epoch_ms(1_700_000_999_999).expect("ts"),
                TimestampNs::from_epoch_ms(1_700_000_111_111).expect("ts"),
                987_654_321,
            ),
            payload,
        };
        second.validate().expect("valid");
        assert_eq!(event_id(&first), event_id(&second));
    }

    #[test]
    fn payload_changes_change_event_id() {
        let base = || {
            envelope(
                1,
                stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                trade("42000.5", "1.25", TickSide::Buy, "t-1"),
            )
        };
        let reference = event_id(&base());
        let different_price = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.6", "1.25", TickSide::Buy, "t-1"),
        );
        let different_qty = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.26", TickSide::Buy, "t-1"),
        );
        let different_side = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.25", TickSide::Sell, "t-1"),
        );
        let different_trade_id = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.25", TickSide::Buy, "t-2"),
        );
        for other in [
            different_price,
            different_qty,
            different_side,
            different_trade_id,
        ] {
            assert_ne!(reference, event_id(&other));
        }
    }

    #[test]
    fn decimal_scale_is_normalized_before_hashing() {
        let scaled = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.50", "1.2500", TickSide::Buy, "t-1"),
        );
        let plain = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.25", TickSide::Buy, "t-1"),
        );
        assert_eq!(event_id(&scaled), event_id(&plain));
    }

    #[test]
    fn exchange_timestamp_and_instrument_are_part_of_the_id() {
        let base = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            trade("42000.5", "1.25", TickSide::Buy, "t-1"),
        );
        let mut other_ts_payload = trade("42000.5", "1.25", TickSide::Buy, "t-1");
        if let MarketEvent::TradeTick(tick) = &mut other_ts_payload {
            tick.timestamp = stamps(Some(1_700_000_000_001), 1_700_000_000_500);
        }
        let other_ts = envelope(
            1,
            stamps(Some(1_700_000_000_001), 1_700_000_000_500),
            other_ts_payload,
        );
        assert_ne!(event_id(&base), event_id(&other_ts));

        let other_venue = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            MarketEvent::TradeTick(TradeTick {
                symbol: instrument("bybit", "BTCUSDT"),
                timestamp: stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                price: Price::new(dec("42000.5")),
                quantity: Quantity::new(dec("1.25")),
                side: TickSide::Buy,
                trade_id: "t-1".to_owned(),
            }),
        );
        assert_ne!(event_id(&base), event_id(&other_venue));
    }

    #[test]
    fn absent_exchange_timestamp_is_hashed_as_none() {
        let payload = MarketEvent::ConnectionState(ConnectionStateEvent {
            symbol: None,
            timestamp: stamps(None, 1_700_000_000_500),
            state: ConnectionState::Disconnected,
            reason: Some("heartbeat timeout".to_owned()),
        });
        let first = envelope(1, stamps(None, 1_700_000_000_500), payload.clone());
        let second = EventEnvelope {
            schema_version: first.schema_version,
            sequence: 2,
            timestamps: EventTimestamps::new(
                None,
                TimestampNs::from_epoch_ms(1_800_000_000_000).expect("ts"),
                TimestampNs::from_epoch_ms(1_800_000_000_001).expect("ts"),
                7,
            ),
            payload,
        };
        assert_eq!(event_id(&first), event_id(&second));

        let with_exchange = EventEnvelope {
            schema_version: first.schema_version,
            sequence: 1,
            timestamps: EventTimestamps::new(
                Some(TimestampNs::from_epoch_ms(1_700_000_000_000).expect("ts")),
                TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                TimestampNs::from_epoch_ms(1_700_000_000_500).expect("ts"),
                0,
            ),
            payload: first.payload.clone(),
        };
        assert_ne!(event_id(&first), event_id(&with_exchange));
    }

    #[test]
    fn snapshot_and_delta_ids_distinguish_levels_and_sequence() {
        let level = |price: &str, qty: &str| {
            OrderBookLevel::new(Price::new(dec(price)), Quantity::new(dec(qty)))
        };
        let snapshot = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            MarketEvent::OrderBookSnapshot(OrderBookSnapshot {
                symbol: instrument("binance", "BTCUSDT"),
                timestamp: stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                bids: vec![level("100", "1"), level("99", "2")],
                asks: vec![level("101", "1")],
                sequence: Some(10),
                is_snapshot: true,
            }),
        );
        let same = snapshot.clone();
        assert_eq!(event_id(&snapshot), event_id(&same));

        let mut changed_levels = snapshot.clone();
        if let MarketEvent::OrderBookSnapshot(inner) = &mut changed_levels.payload {
            inner.bids[1].quantity = Quantity::new(dec("3"));
        }
        changed_levels.validate().expect("valid");
        assert_ne!(event_id(&snapshot), event_id(&changed_levels));

        let mut changed_sequence = snapshot.clone();
        if let MarketEvent::OrderBookSnapshot(inner) = &mut changed_sequence.payload {
            inner.sequence = Some(11);
        }
        assert_ne!(event_id(&snapshot), event_id(&changed_sequence));

        let delta = envelope(
            1,
            stamps(Some(1_700_000_000_000), 1_700_000_000_500),
            MarketEvent::OrderBookDelta(OrderBookDelta {
                symbol: instrument("binance", "BTCUSDT"),
                timestamp: stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                bids: vec![level("100", "1"), level("99", "2")],
                asks: vec![level("101", "1")],
                first_update_id: 1,
                last_update_id: 2,
                prev_update_id: 0,
                purge: false,
            }),
        );
        assert_ne!(event_id(&snapshot), event_id(&delta));
    }

    #[test]
    fn gap_action_and_flags_are_hashed() {
        let gap = |purge: bool| {
            let mut delta = OrderBookDelta {
                symbol: instrument("binance", "BTCUSDT"),
                timestamp: stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                bids: vec![],
                asks: vec![],
                first_update_id: 5,
                last_update_id: 6,
                prev_update_id: 4,
                purge,
            };
            delta.purge = purge;
            envelope(
                1,
                stamps(Some(1_700_000_000_000), 1_700_000_000_500),
                MarketEvent::OrderBookDelta(delta),
            )
        };
        assert_ne!(event_id(&gap(false)), event_id(&gap(true)));

        let gap_event = envelope(
            1,
            stamps(None, 1_700_000_000_500),
            MarketEvent::Gap(GapEvent {
                symbol: instrument("binance", "BTCUSDT"),
                expected_sequence: 7,
                received_sequence: 9,
                missing_count: 2,
                detected_at: TimestampNs::from_epoch_ns(1_700_000_000_000_000_000),
                action: GapAction::InvalidateBookAndSuspendSignals,
            }),
        );
        gap_event.validate().expect("valid gap");
        assert_eq!(event_id(&gap_event).len(), 32);
    }
}
