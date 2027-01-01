//! Margin-mode coverage: liquidation-price estimate, partial liquidation and the
//! effect of funding on available margin (P6-TODO-06).
mod common;

use std::collections::BTreeMap;

use quant_backtest::{
    AccountingMode, BacktestConfig, BacktestEngine, OrderRequest, ScriptedOrderStrategy,
};
use quant_core::OrderSide;
use rust_decimal::Decimal;

use common::*;

fn margin_config(cash: &str, leverage: &str) -> BacktestConfig {
    BacktestConfig {
        initial_cash: dec(cash),
        accounting: AccountingMode::Margin,
        leverage: dec(leverage),
        ..zero_cost_config()
    }
}

#[test]
fn estimated_liquidation_price_and_partial_liquidation() {
    let symbol = perp_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![OrderRequest::market(
            symbol.clone(),
            OrderSide::Buy,
            dec("100"),
        )],
    )]);
    let mut engine = BacktestEngine::new(
        margin_config("1000", "10"),
        vec![perp_contract("1")],
        Box::new(ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");

    engine
        .process_event(flat_candle_env(1, &symbol, 0, "100"))
        .expect("buy at 100");
    let liquidation_price = engine
        .estimated_liquidation_price(&symbol)
        .expect("estimate")
        .expect("perpetual position has an estimate");
    // Analytic solution: (100*1*100 - 1000) / (100 - 100*0.005) = 90.45226...
    assert!(
        liquidation_price > dec("90.4") && liquidation_price < dec("90.5"),
        "unexpected liquidation price {liquidation_price}"
    );

    // 90.4 is below the estimated liquidation price; equity 40 < maintenance 45.2,
    // deficit 5.2 is covered by closing ceil_to_step(5.2 / (90.4 * 0.004)) = 14.381.
    engine
        .process_event(flat_candle_env(2, &symbol, 3_600_000, "90.4"))
        .expect("liquidation step");
    let result = engine.finish().expect("finish");

    let liquidations: Vec<_> = result
        .fills
        .iter()
        .filter(|fill| fill.kind == quant_backtest::FillKind::Liquidation)
        .collect();
    assert_eq!(
        liquidations.len(),
        1,
        "expected one partial liquidation fill"
    );
    let fill = liquidations[0];
    assert_eq!(fill.side, Some(OrderSide::Sell));
    assert!(
        fill.quantity > dec("14.3") && fill.quantity < dec("14.5"),
        "{}",
        fill.quantity
    );
    assert_eq!(fill.price, dec("90.4"));
    assert!(fill
        .reason
        .as_deref()
        .is_some_and(|reason| reason.starts_with("partial liquidation")));
    assert_eq!(result.metrics.num_liquidations, 1);
    // fee = 14.381 * 90.4 * 0.001 = 1.3000424
    assert_eq!(fill.fee, dec("14.381") * dec("90.4") * dec("0.001"));

    let position = &result.final_positions[0];
    assert_eq!(position.side, quant_backtest::PositionSide::Long);
    assert_eq!(position.quantity, dec("100") - fill.quantity);
    assert!(position.quantity > Decimal::ZERO);
    assert!(result.final_equity > Decimal::ZERO);
    assert!(
        result.final_equity >= position.quantity * dec("90.4") * dec("0.005"),
        "remaining position must be above maintenance margin"
    );
}

#[test]
fn funding_reduces_equity_and_available_margin_in_margin_mode() {
    let symbol = perp_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![OrderRequest::market(
            symbol.clone(),
            OrderSide::Buy,
            dec("5"),
        )],
    )]);
    let config = BacktestConfig {
        funding_enabled: true,
        ..margin_config("100", "10")
    };
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        funding_env(2, &symbol, 3_600_000, "0.001"),
        flat_candle_env(3, &symbol, 8 * 3_600_000, "100"),
    ];
    let engine = BacktestEngine::new(
        config,
        vec![perp_contract("1")],
        Box::new(ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");
    let result = engine.run(events).expect("run");

    // 5 contracts * 100 * 1 * 0.001 = 0.5 paid at the 08:00 UTC boundary.
    assert_eq!(result.final_cash, dec("99.5"));
    assert_eq!(result.final_equity, dec("99.5"));
    assert_eq!(result.metrics.total_funding_pnl, dec("-0.5"));
    let last_point = result.equity_curve.last().expect("equity point");
    assert_eq!(last_point.equity, dec("99.5"));
    // Initial margin is 5 * 100 / 10 = 50, so available margin fell from 50 to 49.5.
    assert_eq!(last_point.margin_used, dec("50"));
}
