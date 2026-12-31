//! L2 order book reconstruction with strict sequence validation.
//!
//! The core safety property: on any sequence gap, the book is **invalidated**
//! and no strategy signal may be produced until a fresh REST snapshot restores
//! a known sequence baseline. Stale or duplicate deltas are ignored without
//! corrupting state.

use std::cmp::Reverse;
use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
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

/// Exchange-specific sequence validation strategy.
///
/// The three policies differ in one crucial way: Binance USD-M Futures chains
/// events with `pu == previous u`, Binance Spot requires strict contiguity
/// (`U == previous u + 1`), and Hyperliquid `l2Book` messages are full
/// replacements with no incremental delta chain at all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SequencePolicy {
    /// Binance USD-M Futures: the first event after a snapshot must satisfy
    /// `U <= lastUpdateId + 1 <= u`; every later event must chain `pu == last u`.
    #[default]
    BinanceUsdm,
    /// Binance Spot: the first event after a snapshot must satisfy
    /// `U <= lastUpdateId + 1 <= u`; every later event must be contiguous
    /// (`U == previous u + 1`). `pu` is ignored even if a producer filled it.
    BinanceSpot,
    /// Hyperliquid L2 book: each message is a complete replacement snapshot.
    /// Deltas are rejected with [`ApplyOutcome::RequiresSnapshot`].
    HyperliquidSnapshotOnly,
    /// P1-compatible Binance sequence rules kept for the Python bindings
    /// (`crypto_quant_core`): forward gap on `U > last + 1` is reported as
    /// `(expected = last + 1, received = U)`, otherwise a mismatched non-zero
    /// `pu` is reported as `(expected = last, received = pu)`. No overlap
    /// rejection and no snapshot first-event special case. New Rust gateways
    /// should use [`Self::BinanceUsdm`] or [`Self::BinanceSpot`] explicitly.
    BinanceLegacy,
}

/// Validator for exchange update-id chains (`U`/`u`/`pu` on Binance).
///
/// Ordering of checks (documented so the semantics never drift):
/// 1. stale/duplicate: `u <= last`;
/// 2. forward gap: `U > last + 1` -> `expected = last + 1`, `received = U`;
/// 3. first event after a snapshot: overlap (`U <= last`) is allowed once
///    (`U <= last + 1 <= u`) and the `pu` chain check is skipped because the
///    preceding event lies before the snapshot baseline;
/// 4. later events: USD-M requires `pu == last` (when `pu` is present) and
///    Spot requires `U == last + 1`; an overlap after the first event is a
///    discontinuity (`expected = last + 1`, `received = U`, `missing = 0`).
#[derive(Clone, Debug, Default)]
pub struct SequenceValidator {
    policy: SequencePolicy,
    last_update_id: Option<u64>,
    awaiting_first_delta: bool,
}

impl SequenceValidator {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            policy: SequencePolicy::BinanceUsdm,
            last_update_id: None,
            awaiting_first_delta: false,
        }
    }

    /// Validator using an explicit exchange sequence policy.
    #[must_use]
    pub const fn with_policy(policy: SequencePolicy) -> Self {
        Self {
            policy,
            last_update_id: None,
            awaiting_first_delta: false,
        }
    }

    #[must_use]
    pub const fn policy(&self) -> SequencePolicy {
        self.policy
    }

    /// Install a snapshot's sequence id as the new baseline.
    pub fn reset_from_snapshot(&mut self, sequence: Option<u64>) {
        self.last_update_id = sequence;
        self.awaiting_first_delta = sequence.is_some();
    }

    #[must_use]
    pub const fn last_update_id(&self) -> Option<u64> {
        self.last_update_id
    }

    /// Whether the next accepted delta is the first one after a snapshot.
    #[must_use]
    pub const fn is_awaiting_first_delta(&self) -> bool {
        self.awaiting_first_delta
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

        // 1. Stale/duplicate events carry an update id already applied.
        if delta.last_update_id <= last {
            return SequenceOutcome::DuplicateOrStale;
        }

        let first_after_snapshot = self.awaiting_first_delta;
        let next_expected = last.saturating_add(1);
        match self.policy {
            SequencePolicy::HyperliquidSnapshotOnly => {
                // Defensive: L2OrderBook never calls the validator for this policy.
                return Self::gap_event(symbol, next_expected, delta.first_update_id, detected_at);
            }
            SequencePolicy::BinanceUsdm => {
                if delta.prev_update_id != 0 {
                    // USD-M carries `pu`: after the snapshot-seeding event, `U`
                    // may legitimately skip ahead of `last + 1`, so continuity is
                    // verified through `pu` only. The first event still has to
                    // start within the snapshot window (`U <= last + 1`).
                    if first_after_snapshot && delta.first_update_id > next_expected {
                        return Self::gap_event(
                            symbol,
                            next_expected,
                            delta.first_update_id,
                            detected_at,
                        );
                    }
                    if delta.first_update_id <= last && !first_after_snapshot {
                        // Overlap after the first accepted event: the book already
                        // incorporated everything up to `last`, so replaying older
                        // levels could resurrect stale liquidity.
                        return Self::overlap_gap(
                            symbol,
                            next_expected,
                            delta.first_update_id,
                            detected_at,
                        );
                    }
                    // A first event that starts exactly at `last + 1` still has to
                    // chain to `last`; only an overlapping first event (U <= last)
                    // legitimately points `pu` before the snapshot baseline.
                    let overlap_first = first_after_snapshot && delta.first_update_id <= last;
                    if !overlap_first && delta.prev_update_id != last {
                        return SequenceOutcome::Gap(GapEvent {
                            symbol: symbol.clone(),
                            expected_sequence: last,
                            received_sequence: delta.prev_update_id,
                            missing_count: last.abs_diff(delta.prev_update_id),
                            detected_at,
                            action: GapAction::InvalidateBookAndSuspendSignals,
                        });
                    }
                } else {
                    // Legacy producer without `pu`: fall back to contiguous `U`.
                    if delta.first_update_id > next_expected
                        || (!first_after_snapshot && delta.first_update_id != next_expected)
                    {
                        return if delta.first_update_id > next_expected {
                            Self::gap_event(
                                symbol,
                                next_expected,
                                delta.first_update_id,
                                detected_at,
                            )
                        } else {
                            Self::overlap_gap(
                                symbol,
                                next_expected,
                                delta.first_update_id,
                                detected_at,
                            )
                        };
                    }
                }
            }
            SequencePolicy::BinanceSpot => {
                if delta.first_update_id > next_expected
                    || (!first_after_snapshot && delta.first_update_id != next_expected)
                {
                    return if delta.first_update_id > next_expected {
                        Self::gap_event(symbol, next_expected, delta.first_update_id, detected_at)
                    } else {
                        Self::overlap_gap(symbol, next_expected, delta.first_update_id, detected_at)
                    };
                }
            }
            SequencePolicy::BinanceLegacy => {
                if delta.first_update_id > next_expected {
                    return Self::gap_event(
                        symbol,
                        next_expected,
                        delta.first_update_id,
                        detected_at,
                    );
                }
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
            }
        }

        self.last_update_id = Some(delta.last_update_id);
        self.awaiting_first_delta = false;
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

    fn overlap_gap(
        symbol: &InstrumentId,
        expected: u64,
        received: u64,
        detected_at: TimestampNs,
    ) -> SequenceOutcome {
        SequenceOutcome::Gap(GapEvent {
            symbol: symbol.clone(),
            expected_sequence: expected,
            received_sequence: received,
            missing_count: 0,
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
    ///
    /// Uses the default [`SequencePolicy::BinanceUsdm`] validator.
    #[must_use]
    pub fn new(symbol: InstrumentId) -> Self {
        Self::with_policy(symbol, SequencePolicy::BinanceUsdm)
    }

    /// Create an empty book with an explicit exchange sequence policy.
    #[must_use]
    pub fn with_policy(symbol: InstrumentId, policy: SequencePolicy) -> Self {
        Self {
            symbol,
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            validator: SequenceValidator::with_policy(policy),
            invalidated: true,
            last_gap: None,
        }
    }

    /// Sequence policy currently enforced by this book.
    #[must_use]
    pub const fn policy(&self) -> SequencePolicy {
        self.validator.policy()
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
    ///
    /// Snapshot-only venues (Hyperliquid) carry no update id, so usability
    /// requires only a non-invalidated, two-sided book for that policy.
    #[must_use]
    pub fn is_usable(&self) -> bool {
        let has_sequence = self.validator.last_update_id().is_some()
            || self.validator.policy() == SequencePolicy::HyperliquidSnapshotOnly;
        !self.invalidated && has_sequence && !self.bids.is_empty() && !self.asks.is_empty()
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
        self.invalidated = snapshot.sequence.is_none()
            && self.validator.policy() != SequencePolicy::HyperliquidSnapshotOnly;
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

        // Snapshot-only venues must never apply incremental updates.
        if self.validator.policy() == SequencePolicy::HyperliquidSnapshotOnly {
            return Ok(ApplyOutcome::RequiresSnapshot);
        }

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

    /// Best-first bid levels up to `limit` (empty when the book has no bids).
    #[must_use]
    pub fn top_bids(&self, limit: usize) -> Vec<OrderBookLevel> {
        self.bids
            .iter()
            .take(limit)
            .map(|(Reverse(price), qty)| OrderBookLevel::new(*price, *qty))
            .collect()
    }

    /// Best-first ask levels up to `limit` (empty when the book has no asks).
    #[must_use]
    pub fn top_asks(&self, limit: usize) -> Vec<OrderBookLevel> {
        self.asks
            .iter()
            .take(limit)
            .map(|(price, qty)| OrderBookLevel::new(*price, *qty))
            .collect()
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

    fn spot_delta(u: u64, price: &str, qty: &str) -> OrderBookDelta {
        OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level(price, qty)],
            vec![],
            u,
            u,
            0,
        )
        .expect("valid")
    }

    #[test]
    fn binance_spot_policy_requires_contiguous_u() {
        let mut book = L2OrderBook::with_policy(instrument(), SequencePolicy::BinanceSpot);
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        // First event may overlap the snapshot baseline (U <= last+1 <= u).
        let overlapping = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("60000.20", "1")],
            vec![],
            95,
            101,
            0,
        )
        .expect("valid");
        assert_eq!(
            book.apply_delta(&overlapping).unwrap(),
            ApplyOutcome::Applied
        );
        assert_eq!(book.last_update_id(), Some(101));

        // Next spot event must start exactly at 102.
        assert_eq!(
            book.apply_delta(&spot_delta(103, "60000.30", "1")).unwrap(),
            ApplyOutcome::Gap(GapEvent {
                symbol: instrument(),
                expected_sequence: 102,
                received_sequence: 103,
                missing_count: 1,
                detected_at: book.last_gap().expect("gap").detected_at,
                action: GapAction::InvalidateBookAndSuspendSignals,
            })
        );
        assert!(book.is_invalidated());
    }

    #[test]
    fn binance_usdm_first_event_may_overlap_snapshot_but_not_later_events() {
        let mut book = L2OrderBook::new(instrument());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        // First event after snapshot: pu points before the baseline (e.g. 94) and
        // U overlaps the snapshot window; official rule allows this once.
        let first = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("60000.20", "1")],
            vec![],
            95,
            105,
            94,
        )
        .expect("valid");
        assert_eq!(book.apply_delta(&first).unwrap(), ApplyOutcome::Applied);
        assert_eq!(book.last_update_id(), Some(105));

        // A later overlapping event must not replay old levels.
        let overlap = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("59000.00", "9")],
            vec![],
            100,
            106,
            105,
        )
        .expect("valid");
        match book.apply_delta(&overlap).unwrap() {
            ApplyOutcome::Gap(gap) => {
                assert_eq!(gap.expected_sequence, 106);
                assert_eq!(gap.received_sequence, 100);
                assert_eq!(gap.missing_count, 0);
            }
            other => panic!("expected gap for overlap, got {other:?}"),
        }
        assert!(book.is_invalidated());
    }

    #[test]
    fn binance_usdm_pu_chain_governs_continuity_when_update_ids_skip() {
        let mut book = L2OrderBook::new(instrument());
        book.apply_snapshot(&snapshot(100)).expect("snapshot");
        let first = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("60000.20", "1")],
            vec![],
            95,
            105,
            94,
        )
        .expect("valid");
        assert_eq!(book.apply_delta(&first).unwrap(), ApplyOutcome::Applied);

        // Real USD-M fixtures show U jumping past `last + 1` while `pu` still
        // equals the previous event's `u`; continuity is governed by `pu`.
        let next = OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level("60000.30", "2")],
            vec![],
            150,
            180,
            105,
        )
        .expect("valid");
        assert_eq!(book.apply_delta(&next).unwrap(), ApplyOutcome::Applied);
        assert_eq!(book.last_update_id(), Some(180));

        // A broken `pu` chain is still a gap even when U is far ahead.
        let broken = OrderBookDelta::new(instrument(), stamps(), vec![], vec![], 200, 220, 190)
            .expect("valid");
        match book.apply_delta(&broken).unwrap() {
            ApplyOutcome::Gap(gap) => {
                assert_eq!(gap.expected_sequence, 180);
                assert_eq!(gap.received_sequence, 190);
            }
            other => panic!("expected gap for broken pu chain, got {other:?}"),
        }
        assert!(book.is_invalidated());
    }

    #[test]
    fn hyperliquid_snapshot_only_replaces_book_and_rejects_deltas() {
        let mut book =
            L2OrderBook::with_policy(instrument(), SequencePolicy::HyperliquidSnapshotOnly);
        let snapshot_only = |bids: Vec<OrderBookLevel>, asks: Vec<OrderBookLevel>| {
            OrderBookSnapshot::new(instrument(), stamps(), bids, asks, None).expect("snapshot")
        };
        book.apply_snapshot(&snapshot_only(
            vec![level("60000.00", "1")],
            vec![level("60001.00", "1")],
        ))
        .expect("snapshot");
        assert!(
            book.is_usable(),
            "snapshot-only book is usable without sequence"
        );
        assert_eq!(book.best_bid().unwrap().0.to_string(), "60000.00");

        // Replacement snapshot drops levels absent from the new payload.
        book.apply_snapshot(&snapshot_only(
            vec![level("61000.00", "2")],
            vec![level("61001.00", "2")],
        ))
        .expect("replacement");
        assert_eq!(book.best_bid().unwrap().0.to_string(), "61000.00");
        assert_eq!(book.best_ask().unwrap().0.to_string(), "61001.00");

        assert_eq!(
            book.apply_delta(&delta(1, "60000.00", "1")).unwrap(),
            ApplyOutcome::RequiresSnapshot
        );
        assert!(book.is_usable());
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
