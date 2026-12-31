//! Order-book synchronisation state machine for Binance USD-M diff depth.
//!
//! Implements the official "How to manage a local order book correctly" flow:
//!
//! 1. Open the `depth` stream and buffer the incoming `depthUpdate` events.
//! 2. Fetch a REST `depth` snapshot; keep buffering while it is in flight.
//! 3. On the snapshot: discard every buffered event with `u <= lastUpdateId`.
//! 4. The first remaining event must satisfy `U <= lastUpdateId + 1 <= u`
//!    (enforced by [`quant_orderbook::L2OrderBook`]). If the snapshot is older
//!    than the buffered stream (`U > lastUpdateId + 1`), it cannot seed the book
//!    and the synchroniser asks for a fresh snapshot (`ResyncRequired`).
//! 5. Every later event must chain `pu == previous u`; a mismatch or a forward
//!    `U > last + 1` produces [`SyncEvent::Gap`], invalidates the local book and
//!    requires a new REST snapshot before signals may resume.
//!
//! The buffer is strictly bounded by `max_buffered_deltas`; overflowing it drops
//! the buffer and moves to [`SyncState::ResyncRequired`] instead of growing
//! without bound.

use std::collections::VecDeque;

use quant_core::InstrumentId;
use quant_events::{GapEvent, OrderBookDelta, OrderBookSnapshot};
use quant_gateway::{GatewayError, Result};
use quant_orderbook::{ApplyOutcome, L2OrderBook, SequencePolicy};

/// Lifecycle of one instrument's depth synchroniser.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SyncState {
    /// No depth event has been seen yet.
    #[default]
    Uninitialized,
    /// Deltas are being buffered while the REST snapshot is in flight.
    Buffering,
    /// The local book is seeded from a snapshot and chained to the live stream.
    Synced,
    /// The book is invalid; a fresh REST snapshot is required.
    ResyncRequired,
}

/// Outcome of feeding a delta or a snapshot into [`DepthSynchronizer`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    /// Delta was queued while waiting for a snapshot.
    Buffered,
    /// Delta was applied to the synced book; returned to the caller unchanged so
    /// it can be published without cloning.
    Applied(OrderBookDelta),
    /// Duplicate/stale delta (`u <= last applied u`) ignored while synced.
    Stale,
    /// Snapshot applied and buffered deltas replayed; the book is now usable.
    ///
    /// `snapshot` is the baseline snapshot that was passed to
    /// [`DepthSynchronizer::on_snapshot`] (sequence = `lastUpdateId`); publishing
    /// it followed by `applied` lets downstream rebuild the same book.
    Synced {
        snapshot: OrderBookSnapshot,
        applied: Vec<OrderBookDelta>,
        dropped_buffered: usize,
    },
    /// Sequence gap detected; the local book was invalidated.
    Gap(GapEvent),
    /// Snapshot cannot seed the book or the buffer overflowed; fetch a fresh one.
    ResyncRequired { reason: String },
}

/// Bounded depth synchroniser built on [`L2OrderBook`] with
/// [`SequencePolicy::BinanceUsdm`].
#[derive(Clone, Debug)]
pub struct DepthSynchronizer {
    symbol: InstrumentId,
    book: L2OrderBook,
    buffer: VecDeque<OrderBookDelta>,
    max_buffered_deltas: usize,
    state: SyncState,
    last_reason: Option<String>,
}

impl DepthSynchronizer {
    /// Create an unsynchronised synchroniser for `symbol`.
    ///
    /// The book uses [`SequencePolicy::BinanceUsdm`] (`pu`-chained update ids).
    /// `max_buffered_deltas` bounds the pending-delta buffer; `0` means every
    /// buffered delta triggers `ResyncRequired`.
    #[must_use]
    pub fn new(symbol: InstrumentId, max_buffered_deltas: usize) -> Self {
        Self {
            book: L2OrderBook::with_policy(symbol.clone(), SequencePolicy::BinanceUsdm),
            symbol,
            buffer: VecDeque::new(),
            max_buffered_deltas,
            state: SyncState::Uninitialized,
            last_reason: None,
        }
    }

    /// Feed one live delta from the WebSocket depth stream.
    ///
    /// While [`SyncState::Synced`] the delta is validated and applied directly.
    /// Otherwise it is buffered (bounded); buffer overflow clears the buffer and
    /// requires a fresh snapshot.
    pub fn on_delta(&mut self, delta: OrderBookDelta) -> Result<SyncEvent> {
        if delta.symbol != self.symbol {
            return Err(GatewayError::Protocol(format!(
                "delta symbol {} does not match synchroniser symbol {}",
                delta.symbol.canonical(),
                self.symbol.canonical()
            )));
        }
        delta.validate()?;

        if self.state == SyncState::Synced {
            return match self.book.apply_delta(&delta)? {
                ApplyOutcome::Applied => Ok(SyncEvent::Applied(delta)),
                ApplyOutcome::DuplicateOrStale => Ok(SyncEvent::Stale),
                ApplyOutcome::Gap(gap) => {
                    self.enter_resync(format!(
                        "sequence gap: expected {} received {} (event U={} pu={})",
                        gap.expected_sequence,
                        gap.received_sequence,
                        delta.first_update_id,
                        delta.prev_update_id
                    ));
                    Ok(SyncEvent::Gap(gap))
                }
                ApplyOutcome::RequiresSnapshot => {
                    let reason = "local book requires a snapshot".to_owned();
                    self.enter_resync(reason.clone());
                    Ok(SyncEvent::ResyncRequired { reason })
                }
            };
        }

        if self.buffer.len() >= self.max_buffered_deltas {
            let reason = format!(
                "delta buffer overflow (max_buffered_deltas={})",
                self.max_buffered_deltas
            );
            self.buffer.clear();
            self.enter_resync(reason.clone());
            if self.max_buffered_deltas > 0 {
                // Keep the newest delta so a fresh snapshot can use the stream tail.
                self.buffer.push_back(delta);
            }
            return Ok(SyncEvent::ResyncRequired { reason });
        }

        if self.state == SyncState::Uninitialized {
            self.state = SyncState::Buffering;
        }
        self.buffer.push_back(delta);
        Ok(SyncEvent::Buffered)
    }

    /// Feed a REST depth snapshot.
    ///
    /// Discards buffered events with `u <= snapshot.sequence`, verifies the
    /// official first-event rule `U <= lastUpdateId + 1 <= u`, applies the
    /// snapshot and replays the remaining buffered deltas in order.
    pub fn on_snapshot(&mut self, snapshot: OrderBookSnapshot) -> Result<SyncEvent> {
        if snapshot.symbol != self.symbol {
            return Err(GatewayError::Protocol(format!(
                "snapshot symbol {} does not match synchroniser symbol {}",
                snapshot.symbol.canonical(),
                self.symbol.canonical()
            )));
        }
        snapshot.validate()?;
        let Some(baseline) = snapshot.sequence else {
            let reason = "snapshot has no sequence id".to_owned();
            self.enter_resync(reason.clone());
            return Ok(SyncEvent::ResyncRequired { reason });
        };

        let mut dropped_buffered = 0usize;
        while let Some(front) = self.buffer.front() {
            if front.last_update_id <= baseline {
                self.buffer.pop_front();
                dropped_buffered += 1;
            } else {
                break;
            }
        }

        if let Some(first) = self.buffer.front() {
            if first.first_update_id > baseline.saturating_add(1) {
                let reason = format!(
                    "snapshot is older than the buffered stream: lastUpdateId={baseline}, next U={}",
                    first.first_update_id
                );
                self.enter_resync(reason.clone());
                return Ok(SyncEvent::ResyncRequired { reason });
            }
        }

        self.book.apply_snapshot(&snapshot)?;

        let mut applied = Vec::new();
        while let Some(delta) = self.buffer.front().cloned() {
            match self.book.apply_delta(&delta)? {
                ApplyOutcome::Applied => {
                    self.buffer.pop_front();
                    applied.push(delta);
                }
                ApplyOutcome::DuplicateOrStale => {
                    self.buffer.pop_front();
                }
                ApplyOutcome::Gap(gap) => {
                    self.buffer.clear();
                    self.enter_resync(format!(
                        "sequence gap during catch-up: expected {} received {}",
                        gap.expected_sequence, gap.received_sequence
                    ));
                    return Ok(SyncEvent::Gap(gap));
                }
                ApplyOutcome::RequiresSnapshot => {
                    let reason = "local book requires a snapshot during catch-up".to_owned();
                    self.buffer.clear();
                    self.enter_resync(reason.clone());
                    return Ok(SyncEvent::ResyncRequired { reason });
                }
            }
        }

        self.state = SyncState::Synced;
        self.last_reason = None;
        Ok(SyncEvent::Synced {
            snapshot,
            applied,
            dropped_buffered,
        })
    }

    /// Force the synchroniser back into [`SyncState::ResyncRequired`].
    ///
    /// The local book is replaced by an empty one so `book().is_usable()` is
    /// `false` until a fresh snapshot arrives. Used when a delta already applied
    /// locally could not be delivered downstream (queue full) or when an
    /// operator wants to force a rebuild.
    pub fn mark_resync(&mut self, reason: impl Into<String>) {
        self.enter_resync(reason.into());
    }

    /// Current local order book (empty/invalid unless [`SyncState::Synced`]).
    #[must_use]
    pub fn book(&self) -> &L2OrderBook {
        &self.book
    }

    /// Current lifecycle state.
    #[must_use]
    pub const fn state(&self) -> SyncState {
        self.state
    }

    /// Whether a fresh REST snapshot must be requested.
    #[must_use]
    pub const fn requires_resnapshot(&self) -> bool {
        matches!(self.state, SyncState::ResyncRequired)
    }

    /// Why the synchroniser last entered [`SyncState::ResyncRequired`].
    #[must_use]
    pub fn last_reason(&self) -> Option<&str> {
        self.last_reason.as_deref()
    }

    /// Number of deltas currently waiting in the buffer.
    #[must_use]
    pub fn buffered_len(&self) -> usize {
        self.buffer.len()
    }

    /// Instrument this synchroniser tracks.
    #[must_use]
    pub const fn symbol(&self) -> &InstrumentId {
        &self.symbol
    }

    fn enter_resync(&mut self, reason: String) {
        self.state = SyncState::ResyncRequired;
        self.last_reason = Some(reason);
        self.book = L2OrderBook::with_policy(self.symbol.clone(), SequencePolicy::BinanceUsdm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use quant_core::{
        decimal_from_str, EventTimestamps, MarketType, Price, Quantity, TimestampNs, VenueId,
    };
    use quant_events::{OrderBookLevel, TickSide};
    use quant_gateway::GatewayError;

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
        EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("timestamps")
    }

    fn level(price: &str, qty: &str) -> OrderBookLevel {
        OrderBookLevel::new(
            Price::new(decimal_from_str(price).expect("price")),
            Quantity::new(decimal_from_str(qty).expect("qty")),
        )
    }

    fn snapshot(seq: u64) -> OrderBookSnapshot {
        OrderBookSnapshot::new(
            instrument(),
            stamps(),
            vec![level("100.00", "2"), level("99.00", "3")],
            vec![level("101.00", "2"), level("102.00", "3")],
            Some(seq),
        )
        .expect("snapshot")
    }

    fn delta(first: u64, last: u64, prev: u64, bid: (&str, &str)) -> OrderBookDelta {
        OrderBookDelta::new(
            instrument(),
            stamps(),
            vec![level(bid.0, bid.1)],
            vec![],
            first,
            last,
            prev,
        )
        .expect("delta")
    }

    #[test]
    fn buffers_before_snapshot_then_syncs_and_applies_live_deltas() {
        let mut sync = DepthSynchronizer::new(instrument(), 16);
        assert_eq!(sync.state(), SyncState::Uninitialized);
        assert!(!sync.book().is_usable());

        // Pre-snapshot deltas are buffered.
        assert_eq!(
            sync.on_delta(delta(90, 95, 89, ("100.10", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        assert_eq!(sync.state(), SyncState::Buffering);
        assert_eq!(sync.buffered_len(), 1);
        // First new delta after the snapshot overlaps the baseline window.
        assert_eq!(
            sync.on_delta(delta(96, 101, 95, ("100.20", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        assert_eq!(
            sync.on_delta(delta(102, 102, 101, ("100.30", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        assert_eq!(sync.buffered_len(), 3);

        let event = sync.on_snapshot(snapshot(100)).expect("snapshot");
        let SyncEvent::Synced {
            snapshot: baseline,
            applied,
            dropped_buffered,
        } = event
        else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(baseline.sequence, Some(100));
        // u=95 <= 100 dropped; U=96 <= 101 <= u=101 accepted; pu=101 chains.
        assert_eq!(dropped_buffered, 1);
        assert_eq!(applied.len(), 2);
        assert_eq!(applied[0].first_update_id, 96);
        assert_eq!(applied[1].last_update_id, 102);
        assert_eq!(sync.state(), SyncState::Synced);
        assert!(!sync.requires_resnapshot());
        assert!(sync.book().is_usable());
        assert_eq!(sync.book().last_update_id(), Some(102));
        assert_eq!(sync.book().best_bid().expect("bid").0.to_string(), "100.30");

        // Live delta after sync is applied and returned to the caller.
        let live = delta(103, 104, 102, ("100.40", "2"));
        let outcome = sync.on_delta(live.clone()).expect("apply");
        assert_eq!(outcome, SyncEvent::Applied(live));
        assert_eq!(sync.book().last_update_id(), Some(104));

        // Duplicate/stale delta is ignored without invalidating the book.
        assert_eq!(
            sync.on_delta(delta(104, 104, 103, ("1.00", "1")))
                .expect("stale"),
            SyncEvent::Stale
        );
        assert_eq!(sync.book().last_update_id(), Some(104));
        assert!(sync.book().is_usable());
    }

    #[test]
    fn first_event_must_satisfy_official_rule_and_stale_snapshot_requests_resync() {
        let mut sync = DepthSynchronizer::new(instrument(), 16);
        assert_eq!(
            sync.on_delta(delta(120, 125, 119, ("100.10", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        // Snapshot lastUpdateId=100 is older than the buffered U=120.
        let event = sync.on_snapshot(snapshot(100)).expect("snapshot");
        let SyncEvent::ResyncRequired { reason } = event else {
            panic!("expected ResyncRequired, got {event:?}");
        };
        assert!(
            reason.contains("older than the buffered stream"),
            "reason: {reason}"
        );
        assert!(sync.requires_resnapshot());
        assert_eq!(sync.state(), SyncState::ResyncRequired);
        assert!(!sync.book().is_usable());

        // A fresh snapshot (lastUpdateId=124) seeds the book; U=120 <= 125 <= u=125.
        let event = sync.on_snapshot(snapshot(124)).expect("snapshot");
        let SyncEvent::Synced {
            applied,
            dropped_buffered,
            ..
        } = event
        else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(dropped_buffered, 0);
        assert_eq!(applied.len(), 1);
        assert!(sync.book().is_usable());
    }

    #[test]
    fn snapshot_with_only_old_buffered_events_syncs_without_applying() {
        let mut sync = DepthSynchronizer::new(instrument(), 8);
        assert_eq!(
            sync.on_delta(delta(80, 90, 79, ("100.10", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        let event = sync.on_snapshot(snapshot(100)).expect("snapshot");
        let SyncEvent::Synced {
            applied,
            dropped_buffered,
            ..
        } = event
        else {
            panic!("expected Synced, got {event:?}");
        };
        assert!(applied.is_empty());
        assert_eq!(dropped_buffered, 1);
        assert!(sync.book().is_usable());
        // The next live event must satisfy U <= last+1 <= u; U=101 is contiguous.
        assert!(matches!(
            sync.on_delta(delta(101, 101, 100, ("100.20", "1")))
                .expect("apply"),
            SyncEvent::Applied(_)
        ));
    }

    #[test]
    fn pu_mismatch_produces_gap_invalidates_book_and_marks_resync() {
        let mut sync = DepthSynchronizer::new(instrument(), 16);
        sync.on_snapshot(snapshot(100)).expect("snapshot");
        assert!(matches!(
            sync.on_delta(delta(101, 101, 100, ("100.20", "1")))
                .expect("apply"),
            SyncEvent::Applied(_)
        ));

        let event = sync
            .on_delta(delta(102, 102, 100, ("100.30", "1")))
            .expect("gap");
        let SyncEvent::Gap(gap) = event else {
            panic!("expected Gap, got {event:?}");
        };
        assert_eq!(gap.expected_sequence, 101);
        assert_eq!(gap.received_sequence, 100);
        assert!(sync.requires_resnapshot());
        assert!(!sync.book().is_usable());
        assert!(sync
            .last_reason()
            .is_some_and(|reason| reason.contains("pu=100")));

        // Deltas during resync are buffered, not applied.
        assert_eq!(
            sync.on_delta(delta(103, 103, 102, ("100.40", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        assert_eq!(sync.buffered_len(), 1);

        // Fresh snapshot catches up the buffered delta.
        let event = sync.on_snapshot(snapshot(102)).expect("snapshot");
        let SyncEvent::Synced { applied, .. } = event else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].last_update_id, 103);
        assert!(sync.book().is_usable());
    }

    #[test]
    fn forward_jump_u_beyond_last_plus_one_produces_gap() {
        let mut sync = DepthSynchronizer::new(instrument(), 16);
        sync.on_snapshot(snapshot(100)).expect("snapshot");
        let event = sync
            .on_delta(delta(105, 106, 104, ("100.20", "1")))
            .expect("gap");
        let SyncEvent::Gap(gap) = event else {
            panic!("expected Gap, got {event:?}");
        };
        assert_eq!(gap.expected_sequence, 101);
        assert_eq!(gap.received_sequence, 105);
        assert_eq!(gap.missing_count, 4);
        assert_eq!(
            gap.action,
            quant_events::GapAction::InvalidateBookAndSuspendSignals
        );
        assert!(sync.requires_resnapshot());
    }

    #[test]
    fn buffer_overflow_requires_resync_and_keeps_newest_delta() {
        let mut sync = DepthSynchronizer::new(instrument(), 2);
        assert_eq!(
            sync.on_delta(delta(1, 1, 0, ("100.00", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        assert_eq!(
            sync.on_delta(delta(2, 2, 1, ("100.00", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        let event = sync
            .on_delta(delta(3, 3, 2, ("100.00", "1")))
            .expect("overflow");
        let SyncEvent::ResyncRequired { reason } = event else {
            panic!("expected ResyncRequired, got {event:?}");
        };
        assert!(reason.contains("overflow"), "reason: {reason}");
        assert_eq!(sync.state(), SyncState::ResyncRequired);
        assert!(sync.requires_resnapshot());
        assert_eq!(sync.buffered_len(), 1);
        assert!(!sync.book().is_usable());

        // A fresh snapshot can still use the retained tail delta.
        let event = sync.on_snapshot(snapshot(2)).expect("snapshot");
        let SyncEvent::Synced { applied, .. } = event else {
            panic!("expected Synced, got {event:?}");
        };
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].last_update_id, 3);
    }

    #[test]
    fn gap_during_catch_up_is_reported_and_invalidates_book() {
        let mut sync = DepthSynchronizer::new(instrument(), 8);
        assert_eq!(
            sync.on_delta(delta(101, 101, 100, ("100.10", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        // Broken `pu` chain (101 -> 102) during catch-up is the USD-M gap signal;
        // `U` jumping ahead while `pu` still matches the previous `u` is valid.
        assert_eq!(
            sync.on_delta(delta(103, 103, 102, ("100.20", "1")))
                .expect("buffer"),
            SyncEvent::Buffered
        );
        let event = sync.on_snapshot(snapshot(100)).expect("snapshot");
        let SyncEvent::Gap(gap) = event else {
            panic!("expected Gap, got {event:?}");
        };
        assert_eq!(gap.expected_sequence, 101);
        assert_eq!(gap.received_sequence, 102);
        assert!(sync.requires_resnapshot());
        assert!(!sync.book().is_usable());
        assert_eq!(sync.buffered_len(), 0);
    }

    #[test]
    fn mark_resync_invalidates_book_until_next_snapshot() {
        let mut sync = DepthSynchronizer::new(instrument(), 8);
        sync.on_snapshot(snapshot(100)).expect("snapshot");
        assert!(sync.book().is_usable());
        sync.mark_resync("event queue full");
        assert!(sync.requires_resnapshot());
        assert!(!sync.book().is_usable());
        assert_eq!(sync.last_reason(), Some("event queue full"));
        let event = sync.on_snapshot(snapshot(100)).expect("snapshot");
        assert!(matches!(event, SyncEvent::Synced { .. }));
        assert!(sync.book().is_usable());
    }

    #[test]
    fn symbol_mismatch_and_invalid_delta_are_rejected() {
        let mut sync = DepthSynchronizer::new(instrument(), 8);
        let other = InstrumentId::new(
            VenueId::new("binance").expect("venue"),
            "ETH",
            "USDT",
            MarketType::LinearPerpetual,
            "ETHUSDT",
        )
        .expect("instrument");
        let foreign_delta =
            OrderBookDelta::new(other.clone(), stamps(), vec![], vec![], 1, 1, 0).expect("delta");
        assert!(matches!(
            sync.on_delta(foreign_delta),
            Err(GatewayError::Protocol(_))
        ));
        let foreign_snapshot =
            OrderBookSnapshot::new(other, stamps(), vec![], vec![], Some(1)).expect("snapshot");
        assert!(matches!(
            sync.on_snapshot(foreign_snapshot),
            Err(GatewayError::Protocol(_))
        ));

        // Sequence range U > u is rejected before touching state.
        let invalid = OrderBookDelta::new(instrument(), stamps(), vec![], vec![], 10, 9, 8)
            .expect_err("invalid range");
        assert!(matches!(invalid, quant_core::QuantError::InvalidEvent(_)));
        let _ = TickSide::Buy;
        let _ = TimestampNs::from_epoch_ns(1);
    }
}
