mod common;

use common::*;
use quant_core::InstrumentId;
use quant_events::TickSide;
use quant_features::{
    compute_batch, FeatureBar, FeatureConfig, FeatureEngine, FeatureInterval, FeatureValues,
};

fn bars_for<'a>(bars: &'a [FeatureBar], symbol: &InstrumentId, open_ns: i128) -> &'a FeatureBar {
    bars.iter()
        .find(|bar| &bar.symbol == symbol && bar.window_open_ns == open_ns)
        .unwrap_or_else(|| panic!("missing bar for {} at {open_ns}", symbol.canonical()))
}

#[test]
fn bar_math_covers_book_trade_and_microstructure_features() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS,
            snapshot(
                &symbol,
                BASE_NS,
                &[("100.00", "2.0"), ("99.00", "3.0"), ("98.00", "4.0")],
                &[("100.50", "1.0"), ("101.00", "2.5"), ("102.00", "3.0")],
                Some(100),
            ),
        ),
        envelope(
            2,
            BASE_NS + 100 * MS,
            delta(
                &symbol,
                BASE_NS + 100 * MS,
                &[("100.20", "1.5")],
                &[],
                101,
                101,
                100,
            ),
        ),
        envelope(
            3,
            BASE_NS + 200 * MS,
            delta(
                &symbol,
                BASE_NS + 200 * MS,
                &[],
                &[("100.50", "0.5")],
                102,
                102,
                101,
            ),
        ),
        envelope(
            4,
            BASE_NS + 300 * MS,
            trade(
                &symbol,
                BASE_NS + 300 * MS,
                "100.21",
                "2.0",
                TickSide::Buy,
                "t1",
            ),
        ),
        envelope(
            5,
            BASE_NS + 400 * MS,
            trade(
                &symbol,
                BASE_NS + 400 * MS,
                "100.20",
                "0.5",
                TickSide::Sell,
                "t2",
            ),
        ),
    ];

    let config = FeatureConfig::new(FeatureInterval::S1).with_depth_levels(2);
    let bars = compute_batch(&events, config).expect("batch features");
    assert_eq!(bars.len(), 1);
    let bar = &bars[0];
    assert_eq!(bar.symbol, symbol);
    assert_eq!(bar.interval, FeatureInterval::S1);
    assert_eq!(bar.window_open_ns, BASE_NS);
    assert_eq!(bar.window_close_ns, BASE_NS + SEC);
    assert_eq!(bar.duration_ns(), SEC);

    let values = &bar.values;
    assert_eq!(values.ofi, dec("2.0"));
    assert_eq!(values.multi_level_ofi, dec("4.0"));
    assert_eq!(values.obi, dec("0.5"));
    f64_approx(values.depth_imbalance, 1.0 / 13.0, 1e-12);
    assert_eq!(values.microprice, dec("100.425"));
    assert_eq!(values.spread, dec("0.3"));
    assert_eq!(values.cvd, dec("1.5"));
    assert_eq!(values.cvd_delta, dec("1.5"));
    assert_eq!(values.trade_imbalance, dec("0.6"));
    f64_approx(
        values.realized_vol,
        (100.20_f64 / 100.21_f64).ln().abs(),
        1e-10,
    );
    assert_eq!(values.slope, dec("-0.0001"));
    f64_approx(values.liquidity_withdrawal, 4.0 / 17.0, 1e-12);
    assert_eq!(values.mid_price, dec("100.35"));
    assert_eq!(values.last_trade_price, dec("100.20"));
    assert_eq!(values.trade_count, 2);
    assert_eq!(values.volume, dec("2.5"));
    assert!(values.book_usable);
    assert_eq!(values.cross_venue_lead_lag, dec("0"));
    assert_eq!(values.funding_zscore, dec("0"));
    assert_eq!(values.oi_delta, dec("0"));
    assert_eq!(values.oi_delta_pct, dec("0"));
}

#[test]
fn funding_zscore_and_open_interest_delta_update_across_bars() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS + 50 * MS,
            open_interest(&symbol, BASE_NS + 50 * MS, "100"),
        ),
        envelope(
            2,
            BASE_NS + 100 * MS,
            funding(&symbol, BASE_NS + 100 * MS, "0.0001"),
        ),
        envelope(
            3,
            BASE_NS + 150 * MS,
            open_interest(&symbol, BASE_NS + 150 * MS, "110"),
        ),
        envelope(
            4,
            BASE_NS + 200 * MS,
            funding(&symbol, BASE_NS + 200 * MS, "0.0002"),
        ),
        envelope(
            5,
            BASE_NS + 300 * MS,
            funding(&symbol, BASE_NS + 300 * MS, "0.0003"),
        ),
        // Next bar: OI decreases and a fourth funding observation arrives.
        envelope(
            6,
            BASE_NS + SEC + 50 * MS,
            open_interest(&symbol, BASE_NS + SEC + 50 * MS, "99"),
        ),
        envelope(
            7,
            BASE_NS + SEC + 100 * MS,
            funding(&symbol, BASE_NS + SEC + 100 * MS, "0.0004"),
        ),
    ];

    let config = FeatureConfig::new(FeatureInterval::S1)
        .with_depth_levels(1)
        .with_funding_window(4);
    let mut engine = FeatureEngine::new(config).expect("engine");
    let mut emitted = Vec::new();
    for envelope in &events {
        emitted.extend(engine.on_envelope(envelope).expect("event"));
    }
    emitted.extend(engine.finish().expect("finish"));
    assert_eq!(emitted.len(), 2);

    let first = bars_for(&emitted, &symbol, BASE_NS);
    assert_eq!(first.values.oi_delta, dec("10"));
    assert_eq!(first.values.oi_delta_pct, dec("0.1"));
    // n=3 rates [0.0001, 0.0002, 0.0003]: mean 0.0002, population std sqrt(2/3 e-8),
    // z = 0.0001 / std = sqrt(1.5) ≈ 1.224744871391589.
    f64_approx(first.values.funding_zscore, 1.224_744_871_391_589, 1e-9);
    assert_eq!(first.values.trade_count, 0);

    let second = bars_for(&emitted, &symbol, BASE_NS + SEC);
    assert_eq!(second.values.oi_delta, dec("-11"));
    assert_eq!(second.values.oi_delta_pct, dec("-0.1"));
    // n=4 rates [0.0001..0.0004]: mean 0.00025, population std sqrt(1.25e-8),
    // z = 0.00015 / std = sqrt(1.8) ≈ 1.341640786499874.
    f64_approx(second.values.funding_zscore, 1.341_640_786_499_874, 1e-9);
}

#[test]
fn constant_funding_rates_produce_zero_zscore() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS + 10 * MS,
            funding(&symbol, BASE_NS + 10 * MS, "0.0001"),
        ),
        envelope(
            2,
            BASE_NS + 20 * MS,
            funding(&symbol, BASE_NS + 20 * MS, "0.0001"),
        ),
        envelope(
            3,
            BASE_NS + 30 * MS,
            funding(&symbol, BASE_NS + 30 * MS, "0.0001"),
        ),
    ];
    let config = FeatureConfig::new(FeatureInterval::S1).with_funding_window(3);
    let bars = compute_batch(&events, config).expect("batch");
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].values.funding_zscore, dec("0"));
}

#[test]
fn cross_venue_lead_lag_matches_lagged_returns() {
    let leader = binance_btc();
    let follower = bybit_btc();
    let pair = quant_features::CrossVenuePair::new(leader.clone(), follower.clone());

    let snap_mid = |symbol: &InstrumentId, ts: i128, mid: &str, seq: u64| {
        let bid = dec(mid) - dec("0.1");
        let ask = dec(mid) + dec("0.1");
        let bid_s = bid.to_string();
        let ask_s = ask.to_string();
        snapshot(
            symbol,
            ts,
            &[(bid_s.as_str(), "1")],
            &[(ask_s.as_str(), "1")],
            Some(seq),
        )
    };

    let mut events = Vec::new();
    let mut seq = 1_u64;
    let mut push_both = |ts: i128, leader_mid: &str, follower_mid: &str| {
        events.push(envelope(seq, ts, snap_mid(&leader, ts, leader_mid, seq)));
        seq += 1;
        events.push(envelope(
            seq,
            ts,
            snap_mid(&follower, ts, follower_mid, seq),
        ));
        seq += 1;
    };

    push_both(BASE_NS, "100", "50");
    push_both(BASE_NS + SEC, "101", "50");
    push_both(BASE_NS + 2 * SEC, "103.02", "50.5");
    push_both(BASE_NS + 3 * SEC, "102.5049", "51.51");
    push_both(BASE_NS + 4 * SEC, "102.5049", "51.25245");
    // Boundary event to close bar 4.
    push_both(BASE_NS + 5 * SEC, "102.5049", "51.25245");

    let config = FeatureConfig::new(FeatureInterval::S1)
        .with_depth_levels(1)
        .with_cross_venue_window(5)
        .with_cross_venue_lag(1)
        .with_cross_venue_pair(pair);
    let bars = compute_batch(&events, config).expect("batch");

    let follower_bar3 = bars_for(&bars, &follower, BASE_NS + 3 * SEC);
    assert_eq!(follower_bar3.values.cross_venue_lead_lag, dec("0"));
    let follower_bar4 = bars_for(&bars, &follower, BASE_NS + 4 * SEC);
    dec_approx(
        follower_bar4.values.cross_venue_lead_lag,
        "1",
        "0.000000000000000001",
    );
    // Leader (and non-followers) never populate lead-lag.
    let leader_bar4 = bars_for(&bars, &leader, BASE_NS + 4 * SEC);
    assert_eq!(leader_bar4.values.cross_venue_lead_lag, dec("0"));

    // Also verify lead-lag is populated on the second follower bar only once 3 pairs exist.
    let follower_bar2 = bars_for(&bars, &follower, BASE_NS + 2 * SEC);
    assert_eq!(follower_bar2.values.cross_venue_lead_lag, dec("0"));
}

#[test]
fn gap_invalidates_book_features_until_fresh_snapshot() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS,
            snapshot(
                &symbol,
                BASE_NS,
                &[("100.00", "1.0")],
                &[("100.50", "1.0")],
                Some(10),
            ),
        ),
        envelope(
            2,
            BASE_NS + 100 * MS,
            delta(
                &symbol,
                BASE_NS + 100 * MS,
                &[("100.00", "2.0")],
                &[],
                11,
                11,
                10,
            ),
        ),
        envelope(
            3,
            BASE_NS + 200 * MS,
            gap(&symbol, BASE_NS + 200 * MS, 12, 15, 3),
        ),
        // Next bar: fresh snapshot restores the book and resets the OFI baseline.
        envelope(
            4,
            BASE_NS + SEC + 100 * MS,
            snapshot(
                &symbol,
                BASE_NS + SEC + 100 * MS,
                &[("101.00", "1.0")],
                &[("101.20", "1.0")],
                Some(20),
            ),
        ),
    ];
    let config = FeatureConfig::new(FeatureInterval::S1).with_depth_levels(1);
    let bars = compute_batch(&events, config).expect("batch");
    assert_eq!(bars.len(), 2);

    let first = bars_for(&bars, &symbol, BASE_NS);
    assert_eq!(first.values.ofi, dec("1"));
    assert!(!first.values.book_usable);
    assert_eq!(first.values.obi, dec("0"));
    assert_eq!(first.values.depth_imbalance, dec("0"));
    assert_eq!(first.values.microprice, dec("0"));
    assert_eq!(first.values.spread, dec("0"));
    assert_eq!(first.values.mid_price, dec("0"));
    assert_eq!(first.values.liquidity_withdrawal, dec("0"));

    let second = bars_for(&bars, &symbol, BASE_NS + SEC);
    assert!(second.values.book_usable);
    assert_eq!(second.values.microprice, dec("101.10"));
    assert_eq!(second.values.spread, dec("0.2"));
    assert_eq!(second.values.obi, dec("0"));
    assert_eq!(second.values.ofi, dec("0"));
}

#[test]
fn sequence_gap_detected_from_delta_also_suspends_book_features() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS,
            snapshot(
                &symbol,
                BASE_NS,
                &[("100.00", "1.0")],
                &[("100.50", "1.0")],
                Some(10),
            ),
        ),
        // U=15 > last+1: gap generated by the order book validator itself.
        envelope(
            2,
            BASE_NS + 100 * MS,
            delta(
                &symbol,
                BASE_NS + 100 * MS,
                &[("100.00", "5.0")],
                &[],
                15,
                15,
                14,
            ),
        ),
    ];
    let config = FeatureConfig::new(FeatureInterval::S1).with_depth_levels(1);
    let bars = compute_batch(&events, config).expect("batch");
    assert_eq!(bars.len(), 1);
    assert!(!bars[0].values.book_usable);
    assert_eq!(bars[0].values.ofi, dec("0"));
    assert_eq!(bars[0].values.obi, dec("0"));
}

#[test]
fn stale_delta_is_ignored_without_ofi_contribution() {
    let symbol = binance_btc();
    let events = vec![
        envelope(
            1,
            BASE_NS,
            snapshot(
                &symbol,
                BASE_NS,
                &[("100.00", "1.0")],
                &[("100.50", "1.0")],
                Some(10),
            ),
        ),
        envelope(
            2,
            BASE_NS + 100 * MS,
            delta(
                &symbol,
                BASE_NS + 100 * MS,
                &[("100.00", "9.0")],
                &[],
                10,
                10,
                9,
            ),
        ),
    ];
    let config = FeatureConfig::new(FeatureInterval::S1).with_depth_levels(1);
    let bars = compute_batch(&events, config).expect("batch");
    assert_eq!(bars.len(), 1);
    assert!(bars[0].values.book_usable);
    assert_eq!(bars[0].values.ofi, dec("0"));
    assert_eq!(bars[0].values.obi, dec("0"));
}

#[test]
fn all_supported_intervals_align_windows_and_do_not_synthesize_empty_bars() {
    let symbol = binance_btc();
    let event_time = BASE_NS + 15 * 60 * SEC;
    let events = vec![
        envelope(
            1,
            BASE_NS,
            trade(&symbol, BASE_NS, "100", "1", TickSide::Buy, "t1"),
        ),
        envelope(
            2,
            BASE_NS + MS,
            trade(&symbol, BASE_NS + MS, "101", "1", TickSide::Buy, "t2"),
        ),
        envelope(
            3,
            event_time,
            trade(&symbol, event_time, "102", "1", TickSide::Sell, "t3"),
        ),
    ];

    for interval in FeatureInterval::ALL {
        let bars = compute_batch(&events, FeatureConfig::new(interval)).expect("batch");
        assert_eq!(bars.len(), 2, "interval {interval}");
        assert_eq!(bars[0].window_open_ns, BASE_NS);
        assert_eq!(bars[0].window_close_ns, BASE_NS + interval.duration_ns());
        assert_eq!(bars[1].window_open_ns, event_time);
        assert_eq!(bars[1].window_close_ns, event_time + interval.duration_ns());
        assert!(bars[0].values.trade_count >= 1);
    }
}

#[test]
fn feature_values_serde_roundtrip_is_lossless() {
    let values = FeatureValues {
        ofi: dec("1.23"),
        microprice: dec("100.50"),
        trade_count: 7,
        book_usable: true,
        ..FeatureValues::default()
    };
    let json = serde_json::to_string(&values).expect("serialize");
    let decoded: FeatureValues = serde_json::from_str(&json).expect("deserialize");
    assert_eq!(decoded, values);
}
