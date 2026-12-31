//! Integration tests for the [`DepthSynchronizer`] state machine using
//! synthetic, deterministic `U`/`u`/`pu` sequences.

use quant_binance::{DepthSynchronizer, SyncEvent, SyncState};
use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, Price, Quantity, VenueId,
};
use quant_events::{GapAction, OrderBookDelta, OrderBookLevel, OrderBookSnapshot};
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

fn other_instrument() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "ETH",
        "USDT",
        MarketType::LinearPerpetual,
        "ETHUSDT",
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

fn snapshot(seq: Option<u64>, bid: &str, ask: &str) -> OrderBookSnapshot {
    OrderBookSnapshot::new(
        instrument(),
        stamps(),
        vec![level(bid, "2"), level("90.00", "3")],
        vec![level(ask, "2"), level("110.00", "3")],
        seq,
    )
    .expect("snapshot")
}

fn delta(seq: (u64, u64, u64), bids: &[(&str, &str)], asks: &[(&str, &str)]) -> OrderBookDelta {
    OrderBookDelta::new(
        instrument(),
        stamps(),
        bids.iter().map(|(p, q)| level(p, q)).collect(),
        asks.iter().map(|(p, q)| level(p, q)).collect(),
        seq.0,
        seq.1,
        seq.2,
    )
    .expect("delta")
}

#[test]
fn buffering_to_synced_then_live_apply_stale_and_gap() {
    let mut sync = DepthSynchronizer::new(instrument(), 16);

    // Pre-snapshot stream: one fully covered event and one overlapping event.
    assert_eq!(
        sync.on_delta(delta((900, 999, 899), &[("100.10", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert_eq!(sync.state(), SyncState::Buffering);
    assert_eq!(
        sync.on_delta(delta((995, 1005, 994), &[("100.20", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert_eq!(
        sync.on_delta(delta((1006, 1006, 1005), &[], &[("100.30", "1")]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert_eq!(sync.buffered_len(), 3);

    // Snapshot baseline 1000: drop u<=1000, accept U=995<=1001<=u=1005 once, chain 1006.
    let event = sync
        .on_snapshot(snapshot(Some(1000), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::Synced {
        snapshot: baseline,
        applied,
        dropped_buffered,
    } = event
    else {
        panic!("expected Synced, got {event:?}");
    };
    assert_eq!(baseline.sequence, Some(1000));
    assert_eq!(dropped_buffered, 1);
    assert_eq!(applied.len(), 2);
    assert_eq!(applied[0].first_update_id, 995);
    assert_eq!(applied[0].last_update_id, 1005);
    assert_eq!(applied[1].prev_update_id, 1005);
    assert_eq!(sync.state(), SyncState::Synced);
    assert!(!sync.requires_resnapshot());
    assert_eq!(sync.book().last_update_id(), Some(1006));
    assert_eq!(sync.book().best_bid().expect("bid").0.to_string(), "100.20");
    assert_eq!(sync.book().best_ask().expect("ask").0.to_string(), "100.30");

    // Live delta chains via pu == previous u.
    let live = delta((1007, 1008, 1006), &[("100.25", "4")], &[]);
    assert_eq!(
        sync.on_delta(live.clone()).expect("apply"),
        SyncEvent::Applied(live)
    );
    assert_eq!(sync.book().last_update_id(), Some(1008));
    assert_eq!(sync.book().best_bid().expect("bid").0.to_string(), "100.25");

    // A duplicate (u <= last) is ignored and the book stays usable.
    assert_eq!(
        sync.on_delta(delta((1008, 1008, 1007), &[("1.00", "1")], &[]))
            .expect("stale"),
        SyncEvent::Stale
    );
    assert!(sync.book().is_usable());
    assert_eq!(sync.book().best_bid().expect("bid").0.to_string(), "100.25");

    // USD-M continuity is governed by `pu`: the event carries pu=1010 while the
    // book last applied u=1008, so two update ids (1009, 1010) never arrived.
    let event = sync
        .on_delta(delta((1011, 1011, 1010), &[("100.30", "1")], &[]))
        .expect("gap");
    let SyncEvent::Gap(gap) = event else {
        panic!("expected Gap, got {event:?}");
    };
    assert_eq!(gap.expected_sequence, 1008);
    assert_eq!(gap.received_sequence, 1010);
    assert_eq!(gap.missing_count, 2);
    assert_eq!(gap.action, GapAction::InvalidateBookAndSuspendSignals);
    assert!(sync.requires_resnapshot());
    assert_eq!(sync.state(), SyncState::ResyncRequired);
    assert!(!sync.book().is_usable());
    assert!(sync.book().mid_price().expect("mid").is_none());
    assert!(sync
        .last_reason()
        .is_some_and(|reason| reason.contains("gap")));

    // While resyncing, live deltas are buffered rather than applied.
    assert_eq!(
        sync.on_delta(delta((1012, 1012, 1011), &[("100.40", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert!(!sync.book().is_usable());

    // A fresh snapshot at 1010 catches up the buffered delta (U=1012? no: U=1012 > 1011 -> rejected)
    let event = sync
        .on_snapshot(snapshot(Some(1010), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::ResyncRequired { reason } = event else {
        panic!("expected ResyncRequired for buffered U beyond baseline+1, got {event:?}");
    };
    assert!(reason.contains("older than the buffered stream"));
    assert!(sync.requires_resnapshot());

    // A snapshot at 1011 accepts the buffered delta U=1012 <= 1012 <= u=1012.
    let event = sync
        .on_snapshot(snapshot(Some(1011), "100.00", "100.50"))
        .expect("snapshot");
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
    assert_eq!(applied[0].last_update_id, 1012);
    assert!(sync.book().is_usable());
    assert_eq!(sync.book().last_update_id(), Some(1012));
}

#[test]
fn official_first_event_rule_and_pu_mismatch() {
    // First event U=502 > lastUpdateId+1=501 cannot seed the book.
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    assert_eq!(
        sync.on_delta(delta((502, 502, 501), &[("100.00", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    let event = sync
        .on_snapshot(snapshot(Some(500), "100.00", "100.50"))
        .expect("snapshot");
    assert!(matches!(event, SyncEvent::ResyncRequired { .. }));
    assert!(sync.requires_resnapshot());
    assert!(!sync.book().is_usable());

    // First event with U=last+1 must still chain pu == last.
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    let event = sync
        .on_snapshot(snapshot(Some(500), "100.00", "100.50"))
        .expect("snapshot");
    assert!(matches!(event, SyncEvent::Synced { .. }));
    let event = sync
        .on_delta(delta((501, 501, 499), &[("100.00", "1")], &[]))
        .expect("gap");
    let SyncEvent::Gap(gap) = event else {
        panic!("expected Gap for pu mismatch, got {event:?}");
    };
    assert_eq!(gap.expected_sequence, 500);
    assert_eq!(gap.received_sequence, 499);
    assert_eq!(gap.missing_count, 1);
    assert!(!sync.book().is_usable());

    // An overlapping first event (U <= last) may point pu before the baseline, once.
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    sync.on_snapshot(snapshot(Some(500), "100.00", "100.50"))
        .expect("snapshot");
    let overlapping_first = delta((490, 505, 489), &[("100.10", "1")], &[]);
    let expected = overlapping_first.clone();
    assert_eq!(
        sync.on_delta(overlapping_first).expect("first overlap"),
        SyncEvent::Applied(expected)
    );
    assert_eq!(sync.book().last_update_id(), Some(505));

    // A second overlapping event is a discontinuity, not a replay.
    let event = sync
        .on_delta(delta((500, 506, 505), &[("1.00", "1")], &[]))
        .expect("gap");
    let SyncEvent::Gap(gap) = event else {
        panic!("expected Gap for late overlap, got {event:?}");
    };
    assert_eq!(gap.expected_sequence, 506);
    assert_eq!(gap.received_sequence, 500);
    assert_eq!(gap.missing_count, 0);
    assert!(sync.requires_resnapshot());
}

#[test]
fn buffer_overflow_requires_resync_and_recovers_with_fresh_snapshot() {
    let mut sync = DepthSynchronizer::new(instrument(), 2);
    assert_eq!(
        sync.on_delta(delta((1, 1, 0), &[("100.00", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert_eq!(
        sync.on_delta(delta((2, 2, 1), &[("100.00", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    let event = sync
        .on_delta(delta((3, 3, 2), &[("100.00", "1")], &[]))
        .expect("overflow");
    let SyncEvent::ResyncRequired { reason } = event else {
        panic!("expected ResyncRequired on overflow, got {event:?}");
    };
    assert!(reason.contains("overflow"), "reason: {reason}");
    assert_eq!(sync.state(), SyncState::ResyncRequired);
    assert!(sync.requires_resnapshot());
    // Old buffered deltas were discarded; only the newest one is retained.
    assert_eq!(sync.buffered_len(), 1);
    assert!(!sync.book().is_usable());

    let event = sync
        .on_snapshot(snapshot(Some(2), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::Synced { applied, .. } = event else {
        panic!("expected Synced, got {event:?}");
    };
    assert_eq!(applied.len(), 1);
    assert_eq!(applied[0].last_update_id, 3);
    assert!(sync.book().is_usable());
    assert_eq!(sync.book().last_update_id(), Some(3));
}

#[test]
fn zero_capacity_buffer_rejects_every_buffered_delta() {
    let mut sync = DepthSynchronizer::new(instrument(), 0);
    let event = sync
        .on_delta(delta((1, 1, 0), &[("100.00", "1")], &[]))
        .expect("overflow");
    assert!(matches!(event, SyncEvent::ResyncRequired { .. }));
    assert_eq!(sync.buffered_len(), 0);
    // Snapshot alone can still sync the book.
    let event = sync
        .on_snapshot(snapshot(Some(5), "100.00", "100.50"))
        .expect("snapshot");
    assert!(matches!(event, SyncEvent::Synced { .. }));
    assert!(sync.book().is_usable());
}

#[test]
fn gap_during_catch_up_discards_buffer_and_invalidates() {
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    assert_eq!(
        sync.on_delta(delta((101, 101, 100), &[("100.10", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    assert_eq!(
        sync.on_delta(delta((104, 104, 103), &[("100.20", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    let event = sync
        .on_snapshot(snapshot(Some(100), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::Gap(gap) = event else {
        panic!("expected Gap during catch-up, got {event:?}");
    };
    // First buffered event (pu=100) chained; the second reports pu=103 while the
    // book last applied u=101, so 102 and 103 were never delivered.
    assert_eq!(gap.expected_sequence, 101);
    assert_eq!(gap.received_sequence, 103);
    assert_eq!(gap.missing_count, 2);
    assert_eq!(sync.buffered_len(), 0);
    assert!(sync.requires_resnapshot());
    assert!(!sync.book().is_usable());
}

#[test]
fn mark_resync_invalidates_book_and_next_snapshot_rebuilds_it() {
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    sync.on_snapshot(snapshot(Some(100), "100.00", "100.50"))
        .expect("snapshot");
    assert!(sync.book().is_usable());
    sync.mark_resync("event queue full while publishing order book delta");
    assert!(sync.requires_resnapshot());
    assert!(!sync.book().is_usable());
    assert_eq!(
        sync.last_reason(),
        Some("event queue full while publishing order book delta")
    );

    // Deltas arriving before the recovery snapshot are buffered.
    assert_eq!(
        sync.on_delta(delta((101, 105, 100), &[("100.10", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    let event = sync
        .on_snapshot(snapshot(Some(100), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::Synced { applied, .. } = event else {
        panic!("expected Synced, got {event:?}");
    };
    assert_eq!(applied.len(), 1);
    assert!(sync.book().is_usable());
    assert_eq!(sync.book().last_update_id(), Some(105));
    assert_eq!(sync.last_reason(), None);
}

#[test]
fn snapshot_without_sequence_and_snapshot_predating_buffer_need_resync() {
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    let event = sync
        .on_snapshot(snapshot(None, "100.00", "100.50"))
        .expect("snapshot without sequence");
    assert!(matches!(event, SyncEvent::ResyncRequired { .. }));
    assert!(sync.requires_resnapshot());
    assert!(!sync.book().is_usable());

    // Snapshot baseline older than the buffered first event.
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    assert_eq!(
        sync.on_delta(delta((700, 705, 699), &[("100.10", "1")], &[]))
            .expect("buffer"),
        SyncEvent::Buffered
    );
    let event = sync
        .on_snapshot(snapshot(Some(600), "100.00", "100.50"))
        .expect("snapshot");
    let SyncEvent::ResyncRequired { reason } = event else {
        panic!("expected ResyncRequired, got {event:?}");
    };
    assert!(reason.contains("lastUpdateId=600"), "reason: {reason}");
    assert_eq!(
        sync.buffered_len(),
        1,
        "buffered deltas must be kept for a fresh snapshot"
    );
}

#[test]
fn wrong_symbol_and_invalid_inputs_are_protocol_errors() {
    let mut sync = DepthSynchronizer::new(instrument(), 8);
    let foreign = InstrumentId::clone(&other_instrument());
    let foreign_delta = OrderBookDelta::new(
        foreign.clone(),
        stamps(),
        vec![level("100.00", "1")],
        vec![],
        1,
        1,
        0,
    )
    .expect("delta");
    assert!(matches!(
        sync.on_delta(foreign_delta),
        Err(GatewayError::Protocol(_))
    ));
    let foreign_snapshot = OrderBookSnapshot::new(
        foreign.clone(),
        stamps(),
        vec![level("100.00", "1")],
        vec![],
        Some(1),
    )
    .expect("snapshot");
    assert!(matches!(
        sync.on_snapshot(foreign_snapshot),
        Err(GatewayError::Protocol(_))
    ));
    assert_eq!(sync.state(), SyncState::Uninitialized);

    // Struct-literal bypass of the constructor is caught before mutating state.
    let mut invalid = snapshot(Some(100), "100.00", "100.50");
    invalid.is_snapshot = false;
    assert!(sync.on_snapshot(invalid).is_err());
    assert_eq!(sync.state(), SyncState::Uninitialized);
    assert!(!sync.book().is_usable());
}
