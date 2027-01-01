//! Matching-model refinements (P6-TODO-11): stop-market / stop-limit orders and
//! strategy-initiated cancellation (`StrategyAction::Cancel`).
mod common;

use std::collections::BTreeMap;

use quant_backtest::{
    BacktestConfig, BacktestEngine, CancelReason, OrderReport, OrderRequest, Strategy,
    StrategyAction,
};
use quant_core::{OrderSide, OrderStatus, TimeInForce};
use quant_events::{EventEnvelope, TickSide};

use common::*;

/// Deterministic action script keyed by strategy invocation index.
struct ScriptedActionStrategy {
    actions: BTreeMap<usize, Vec<StrategyAction>>,
    index: usize,
}

impl ScriptedActionStrategy {
    fn new(actions: BTreeMap<usize, Vec<StrategyAction>>) -> Self {
        Self { actions, index: 0 }
    }
}

impl Strategy for ScriptedActionStrategy {
    fn on_market(
        &mut self,
        _market: &quant_backtest::MarketView<'_>,
        _portfolio: &quant_backtest::PortfolioView,
    ) -> Result<Vec<StrategyAction>, String> {
        let actions = self.actions.get(&self.index).cloned().unwrap_or_default();
        self.index += 1;
        Ok(actions)
    }

    fn name(&self) -> &str {
        "scripted_actions"
    }
}

fn run_actions(
    config: BacktestConfig,
    actions: BTreeMap<usize, Vec<StrategyAction>>,
    events: Vec<EventEnvelope>,
) -> quant_backtest::BacktestResult {
    let mut engine = BacktestEngine::new(
        config,
        vec![spot_contract()],
        Box::new(ScriptedActionStrategy::new(actions)),
    )
    .expect("engine");
    for event in events {
        engine.process_event(event).expect("process event");
    }
    engine.finish().expect("finish")
}

fn report(result: &quant_backtest::BacktestResult, order_id: u64) -> &OrderReport {
    result
        .orders
        .iter()
        .find(|order| order.order_id == order_id)
        .expect("order report")
}

#[test]
fn stop_market_buy_triggers_on_candle_high_and_fills_at_mark() {
    let symbol = spot_symbol();
    let request =
        OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1")).with_stop_price(dec("105"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        // high 106 reaches the buy stop; close 101 is the mark used for the market leg.
        candle_env(
            2, &symbol, 3_600_000, 3_600_000, "100", "106", "99", "101", "1000",
        ),
        flat_candle_env(3, &symbol, 2 * 3_600_000, "100"),
    ];
    let first = run_actions(zero_cost_config(), actions.clone(), events.clone());

    assert_eq!(first.fills.len(), 1, "exactly one stop-market fill");
    let fill = &first.fills[0];
    assert_eq!(fill.side, Some(OrderSide::Buy));
    assert_eq!(fill.quantity, dec("1"));
    assert_eq!(fill.price, dec("101"));
    assert!(!fill.is_maker);
    assert_eq!(fill.ts_ns, ts_ns(3_600_000));

    let order = report(&first, 1);
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.stop_price, Some(dec("105")));
    assert_eq!(order.submitted_at_ns, ts_ns(0));
    assert_eq!(order.arrived_at_ns, Some(ts_ns(0)));
    assert_eq!(order.completed_at_ns, Some(ts_ns(3_600_000)));
    assert_eq!(order.fill_count, 1);

    // Deterministic replay: running the same scenario twice hashes identically.
    let second = run_actions(zero_cost_config(), actions, events);
    assert_eq!(first.replay_hash, second.replay_hash);
}

#[test]
fn stop_market_sell_triggers_on_trade_price() {
    let symbol = spot_symbol();
    let request =
        OrderRequest::market(symbol.clone(), OrderSide::Sell, dec("1")).with_stop_price(dec("95"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        // Trade at 96 does not reach a sell stop at 95.
        trade_env(2, &symbol, 60_000, "96", "1", TickSide::Sell),
        trade_env(3, &symbol, 120_000, "95", "1", TickSide::Sell),
        trade_env(4, &symbol, 180_000, "94", "1", TickSide::Sell),
    ];
    let result = run_actions(zero_cost_config(), actions, events);

    assert_eq!(result.fills.len(), 1);
    let fill = &result.fills[0];
    assert_eq!(fill.side, Some(OrderSide::Sell));
    assert_eq!(fill.price, dec("95"));
    assert_eq!(fill.ts_ns, ts_ns(120_000));

    let order = report(&result, 1);
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.completed_at_ns, Some(ts_ns(120_000)));
}

#[test]
fn stop_limit_rests_after_trigger_then_fills_on_later_candle() {
    let symbol = spot_symbol();
    let request = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("102"))
        .with_stop_price(dec("105"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        // Triggers the stop (high >= 105) but the 102 limit is below the candle range
        // [106, 107], so the stop-limit order rests.
        candle_env(
            2, &symbol, 3_600_000, 3_600_000, "106", "107", "106", "106", "1000",
        ),
        // Later candle trades through 102 and fills the resting limit as maker.
        candle_env(
            3,
            &symbol,
            2 * 3_600_000,
            2 * 3_600_000,
            "106",
            "106",
            "101",
            "103",
            "1000",
        ),
    ];
    let result = run_actions(zero_cost_config(), actions, events);

    assert_eq!(result.fills.len(), 1);
    let fill = &result.fills[0];
    assert_eq!(fill.price, dec("102"));
    assert!(fill.is_maker);
    assert_eq!(fill.ts_ns, ts_ns(2 * 3_600_000));

    let order = report(&result, 1);
    assert_eq!(order.status, OrderStatus::Filled);
    assert_eq!(order.limit_price, Some(dec("102")));
    assert_eq!(order.stop_price, Some(dec("105")));
    // The order arrived at submission time, but execution began at the trigger.
    assert_eq!(order.arrived_at_ns, Some(ts_ns(0)));
    assert_eq!(order.completed_at_ns, Some(ts_ns(2 * 3_600_000)));
}

#[test]
fn stop_limit_ttl_starts_at_trigger_and_expires_before_fill() {
    let symbol = spot_symbol();
    let request = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("102"))
        .with_stop_price(dec("105"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        candle_env(
            2, &symbol, 3_600_000, 3_600_000, "106", "107", "106", "106", "1000",
        ),
        candle_env(
            3,
            &symbol,
            2 * 3_600_000,
            2 * 3_600_000,
            "106",
            "106",
            "101",
            "103",
            "1000",
        ),
    ];
    let config = BacktestConfig {
        order_ttl_ms: Some(60_000),
        ..zero_cost_config()
    };
    let result = run_actions(config, actions, events);

    assert!(result.fills.is_empty(), "expired stop-limit must not fill");
    let order = report(&result, 1);
    assert_eq!(order.status, OrderStatus::Expired);
    assert_eq!(order.cancel_reason, Some(CancelReason::TtlExpired));
    // Triggered at 1h; TTL is measured from execution start, not submission.
    assert_eq!(order.completed_at_ns, Some(ts_ns(3_600_000 + 60_000)));
}

#[test]
fn untriggered_stop_is_canceled_at_backtest_end() {
    let symbol = spot_symbol();
    let request =
        OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1")).with_stop_price(dec("120"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        flat_candle_env(2, &symbol, 3_600_000, "101"),
    ];
    let result = run_actions(zero_cost_config(), actions, events);

    assert!(result.fills.is_empty());
    let order = report(&result, 1);
    assert_eq!(order.status, OrderStatus::Canceled);
    assert_eq!(order.cancel_reason, Some(CancelReason::BacktestEnd));
    assert_eq!(order.completed_at_ns, Some(ts_ns(3_600_000)));
}

#[test]
fn invalid_stop_orders_are_rejected() {
    let symbol = spot_symbol();
    let zero_stop =
        OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1")).with_stop_price(dec("0"));
    let ioc_stop = OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1"))
        .with_stop_price(dec("105"))
        .with_time_in_force(TimeInForce::Ioc);
    let actions = BTreeMap::from([(
        0usize,
        vec![
            StrategyAction::Order(zero_stop),
            StrategyAction::Order(ioc_stop),
        ],
    )]);
    let events = vec![flat_candle_env(1, &symbol, 0, "100")];
    let result = run_actions(zero_cost_config(), actions, events);

    assert_eq!(result.orders.len(), 2);
    for order in &result.orders {
        assert_eq!(order.status, OrderStatus::Rejected);
        assert_eq!(
            order.reject_reason,
            Some(quant_backtest::RejectReason::InvalidOrder)
        );
    }
    assert!(result.orders[0]
        .reject_detail
        .as_deref()
        .is_some_and(|detail| detail.contains("positive stop price")));
    assert!(result.orders[1]
        .reject_detail
        .as_deref()
        .is_some_and(|detail| detail.contains("GTC time-in-force only")));
    assert!(result.fills.is_empty());
}

#[test]
fn stop_price_is_rounded_half_up_to_tick() {
    let symbol = spot_symbol();
    let request = OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1"))
        .with_stop_price(dec("105.005"));
    let actions = BTreeMap::from([(0usize, vec![StrategyAction::Order(request)])]);
    let events = vec![flat_candle_env(1, &symbol, 0, "100")];
    let result = run_actions(zero_cost_config(), actions, events);

    let order = report(&result, 1);
    assert_eq!(order.status, OrderStatus::Canceled);
    assert_eq!(order.stop_price, Some(dec("105.01")));
    assert_eq!(order.cancel_reason, Some(CancelReason::BacktestEnd));
}

#[test]
fn cancel_action_matches_order_id_client_id_and_symbol_with_and_semantics() {
    let symbol = spot_symbol();
    let first = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("90"))
        .with_client_order_id("alpha");
    let second = OrderRequest::limit(symbol.clone(), OrderSide::Sell, dec("1"), dec("110"));
    let actions = BTreeMap::from([
        (
            0usize,
            vec![StrategyAction::Order(first), StrategyAction::Order(second)],
        ),
        (
            1usize,
            vec![
                // ANDed filters that match nothing: no-op.
                StrategyAction::Cancel {
                    order_id: Some(1),
                    client_order_id: Some("bt-2".into()),
                    symbol: None,
                },
                // Matches order 1 by client id.
                StrategyAction::Cancel {
                    order_id: None,
                    client_order_id: Some("alpha".into()),
                    symbol: None,
                },
            ],
        ),
    ]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        flat_candle_env(2, &symbol, 3_600_000, "100"),
    ];
    let result = run_actions(zero_cost_config(), actions, events);

    let first_report = report(&result, 1);
    assert_eq!(first_report.status, OrderStatus::Canceled);
    assert_eq!(
        first_report.cancel_reason,
        Some(CancelReason::StrategyCancel)
    );
    assert_eq!(first_report.completed_at_ns, Some(ts_ns(3_600_000)));

    let second_report = report(&result, 2);
    assert_eq!(second_report.status, OrderStatus::Canceled);
    assert_eq!(second_report.cancel_reason, Some(CancelReason::BacktestEnd));
    assert_eq!(second_report.completed_at_ns, Some(ts_ns(3_600_000)));
}

#[test]
fn cancel_action_by_symbol_and_cancel_all_include_pending_stops() {
    let symbol = spot_symbol();
    let resting = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("90"));
    let pending_stop =
        OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1")).with_stop_price(dec("120"));
    let same_decision_new =
        OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("91"));
    let actions = BTreeMap::from([
        (
            0usize,
            vec![
                StrategyAction::Order(resting),
                StrategyAction::Order(pending_stop),
            ],
        ),
        (
            1usize,
            vec![
                // Cancels every working order (all filters None), including the
                // pending stop; the new order in the same decision is submitted after.
                StrategyAction::Cancel {
                    order_id: None,
                    client_order_id: None,
                    symbol: None,
                },
                StrategyAction::Order(same_decision_new),
            ],
        ),
        (
            2usize,
            vec![StrategyAction::Cancel {
                order_id: None,
                client_order_id: None,
                symbol: Some(symbol.clone()),
            }],
        ),
    ]);
    let events = vec![
        flat_candle_env(1, &symbol, 0, "100"),
        flat_candle_env(2, &symbol, 3_600_000, "100"),
        flat_candle_env(3, &symbol, 2 * 3_600_000, "100"),
    ];
    let result = run_actions(zero_cost_config(), actions, events);

    for order_id in [1u64, 2, 3] {
        let order = report(&result, order_id);
        assert_eq!(order.status, OrderStatus::Canceled, "order {order_id}");
        assert_eq!(
            order.cancel_reason,
            Some(CancelReason::StrategyCancel),
            "order {order_id}"
        );
    }
    assert_eq!(report(&result, 1).completed_at_ns, Some(ts_ns(3_600_000)));
    assert_eq!(report(&result, 2).completed_at_ns, Some(ts_ns(3_600_000)));
    assert_eq!(
        report(&result, 3).completed_at_ns,
        Some(ts_ns(2 * 3_600_000))
    );
    assert!(result.fills.is_empty());
}
