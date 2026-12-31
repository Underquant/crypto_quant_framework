mod common;

use std::collections::BTreeMap;

use quant_backtest::{
    BacktestConfig, BacktestEngine, MarketView, OrderRequest, PortfolioView, Scenario, Strategy,
    StrategyAction, StrategySpec,
};
use quant_core::OrderSide;
use quant_events::{EventEnvelope, MarketEvent};

use common::*;

fn replay_scenario() -> Scenario {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        fee_schedule: quant_backtest::FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.0005"),
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: dec("5"),
        },
        risk_limits: unlimited_risk(),
        funding_enabled: true,
        assumed_funding_rate: dec("0.0001"),
        ..BacktestConfig::default()
    };
    let orders = BTreeMap::from([
        (0usize, vec![market_order(&symbol, OrderSide::Buy, "1")]),
        (
            1usize,
            vec![limit_order(&symbol, OrderSide::Buy, "1", "95")],
        ),
    ]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        funding_env(2, &symbol, 2 * 3_600_000, "0.0001"),
        candle_env(
            3,
            &symbol,
            7_200_000,
            9 * 3_600_000,
            "98",
            "101",
            "94",
            "96",
            "1000",
        ),
        trade_env(
            4,
            &symbol,
            10 * 3_600_000,
            "97",
            "1",
            quant_events::TickSide::Sell,
        ),
        book_snapshot_env(
            5,
            &symbol,
            11 * 3_600_000,
            &[("96", "2")],
            &[("97", "2")],
            Some(1),
        ),
    ];
    Scenario {
        config,
        contracts: vec![perp_contract("1")],
        strategy: StrategySpec::ScriptedOrders {
            orders: orders
                .into_iter()
                .map(|(index, requests)| (index.to_string(), requests))
                .collect(),
        },
        events,
    }
}

#[test]
fn replay_hash_is_identical_across_chunking_and_repetition() {
    let scenario = replay_scenario();
    let baseline = scenario.run().expect("baseline run");
    assert_eq!(
        baseline.fills.len(),
        3,
        "trade, funding, resting limit fill"
    );
    assert!(baseline
        .fills
        .iter()
        .any(|fill| fill.kind == quant_backtest::FillKind::Funding));
    assert_eq!(baseline.orders.len(), 2);
    assert_eq!(baseline.orders[0].status.as_str(), "FILLED");
    assert_eq!(baseline.orders[1].status.as_str(), "FILLED");
    assert_eq!(baseline.replay_hash.len(), 32);
    assert_eq!(
        quant_backtest::compute_replay_hash(&baseline),
        baseline.replay_hash
    );

    // Repeated runs produce identical results and hashes.
    let repeated = scenario.run().expect("repeat run");
    assert_eq!(baseline, repeated);
    assert_eq!(baseline.replay_hash, repeated.replay_hash);

    // Feeding the same events one at a time or in arbitrary chunks is equivalent.
    for chunk_size in [1usize, 2, 3, scenario.events.len()] {
        let mut engine = BacktestEngine::new(
            scenario.config.clone(),
            scenario.contracts.clone(),
            scenario.strategy.build().expect("strategy"),
        )
        .expect("engine");
        for chunk in scenario.events.chunks(chunk_size) {
            engine.process_events(chunk.iter().cloned()).expect("chunk");
        }
        let result = engine.finish().expect("finish");
        assert_eq!(result, baseline, "chunk size {chunk_size} diverged");
        assert_eq!(result.replay_hash, baseline.replay_hash);
    }

    let baseline_json = serde_json::to_string(&baseline).expect("json");
    assert_eq!(
        baseline_json,
        serde_json::to_string(&scenario.run().expect("rerun")).expect("json")
    );
}

#[test]
fn replay_hash_changes_when_outputs_change() {
    let scenario = replay_scenario();
    let baseline = scenario.run().expect("run");

    let mut different_fees = scenario.clone();
    different_fees.config.fee_schedule.taker_fee_rate = dec("0.0006");
    let other = different_fees.run().expect("run");
    assert_ne!(baseline.replay_hash, other.replay_hash);
    assert_ne!(baseline.final_equity, other.final_equity);
    assert!(baseline.metrics.total_fees != other.metrics.total_fees);

    // Deterministic decimal normalization: 100.0 and 100.00 hash identically.
    let mut trailing_zero = scenario.clone();
    trailing_zero.config.assumed_funding_rate = dec("0.00010");
    assert_eq!(
        trailing_zero.run().expect("run").replay_hash,
        baseline.replay_hash
    );
}

#[test]
fn identical_prefix_events_produce_identical_prefix_outputs() {
    let symbol = spot_symbol();
    let config = zero_cost_config();
    let run_tail = |tail_price: &str| {
        let engine = target_engine(config.clone(), vec![spot_contract()], &[(0, "1")]);
        let events = vec![
            flat_candle_env(1, &symbol, 3_600_000, "100"),
            flat_candle_env(2, &symbol, 7_200_000, "110"),
            flat_candle_env(3, &symbol, 10_800_000, "90"),
            flat_candle_env(4, &symbol, 14_400_000, tail_price),
        ];
        run(engine, events)
    };
    let bullish = run_tail("130");
    let bearish = run_tail("80");

    assert_eq!(
        bullish.equity_curve[..3],
        bearish.equity_curve[..3],
        "prefix equity must not depend on the future tail"
    );
    assert_eq!(bullish.fills, bearish.fills);
    assert_eq!(bullish.orders, bearish.orders);
    assert_eq!(bullish.strategy_invocations, 4);
    assert_eq!(bullish.strategy_invocations, bearish.strategy_invocations);
    assert_eq!(bullish.final_equity, dec("100030"));
    assert_eq!(bearish.final_equity, dec("99980"));
    assert_ne!(bullish.replay_hash, bearish.replay_hash);
}

#[test]
fn cross_venue_two_leg_latency_clock_offset_and_pair_id() {
    let binance = perp_symbol();
    let bybit = perp_symbol_on("bybit");
    let mut config = zero_cost_config();
    config.latency_ms = 0;
    config.venue_latency_ms = BTreeMap::from([("bybit".to_owned(), 3_600_000)]);
    config.venue_clock_offset_ns = BTreeMap::from([("bybit".to_owned(), 1_000 * MS_NS)]);

    let orders = BTreeMap::from([(
        1usize,
        vec![
            market_order(&binance, OrderSide::Buy, "1").with_pair_id("arb-1"),
            market_order(&bybit, OrderSide::Sell, "1").with_pair_id("arb-1"),
        ],
    )]);
    let engine = order_engine(
        config,
        vec![
            perp_contract_for(binance.clone(), "1"),
            perp_contract_for(bybit.clone(), "1"),
        ],
        orders,
    );
    let events = vec![
        flat_candle_env(1, &binance, 3_600_000, "100"),
        flat_candle_env(2, &bybit, 3_600_000, "101"),
        flat_candle_env(3, &bybit, 10_800_000, "95"),
    ];
    let result = run(engine, events);

    assert_eq!(result.orders.len(), 2);
    let submit_ts = ts_ns(3_600_000) + 1_000 * MS_NS;
    assert_eq!(result.orders[0].submitted_at_ns, submit_ts);
    assert_eq!(result.orders[0].arrived_at_ns, Some(submit_ts));
    assert_eq!(result.orders[0].pair_id.as_deref(), Some("arb-1"));
    assert_eq!(result.orders[1].submitted_at_ns, submit_ts);
    assert_eq!(
        result.orders[1].arrived_at_ns,
        Some(ts_ns(7_200_000) + 1_000 * MS_NS)
    );
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[1].status.as_str(), "FILLED");

    assert_eq!(result.fills.len(), 2);
    // Binance leg fills immediately at the submission timestamp/price.
    assert_eq!(result.fills[0].symbol, binance);
    assert_eq!(result.fills[0].price, dec("100"));
    assert_eq!(result.fills[0].ts_ns, submit_ts);
    assert_eq!(result.fills[0].pair_id.as_deref(), Some("arb-1"));
    // Bybit leg arrives one hour later (between events) at its stale-but-latest mark.
    let bybit_arrival = ts_ns(7_200_000) + 1_000 * MS_NS;
    assert_eq!(result.fills[1].symbol, bybit);
    assert_eq!(result.fills[1].price, dec("101"));
    assert_eq!(result.fills[1].ts_ns, bybit_arrival);
    assert_eq!(result.fills[1].arrived_at_ns, Some(bybit_arrival));
    assert_eq!(result.fills[1].pair_id.as_deref(), Some("arb-1"));

    // Final positions sorted by canonical symbol.
    assert_eq!(result.final_positions.len(), 2);
    assert_eq!(result.final_positions[0].symbol, binance);
    assert_eq!(result.final_positions[0].quantity, dec("1"));
    assert_eq!(result.final_positions[1].symbol, bybit);
    assert_eq!(result.final_positions[1].quantity, dec("-1"));
    // Cash: -100 (buy binance) +101 (sell bybit) = 100001; marks 100 and 95.
    assert_eq!(result.final_cash, dec("100001"));
    assert_eq!(result.final_equity, dec("100006"));
}

struct FlakyStrategy {
    calls: usize,
}

impl Strategy for FlakyStrategy {
    fn on_market(
        &mut self,
        market: &MarketView<'_>,
        _portfolio: &PortfolioView,
    ) -> Result<Vec<StrategyAction>, String> {
        let call = self.calls;
        self.calls += 1;
        match call {
            0 => Err("boom-0".into()),
            1 => Ok(vec![StrategyAction::Order(OrderRequest::market(
                market.symbol.clone(),
                OrderSide::Buy,
                dec("1"),
            ))]),
            _ => Err("boom-1".into()),
        }
    }

    fn name(&self) -> &str {
        "flaky"
    }
}

#[test]
fn strategy_error_becomes_warning_and_does_not_abort() {
    let symbol = spot_symbol();
    let engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        Box::new(FlakyStrategy { calls: 0 }),
    )
    .expect("engine");
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
        flat_candle_env(3, &symbol, 10_800_000, "120"),
    ];
    let result = run(engine, events);
    assert_eq!(result.strategy_invocations, 3);
    assert_eq!(result.warnings.len(), 2);
    assert!(result.warnings[0].contains("strategy flaky raised an error"));
    assert!(result.warnings[0].contains("boom-0"));
    assert!(result.warnings[1].contains("boom-1"));
    assert_eq!(result.orders.len(), 1);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.fills.len(), 1);
    assert_eq!(result.fills[0].price, dec("110"));
}

#[test]
fn scenario_json_roundtrip_and_jsonl_event_loading() {
    let symbol = spot_symbol();
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
    ];
    let scenario = Scenario {
        config: zero_cost_config(),
        contracts: vec![spot_contract()],
        strategy: StrategySpec::ScriptedTargets {
            targets: BTreeMap::from([("0".to_owned(), dec("1")), ("1".to_owned(), dec("0"))]),
        },
        events,
    };
    let json = scenario.to_json_pretty().expect("json");
    let parsed = Scenario::from_json_str(&json).expect("parse");
    let direct = scenario.run().expect("direct");
    let from_json = parsed.run().expect("from json");
    assert_eq!(direct, from_json);
    assert_eq!(direct.replay_hash, from_json.replay_hash);
    assert!(json.contains("\"scripted_targets\""));

    // Events can also be loaded from JSONL independently of the scenario JSON.
    let jsonl = scenario
        .events
        .iter()
        .map(|event| serde_json::to_string(event).expect("event json"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut no_events = scenario.clone();
    no_events.events.clear();
    let with_jsonl = no_events
        .clone()
        .with_events_jsonl_str(&jsonl)
        .expect("jsonl events");
    assert_eq!(
        with_jsonl.run().expect("run").replay_hash,
        direct.replay_hash
    );

    let error = no_events
        .clone()
        .with_events_jsonl_str("\n{broken")
        .expect_err("invalid jsonl");
    assert!(error.to_string().contains("line 2"), "{error}");
}

#[test]
fn every_order_has_terminal_audit_report_and_consistent_fills() {
    let symbol = spot_symbol();
    let unknown = perp_symbol_on("bybit");
    let orders = BTreeMap::from([
        (
            0usize,
            vec![
                market_order(&symbol, OrderSide::Buy, "2"),
                limit_order(&symbol, OrderSide::Buy, "1", "90"),
                market_order(&unknown, OrderSide::Buy, "1"),
            ],
        ),
        (
            1usize,
            vec![market_order(&symbol, OrderSide::Buy, "1").with_client_order_id("custom-1")],
        ),
    ]);
    let engine = order_engine(zero_cost_config(), vec![spot_contract()], orders);
    let events = vec![
        candle_env(1, &symbol, 0, 3_600_000, "100", "101", "99", "100", "1000"),
        candle_env(
            2, &symbol, 3_600_000, 7_200_000, "96", "100", "95", "96", "1000",
        ),
    ];
    let result = run(engine, events);

    assert_eq!(result.orders.len(), 4);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[1].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[1].cancel_reason,
        Some(quant_backtest::CancelReason::BacktestEnd)
    );
    assert_eq!(
        result.orders[2].reject_reason,
        Some(quant_backtest::RejectReason::UnknownContract)
    );
    assert_eq!(result.orders[3].status.as_str(), "FILLED");
    assert_eq!(result.orders[3].client_order_id, "custom-1");
    assert_eq!(result.orders[0].client_order_id, "bt-1");

    let fill_ids: Vec<u64> = result.fills.iter().map(|fill| fill.fill_id).collect();
    assert_eq!(fill_ids, vec![1, 2]);
    for (index, report) in result.orders.iter().enumerate() {
        assert_eq!(report.order_id, index as u64 + 1);
        assert!(report.status.is_terminal());
        let order_fills: Vec<_> = result
            .fills
            .iter()
            .filter(|fill| fill.order_id == Some(report.order_id))
            .collect();
        assert_eq!(report.fill_count as usize, order_fills.len());
        let filled: rust_decimal::Decimal = order_fills
            .iter()
            .map(|fill| fill.quantity)
            .fold(rust_decimal::Decimal::ZERO, |acc, value| acc + value);
        assert_eq!(report.filled_quantity, filled);
        if report.status == quant_core::OrderStatus::Rejected {
            assert!(report.reject_reason.is_some());
            assert!(report.arrived_at_ns.is_none());
            assert!(order_fills.is_empty());
        } else {
            assert!(report.completed_at_ns.is_some());
        }
        if let Some(average) = report.average_fill_price {
            let notional: rust_decimal::Decimal = order_fills
                .iter()
                .map(|fill| fill.quantity * fill.price)
                .fold(rust_decimal::Decimal::ZERO, |acc, value| acc + value);
            assert_eq!(average, notional / filled);
        }
    }
}

#[test]
fn engine_rejects_missing_contract_invalid_candles_and_bad_schema() {
    let symbol = spot_symbol();

    // Missing contract spec for a symbol-bearing event.
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        Vec::new(),
        StrategySpec::Noop.build().expect("strategy"),
    )
    .expect("engine");
    let error = engine
        .process_event(flat_candle_env(1, &symbol, 3_600_000, "100"))
        .expect_err("missing contract");
    assert!(matches!(
        error,
        quant_backtest::BacktestError::MissingContract { .. }
    ));

    // Inconsistent OHLC bounds.
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        StrategySpec::Noop.build().expect("strategy"),
    )
    .expect("engine");
    let bad_candle = candle_env(1, &symbol, 0, 3_600_000, "100", "90", "110", "100", "10");
    let error = engine
        .process_event(bad_candle)
        .expect_err("invalid candle");
    assert!(matches!(error, quant_backtest::BacktestError::Event(_)));

    // Unsupported schema version.
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        StrategySpec::Noop.build().expect("strategy"),
    )
    .expect("engine");
    let mut envelope = flat_candle_env(1, &symbol, 3_600_000, "100");
    envelope.schema_version = 99;
    let error = engine.process_event(envelope).expect_err("schema");
    assert!(matches!(error, quant_backtest::BacktestError::Event(_)));

    // Non-monotonic timestamps.
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        StrategySpec::Noop.build().expect("strategy"),
    )
    .expect("engine");
    engine
        .process_event(flat_candle_env(1, &symbol, 7_200_000, "100"))
        .expect("first");
    let error = engine
        .process_event(flat_candle_env(2, &symbol, 3_600_000, "100"))
        .expect_err("out of order");
    assert!(matches!(
        error,
        quant_backtest::BacktestError::OutOfOrderTimestamp { .. }
    ));

    // Finished engine rejects further events.
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        StrategySpec::Noop.build().expect("strategy"),
    )
    .expect("engine");
    engine.finish().expect("finish");
    let error = engine
        .process_event(flat_candle_env(1, &symbol, 3_600_000, "100"))
        .expect_err("finished");
    assert!(matches!(
        error,
        quant_backtest::BacktestError::InvalidConfig(_)
    ));
}

#[test]
fn liquidation_event_updates_mark_and_is_visible_to_strategy() {
    type SeenEvent = (
        i128,
        Option<quant_backtest::MarketEventKind>,
        Option<rust_decimal::Decimal>,
    );
    struct LiquidationProbe {
        seen: std::rc::Rc<std::cell::RefCell<Vec<SeenEvent>>>,
    }
    impl Strategy for LiquidationProbe {
        fn on_market(
            &mut self,
            market: &MarketView<'_>,
            _portfolio: &PortfolioView,
        ) -> Result<Vec<StrategyAction>, String> {
            self.seen
                .borrow_mut()
                .push((market.ts_ns, Some(market.event_kind), market.mark_price));
            Ok(Vec::new())
        }
    }
    let symbol = spot_symbol();
    let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let mut engine = BacktestEngine::new(
        zero_cost_config(),
        vec![spot_contract()],
        Box::new(LiquidationProbe {
            seen: std::rc::Rc::clone(&seen),
        }),
    )
    .expect("engine");
    let liquidation = envelope(
        2,
        stamps(3_700_000),
        MarketEvent::Liquidation(quant_events::LiquidationEvent {
            symbol: symbol.clone(),
            timestamp: stamps(3_700_000),
            side: quant_events::TickSide::Sell,
            price: price("88"),
            quantity: qty("5"),
            liquidation_id: Some("liq-1".into()),
        }),
    );
    let events: Vec<EventEnvelope> =
        vec![flat_candle_env(1, &symbol, 3_600_000, "100"), liquidation];
    engine.process_events(events).expect("process");
    let _ = engine.finish().expect("finish");
    let seen = seen.borrow();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1].1,
        Some(quant_backtest::MarketEventKind::Liquidation)
    );
    assert_eq!(seen[1].2, Some(dec("88")));
}
