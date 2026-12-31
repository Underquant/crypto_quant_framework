mod common;

use common::*;
use quant_core::{Price, Quantity};
use quant_events::{
    EventEnvelope, FundingEvent, MarketEvent, OpenInterestEvent, OrderBookDelta, OrderBookLevel,
    OrderBookSnapshot, TickSide, TradeTick,
};
use quant_features::{
    compute_batch, CrossVenuePair, FeatureBar, FeatureConfig, FeatureEngine, FeatureInterval,
};
use quant_orderbook::SequencePolicy;

fn effective_ts(envelope: &EventEnvelope) -> i128 {
    envelope.timestamps.exchange_ts_ns.map_or_else(
        || envelope.timestamps.receive_ts_ns.epoch_ns(),
        |ts| ts.epoch_ns(),
    )
}

/// Deterministic synthetic multi-symbol stream (ledger: binance BTC-USDT perp,
/// snapshot-only hyperliquid BTC-USD) exercising every feature input.
fn build_stream(steps: usize) -> Vec<EventEnvelope> {
    let leader = binance_btc();
    let follower = hyperliquid_btc();
    let mut events = Vec::new();
    let mut seq = 1_u64;

    for step in 0..steps {
        let ts = BASE_NS + (step as i128) * 100 * MS;

        if step == 0 {
            events.push(envelope(
                seq,
                ts,
                snapshot(
                    &leader,
                    ts,
                    &[("50000.0", "2.0"), ("49999.0", "3.0")],
                    &[("50000.5", "1.5"), ("50001.0", "2.0")],
                    Some(100),
                ),
            ));
        } else {
            let bid_price = format!("50000.{}", step % 5);
            let bid_qty = format!("{}", 1 + step % 3);
            let ask_qty = format!("{}", 1 + step % 4);
            events.push(envelope(
                seq,
                ts,
                delta(
                    &leader,
                    ts,
                    &[(bid_price.as_str(), bid_qty.as_str())],
                    &[("50000.5", ask_qty.as_str())],
                    100 + step as u64,
                    100 + step as u64,
                    99 + step as u64,
                ),
            ));
        }
        seq += 1;

        let trade_price = format!("50000.{}", (step + 2) % 5);
        let side = if step % 2 == 0 {
            TickSide::Buy
        } else {
            TickSide::Sell
        };
        events.push(envelope(
            seq,
            ts,
            trade(&leader, ts, &trade_price, "1.0", side, &format!("a-{step}")),
        ));
        seq += 1;

        if step % 10 == 0 {
            let rate = format!("0.000{}", 1 + (step / 10) % 5);
            events.push(envelope(seq, ts, funding(&leader, ts, &rate)));
            seq += 1;
            let oi = format!("{}", 1000 + step);
            events.push(envelope(seq, ts, open_interest(&leader, ts, &oi)));
            seq += 1;
        }

        let mid = 30_000 + step as i64;
        let bid = format!("{}.0", mid - 1);
        let ask = format!("{}.0", mid + 1);
        events.push(envelope(
            seq,
            ts,
            snapshot(
                &follower,
                ts,
                &[(bid.as_str(), "1.0")],
                &[(ask.as_str(), "1.0")],
                None,
            ),
        ));
        seq += 1;
    }
    events
}

fn stream_config(interval: FeatureInterval) -> FeatureConfig {
    let leader = binance_btc();
    let follower = hyperliquid_btc();
    FeatureConfig::new(interval)
        .with_depth_levels(3)
        .with_funding_window(5)
        .with_cross_venue_window(5)
        .with_cross_venue_lag(1)
        .with_cross_venue_pair(CrossVenuePair::new(leader, follower.clone()))
        .with_symbol_sequence_policy(follower, SequencePolicy::HyperliquidSnapshotOnly)
}

fn find_bar<'a>(
    bars: &'a [FeatureBar],
    symbol: &quant_core::InstrumentId,
    open_ns: i128,
) -> &'a FeatureBar {
    bars.iter()
        .find(|bar| &bar.symbol == symbol && bar.window_open_ns == open_ns)
        .unwrap_or_else(|| panic!("missing bar for {} at {open_ns}", symbol.canonical()))
}

#[test]
fn online_incremental_matches_offline_batch_for_every_interval() {
    let events = build_stream(60);
    assert!(events.len() > 180);
    for interval in FeatureInterval::ALL {
        let config = stream_config(interval);
        let batch = compute_batch(&events, config.clone()).expect("batch");
        assert!(!batch.is_empty(), "no bars for {interval}");

        let mut engine = FeatureEngine::new(config).expect("engine");
        let mut streamed = Vec::new();
        for envelope in &events {
            streamed.extend(engine.on_envelope(envelope).expect("envelope"));
        }
        streamed.extend(engine.finish().expect("finish"));
        assert_eq!(streamed, batch, "online/offline mismatch for {interval}");
    }
}

#[test]
fn chunked_feeds_match_single_envelope_feed() {
    let events = build_stream(50);
    let config = stream_config(FeatureInterval::Ms100);
    let batch = compute_batch(&events, config.clone()).expect("batch");
    for chunk_size in [1_usize, 2, 7, 50] {
        let mut engine = FeatureEngine::new(config.clone()).expect("engine");
        let mut out = Vec::new();
        for chunk in events.chunks(chunk_size) {
            out.extend(engine.on_envelopes(chunk).expect("chunk"));
        }
        out.extend(engine.finish().expect("finish"));
        assert_eq!(out, batch, "chunk size {chunk_size} mismatch");
    }
}

#[test]
fn json_helpers_match_typed_batch() {
    let events = build_stream(20);
    let config = stream_config(FeatureInterval::S1);
    let typed = compute_batch(&events, config.clone()).expect("typed");
    let json = serde_json::to_string(&events).expect("events json");
    let from_json = quant_features::compute_batch_json(&json, config.clone()).expect("json batch");
    assert_eq!(from_json, typed);

    let mut engine = FeatureEngine::new(config).expect("engine");
    let mut out = Vec::new();
    for envelope in &events {
        let one = serde_json::to_string(envelope).expect("envelope json");
        out.extend(engine.on_envelope_json(&one).expect("json envelope"));
    }
    out.extend(engine.finish().expect("finish"));
    assert_eq!(out, typed);
}

#[test]
fn no_lookahead_prefix_bars_match_full_stream() {
    let events = build_stream(80);
    let config = stream_config(FeatureInterval::S1);
    let cutoff = BASE_NS + 5 * SEC;

    let prefix: Vec<EventEnvelope> = events
        .iter()
        .filter(|envelope| effective_ts(envelope) < cutoff)
        .cloned()
        .collect();
    assert!(!prefix.is_empty());
    let prefix_bars = compute_batch(&prefix, config.clone()).expect("prefix");
    let full_bars = compute_batch(&events, config.clone()).expect("full");

    let mut compared = 0_usize;
    for bar in &prefix_bars {
        assert!(
            bar.window_close_ns <= cutoff,
            "prefix flush produced a bar whose window extends past the cutoff"
        );
        let matching = find_bar(&full_bars, &bar.symbol, bar.window_open_ns);
        assert_eq!(
            bar, matching,
            "prefix bar changed when future events were added"
        );
        compared += 1;
    }
    assert!(compared > 0);
    assert!(prefix_bars.iter().any(|bar| bar.window_close_ns == cutoff));
}

fn scale_price(value: Price, factor: &str) -> Price {
    Price::new(value.value() * dec(factor))
}

fn scale_qty(value: Quantity, factor: &str) -> Quantity {
    Quantity::new(value.value() * dec(factor))
}

fn scale_levels(
    levels: &[OrderBookLevel],
    price_factor: &str,
    qty_factor: &str,
) -> Vec<OrderBookLevel> {
    levels
        .iter()
        .map(|level| {
            OrderBookLevel::new(
                scale_price(level.price, price_factor),
                scale_qty(level.quantity, qty_factor),
            )
        })
        .collect()
}

fn mutate_future(events: &[EventEnvelope], cutoff: i128) -> Vec<EventEnvelope> {
    events
        .iter()
        .map(|envelope| {
            if effective_ts(envelope) < cutoff {
                return envelope.clone();
            }
            let payload = match &envelope.payload {
                MarketEvent::OrderBookSnapshot(snapshot) => MarketEvent::OrderBookSnapshot(
                    OrderBookSnapshot::new(
                        snapshot.symbol.clone(),
                        snapshot.timestamp,
                        scale_levels(&snapshot.bids, "1.5", "3"),
                        scale_levels(&snapshot.asks, "1.5", "3"),
                        snapshot.sequence,
                    )
                    .expect("scaled snapshot"),
                ),
                MarketEvent::OrderBookDelta(delta) => MarketEvent::OrderBookDelta(
                    OrderBookDelta::new(
                        delta.symbol.clone(),
                        delta.timestamp,
                        scale_levels(&delta.bids, "1.5", "3"),
                        scale_levels(&delta.asks, "1.5", "3"),
                        delta.first_update_id,
                        delta.last_update_id,
                        delta.prev_update_id,
                    )
                    .expect("scaled delta"),
                ),
                MarketEvent::TradeTick(trade) => MarketEvent::TradeTick(TradeTick {
                    price: scale_price(trade.price, "10"),
                    quantity: scale_qty(trade.quantity, "5"),
                    side: match trade.side {
                        TickSide::Buy => TickSide::Sell,
                        TickSide::Sell => TickSide::Buy,
                    },
                    ..trade.clone()
                }),
                MarketEvent::FundingEvent(funding_event) => {
                    MarketEvent::FundingEvent(FundingEvent {
                        funding_rate: funding_event.funding_rate * dec("10"),
                        ..funding_event.clone()
                    })
                }
                MarketEvent::OpenInterest(oi) => MarketEvent::OpenInterest(OpenInterestEvent {
                    open_interest: oi.open_interest * dec("2"),
                    open_interest_value: oi.open_interest_value.map(|value| value * dec("2")),
                    ..oi.clone()
                }),
                other => other.clone(),
            };
            EventEnvelope::new(envelope.sequence, envelope.timestamps, payload)
                .expect("valid mutated envelope")
        })
        .collect()
}

#[test]
fn mutating_future_events_never_changes_past_bars() {
    let events = build_stream(80);
    let config = stream_config(FeatureInterval::S1);
    let cutoff = BASE_NS + 4 * SEC;

    let baseline = compute_batch(&events, config.clone()).expect("baseline");
    let mutated_events = mutate_future(&events, cutoff);
    let mutated = compute_batch(&mutated_events, config).expect("mutated");

    let baseline_early: Vec<&FeatureBar> = baseline
        .iter()
        .filter(|bar| bar.window_close_ns <= cutoff)
        .collect();
    let mutated_early: Vec<&FeatureBar> = mutated
        .iter()
        .filter(|bar| bar.window_close_ns <= cutoff)
        .collect();
    assert!(!baseline_early.is_empty());
    assert_eq!(baseline_early, mutated_early);

    let baseline_late: Vec<&FeatureBar> = baseline
        .iter()
        .filter(|bar| bar.window_open_ns >= cutoff)
        .collect();
    let mutated_late: Vec<&FeatureBar> = mutated
        .iter()
        .filter(|bar| bar.window_open_ns >= cutoff)
        .collect();
    assert!(!baseline_late.is_empty());
    assert_ne!(baseline_late, mutated_late, "future mutation had no effect");
}
