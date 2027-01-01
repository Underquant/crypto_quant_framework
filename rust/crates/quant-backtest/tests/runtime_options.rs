//! Runtime options, arithmetic boundary and config-switch coverage (P6-TODO-12/16).
mod common;

use std::collections::BTreeMap;

use quant_backtest::{BacktestConfig, BacktestEngine, BacktestError, OrderRequest};
use quant_core::{
    ContractSpec, FundingSchedule, MarginMode, PerpetualDetails, PrecisionRule, PrecisionSpec,
    RiskParamSource,
};
use rust_decimal::Decimal;

use common::*;

fn buy_once(
    symbol: &quant_core::InstrumentId,
    index: usize,
    quantity: &str,
) -> BTreeMap<usize, Vec<OrderRequest>> {
    BTreeMap::from([(
        index,
        vec![OrderRequest::market(
            symbol.clone(),
            quant_core::OrderSide::Buy,
            dec(quantity),
        )],
    )])
}

#[test]
fn record_equity_curve_false_keeps_final_equity_and_fills() {
    let symbol = spot_symbol();
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        flat_candle_env(2, &symbol, 3_600_000, "110"),
        flat_candle_env(3, &symbol, 7_200_000, "120"),
    ];
    let base = BacktestConfig {
        ..zero_cost_config()
    };
    let orders = buy_once(&symbol, 0, "1");
    let build = |record: bool| {
        let config = BacktestConfig {
            record_equity_curve: record,
            ..base.clone()
        };
        let engine = BacktestEngine::new(
            config,
            vec![spot_contract()],
            Box::new(quant_backtest::ScriptedOrderStrategy::new(orders.clone())),
        )
        .expect("engine");
        engine.run(events.clone()).expect("run")
    };
    let with_curve = build(true);
    let without_curve = build(false);

    assert_eq!(with_curve.equity_curve.len(), 3);
    assert_eq!(without_curve.equity_curve.len(), 1);
    assert_eq!(without_curve.metrics.num_bars, 1);
    assert_eq!(without_curve.final_equity, with_curve.final_equity);
    assert_eq!(without_curve.final_cash, with_curve.final_cash);
    assert_eq!(without_curve.fills, with_curve.fills);
    assert_eq!(without_curve.orders, with_curve.orders);
    assert_eq!(
        without_curve.metrics.final_equity,
        with_curve.metrics.final_equity
    );
    assert_eq!(without_curve.metrics.total_return_pct, Decimal::ZERO);
    assert!(without_curve.metrics.sharpe_ratio.is_none());
    assert_eq!(without_curve.replay_hash.len(), 32);
    assert_ne!(without_curve.replay_hash, with_curve.replay_hash);
}

#[test]
fn funding_boundary_limit_returns_arithmetic_error_instead_of_looping() {
    let symbol = perp_symbol();
    let contract = ContractSpec::new(
        symbol.clone(),
        PrecisionSpec {
            price: PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: None,
        },
        true,
        Some(
            PerpetualDetails::new(
                dec("1"),
                MarginMode::Cross,
                dec("20"),
                FundingSchedule::new(1, None).expect("funding"),
                dec("0.005"),
                dec("0.001"),
                RiskParamSource::Placeholder,
            )
            .expect("perpetual"),
        ),
    )
    .expect("contract");
    let config = BacktestConfig {
        funding_enabled: true,
        assumed_funding_rate: dec("0.0001"),
        ..zero_cost_config()
    };
    let orders = BTreeMap::from([(
        0usize,
        vec![OrderRequest::market(
            symbol.clone(),
            quant_core::OrderSide::Buy,
            dec("1"),
        )],
    )]);
    let mut engine = BacktestEngine::new(
        config,
        vec![contract],
        Box::new(quant_backtest::ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");
    engine
        .process_event(flat_candle_env(1, &symbol, 0, "100"))
        .expect("first event");
    // 100_001 one-hour funding boundaries crossed in a single step.
    let offset_ms = 100_001_i64 * 3_600_000;
    let error = engine
        .process_event(flat_candle_env(2, &symbol, offset_ms, "100"))
        .expect_err("must fail");
    assert!(
        matches!(&error, BacktestError::Arithmetic(message) if message.contains("funding boundaries")),
        "unexpected error: {error}"
    );
}

#[test]
fn decimal_overflow_returns_arithmetic_error() {
    let symbol = spot_symbol();
    let config = BacktestConfig {
        initial_cash: Decimal::MAX,
        ..zero_cost_config()
    };
    let orders = buy_once(&symbol, 0, "1");
    let mut engine = BacktestEngine::new(
        config,
        vec![spot_contract()],
        Box::new(quant_backtest::ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");
    engine
        .process_event(flat_candle_env(1, &symbol, 0, "100"))
        .expect("buy fills at 100");
    let error = engine
        .process_event(flat_candle_env(2, &symbol, 3_600_000, "200"))
        .expect_err("equity overflow must be reported");
    assert!(
        matches!(error, BacktestError::Arithmetic(_)),
        "unexpected: {error}"
    );
}
