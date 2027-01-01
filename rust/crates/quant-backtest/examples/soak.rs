//! Deterministic large-scale soak driver for the backtest engine (P6-TODO-05).
//!
//! Generates a synthetic multi-symbol candle stream, routes a scripted market order
//! every `--orders-every` strategy invocations and prints elapsed time, throughput
//! and output-vector sizes. No files are written and no network/funds are touched.
//!
//! Usage:
//! ```bash
//! cargo run --release -p quant-backtest --example soak -- \
//!   --events 500000 --symbols 1 --orders-every 250 [--no-curve]
//! ```

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Instant;

use quant_backtest::{
    BacktestConfig, BacktestEngine, FeeSchedule, OrderRequest, ScriptedOrderStrategy,
    SlippageConfig,
};
use quant_core::{ContractSpec, InstrumentId, MarketType, OrderSide, PrecisionRule, PrecisionSpec};
use quant_events::{Candle, EventEnvelope, EventTimestamps, MarketEvent};
use rust_decimal::Decimal;

const BASE_MS: i64 = 1_728_000_000_000;

fn dec(value: &str) -> Decimal {
    rust_decimal::Decimal::from_str_exact(value).expect("valid decimal")
}

fn spot_symbol(base: &str, native: &str) -> InstrumentId {
    InstrumentId::new(
        quant_core::VenueId::new("binance").expect("venue"),
        base,
        "USDT",
        MarketType::Spot,
        native,
    )
    .expect("instrument")
}

fn spot_contract(symbol: InstrumentId) -> ContractSpec {
    ContractSpec::new(
        symbol,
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

fn candle_event(
    symbol: &InstrumentId,
    sequence: u64,
    offset_ms: i64,
    price: Decimal,
) -> EventEnvelope {
    let ns = i128::from(BASE_MS + offset_ms) * 1_000_000;
    let ts = quant_core::TimestampNs::from_epoch_ns(ns);
    let stamps = EventTimestamps::new(Some(ts), ts, ts, 0);
    let payload = MarketEvent::Candle(Candle {
        symbol: symbol.clone(),
        open_time: ts,
        close_time: ts,
        interval: "1m".into(),
        open: quant_core::Price::new(price),
        high: quant_core::Price::new(price),
        low: quant_core::Price::new(price),
        close: quant_core::Price::new(price),
        volume: quant_core::Quantity::new(dec("10")),
        quote_volume: None,
        trade_count: None,
        is_closed: true,
    });
    EventEnvelope::new(sequence, stamps, payload).expect("envelope")
}

fn parse_args() -> Result<(usize, usize, usize, bool), String> {
    let mut events = 200_000_usize;
    let mut symbols = 1_usize;
    let mut orders_every = 250_usize;
    let mut curve = true;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || {
            args.next()
                .ok_or_else(|| format!("missing value for {arg}"))
        };
        match arg.as_str() {
            "--events" => events = value()?.parse().map_err(|_| "invalid --events")?,
            "--symbols" => symbols = value()?.parse().map_err(|_| "invalid --symbols")?,
            "--orders-every" => {
                orders_every = value()?.parse().map_err(|_| "invalid --orders-every")?
            }
            "--no-curve" => curve = false,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    if symbols == 0 || symbols > 4 || orders_every == 0 {
        return Err("symbols must be 1..=4 and orders-every must be positive".into());
    }
    Ok((events, symbols, orders_every, curve))
}

fn main() -> ExitCode {
    let (event_count, symbol_count, orders_every, curve) = match parse_args() {
        Ok(values) => values,
        Err(message) => {
            eprintln!("soak error: {message}");
            return ExitCode::FAILURE;
        }
    };
    let symbol_specs = [
        ("BTC", "BTCUSDT"),
        ("ETH", "ETHUSDT"),
        ("SOL", "SOLUSDT"),
        ("XRP", "XRPUSDT"),
    ];
    let symbols: Vec<InstrumentId> = symbol_specs[..symbol_count]
        .iter()
        .map(|(base, native)| spot_symbol(base, native))
        .collect();
    let contracts: Vec<ContractSpec> = symbols.iter().cloned().map(spot_contract).collect();

    let mut events = Vec::with_capacity(event_count);
    let mut orders: BTreeMap<usize, Vec<OrderRequest>> = BTreeMap::new();
    for index in 0..event_count {
        let symbol_index = index % symbol_count;
        let symbol = &symbols[symbol_index];
        let price =
            dec("100") + dec("0.01") * Decimal::from(((index / symbol_count) % 4000) as u64);
        let offset_ms = (index as i64) * 4 + symbol_index as i64;
        events.push(candle_event(symbol, index as u64 + 1, offset_ms, price));
        if index % orders_every == 0 {
            let side = if (index / orders_every) % 2 == 0 {
                OrderSide::Buy
            } else {
                OrderSide::Sell
            };
            orders.insert(
                index,
                vec![OrderRequest::market(symbol.clone(), side, dec("0.5"))],
            );
        }
    }

    let config = BacktestConfig {
        initial_cash: dec("1000000"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.0005"),
        },
        slippage: SlippageConfig {
            fallback_slippage_bps: dec("1"),
        },
        record_equity_curve: curve,
        ..BacktestConfig::default()
    };
    let started = Instant::now();
    let engine = BacktestEngine::new(
        config,
        contracts,
        Box::new(ScriptedOrderStrategy::new(orders)),
    )
    .expect("engine");
    let result = engine.run(events).expect("run");
    let elapsed = started.elapsed();
    let seconds = elapsed.as_secs_f64();
    println!(
        "{{\"events\":{},\"symbols\":{},\"curve\":{},\"elapsed_ms\":{:.2},\"events_per_sec\":{:.0},\"orders\":{},\"fills\":{},\"equity_points\":{},\"final_equity\":\"{}\",\"replay_hash\":\"{}\",\"warnings\":{}}}",
        event_count,
        symbol_count,
        curve,
        seconds * 1000.0,
        event_count as f64 / seconds,
        result.metrics.num_orders,
        result.metrics.num_fills,
        result.equity_curve.len(),
        result.final_equity,
        result.replay_hash,
        result.warnings.len()
    );
    ExitCode::SUCCESS
}
