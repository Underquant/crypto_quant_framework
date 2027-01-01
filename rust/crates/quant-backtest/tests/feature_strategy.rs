//! Feature-engine driven strategy integration tests (P6-TODO-09).
#![cfg(feature = "features")]
mod common;

use quant_backtest::{
    BacktestConfig, BacktestEngine, FeatureMomentumStrategy, FeatureSignal, FeeSchedule,
    StrategySpec,
};
use quant_events::TickSide;

use common::*;

fn trade_events(symbol: &quant_core::InstrumentId) -> Vec<quant_events::EventEnvelope> {
    vec![
        trade_env(1, symbol, 1_000, "100", "2", TickSide::Buy),
        trade_env(2, symbol, 2_000, "101", "3", TickSide::Buy),
        trade_env(3, symbol, 3_000, "102", "1", TickSide::Sell),
        trade_env(4, symbol, 4_000, "99", "10", TickSide::Sell),
    ]
}

#[test]
fn feature_momentum_strategy_trades_from_cvd_delta_bars() {
    let symbol = spot_symbol();
    let events = trade_events(&symbol);
    let config = BacktestConfig {
        initial_cash: dec("100000"),
        ..zero_cost_config()
    };
    let strategy =
        FeatureMomentumStrategy::new("1s", FeatureSignal::CvdDelta, dec("0.5"), dec("1"))
            .expect("strategy");
    let engine =
        BacktestEngine::new(config, vec![spot_contract()], Box::new(strategy)).expect("engine");
    let result = engine.run(events).expect("run");

    assert_eq!(result.strategy_invocations, 4);
    assert_eq!(result.orders.len(), 2);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].side, Some(quant_core::OrderSide::Buy));
    assert_eq!(result.fills[0].quantity, dec("1"));
    assert_eq!(result.fills[0].price, dec("101"));
    assert_eq!(result.fills[0].realized_pnl, dec("0"));
    assert_eq!(result.fills[1].side, Some(quant_core::OrderSide::Sell));
    assert_eq!(result.fills[1].quantity, dec("2"));
    assert_eq!(result.fills[1].price, dec("99"));
    assert_eq!(result.fills[1].realized_pnl, dec("-2"));
    assert_eq!(
        result.final_positions[0].side,
        quant_backtest::PositionSide::Short
    );
    assert_eq!(result.final_positions[0].quantity, dec("-1"));
    assert_eq!(result.final_positions[0].entry_price, dec("99"));
    assert_eq!(result.final_cash, dec("100097"));
    assert_eq!(result.final_equity, dec("99998"));
}

#[test]
fn feature_momentum_spec_roundtrips_and_matches_signal_cost_sensitivity() {
    let symbol = spot_symbol();
    let events = trade_events(&symbol);
    let spec: StrategySpec = serde_json::from_str(
        r#"{"kind":"feature_momentum","interval":"1s","signal":"cvd_delta","threshold":"0.5","quantity":"1"}"#,
    )
    .expect("spec json");

    let build_engine = |config: BacktestConfig| {
        BacktestEngine::new(
            config,
            vec![spot_contract()],
            spec.build().expect("build strategy"),
        )
        .expect("engine")
    };
    let zero_cost = build_engine(BacktestConfig {
        initial_cash: dec("100000"),
        ..zero_cost_config()
    })
    .run(events.clone())
    .expect("zero cost run");
    let with_fees = build_engine(BacktestConfig {
        initial_cash: dec("100000"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.001"),
        },
        ..zero_cost_config()
    })
    .run(events)
    .expect("fee run");

    assert_eq!(zero_cost.final_equity, dec("99998"));
    // fees: buy 1*101*0.001 = 0.101, sell 2*99*0.001 = 0.198
    assert_eq!(with_fees.metrics.total_fees, dec("0.299"));
    assert_eq!(with_fees.final_equity, dec("99997.701"));
    assert!(with_fees.final_equity < zero_cost.final_equity);
    assert_eq!(with_fees.fills.len(), zero_cost.fills.len());
    assert_eq!(with_fees.fills[0].price, zero_cost.fills[0].price);
    assert_eq!(with_fees.fills[1].price, zero_cost.fills[1].price);
    assert_ne!(with_fees.replay_hash, zero_cost.replay_hash);
}

#[test]
fn invalid_feature_momentum_spec_is_rejected() {
    let error = match (StrategySpec::FeatureMomentum {
        interval: "7m".into(),
        signal: FeatureSignal::Ofi,
        threshold: dec("0"),
        quantity: dec("1"),
    })
    .build()
    {
        Ok(_) => panic!("invalid interval must be rejected"),
        Err(error) => error,
    };
    assert!(
        error
            .to_string()
            .contains("invalid feature_momentum interval"),
        "{error}"
    );
    let error = FeatureMomentumStrategy::new("1s", FeatureSignal::Ofi, dec("0"), dec("0"))
        .expect_err("bad quantity");
    assert!(
        error.to_string().contains("quantity must be positive"),
        "{error}"
    );
}
