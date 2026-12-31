mod common;

use common::*;
use quant_events::{EventEnvelope, MarketEvent};
use quant_features::{
    compute_batch, CrossVenuePair, FeatureConfig, FeatureEngine, FeatureError, FeatureInterval,
};
use quant_orderbook::SequencePolicy;

#[test]
fn config_validation_rejects_invalid_parameters() {
    let symbol = binance_btc();
    let other = bybit_btc();

    let cases = vec![
        FeatureConfig::new(FeatureInterval::S1).with_depth_levels(0),
        FeatureConfig::new(FeatureInterval::S1).with_depth_levels(51),
        FeatureConfig::new(FeatureInterval::S1).with_funding_window(2),
        FeatureConfig::new(FeatureInterval::S1).with_cross_venue_window(2),
        FeatureConfig::new(FeatureInterval::S1).with_cross_venue_lag(0),
        FeatureConfig::new(FeatureInterval::S1)
            .with_cross_venue_window(4)
            .with_cross_venue_lag(4),
        FeatureConfig::new(FeatureInterval::S1)
            .with_cross_venue_pair(CrossVenuePair::new(symbol.clone(), symbol.clone())),
        FeatureConfig::new(FeatureInterval::S1)
            .with_cross_venue_pair(CrossVenuePair::new(symbol.clone(), other.clone()))
            .with_cross_venue_pair(CrossVenuePair::new(symbol, other)),
    ];
    for config in cases {
        let err = FeatureEngine::new(config).expect_err("invalid config rejected");
        assert!(matches!(err, FeatureError::InvalidConfig(_)), "{err}");
    }

    let err = "7m".parse::<FeatureInterval>().expect_err("bad interval");
    assert!(matches!(err, FeatureError::InvalidInterval(_)));
}

#[test]
fn out_of_order_timestamp_is_rejected_with_symbol_context() {
    let symbol = binance_btc();
    let events = [
        envelope(
            1,
            BASE_NS + SEC,
            trade(
                &symbol,
                BASE_NS + SEC,
                "100",
                "1",
                quant_events::TickSide::Buy,
                "t1",
            ),
        ),
        envelope(
            2,
            BASE_NS + 500 * MS,
            trade(
                &symbol,
                BASE_NS + 500 * MS,
                "100",
                "1",
                quant_events::TickSide::Buy,
                "t2",
            ),
        ),
    ];
    let mut engine = FeatureEngine::new(FeatureConfig::new(FeatureInterval::S1)).expect("engine");
    engine.on_envelope(&events[0]).expect("first event");
    let err = engine.on_envelope(&events[1]).expect_err("out of order");
    match err {
        FeatureError::OutOfOrderTimestamp {
            symbol: offending,
            last_ns,
            received_ns,
        } => {
            assert_eq!(offending, symbol.canonical());
            assert_eq!(last_ns, BASE_NS + SEC);
            assert_eq!(received_ns, BASE_NS + 500 * MS);
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn invalid_envelope_and_invalid_json_are_reported() {
    let symbol = binance_btc();
    let mut bad = envelope(
        1,
        BASE_NS,
        trade(
            &symbol,
            BASE_NS,
            "100",
            "1",
            quant_events::TickSide::Buy,
            "t1",
        ),
    );
    bad.schema_version = 99;
    let mut engine = FeatureEngine::new(FeatureConfig::new(FeatureInterval::S1)).expect("engine");
    let err = engine
        .on_envelope(&bad)
        .expect_err("schema version rejected");
    assert!(matches!(err, FeatureError::Event(_)), "{err}");

    let err = engine.on_envelope_json("{not json").expect_err("bad json");
    assert!(matches!(err, FeatureError::Json(_)), "{err}");
}

#[test]
fn empty_batch_and_repeated_finish_are_empty() {
    let config = FeatureConfig::new(FeatureInterval::Ms100);
    let bars = compute_batch(&[], config.clone()).expect("empty batch");
    assert!(bars.is_empty());

    let mut engine = FeatureEngine::new(config).expect("engine");
    assert!(engine.finish().expect("first finish").is_empty());
    assert!(engine.finish().expect("second finish").is_empty());
    assert_eq!(engine.last_ts_ns(), None);
}

#[test]
fn snapshot_only_policy_can_be_selected_per_symbol() {
    let symbol = hyperliquid_btc();
    let snap = || {
        envelope(
            1,
            BASE_NS,
            snapshot(
                &symbol,
                BASE_NS,
                &[("100.0", "1.0")],
                &[("100.4", "1.0")],
                None,
            ),
        )
    };

    // Default Binance USD-M policy treats a snapshot without sequence as unusable.
    let default_bars = compute_batch(
        &[snap()],
        FeatureConfig::new(FeatureInterval::S1).with_depth_levels(1),
    )
    .expect("default policy");
    assert!(!default_bars[0].values.book_usable);
    assert_eq!(default_bars[0].values.microprice, dec("0"));

    // Snapshot-only policy (Hyperliquid) makes the same snapshot usable.
    let snapshot_only = FeatureConfig::new(FeatureInterval::S1)
        .with_depth_levels(1)
        .with_symbol_sequence_policy(symbol.clone(), SequencePolicy::HyperliquidSnapshotOnly);
    let bars = compute_batch(&[snap()], snapshot_only).expect("snapshot-only policy");
    assert!(bars[0].values.book_usable);
    assert_eq!(bars[0].values.microprice, dec("100.2"));
    assert_eq!(bars[0].values.spread, dec("0.4"));
}

#[test]
fn finish_orders_multi_symbol_bars_deterministically() {
    let binance = binance_btc();
    let bybit = bybit_btc();
    let events = vec![
        envelope(
            2,
            BASE_NS + 10 * MS,
            trade(
                &bybit,
                BASE_NS + 10 * MS,
                "200",
                "1",
                quant_events::TickSide::Sell,
                "b1",
            ),
        ),
        envelope(
            1,
            BASE_NS + 20 * MS,
            trade(
                &binance,
                BASE_NS + 20 * MS,
                "100",
                "1",
                quant_events::TickSide::Buy,
                "a1",
            ),
        ),
    ];
    let mut engine = FeatureEngine::new(FeatureConfig::new(FeatureInterval::S1)).expect("engine");
    for event in &events {
        assert!(engine.on_envelope(event).expect("event").is_empty());
    }
    let bars = engine.finish().expect("finish");
    assert_eq!(bars.len(), 2);
    assert_eq!(bars[0].symbol, binance);
    assert_eq!(bars[1].symbol, bybit);
    assert_eq!(bars[0].window_open_ns, BASE_NS);
    assert_eq!(bars[1].window_open_ns, BASE_NS);
    assert_eq!(bars[0].values.cvd_delta, dec("1"));
    assert_eq!(bars[1].values.cvd_delta, dec("-1"));

    // Feeding a new event after finish opens a fresh bar without resetting CVD.
    let next_env = envelope(
        3,
        BASE_NS + SEC + 10 * MS,
        trade(
            &binance,
            BASE_NS + SEC + 10 * MS,
            "101",
            "2",
            quant_events::TickSide::Sell,
            "a2",
        ),
    );
    engine.on_envelope(&next_env).expect("next");
    let next_bars = engine.finish().expect("finish next");
    assert_eq!(next_bars.len(), 1);
    assert_eq!(next_bars[0].values.cvd_delta, dec("-2"));
    assert_eq!(next_bars[0].values.cvd, dec("-1"));
}

#[test]
fn malformed_envelope_struct_is_rejected_via_validate() {
    // Struct literal with an invalid payload timestamp bypasses `EventEnvelope::new` checks.
    let symbol = binance_btc();
    let mut bad_payload = snapshot(
        &symbol,
        BASE_NS,
        &[("100.0", "1.0")],
        &[("100.4", "1.0")],
        Some(1),
    );
    if let MarketEvent::OrderBookSnapshot(snapshot) = &mut bad_payload {
        snapshot.bids[0].quantity = quant_core::Quantity::new(dec("-1"));
    }
    let env = EventEnvelope {
        schema_version: 1,
        sequence: 1,
        timestamps: stamps(BASE_NS),
        payload: bad_payload,
    };
    let mut engine = FeatureEngine::new(FeatureConfig::new(FeatureInterval::S1)).expect("engine");
    assert!(matches!(
        engine
            .on_envelope(&env)
            .expect_err("invalid payload rejected"),
        FeatureError::Event(_)
    ));
}

#[test]
fn reset_clears_state_and_allows_earlier_timestamps_again() {
    let symbol = binance_btc();
    let first = envelope(
        1,
        BASE_NS + SEC,
        trade(
            &symbol,
            BASE_NS + SEC,
            "100",
            "2",
            quant_events::TickSide::Buy,
            "t1",
        ),
    );
    let later = envelope(
        2,
        BASE_NS + 2 * SEC,
        trade(
            &symbol,
            BASE_NS + 2 * SEC,
            "101",
            "1",
            quant_events::TickSide::Sell,
            "t2",
        ),
    );
    let mut engine = FeatureEngine::new(FeatureConfig::new(FeatureInterval::S1)).expect("engine");
    engine.on_envelope(&first).expect("first");
    assert_eq!(engine.last_ts_ns(), Some(BASE_NS + SEC));
    engine.reset();
    assert_eq!(engine.last_ts_ns(), None);
    // Earlier timestamp is accepted again and CVD session restarted at zero.
    engine.on_envelope(&first).expect("after reset");
    let mut bars = engine.finish().expect("finish");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars.pop().expect("bar").values.cvd_delta, dec("2"));
    // Subsequent non-decreasing events continue normally after reset.
    engine.on_envelope(&later).expect("event after reset bar");
}
