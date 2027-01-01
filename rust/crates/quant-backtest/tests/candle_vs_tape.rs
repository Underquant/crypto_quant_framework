//! Execution-mode comparison (`allow_candle_range_fills` on/off) and multi-symbol
//! shared-cash portfolio coverage (P6-TODO-10 / P6-TODO-14).
mod common;

use std::collections::BTreeMap;

use quant_backtest::{BacktestConfig, BacktestEngine, OrderRequest, ScriptedOrderStrategy};
use quant_core::{ContractSpec, MarketType, OrderSide, PrecisionRule, PrecisionSpec};
use quant_events::TickSide;

use common::*;

#[test]
fn candle_range_mode_fills_limit_that_tape_only_mode_waits_on() {
    let symbol = spot_symbol();
    let request = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("99"));
    let orders = BTreeMap::from([(0usize, vec![request.clone()])]);

    // Candle 2 trades down to 98 (touching the 99 bid) but no trade prints are given.
    let candle_events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        candle_env(
            2, &symbol, 3_600_000, 3_600_000, "100", "100", "98", "100", "1000",
        ),
    ];
    let candle_result = {
        let mut engine = order_engine(zero_cost_config(), vec![spot_contract()], orders.clone());
        for event in candle_events.clone() {
            engine.process_event(event).expect("event");
        }
        engine.finish().expect("finish")
    };
    assert_eq!(
        candle_result.fills.len(),
        1,
        "candle-range mode fills on touch"
    );
    assert_eq!(candle_result.fills[0].price, dec("99"));
    assert!(candle_result.fills[0].is_maker);

    let tape_config = BacktestConfig {
        allow_candle_range_fills: false,
        record_equity_curve: false,
        ..zero_cost_config()
    };
    let tape_result = {
        let mut engine = BacktestEngine::new(
            tape_config,
            vec![spot_contract()],
            Box::new(ScriptedOrderStrategy::new(orders)),
        )
        .expect("engine");
        for event in candle_events {
            engine.process_event(event).expect("event");
        }
        // Same candle range in tape-only mode does not fill; the order rests until a
        // trade print at or below the limit appears.
        let resting = engine.portfolio_snapshot().expect("view");
        assert_eq!(resting.open_orders, 1);
        engine
            .process_event(trade_env(
                3,
                &symbol,
                2 * 3_600_000,
                "98",
                "1",
                TickSide::Sell,
            ))
            .expect("trade");
        engine.finish().expect("finish")
    };
    assert_eq!(tape_result.fills.len(), 1, "tape mode fills on trade print");
    assert_eq!(tape_result.fills[0].price, dec("99"));
    assert_eq!(tape_result.fills[0].ts_ns, ts_ns(2 * 3_600_000));
    assert!(tape_result.fills[0].is_maker);
    assert_ne!(candle_result.replay_hash, tape_result.replay_hash);
}

fn eth_spot_symbol() -> quant_core::InstrumentId {
    symbol("binance", MarketType::Spot, "ETH", "USDT", "ETHUSDT")
}

fn eth_spot_contract() -> ContractSpec {
    ContractSpec::new(
        eth_spot_symbol(),
        PrecisionSpec {
            price: PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: None,
        },
        true,
        None,
    )
    .expect("contract")
}

#[test]
fn multi_symbol_positions_share_one_quote_cash_ledger() {
    let btc = spot_symbol();
    let eth = eth_spot_symbol();
    let orders = BTreeMap::from([
        (
            0usize,
            vec![OrderRequest::market(btc.clone(), OrderSide::Buy, dec("1"))],
        ),
        (
            1usize,
            vec![OrderRequest::market(eth.clone(), OrderSide::Buy, dec("2"))],
        ),
    ]);
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract(), eth_spot_contract()],
        Box::new(ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");

    engine
        .process_event(flat_candle_env(1, &btc, 0, "100"))
        .expect("btc");
    engine
        .process_event(flat_candle_env(2, &eth, 60_000, "50"))
        .expect("eth");

    let view = engine.portfolio_snapshot().expect("portfolio view");
    // One shared quote cash ledger: initial 100000 - 1*100 - 2*50 = 99800.
    assert_eq!(view.cash, dec("99800"));
    assert_eq!(view.positions.len(), 2);
    let symbols: Vec<String> = view
        .positions
        .iter()
        .map(|position| position.symbol.canonical())
        .collect();
    // Positions are sorted by canonical symbol regardless of event order.
    let mut sorted = symbols.clone();
    sorted.sort_unstable();
    assert_eq!(symbols, sorted);

    let result = engine.finish().expect("finish");
    assert_eq!(result.final_cash, dec("99800"));
    let btc_value = result
        .final_positions
        .iter()
        .find(|position| position.symbol.canonical() == btc.canonical())
        .map_or(dec("0"), |position| position.quantity * dec("100"));
    let eth_value = result
        .final_positions
        .iter()
        .find(|position| position.symbol.canonical() == eth.canonical())
        .map_or(dec("0"), |position| position.quantity * dec("50"));
    assert_eq!(btc_value, dec("100"));
    assert_eq!(eth_value, dec("100"));
    assert_eq!(result.final_equity, dec("100000"));
    assert_eq!(result.metrics.total_fees, dec("0"));
    assert!(result.final_positions.len() == 2);
}
