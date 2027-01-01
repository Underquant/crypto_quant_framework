mod common;

use std::collections::BTreeMap;
use std::str::FromStr;

use rust_decimal::Decimal;

use quant_backtest::{AccountingMode, BacktestConfig, FeeSchedule, FillKind, PositionSide};
use quant_core::{OrderSide, OrderType};

use common::*;

fn assert_dec(actual: Decimal, expected: &str) {
    assert_eq!(actual, dec(expected), "actual={actual}");
}

#[test]
fn spot_round_trip_exact_ledger_and_metrics() {
    let config = BacktestConfig {
        fee_schedule: FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.0005"),
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: dec("5"),
        },
        risk_limits: unlimited_risk(),
        funding_enabled: false,
        ..BacktestConfig::default()
    };
    let engine = target_engine(config, vec![spot_contract()], &[(0, "1"), (1, "0")]);
    let symbol = spot_symbol();
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
    ];
    let result = run(engine, events);

    assert_eq!(result.orders.len(), 2);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[1].status.as_str(), "FILLED");
    assert_eq!(result.orders[0].fill_count, 1);
    assert_eq!(result.fills.len(), 2);

    let first = &result.fills[0];
    assert_eq!(first.kind, FillKind::Trade);
    assert_eq!(first.side, Some(OrderSide::Buy));
    assert_dec(first.price, "100.05");
    assert_dec(first.fee, "0.050025");
    assert_dec(first.realized_pnl, "0");
    assert!(!first.is_maker);
    assert_eq!(first.ts_ns, ts_ns(3_600_000));

    let second = &result.fills[1];
    assert_eq!(second.side, Some(OrderSide::Sell));
    assert_dec(second.price, "109.945");
    assert_dec(second.fee, "0.0549725");
    assert_dec(second.realized_pnl, "9.895");

    assert_dec(result.final_cash, "100009.7900025");
    assert_dec(result.final_equity, "100009.7900025");
    assert_eq!(result.final_positions.len(), 1);
    let position = &result.final_positions[0];
    assert_eq!(position.side, PositionSide::Flat);
    assert_dec(position.quantity, "0");
    assert_dec(position.realized_pnl, "9.895");
    assert_dec(position.unrealized_pnl, "0");

    // Equity curve: mark-to-market after each event.
    assert_eq!(result.equity_curve.len(), 2);
    assert_dec(result.equity_curve[0].equity, "99999.899975");
    assert_dec(result.equity_curve[1].equity, "100009.7900025");
    assert_dec(result.equity_curve[0].unrealized_pnl, "-0.05");
    assert_dec(result.equity_curve[1].unrealized_pnl, "0");

    let m = &result.metrics;
    // Total return is measured from the first equity point (99999.899975).
    assert_eq!(m.total_return_pct.round_dp(10), dec("0.0098900374"));
    assert_dec(m.max_drawdown_pct, "0");
    assert!(m.sharpe_ratio.is_none());
    assert_eq!(m.win_rate_pct, Some(dec("100")));
    assert!(m.profit_factor.is_none());
    assert_eq!(m.num_trades, 1);
    assert_eq!(m.num_bars, 2);
    assert_dec(m.net_pnl, "9.7900025");
    assert_dec(m.gross_profit, "9.895");
    assert_dec(m.gross_loss, "0");
    assert_dec(m.total_fees, "0.1049975");
    assert_dec(m.total_funding_pnl, "0");
    assert_dec(m.total_traded_quantity, "2");
    assert_dec(m.total_traded_notional, "209.995");
    assert_eq!(m.num_fills, 2);
    assert_eq!(m.num_trade_fills, 2);
    assert_eq!(m.num_orders, 2);
    assert_eq!(m.num_rejected_orders, 0);
    assert_eq!(m.order_status_counts.get("FILLED"), Some(&2));
    assert_eq!(m.fill_kind_counts.get("trade"), Some(&2));
}

#[test]
fn weighted_average_reduce_and_flip_pnl() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([
        (0usize, vec![market_order(&symbol, OrderSide::Buy, "2")]),
        (1usize, vec![market_order(&symbol, OrderSide::Buy, "2")]),
        (2usize, vec![market_order(&symbol, OrderSide::Sell, "1")]),
        (3usize, vec![market_order(&symbol, OrderSide::Sell, "5")]),
    ]);
    let engine = order_engine(zero_cost_config(), vec![spot_contract()], orders);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "120"),
        flat_candle_env(3, &symbol, 10_800_000, "130"),
        flat_candle_env(4, &symbol, 14_400_000, "90"),
    ];
    let result = run(engine, events);

    let realized: Vec<Decimal> = result.fills.iter().map(|fill| fill.realized_pnl).collect();
    assert_eq!(realized, vec![dec("0"), dec("0"), dec("20"), dec("-60")]);
    assert_dec(result.final_cash, "100140");

    let position = &result.final_positions[0];
    assert_eq!(position.side, PositionSide::Short);
    assert_dec(position.quantity, "-2");
    assert_dec(position.entry_price, "90");
    assert_dec(position.realized_pnl, "-40");
    assert_dec(position.unrealized_pnl, "0");
    assert_dec(result.final_equity, "99960");

    let m = &result.metrics;
    assert_dec(m.total_return_pct, "-0.04");
    assert_eq!(m.num_trades, 2);
    assert_eq!(m.win_rate_pct, Some(dec("50")));
    assert_dec(m.gross_profit, "20");
    assert_dec(m.gross_loss, "60");
    let profit_factor = m.profit_factor.expect("profit factor");
    assert_eq!(profit_factor.round_dp(6), dec("0.333333"));
    // Peak equity 100080 (after the 130 mark) -> trough 99960 = 120 drawdown.
    assert_dec(m.max_drawdown_abs, "120");
    assert_eq!(m.max_drawdown_pct.round_dp(6), dec("0.119904"));
}

#[test]
fn contract_multiplier_scales_notional_fees_and_pnl() {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        funding_enabled: false,
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: dec("0.001"),
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    let engine = target_engine(config, vec![perp_contract("10")], &[(0, "1"), (1, "0")]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
    ];
    let result = run(engine, events);

    assert_dec(result.fills[0].fee, "1");
    assert_dec(result.fills[1].fee, "1.1");
    assert_dec(result.fills[0].price, "100");
    assert_dec(result.fills[1].price, "110");
    assert_dec(result.fills[1].realized_pnl, "100");
    assert_dec(result.final_cash, "100097.9");
    assert_dec(result.final_equity, "100097.9");
    assert_dec(result.metrics.total_fees, "2.1");
    assert_dec(result.metrics.net_pnl, "97.9");
    assert_dec(result.final_positions[0].multiplier, "10");
}

fn funding_test_events() -> Vec<quant_events::EventEnvelope> {
    let symbol = perp_symbol();
    vec![
        // Event 0: baseline funding clock at 1h, strategy opens long 1 @ 100.
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        // Funding rate history at 2h.
        funding_env(2, &symbol, 2 * 3_600_000, "0.001"),
        // Candle closing at 9h crosses the 8h boundary; mark price is 110.
        flat_candle_env(3, &symbol, 9 * 3_600_000, "110"),
        // Candle closing at 17h crosses the 16h boundary; mark price is 90.
        flat_candle_env(4, &symbol, 17 * 3_600_000, "90"),
        // Candle closing at 25h crosses the 24h boundary; mark price is 90.
        flat_candle_env(5, &symbol, 25 * 3_600_000, "90"),
    ]
}

#[test]
fn perpetual_funding_uses_history_cap_and_marks_boundaries() {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        funding_enabled: true,
        assumed_funding_rate: dec("0.0001"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: Decimal::ZERO,
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    // Contract with an 8h funding interval and a 0.0005 rate cap.
    let contract = quant_core::ContractSpec::new(
        symbol.clone(),
        quant_core::PrecisionSpec {
            price: quant_core::PrecisionRule::from_strs("0.01", None, None).expect("price"),
            quantity: quant_core::PrecisionRule::from_strs("0.001", None, None).expect("quantity"),
            min_notional: None,
        },
        true,
        Some(
            quant_core::PerpetualDetails::new(
                dec("1"),
                quant_core::MarginMode::Cross,
                dec("20"),
                quant_core::FundingSchedule::new(8, Some(dec("0.0005"))).expect("funding"),
                dec("0.005"),
                dec("0.001"),
                quant_core::RiskParamSource::Placeholder,
            )
            .expect("perp"),
        ),
    )
    .expect("contract");
    let engine = target_engine(config, vec![contract], &[(0, "1")]);
    let result = run(engine, funding_test_events());

    let funding: Vec<_> = result
        .fills
        .iter()
        .filter(|fill| fill.kind == FillKind::Funding)
        .collect();
    assert_eq!(funding.len(), 3, "expected three 8h settlements");
    for fill in &funding {
        assert!(fill.side.is_none());
        assert!(!fill.is_maker);
        assert_eq!(fill.order_id, None);
        assert_dec(fill.fee, "0");
        assert_dec(fill.quantity, "1");
    }
    // 8h: 110 * 0.0005 = 0.055 (raw rate 0.001 capped to 0.0005).
    assert_dec(funding[0].realized_pnl, "-0.055");
    assert_dec(funding[0].price, "110");
    assert_eq!(funding[0].ts_ns, ts_ns(8 * 3_600_000));
    // 16h: 90 * 0.0005 = 0.045.
    assert_dec(funding[1].realized_pnl, "-0.045");
    assert_dec(funding[1].price, "90");
    assert_eq!(funding[1].ts_ns, ts_ns(16 * 3_600_000));
    // 24h: 90 * 0.0005 = 0.045.
    assert_dec(funding[2].realized_pnl, "-0.045");
    assert_eq!(funding[2].ts_ns, ts_ns(24 * 3_600_000));

    // Cash ledger: buy -100, funding -0.145, mark 90 => 99989.855.
    assert_dec(result.final_cash, "99899.855");
    assert_dec(result.final_equity, "99989.855");
    assert_dec(result.final_positions[0].realized_pnl, "-0.145");
    assert_dec(result.metrics.total_funding_pnl, "-0.145");
    assert_eq!(result.metrics.num_funding_settlements, 3);
    assert_eq!(
        result.metrics.num_trades, 0,
        "funding is not a closing trade"
    );
}

#[test]
fn short_receives_positive_funding_and_assumed_rate_applies() {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        funding_enabled: true,
        assumed_funding_rate: dec("0.0005"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: Decimal::ZERO,
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    let engine = target_engine(config, vec![perp_contract("1")], &[(0, "-1")]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 9 * 3_600_000, "100"),
    ];
    let result = run(engine, events);
    let funding: Vec<_> = result
        .fills
        .iter()
        .filter(|fill| fill.kind == FillKind::Funding)
        .collect();
    assert_eq!(funding.len(), 1);
    // Short quantity -1: payment = -1 * 100 * 0.0005 = -0.05, realized = +0.05.
    assert_dec(funding[0].realized_pnl, "0.05");
    assert_dec(result.metrics.total_funding_pnl, "0.05");
    // Cash ledger: sell -(-1*100) = +100, funding +0.05, equity = cash - 100.
    assert_dec(result.final_cash, "100100.05");
    assert_dec(result.final_equity, "100000.05");
}

#[test]
fn funding_rate_at_exact_boundary_is_used() {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        funding_enabled: true,
        assumed_funding_rate: dec("0.0001"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: Decimal::ZERO,
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    let engine = target_engine(config, vec![perp_contract("1")], &[(0, "1")]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        funding_env(2, &symbol, 2 * 3_600_000, "0.0002"),
        funding_env(3, &symbol, 8 * 3_600_000, "0.0004"),
        flat_candle_env(4, &symbol, 9 * 3_600_000, "100"),
    ];
    let result = run(engine, events);
    let funding: Vec<_> = result
        .fills
        .iter()
        .filter(|fill| fill.kind == FillKind::Funding)
        .collect();
    assert_eq!(funding.len(), 1);
    // Boundary at 8h uses the funding event timestamped exactly at 8h (0.0004).
    assert_dec(funding[0].realized_pnl, "-0.04");
}

#[test]
fn no_funding_when_no_boundary_crossed() {
    let symbol = perp_symbol();
    let config = BacktestConfig {
        funding_enabled: true,
        assumed_funding_rate: dec("0.001"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: Decimal::ZERO,
            taker_fee_rate: Decimal::ZERO,
        },
        slippage: quant_backtest::SlippageConfig {
            fallback_slippage_bps: Decimal::ZERO,
        },
        risk_limits: unlimited_risk(),
        ..BacktestConfig::default()
    };
    let engine = target_engine(config, vec![perp_contract("1")], &[(0, "1")]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 2 * 3_600_000, "100"),
    ];
    let result = run(engine, events);
    assert!(result
        .fills
        .iter()
        .all(|fill| fill.kind != FillKind::Funding));
    assert_eq!(result.metrics.num_funding_settlements, 0);
}

#[test]
fn metrics_sharpe_drawdown_and_annualization() {
    let symbol = spot_symbol();
    let config = BacktestConfig {
        bars_per_year: Some(dec("8760")),
        ..zero_cost_config()
    };
    let engine = target_engine(config, vec![spot_contract()], &[(0, "1")]);
    let events = vec![
        flat_candle_env(1, &symbol, 3_600_000, "100"),
        flat_candle_env(2, &symbol, 7_200_000, "110"),
        flat_candle_env(3, &symbol, 10_800_000, "90"),
        flat_candle_env(4, &symbol, 14_400_000, "105"),
    ];
    let result = run(engine, events);
    let equities: Vec<f64> = result
        .equity_curve
        .iter()
        .map(|point| point.equity.to_string().parse::<f64>().expect("f64"))
        .collect();
    assert_eq!(equities, vec![100000.0, 100010.0, 99990.0, 100005.0]);

    let m = &result.metrics;
    assert_eq!(m.num_bars, 4);
    assert_dec(m.peak_equity, "100010");
    assert_dec(m.max_drawdown_abs, "20");
    assert_eq!(m.max_drawdown_pct.round_dp(6), dec("0.019998"));
    // total return measured from the first equity point (100000) to 100005.
    assert_dec(m.total_return_pct, "0.005");

    // Independently compute the expected annualized Sharpe from the same equities.
    let returns: Vec<f64> = equities
        .windows(2)
        .map(|window| (window[1] - window[0]) / window[0])
        .collect();
    let count = returns.len() as f64;
    let mean = returns.iter().sum::<f64>() / count;
    let variance = returns
        .iter()
        .map(|value| (value - mean) * (value - mean))
        .sum::<f64>()
        / (count - 1.0);
    let expected = mean / variance.sqrt() * 8760.0_f64.sqrt();
    let expected_dec = Decimal::from_str(&expected.to_string()).expect("decimal");
    assert_eq!(m.sharpe_ratio, Some(expected_dec));
    assert_dec(m.gross_loss, "0");
    assert_eq!(m.num_trades, 0);
    assert!(m.win_rate_pct.is_none());
}

#[test]
fn cash_mode_is_default_and_margin_mode_requires_leverage_within_contract_cap() {
    assert_eq!(BacktestConfig::default().accounting, AccountingMode::Cash);

    let mut config = zero_cost_config();
    config.accounting = AccountingMode::Margin;
    config.leverage = dec("50");
    let error = quant_backtest::BacktestEngine::new(
        config,
        vec![perp_contract("1")],
        quant_backtest::StrategySpec::Noop
            .build()
            .expect("strategy"),
    )
    .expect_err("leverage above max_leverage must fail");
    assert!(error.to_string().contains("max_leverage"), "{error}");
}

#[test]
fn invalid_order_request_is_rejected_with_audit_report() {
    let symbol = spot_symbol();
    let orders = BTreeMap::from([(
        0usize,
        vec![
            quant_backtest::OrderRequest {
                symbol: symbol.clone(),
                side: OrderSide::Buy,
                order_type: OrderType::Market,
                quantity: dec("0"),
                price: None,
                stop_price: None,
                time_in_force: quant_core::TimeInForce::Gtc,
                reduce_only: false,
                pair_id: None,
                client_order_id: None,
            },
            quant_backtest::OrderRequest {
                symbol: symbol.clone(),
                side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: dec("1"),
                price: None,
                stop_price: None,
                time_in_force: quant_core::TimeInForce::Gtc,
                reduce_only: false,
                pair_id: None,
                client_order_id: None,
            },
        ],
    )]);
    let engine = order_engine(zero_cost_config(), vec![spot_contract()], orders);
    let result = run(engine, vec![flat_candle_env(1, &symbol, 3_600_000, "100")]);
    assert_eq!(result.orders.len(), 2);
    for report in &result.orders {
        assert_eq!(report.status.as_str(), "REJECTED");
        assert_eq!(
            report.reject_reason,
            Some(quant_backtest::RejectReason::InvalidOrder)
        );
        assert!(report.reject_detail.is_some());
        assert_eq!(report.fill_count, 0);
    }
    assert!(result.fills.is_empty());
}
