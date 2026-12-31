//! L2 order book reconstruction with strict sequence validation.
//!
//! The core safety property: on any sequence gap, the book is **invalidated**
//! and no strategy signal may be produced until a fresh REST snapshot restores
//! a known sequence baseline. Stale or duplicate deltas are ignored without
//! corrupting state.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use tracing::{debug, warn};

use quant_core::{EventTimestamps, InstrumentId, Price, QuantError, Quantity, Result, TimestampNs};
use quant_events::{GapAction, GapEvent, OrderBookDelta, OrderBookLevel, OrderBookSnapshot};

/// Decision returned by [`SequenceValidator::check_delta`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SequenceOutcome {
    Accept,
    DuplicateOrStale,
    Gap(GapEvent),
}

/// Validator for Binance-style `U`/`u`/`pu` update id chains.
#[derive(Clone, Debug, Default)]
pub struct SequenceValidator {
    last_update_id: Option<u64>,
}

impl SequenceValidator {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_update_id: None,
        }
    }

    /// Install a snapshot's sequence id as the new baseline.
    pub fn reset_from_snapshot(&mut self, sequence: Option<u64>) {
        self.last_update_id = sequence;
    }

    #[must_use]
    pub const fn last_update_id(&self) -> Option<u64> {
        self.last_update_id
    }

    /// Classify an incoming delta against the current baseline.
    pub fn check_delta(
        &mut self,
        symbol: &InstrumentId,
        delta: &OrderBookDelta,
        detected_at: TimestampNs,
    ) -> SequenceOutcome {
        let Some(last) = self.last_update_id else {
            return Self::gap_event(symbol, 1, delta.first_update_id, detected_at);
        };

        // Stale/duplicate events carry an update id already applied.
        if delta.last_update_id <= last {
            return SequenceOutcome::DuplicateOrStale;
        }

        // A first update id beyond last+1 means at least one delta was missed.
        if delta.first_update_id > last.saturating_add(1) {
            return Self::gap_event(symbol, last + 1, delta.first_update_id, detected_at);
        }

        // `pu` must chain to our last applied update id when present. Report
        // the mismatched chain ids (last u vs received pu), never expected==received.
        if delta.prev_update_id != 0 && delta.prev_update_id != last {
            return SequenceOutcome::Gap(GapEvent {
                symbol: symbol.clone(),
                expected_sequence: last,
                received_sequence: delta.prev_update_id,
                missing_count: last.abs_diff(delta.prev_update_id),
                detected_at,
                action: GapAction::InvalidateBookAndSuspendSignals,
            });
        }

        self.last_update_id = Some(delta.last_update_id);
        SequenceOutcome::Accept
    }

    fn gap_event(
        symbol: &InstrumentId,
        expected: u64,
        received: u64,
        detected_at: TimestampNs,
    ) -> SequenceOutcome {
        SequenceOutcome::Gap(GapEvent {
            symbol: symbol.clone(),
            expected_sequence: expected,
            received_sequence: received,
            missing_count: received.saturating_sub(expected),
            detected_at,
            action: GapAction::InvalidateBookAndSuspendSignals,
        })
    }
}

/// Result of applying an incremental update to an [`L2OrderBook`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyOutcome {
    Applied,
    DuplicateOrStale,
    Gap(GapEvent),
    RequiresSnapshot,
}

/// Reconstructed L2 book for a single instrument.
#[derive(Clone, Debug)]
pub struct L2OrderBook {
    symbol: InstrumentId,
    bids: BTreeMap<Reverse<Price>, Quantity>,
    asks: BTreeMap<Price, Quantity>,
    validator: SequenceValidator,
    invalidated: bool,
    last_gap: Option<GapEvent>,
}

impl L2OrderBook {
    /// Create an empty book that requires a snapshot before deltas are accepted.
    #[must_use]
    pub fn new(symbol: InstrumentId) -> Self {
        Self {
            symbol,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            validator: SequenceValidator::new(),
            invalidated: true,
            last_gap: None,
        }
    }

    #[must_use]
    pub const fn symbol(&self) -> &InstrumentId {
        &self.symbol
    }

    #[must_use]
    pub const fn last_update_id(&self) -> Option<u64> {
        self.validator.last_update_id()
    }

    #[must_use]
    pub const fn is_invalidated(&self) -> bool {
        self.invalidated
    }

    #[must_use]
    pub const fn last_gap(&self) -> Option<&GapEvent> {
        self.last_gap.as_ref()
    }

    /// Whether the book may be used to derive strategy signals.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        !self.invalidated
            && self.validator.last_update_id().is_some()
            && !self.bids.is_empty()
            && !self.asks.is_empty()
    }

    /// Replace the entire book from a REST/WS full snapshot.
    pub fn apply_snapshot(&mut self, snapshot: &OrderBookSnapshot) -> Result<()> {
        self.ensure_symbol(&snapshot.symbol)?;
        snapshot.validate()?;
        self.bids.clear();
        self.asks.clear();
        for level in &snapshot.bids {
            self.bids.insert(Reverse(level.price), level.quantity);
        }
        for level in &snapshot.asks {
            self.asks.insert(level.price, level.quantity);
        }
        self.validator.reset_from_snapshot(snapshot.sequence);
        self.invalidated = snapshot.sequence.is_none();
        self.last_gap = None;
        debug!(
            symbol = %self.symbol.canonical(),
            sequence = ?snapshot.sequence,
            bid_levels = self.bids.len(),
            ask_levels = self.asks.len(),
            "applied L2 snapshot"
        );
        Ok(())
    }

    /// Apply an incremental delta, emitting a gap event on any sequence break.
    pub fn apply_delta(&mut self, delta: &OrderBookDelta) -> Result<ApplyOutcome> {
        self.ensure_symbol(&delta.symbol)?;
        delta.validate()?;

        if self.invalidated {
            return Ok(ApplyOutcome::RequiresSnapshot);
        }

        let detected_at = TimestampNs::now_utc()?;
        match self.validator.check_delta(&self.symbol, delta, detected_at) {
            SequenceOutcome::DuplicateOrStale => {
                debug!(
                    symbol = %self.symbol.canonical(),
                    u = delta.last_update_id,
                    last = ?self.validator.last_update_id(),
                    "ignored stale or duplicate delta"
                );
                Ok(ApplyOutcome::DuplicateOrStale)
            }
            SequenceOutcome::Gap(gap) => {
                self.invalidated = true;
                self.last_gap = Some(gap.clone());
                warn!(
                    symbol = %self.symbol.canonical(),
                    expected = gap.expected_sequence,
                    received = gap.received_sequence,
                    missing = gap.missing_count,
                    "order book sequence gap; signals suspended until snapshot"
                );
                Ok(ApplyOutcome::Gap(gap))
            }
            SequenceOutcome::Accept => {
                if delta.purge {
                    self.bids.clear();
                    self.asks.clear();
                }
                for level in &delta.bids {
                    upsert_level(&mut self.bids, Reverse(level.price), level.quantity);
                }
                for level in &delta.asks {
                    upsert_level(&mut self.asks, level.price, level.quantity);
                }
                Ok(ApplyOutcome::Applied)
            }
        }
    }

    #[must_use]
    pub fn best_bid(&self) -> Option<(Price, Quantity)> {
        self.bids
            .iter()
            .next()
            .map(|(Reverse(price), qty)| (*price, *qty))
    }

    #[must_use]
    pub fn best_ask(&self) -> Option<(Price, Quantity)> {
        self.asks.iter().next().map(|(price, qty)| (*price, *qty))
    }

    /// Mid price, available only when the book is usable.
    pub fn mid_price(&self) -> Result<Option<Decimal>> {
        if !self.is_usable() {
            return Ok(None);
        }
        let (bid, _) = self.best_bid().expect("usable book has bids");
        let (ask, _) = self.best_ask().expect("usable book has asks");
        let sum = bid
            .value()
            .checked_add(ask.value())
            .ok_or_else(|| QuantError::Arithmetic("mid price addition overflow".into()))?;
        Ok(Some(sum.checked_div(Decimal::from(2)).ok_or_else(
            || QuantError::Arithmetic("mid price division overflow".into()),
        )?))
    }

    /// Best-ask minus best-bid, available only when the book is usable.
    pub fn spread(&self) -> Result<Option<Decimal>> {
        if !self.is_usable() {
            return Ok(None);
        }
        let (bid, _) = self.best_bid().expect("usable book has bids");
        let (ask, _) = self.best_ask().expect("usable book has asks");
        Ok(Some(ask.value().checked_sub(bid.value()).ok_or_else(
            || QuantError::Arithmetic("spread subtraction overflow".into()),
        )?))
    }

    /// Export the current book as a best-first sorted snapshot.
    pub fn snapshot(&self, timestamp: EventTimestamps) -> OrderBookSnapshot {
        let bids = self
            .bids
            .iter()
            .map(|(Reverse(price), qty)| OrderBookLevel::new(*price, *qty))
            .collect();
        let asks = self
            .asks
            .iter()
            .map(|(price, qty)| OrderBookLevel::new(*price, *qty))
            .collect();
        OrderBookSnapshot {
            symbol: self.symbol.clone(),
            timestamp,
            bids,
            asks,
            sequence: self.validator.last_update_id(),
            is_snapshot: true,
        }
    }

    fn ensure_symbol(&self, other: &InstrumentId) -> Result<()> {
        if &self.symbol != other {
            return Err(QuantError::InvalidEvent(format!(
                "order book symbol mismatch: expected {}, got {}",
                self.symbol.canonical(),
                other.canonical()
            )));
        }
        Ok(())
    }
}

fn upsert_level<T: Ord>(map: &mut BTreeMap<T, Quantity>, key: T, quantity: Quantity) {
    if quantity.value().is_zero() {
        map.remove(&key);
    } else if quantity.value().is_sign_positive() {
        map.insert(key, quantity);
    }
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

    fn level(price: &str, qty: &str) -> OrderBookLevel {
        OrderBookLevel::new(Price::new(dec(price)), Quantity::new(dec(qty)))
    }

    fn snapshot(seq: u64) -> OrderBookSnapshot {
        OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![level("60000.00", "1.5"), level("59999.00", "3.0")],
            vec![level("60000.10", "2.0"), level("60001.00", "4.0")],
            Some(seq),
        )
        .expect("valid")
    }

    fn delta(u: u64, bid_price: &str, bid_qty: &str) -> OrderBookDelta {
        OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level(bid_price, bid_qty)],
            vec![],
            u,
            u,
            u - 1,
        )
        .expect("valid")
    }

    #[test]
    fn snapshot_then_delta_updates_best_bid_and_mid() {
        let mut book = L2OrderBook::new(instrument());
        assert!(!book.is_usable());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        assert!(book.is_usable());
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.00");
        assert_eq!(book.mid_price().unwrap(), Some(dec("60000.05")));
        assert_eq!(book.spread().unwrap(), Some(dec("0.10")));

        assert_eq!(
            book.apply_delta(&delta(101, "60000.20", "0.5")).unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.20");
        assert_eq!(book.mid_price().unwrap(), Some(dec("60000.15")));

        // Zero quantity removes the level and falls back to next best bid.
        assert_eq!(
            book.apply_delta(&delta(102, "60000.20", "0")).unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.00");
    }

    #[test]
    fn duplicate_and_stale_deltas_are_ignored() {
        let mut book = L2OrderBook::new(instrument());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        assert_eq!(
            book.apply_delta(&delta(100, "99999.00", "1")).unwrap(),
            ApplyOutcome::DuplicateOrStale
        );
        assert_eq!(
            book.apply_delta(&delta(101, "60000.20", "1")).unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(
            book.apply_delta(&delta(101, "99999.00", "1")).unwrap(),
            ApplyOutcome::DuplicateOrStale
        );
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.20");
    }

    #[test]
    fn sequence_gap_invalidates_book_and_blocks_signals_until_snapshot() {
        let mut book = L2OrderBook::new(instrument());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");

        let gap_delta = delta(105, "60000.30", "9.0");
        match book.apply_delta(&gap_delta).expect("apply") {
            ApplyOutcome::Gap(gap) => {
                assert_eq!(gap.expected_sequence, 101);
                assert_eq!(gap.received_sequence, 105);
                assert_eq!(gap.missing_count, 4);
                assert_eq!(gap.action, GapAction::InvalidateBookAndSuspendSignals);
            }
            other => panic!("expected Gap, got {other:?}"),
        }
        assert!(book.is_invalidated());
        assert!(!book.is_usable());
        assert_eq!(book.mid_price().unwrap(), None);

        // Even a well-formed follow-up delta cannot resurrect the book.
        assert_eq!(
            book.apply_delta(&delta(106, "60000.40", "1")).unwrap(),
            ApplyOutcome::RequiresSnapshot
        );

        book.apply_snapshot(&snapshot(105))
            .expect("recovery snapshot");
        assert!(book.is_usable());
        assert_eq!(book.last_gap(), None);
        assert_eq!(book.last_update_id(), Some(105));
    }

    #[test]
    fn prev_update_id_mismatch_emits_gap() {
        let mut book = L2OrderBook::new(instrument());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        let bad_pu = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("60000.20", "1")],
            vec![],
            101,
            101,
            99,
        )
        .expect("valid");
        match book.apply_delta(&bad_pu).unwrap() {
            ApplyOutcome::Gap(gap) => {
                assert_eq!(gap.expected_sequence, 100);
                assert_eq!(gap.received_sequence, 99);
                assert_eq!(gap.missing_count, 1);
            }
            other => panic!("expected Gap for pu mismatch, got {other:?}"),
        }
        assert!(book.is_invalidated());
        assert!(!book.is_usable());
    }

    #[test]
    fn apply_revalidates_deserialized_structs_before_mutating_state() {
        let mut book = L2OrderBook::new(instrument());
        let mut bad_snap = snapshot(100);
        bad_snap.is_snapshot = false;
        assert!(book.apply_snapshot(&bad_snap).is_err());
        assert!(!book.is_usable());

        bad_snap.is_snapshot = true;
        bad_snap.bids[0].price = Price::new(dec("-5"));
        assert!(book.apply_snapshot(&bad_snap).is_err());
        assert!(!book.is_usable());

        book.apply_snapshot(&snapshot(100)).expect("valid snapshot");
        let mut bad_delta = delta(101, "60000.20", "1");
        bad_delta.bids[0].quantity = Quantity::new(dec("-1"));
        assert!(book.apply_delta(&bad_delta).is_err());
        assert_eq!(book.last_update_id(), Some(100));
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.00");

        // Extreme u64 baseline never panics on overflow arithmetic.
        book.apply_snapshot(&snapshot(u64::MAX)).expect("max seq");
        assert_eq!(
            book.apply_delta(&delta(1, "60000.30", "1")).unwrap(),
            ApplyOutcome::DuplicateOrStale
        );
    }

    #[test]
    fn delta_before_any_snapshot_requires_snapshot() {
        let mut book = L2OrderBook::new(instrument());
        assert!(matches!(
            book.apply_delta(&delta(1, "60000", "1")).unwrap(),
            ApplyOutcome::RequiresSnapshot
        ));
    }
}
