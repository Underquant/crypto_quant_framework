mod common;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;

use rust_decimal::Decimal;

use quant_backtest::{
    AccountingMode, BacktestConfig, BacktestEngine, FeeSchedule, MarketView, OrderRequest,
    PortfolioView, RejectReason, SlippageConfig, Strategy, StrategyAction,
};
use quant_core::{OrderSide, OrderType, TimeInForce};
use quant_events::TickSide;

use common::*;

fn zero_fee_config() -> BacktestConfig {
    zero_cost_config()
}

#[test]
fn precision_rounding_min_notional_and_limit_price_rounding() {
    let symbol = spot_symbol();
    let config = BacktestConfig {
        fee_schedule: FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.0005"),
        },
        slippage: SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        funding_enabled: false,
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    let orders = BTreeMap::from([(
        0usize,
        vec![
            // rounds down to zero under the 0.001 quantity step
            market_order(&symbol, OrderSide::Buy, "0.0005"),
            // notional 500 < min_notional 1000
            market_order(&symbol, OrderSide::Buy, "5"),
            // buy 12.3456 @ 100.009 -> qty 12.345, price rounded DOWN to 100.00
            limit_order(&symbol, OrderSide::Buy, "12.3456", "100.009"),
            // sell 11 @ 100.001 -> price rounded UP to 100.01
            limit_order(&symbol, OrderSide::Sell, "11", "100.001"),
        ],
    )]);
    let engine = order_engine(
        config,
        vec![spot_contract_with_min_notional("1000")],
        orders,
    );
    let result = run(
        engine,
        vec![candle_env(
            1, &symbol, 0, 3_600_000, "100", "101", "99", "100", "1000",
        )],
    );

    assert_eq!(result.orders.len(), 4);
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::QuantityRoundsToZero)
    );
    assert_eq!(
        result.orders[1].reject_reason,
        Some(RejectReason::MinNotional)
    );
    assert_eq!(result.orders[2].status.as_str(), "FILLED");
    assert_eq!(result.orders[2].rounded_quantity, dec("12.345"));
    assert_eq!(result.orders[2].limit_price, Some(dec("100.00")));
    assert_eq!(result.orders[3].status.as_str(), "FILLED");
    assert_eq!(result.orders[3].limit_price, Some(dec("100.01")));

    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].quantity, dec("12.345"));
    assert_eq!(result.fills[0].price, dec("100.00"));
    assert!(result.fills[0].is_maker);
    assert_eq!(result.fills[0].fee, dec("0.2469"));
    assert_eq!(result.fills[1].quantity, dec("11"));
    assert_eq!(result.fills[1].price, dec("100.01"));
    assert!(result.fills[1].is_maker);
    assert_eq!(result.fills[1].fee, dec("0.220022"));
    assert_eq!(result.fills[1].realized_pnl, dec("0.11"));

    assert_eq!(result.final_cash, dec("99865.143078"));
    assert_eq!(result.final_positions[0].quantity, dec("1.345"));
    assert_eq!(result.final_equity, dec("99999.643078"));
}

#[test]
fn risk_limits_reject_orders_with_reasons() {
    let symbol = spot_symbol();

    // Kill switch rejects everything.
    let mut halted = zero_fee_config();
    halted.risk_limits.trading_halted = true;
    let orders = BTreeMap::from([(0usize, vec![market_order(&symbol, OrderSide::Buy, "1")])]);
    let result = run(
        order_engine(halted, vec![spot_contract()], orders),
        vec![flat_candle_env(1, &symbol, 3_600_000, "100")],
    );
    assert_eq!(result.orders.len(), 1);
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::TradingHalted)
    );
    assert!(result.fills.is_empty());

    // Default limits: max_order_notional 2000 rejects an oversized decision;
    // a later small decision is accepted.
    let orders = BTreeMap::from([
        (0usize, vec![market_order(&symbol, OrderSide::Buy, "25")]), // 2500 > 2000
        (1usize, vec![market_order(&symbol, OrderSide::Buy, "1")]),  // 100 <= 2000
    ]);
    let result = run(
        order_engine(
            BacktestConfig {
                funding_enabled: false,
                ..BacktestConfig::default()
            },
            vec![spot_contract()],
            orders,
        ),
        vec![
            flat_candle_env(1, &symbol, 3_600_000, "100"),
            flat_candle_env(2, &symbol, 7_200_000, "100"),
        ],
    );
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::MaxOrderNotional)
    );
    assert_eq!(result.orders[1].status.as_str(), "FILLED");

    // Max orders per decision rejects the whole decision.
    let mut per_decision = zero_fee_config();
    per_decision.risk_limits.max_orders_per_decision = 1;
    let orders = BTreeMap::from([(
        0usize,
        vec![
            market_order(&symbol, OrderSide::Buy, "1"),
            market_order(&symbol, OrderSide::Buy, "1"),
        ],
    )]);
    let result = run(
        order_engine(per_decision, vec![spot_contract()], orders),
        vec![flat_candle_env(1, &symbol, 3_600_000, "100")],
    );
    assert_eq!(result.orders.len(), 2);
    for report in &result.orders {
        assert_eq!(
            report.reject_reason,
            Some(RejectReason::MaxOrdersPerDecision)
        );
    }
    assert!(result.fills.is_empty());

    // Max total notional per decision rejects the whole decision.
    let mut total = zero_fee_config();
    total.risk_limits.max_total_notional_per_decision = Some(dec("2500"));
    let orders = BTreeMap::from([(
        0usize,
        vec![
            market_order(&symbol, OrderSide::Buy, "15"), // 1500
            market_order(&symbol, OrderSide::Buy, "15"), // 1500 -> total 3000
        ],
    )]);
    let result = run(
        order_engine(total, vec![spot_contract()], orders),
        vec![flat_candle_env(1, &symbol, 3_600_000, "100")],
    );
    for report in &result.orders {
        assert_eq!(report.reject_reason, Some(RejectReason::MaxTotalNotional));
    }
    assert!(result.fills.is_empty());

    // Unknown contract symbol is rejected, not fatal.
    let unknown = perp_symbol_on("bybit");
    let orders = BTreeMap::from([(0usize, vec![market_order(&unknown, OrderSide::Buy, "1")])]);
    let result = run(
        order_engine(zero_fee_config(), vec![spot_contract()], orders),
        vec![flat_candle_env(1, &symbol, 3_600_000, "100")],
    );
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::UnknownContract)
    );
}

#[test]
fn daily_loss_limit_blocks_new_orders_until_recovered() {
    let symbol = spot_symbol();
    let mut config = zero_fee_config();
    config.risk_limits.daily_loss_limit = Some(dec("50"));
    let orders = BTreeMap::from([
        (0usize, vec![market_order(&symbol, OrderSide::Buy, "10")]),
        (1usize, vec![market_order(&symbol, OrderSide::Buy, "1")]),
        (2usize, vec![market_order(&symbol, OrderSide::Buy, "1")]),
    ]);
    let engine = order_engine(config, vec![spot_contract()], orders);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "90"), // unrealized -100 -> breach
        flat_candle_env(3, &symbol, 10_800_000, "100"), // unrealized 0 -> recovered
    ];
    let result = run(engine, events);
    assert_eq!(result.orders.len(), 3);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(
        result.orders[1].reject_reason,
        Some(RejectReason::DailyLossLimit)
    );
    assert_eq!(result.orders[2].status.as_str(), "FILLED");
    assert_eq!(result.fills.len(), 2);
}

#[test]
fn reduce_only_rejects_opens_and_clamps_oversized_closes() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([
        (
            0usize,
            vec![
                OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("2"))
                    .with_reduce_only(true),
            ],
        ),
        (1usize, vec![market_order(&symbol, OrderSide::Buy, "2")]),
        (
            2usize,
            vec![
                OrderRequest::market(symbol.clone(), OrderSide::Buy, dec("1"))
                    .with_reduce_only(true),
            ],
        ),
        (
            3usize,
            vec![
                OrderRequest::market(symbol.clone(), OrderSide::Sell, dec("5"))
                    .with_reduce_only(true),
            ],
        ),
        (
            4usize,
            vec![
                OrderRequest::market(symbol.clone(), OrderSide::Sell, dec("1"))
                    .with_reduce_only(true),
            ],
        ),
    ]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let events: Vec<_> = (1..=5)
        .map(|i| flat_candle_env(i, &symbol, i as i64 * 3_600_000, "100"))
        .collect();
    let result = run(engine, events);

    assert_eq!(result.orders.len(), 5);
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::ReduceOnly)
    );
    assert_eq!(result.orders[1].status.as_str(), "FILLED");
    assert_eq!(
        result.orders[2].reject_reason,
        Some(RejectReason::ReduceOnly)
    );
    assert_eq!(result.orders[3].status.as_str(), "FILLED");
    assert_eq!(result.orders[3].rounded_quantity, dec("5"));
    assert_eq!(result.orders[3].filled_quantity, dec("2"));
    assert_eq!(
        result.orders[4].reject_reason,
        Some(RejectReason::ReduceOnly)
    );
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.finals().0, Decimal::ZERO);
}

trait FinalQuantity {
    fn finals(&self) -> (Decimal, Decimal);
}

impl FinalQuantity for quant_backtest::BacktestResult {
    fn finals(&self) -> (Decimal, Decimal) {
        let position = &self.final_positions[0];
        (position.quantity, position.realized_pnl)
    }
}

#[test]
fn limit_order_rests_until_candle_touch_or_backtest_end() {
    let symbol = spot_symbol();
    let touched = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "1", "95")],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], touched);
    let events = vec![
        candle_env(1, &symbol, 0, 3_600_000, "100", "101", "99", "100", "1000"),
        candle_env(
            2, &symbol, 3_600_000, 7_200_000, "96", "97", "94", "96", "1000",
        ),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 1);
    let fill = &result.fills[0];
    assert!(fill.is_maker);
    assert_eq!(fill.price, dec("95"));
    assert_eq!(fill.ts_ns, ts_ns(7_200_000));
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[0].average_fill_price, Some(dec("95")));

    // Never touched: canceled at backtest end.
    let untouched = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "1", "90")],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], untouched);
    let events = vec![
        candle_env(1, &symbol, 0, 3_600_000, "100", "101", "99", "100", "1000"),
        candle_env(
            2, &symbol, 3_600_000, 7_200_000, "105", "106", "104", "105", "1000",
        ),
    ];
    let result = run(engine, events);
    assert!(result.fills.is_empty());
    assert_eq!(result.orders[0].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[0].cancel_reason,
        Some(quant_backtest::CancelReason::BacktestEnd)
    );
    assert_eq!(result.orders[0].completed_at_ns, Some(ts_ns(7_200_000)));
}

#[test]
fn resting_limit_expires_after_ttl() {
    let symbol = spot_symbol();
    let mut config = zero_fee_config();
    config.order_ttl_ms = Some(3_600_000);
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "1", "95")],
    )]);
    let engine = order_engine(config, vec![spot_contract()], orders);
    // Order arrives at 1h, expires at 2h; the 3h candle touches 95 but is too late.
    let events = vec![
        candle_env(1, &symbol, 0, 3_600_000, "100", "101", "99", "100", "1000"),
        candle_env(
            2, &symbol, 7_200_000, 10_800_000, "96", "97", "94", "96", "1000",
        ),
    ];
    let result = run(engine, events);
    assert!(result.fills.is_empty());
    assert_eq!(result.orders[0].status.as_str(), "EXPIRED");
    assert_eq!(
        result.orders[0].cancel_reason,
        Some(quant_backtest::CancelReason::TtlExpired)
    );
    assert_eq!(result.orders[0].completed_at_ns, Some(ts_ns(2 * 3_600_000)));
}

#[test]
fn ioc_and_fok_semantics_against_order_book() {
    let symbol = spot_symbol();
    // Book: asks 100 x 0.5, 101 x 0.2; bids 99 x 1 (sequence 1).
    let snapshot = |seq: u64, offset_ms: i64| {
        book_snapshot_env(
            seq,
            &symbol,
            offset_ms,
            &[("99", "1")],
            &[("100", "0.5"), ("101", "0.2")],
            Some(100),
        )
    };

    // IOC marketable limit buys 0.7 across two levels, remainder canceled.
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_ioc(limit_order(&symbol, OrderSide::Buy, "1", "101"))],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let result = run(engine, vec![snapshot(1, 0)]);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].quantity, dec("0.5"));
    assert_eq!(result.fills[0].price, dec("100"));
    assert_eq!(result.fills[1].quantity, dec("0.2"));
    assert_eq!(result.fills[1].price, dec("101"));
    assert!(!result.fills[0].is_maker);
    assert_eq!(result.orders[0].filled_quantity, dec("0.7"));
    assert_eq!(result.orders[0].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[0].cancel_reason,
        Some(quant_backtest::CancelReason::IocRemainder)
    );
    assert_eq!(
        result.orders[0]
            .average_fill_price
            .expect("avg")
            .round_dp(6),
        dec("100.285714")
    );

    // FOK cannot fill in full -> rejected with no fills.
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_fok(limit_order(&symbol, OrderSide::Buy, "1", "101"))],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let result = run(engine, vec![snapshot(1, 0)]);
    assert!(result.fills.is_empty());
    assert_eq!(result.orders[0].status.as_str(), "REJECTED");
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::FokUnfillable)
    );
    assert_eq!(result.final_cash, dec("100000"));

    // FOK with enough depth fills fully.
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_fok(limit_order(
            &symbol,
            OrderSide::Buy,
            "0.7",
            "101",
        ))],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let result = run(engine, vec![snapshot(1, 0)]);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[0].filled_quantity, dec("0.7"));

    // IOC non-marketable limit is canceled without fills.
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_ioc(limit_order(&symbol, OrderSide::Buy, "1", "98"))],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let result = run(engine, vec![snapshot(1, 0)]);
    assert!(result.fills.is_empty());
    assert_eq!(result.orders[0].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[0].cancel_reason,
        Some(quant_backtest::CancelReason::IocRemainder)
    );
}

#[test]
fn marketable_limit_partially_fills_then_rests_and_fills_on_book_update() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "1", "101")],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let events = vec![
        book_snapshot_env(1, &symbol, 0, &[("99", "1")], &[("100", "0.4")], Some(100)),
        book_snapshot_env(
            2,
            &symbol,
            60_000,
            &[("99", "1")],
            &[("100.5", "2")],
            Some(200),
        ),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].quantity, dec("0.4"));
    assert_eq!(result.fills[0].price, dec("100"));
    assert!(!result.fills[0].is_maker);
    assert_eq!(result.fills[1].quantity, dec("0.6"));
    assert_eq!(result.fills[1].price, dec("101"));
    assert!(result.fills[1].is_maker);
    assert_eq!(result.fills[1].ts_ns, ts_ns(60_000));
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[0].fill_count, 2);
    assert_eq!(result.orders[0].average_fill_price, Some(dec("100.6")));
}

#[test]
fn market_order_walks_book_and_cancels_shortfall() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([(0usize, vec![market_order(&symbol, OrderSide::Buy, "4")])]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let events = vec![book_snapshot_env(
        1,
        &symbol,
        0,
        &[("99", "1"), ("98", "2")],
        &[("100", "1"), ("101", "2")],
        Some(1),
    )];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].quantity, dec("1"));
    assert_eq!(result.fills[0].price, dec("100"));
    assert_eq!(result.fills[1].quantity, dec("2"));
    assert_eq!(result.fills[1].price, dec("101"));
    assert!(!result.fills[0].is_maker);
    assert_eq!(result.orders[0].filled_quantity, dec("3"));
    assert_eq!(result.orders[0].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[0].cancel_reason,
        Some(quant_backtest::CancelReason::InsufficientLiquidity)
    );
    assert_eq!(result.final_positions[0].quantity, dec("3"));
    assert_eq!(
        result.final_positions[0].entry_price.round_dp(6),
        dec("100.666667")
    );
    // Mark price falls back to the usable book mid (99.5).
    assert_eq!(result.final_equity, dec("99996.5"));
}

#[test]
fn resting_limit_queue_position_is_consumed_by_candle_volume() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "1", "99")],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let events = vec![
        book_snapshot_env(
            1,
            &symbol,
            0,
            &[("99", "5"), ("98", "5")],
            &[("100", "10")],
            Some(1),
        ),
        // Touches 99 with volume 3: only 3 of the 5 queued ahead are consumed.
        candle_env(
            2, &symbol, 3_600_000, 7_199_999, "99", "100", "98", "99", "3",
        ),
        // Volume 3 > remaining queue 2 -> fills the full remaining quantity at 99.
        candle_env(
            3, &symbol, 7_200_000, 10_799_999, "99", "100", "98", "99", "3",
        ),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 1);
    let fill = &result.fills[0];
    assert_eq!(fill.quantity, dec("1"));
    assert_eq!(fill.price, dec("99"));
    assert!(fill.is_maker);
    assert_eq!(fill.ts_ns, ts_ns(10_799_999));
}

#[test]
fn resting_limit_fills_from_trade_prints_with_partial_fill() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![limit_order(&symbol, OrderSide::Buy, "2", "99")],
    )]);
    let engine = order_engine(zero_fee_config(), vec![spot_contract()], orders);
    let events = vec![
        book_snapshot_env(1, &symbol, 0, &[("98", "5")], &[("100", "5")], Some(1)),
        // Partial fill of 0.5 at the limit price.
        trade_env(2, &symbol, 60_000, "99", "0.5", TickSide::Sell),
        // Price above a buy limit does not fill.
        trade_env(3, &symbol, 120_000, "99.5", "5", TickSide::Sell),
        // Trade at 98 fills the remaining 1.5 at the limit price.
        trade_env(4, &symbol, 180_000, "98", "5", TickSide::Sell),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 2);
    assert_eq!(result.fills[0].quantity, dec("0.5"));
    assert_eq!(result.fills[0].price, dec("99"));
    assert!(result.fills[0].is_maker);
    assert_eq!(result.fills[0].ts_ns, ts_ns(60_000));
    assert_eq!(result.fills[1].quantity, dec("1.5"));
    assert_eq!(result.fills[1].price, dec("99"));
    assert_eq!(result.fills[1].ts_ns, ts_ns(180_000));
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[0].fill_count, 2);
    assert_eq!(result.orders[0].average_fill_price, Some(dec("99")));
}

#[test]
fn latency_delays_arrival_to_later_market_state() {
    let symbol = spot_symbol();
    let mut config = zero_fee_config();
    config.latency_ms = 3_600_000;
    let orders = BTreeMap::from([(0usize, vec![market_order(&symbol, OrderSide::Buy, "1")])]);
    let engine = order_engine(config.clone(), vec![spot_contract()], orders);
    // Submitted at 1h, arrives exactly at the 2h event -> fills at the 2h price.
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 1);
    assert_eq!(result.fills[0].price, dec("110"));
    assert_eq!(result.fills[0].submitted_at_ns, Some(ts_ns(3_600_000)));
    assert_eq!(result.fills[0].arrived_at_ns, Some(ts_ns(7_200_000)));
    assert_eq!(result.fills[0].ts_ns, ts_ns(7_200_000));

    // Arrival strictly between events (2h) uses the stale 1h price.
    let orders = BTreeMap::from([(0usize, vec![market_order(&symbol, OrderSide::Buy, "1")])]);
    let engine = order_engine(config, vec![spot_contract()], orders);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 10_800_000, "130"),
    ];
    let result = run(engine, events);
    assert_eq!(result.fills.len(), 1);
    assert_eq!(result.fills[0].price, dec("100"));
    assert_eq!(result.fills[0].ts_ns, ts_ns(7_200_000));
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
}

struct BookProbe {
    seen: Rc<RefCell<Vec<(i128, bool)>>>,
}

impl Strategy for BookProbe {
    fn on_market(
        &mut self,
        market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> Result<Vec<StrategyAction>, String> {
        self.seen.borrow_mut().push((
            market.ts_ns,
            market.book.as_ref().is_some_and(|book| book.usable),
        ));
        Ok(Vec::new())
    }

    fn name(&self) -> &str {
        "book_probe"
    }
}

#[test]
fn book_gap_invalidates_book_until_snapshot() {
    let symbol = spot_symbol();
    let seen = Rc::new(RefCell::new(Vec::new()));
    let probe = BookProbe {
        seen: Rc::clone(&seen),
    };
    let mut engine = BacktestEngine::new(zero_fee_config(), vec![spot_contract()], Box::new(probe))
        .expect("engine");
    let events = vec![
        book_snapshot_env(1, &symbol, 0, &[("100", "1")], &[("101", "1")], Some(100)),
        book_delta_env(2, &symbol, 60_000, &[("100", "2")], &[], 101, 102, 100),
        // pu mismatch: expected last 102, received 105 -> gap invalidates the book.
        book_delta_env(3, &symbol, 120_000, &[], &[], 110, 111, 105),
        // Deltas are rejected until a fresh snapshot.
        book_delta_env(4, &symbol, 180_000, &[], &[], 112, 113, 111),
        book_snapshot_env(
            5,
            &symbol,
            240_000,
            &[("100", "1")],
            &[("101", "1")],
            Some(200),
        ),
    ];
    engine.process_events(events).expect("process");
    let result = engine.finish().expect("finish");
    let seen = seen.borrow();
    let usable: Vec<bool> = seen.iter().map(|(_, usable)| *usable).collect();
    assert_eq!(usable, vec![true, true, false, false, true]);
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("order book gap")));
    assert!(result
        .warnings
        .iter()
        .any(|warning| warning.contains("snapshot required")));
}

#[test]
fn margin_mode_admission_fees_and_forced_liquidation() {
    let symbol = perp_symbol();

    // Insufficient margin: 20 @ 100 with 10x leverage needs 200 > 100 available.
    let mut config = zero_fee_config();
    config.accounting = AccountingMode::Margin;
    config.leverage = dec("10");
    config.initial_cash = dec("100");
    let orders = BTreeMap::from([(
        0usize,
        vec![
            market_order(&symbol, OrderSide::Buy, "20"),
            market_order(&symbol, OrderSide::Buy, "5"),
        ],
    )]);
    let engine = order_engine(config.clone(), vec![perp_contract("1")], orders);
    let result = run(
        engine,
        vec![
            flat_candle_env(1, &symbol, 3_600_000, "100"),
            flat_candle_env(2, &symbol, 7_200_000, "110"),
        ],
    );
    assert_eq!(
        result.orders[0].reject_reason,
        Some(RejectReason::InsufficientMargin)
    );
    assert_eq!(result.orders[1].status.as_str(), "FILLED");
    assert_eq!(result.fills.len(), 1);
    // Margin ledger: notional is not debited from cash.
    assert_eq!(result.equity_curve[0].cash, dec("100"));
    assert_eq!(result.equity_curve[0].equity, dec("100"));
    assert_eq!(result.equity_curve[0].margin_used, dec("50"));
    assert_eq!(result.equity_curve[1].equity, dec("150"));
    assert_eq!(result.equity_curve[1].unrealized_pnl, dec("50"));
    assert_eq!(result.equity_curve[1].margin_used, dec("55"));
    assert_eq!(result.final_cash, dec("100"));

    // Forced liquidation when equity falls below maintenance margin.
    let orders = BTreeMap::from([(
        0usize,
        vec![
            market_order(&symbol, OrderSide::Buy, "10"),
            limit_order(&symbol, OrderSide::Buy, "1", "80"),
        ],
    )]);
    let engine = order_engine(config, vec![perp_contract("1")], orders);
    let result = run(
        engine,
        vec![
            flat_candle_env(1, &symbol, 3_600_000, "100"),
            flat_candle_env(2, &symbol, 7_200_000, "90"),
        ],
    );
    let liquidations: Vec<_> = result
        .fills
        .iter()
        .filter(|fill| fill.kind == quant_backtest::FillKind::Liquidation)
        .collect();
    assert_eq!(liquidations.len(), 1);
    let liquidation = liquidations[0];
    assert_eq!(liquidation.side, Some(OrderSide::Sell));
    assert_eq!(liquidation.quantity, dec("10"));
    assert_eq!(liquidation.price, dec("90"));
    assert_eq!(liquidation.fee, dec("0.9"));
    assert_eq!(liquidation.realized_pnl, dec("-100"));
    assert!(liquidation
        .reason
        .as_deref()
        .is_some_and(|reason| reason.contains("liquidation")));
    assert_eq!(result.final_cash, dec("-0.9"));
    assert_eq!(result.final_equity, dec("-0.9"));
    let position = &result.final_positions[0];
    assert_eq!(position.side, quant_backtest::PositionSide::Flat);
    assert_eq!(position.quantity, Decimal::ZERO);
    assert_eq!(position.realized_pnl, dec("-100"));
    // Working limit order was canceled with the liquidated reason.
    assert_eq!(result.orders[1].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[1].cancel_reason,
        Some(quant_backtest::CancelReason::Liquidated)
    );
    assert_eq!(result.metrics.num_liquidations, 1);
    assert_eq!(result.metrics.total_fees, dec("0.9"));
    assert_eq!(result.metrics.num_trades, 1);
    assert_eq!(result.metrics.win_rate_pct, Some(dec("0")));
    assert_eq!(result.metrics.profit_factor, Some(dec("0")));
}

#[test]
fn order_request_builder_helpers_and_unused_time_in_force_preserved() {
    let symbol = spot_symbol();
    let request = OrderRequest::limit(symbol.clone(), OrderSide::Buy, dec("1"), dec("100"))
        .with_time_in_force(TimeInForce::Ioc)
        .with_pair_id("pair-1")
        .with_client_order_id("custom-1");
    assert_eq!(request.order_type, OrderType::Limit);
    assert_eq!(request.pair_id.as_deref(), Some("pair-1"));
    assert_eq!(request.client_order_id.as_deref(), Some("custom-1"));
}
