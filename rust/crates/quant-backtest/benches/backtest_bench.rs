//! Criterion benchmarks for the deterministic backtest engine.
//!
//! Run with:
//! ```bash
//! cargo bench -p quant-backtest --bench backtest_bench -- --warm-up-time 1 --measurement-time 2
//! ```

use std::collections::BTreeMap;

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use rust_decimal::Decimal;

use quant_backtest::{
    BacktestConfig, BacktestEngine, FeeSchedule, OrderRequest, RiskLimits, ScriptedOrderStrategy,
    SlippageConfig,
};
use quant_core::{
    decimal_from_str, ContractSpec, EventTimestamps, InstrumentId, MarketType, OrderSide,
    OrderType, PrecisionRule, PrecisionSpec, Price, Quantity, TimeInForce, TimestampNs, VenueId,
};
use quant_events::{
    Candle, EventEnvelope, MarketEvent, OrderBookDelta, OrderBookLevel, OrderBookSnapshot,
};

const BASE_MS: i64 = 1_728_000_000_000;
const MS_NS: i128 = 1_000_000;

fn dec(value: &str) -> Decimal {
    decimal_from_str(value).expect("decimal")
}

fn ts_ns(offset_ms: i64) -> i128 {
    i128::from(BASE_MS + offset_ms) * MS_NS
}

fn stamps(offset_ms: i64) -> EventTimestamps {
    let ns = ts_ns(offset_ms);
    let ts = TimestampNs::from_epoch_ns(ns);
    EventTimestamps::new(Some(ts), ts, ts, 0)
}

fn spot_symbol() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::Spot,
        "BTCUSDT",
    )
    .expect("symbol")
}

fn spot_symbol_named(base: &str, native: &str) -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        base,
        "USDT",
        MarketType::Spot,
        native,
    )
    .expect("symbol")
}

fn spot_contract_for(symbol: InstrumentId) -> ContractSpec {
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

fn spot_contract() -> ContractSpec {
    ContractSpec::new(
        spot_symbol(),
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

fn bench_config() -> BacktestConfig {
    BacktestConfig {
        initial_cash: dec("100000"),
        fee_schedule: FeeSchedule {
            maker_fee_rate: dec("0.0002"),
            taker_fee_rate: dec("0.0005"),
        },
        slippage: SlippageConfig {
            fallback_slippage_bps: dec("5"),
        },
        risk_limits: RiskLimits {
            max_order_notional: None,
            max_total_notional_per_decision: None,
            daily_loss_limit: None,
            trading_halted: false,
            max_orders_per_decision: 1000,
        },
        funding_enabled: false,
        ..BacktestConfig::default()
    }
}

fn candle_event(
    symbol: &InstrumentId,
    sequence: u64,
    offset_ms: i64,
    price: &str,
) -> EventEnvelope {
    let payload = MarketEvent::Candle(Candle {
        symbol: symbol.clone(),
        open_time: TimestampNs::from_epoch_ns(ts_ns(offset_ms - 1)),
        close_time: TimestampNs::from_epoch_ns(ts_ns(offset_ms)),
        interval: "1m".into(),
        open: Price::new(dec(price)),
        high: Price::new(dec(price)),
        low: Price::new(dec(price)),
        close: Price::new(dec(price)),
        volume: Quantity::new(dec("10")),
        quote_volume: None,
        trade_count: None,
        is_closed: true,
    });
    EventEnvelope::new(sequence, stamps(offset_ms), payload).expect("envelope")
}

fn candle_events(count: usize) -> Vec<EventEnvelope> {
    let symbol = spot_symbol();
    (0..count)
        .map(|index| {
            let price = format!("{}.00", 100 + (index % 40));
            candle_event(&symbol, index as u64 + 1, index as i64 + 1, &price)
        })
        .collect()
}

fn run_events(
    config: &BacktestConfig,
    orders: BTreeMap<usize, Vec<OrderRequest>>,
    events: &[EventEnvelope],
) -> Decimal {
    let strategy = ScriptedOrderStrategy::new(orders);
    let mut engine = BacktestEngine::new(config.clone(), vec![spot_contract()], Box::new(strategy))
        .expect("engine");
    for event in events {
        engine.process_envelope(event).expect("event");
    }
    engine.finish().expect("finish").final_equity
}

fn bench_candle_noop(c: &mut Criterion) {
    let events = candle_events(1000);
    let config = bench_config();
    let contracts = vec![spot_contract()];
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("candle_noop_1000", |b| {
        b.iter(|| {
            let mut engine =
                BacktestEngine::with_default_strategy(config.clone(), contracts.clone())
                    .expect("engine");
            for event in &events {
                engine.process_envelope(event).expect("event");
            }
            let result = engine.finish().expect("finish");
            black_box(result.final_equity);
        });
    });
    group.finish();
}

fn bench_candle_noop_no_curve(c: &mut Criterion) {
    let events = candle_events(1000);
    let config = BacktestConfig {
        record_equity_curve: false,
        ..bench_config()
    };
    let contracts = vec![spot_contract()];
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("candle_noop_1000_no_curve", |b| {
        b.iter(|| {
            let mut engine =
                BacktestEngine::with_default_strategy(config.clone(), contracts.clone())
                    .expect("engine");
            for event in &events {
                engine.process_envelope(event).expect("event");
            }
            let result = engine.finish().expect("finish");
            black_box(result.final_equity);
        });
    });
    group.finish();
}

fn bench_candle_market_orders(c: &mut Criterion) {
    let symbol = spot_symbol();
    let events = candle_events(1000);
    let config = bench_config();
    let mut orders = BTreeMap::new();
    for index in (0..1000).step_by(50) {
        let side = if (index / 50) % 2 == 0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        orders.insert(
            index,
            vec![OrderRequest::market(symbol.clone(), side, dec("1"))],
        );
    }
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("candle_market_orders_1000", |b| {
        b.iter(|| {
            let value = run_events(&config, orders.clone(), &events);
            black_box(value);
        });
    });
    group.finish();
}

fn bench_limit_touched(c: &mut Criterion) {
    let symbol = spot_symbol();
    let events: Vec<EventEnvelope> = (0..1000)
        .map(|index| {
            let payload = MarketEvent::Candle(Candle {
                symbol: symbol.clone(),
                open_time: TimestampNs::from_epoch_ns(ts_ns(index as i64)),
                close_time: TimestampNs::from_epoch_ns(ts_ns(index as i64 + 1)),
                interval: "1m".into(),
                open: Price::new(dec("100")),
                high: Price::new(dec("101")),
                low: Price::new(dec("94")),
                close: Price::new(dec("100")),
                volume: Quantity::new(dec("1000")),
                quote_volume: None,
                trade_count: None,
                is_closed: true,
            });
            EventEnvelope::new(index as u64 + 1, stamps(index as i64 + 1), payload)
                .expect("envelope")
        })
        .collect();
    let config = bench_config();
    let mut orders = BTreeMap::new();
    for index in 0..1000 {
        orders.insert(
            index,
            vec![OrderRequest {
                symbol: symbol.clone(),
                side: OrderSide::Buy,
                order_type: OrderType::Limit,
                quantity: dec("0.1"),
                price: Some(dec("95")),
                stop_price: None,
                time_in_force: TimeInForce::Gtc,
                reduce_only: false,
                pair_id: None,
                client_order_id: None,
            }],
        );
    }
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("limit_touched_1000", |b| {
        b.iter(|| {
            let value = run_events(&config, orders.clone(), &events);
            black_box(value);
        });
    });
    group.finish();
}

fn bench_book_deltas(c: &mut Criterion) {
    let symbol = spot_symbol();
    let snapshot = OrderBookSnapshot::new(
        symbol.clone(),
        stamps(0),
        vec![OrderBookLevel::new(
            Price::new(dec("99.90")),
            Quantity::new(dec("5")),
        )],
        vec![OrderBookLevel::new(
            Price::new(dec("100.10")),
            Quantity::new(dec("5")),
        )],
        Some(100),
    )
    .expect("snapshot");
    let mut events = Vec::with_capacity(1001);
    events.push(
        EventEnvelope::new(1, stamps(0), MarketEvent::OrderBookSnapshot(snapshot))
            .expect("envelope"),
    );
    for index in 0..1000_u64 {
        let last = 100 + 2 * index;
        let offset_ms = index as i64 + 1;
        let quantity_ask = format!("{}.000", 1 + (index % 5));
        let quantity_bid = format!("{}.000", 2 + (index % 3));
        let delta = OrderBookDelta::new(
            symbol.clone(),
            stamps(offset_ms),
            vec![OrderBookLevel::new(
                Price::new(dec("99.90")),
                Quantity::new(dec(&quantity_bid)),
            )],
            vec![OrderBookLevel::new(
                Price::new(dec("100.10")),
                Quantity::new(dec(&quantity_ask)),
            )],
            last + 1,
            last + 2,
            last,
        )
        .expect("delta");
        events.push(
            EventEnvelope::new(
                index + 2,
                stamps(offset_ms),
                MarketEvent::OrderBookDelta(delta),
            )
            .expect("envelope"),
        );
    }
    let config = bench_config();
    let mut orders = BTreeMap::from([(0usize, Vec::new())]);
    for index in (100..=1000).step_by(100) {
        orders.insert(
            index,
            vec![OrderRequest::market(
                symbol.clone(),
                OrderSide::Buy,
                dec("0.05"),
            )],
        );
    }
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("book_delta_matching_1001", |b| {
        b.iter(|| {
            let value = run_events(&config, orders.clone(), &events);
            black_box(value);
        });
    });
    group.finish();
}

fn bench_multi_symbol_candles(c: &mut Criterion) {
    let symbols = [
        spot_symbol_named("BTC", "BTCUSDT"),
        spot_symbol_named("ETH", "ETHUSDT"),
        spot_symbol_named("SOL", "SOLUSDT"),
        spot_symbol_named("XRP", "XRPUSDT"),
    ];
    let contracts: Vec<ContractSpec> = symbols.iter().cloned().map(spot_contract_for).collect();
    let mut events = Vec::with_capacity(4000);
    let mut sequence = 0_u64;
    for index in 0..1000_i64 {
        for (symbol_index, symbol) in symbols.iter().enumerate() {
            sequence += 1;
            let price = format!("{}.00", 100 + symbol_index + (index % 40) as usize);
            events.push(candle_event(
                symbol,
                sequence,
                index * 4 + symbol_index as i64 + 1,
                &price,
            ));
        }
    }
    let config = bench_config();
    let mut orders = BTreeMap::new();
    for index in (0..events.len()).step_by(250) {
        let side = if (index / 250) % 2 == 0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };
        let symbol = &symbols[index % symbols.len()];
        orders.insert(
            index,
            vec![OrderRequest::market(symbol.clone(), side, dec("0.5"))],
        );
    }
    let mut group = c.benchmark_group("backtest_engine");
    group.throughput(Throughput::Elements(events.len() as u64));
    group.bench_function("candle_multi_symbol_4000", |b| {
        b.iter(|| {
            let strategy = ScriptedOrderStrategy::new(orders.clone());
            let mut engine =
                BacktestEngine::new(config.clone(), contracts.clone(), Box::new(strategy))
                    .expect("engine");
            for event in &events {
                engine.process_envelope(event).expect("event");
            }
            let result = engine.finish().expect("finish");
            black_box(result.final_equity);
        });
    });
    group.finish();
}

fn benchmarks(c: &mut Criterion) {
    bench_candle_noop(c);
    bench_candle_noop_no_curve(c);
    bench_candle_market_orders(c);
    bench_limit_touched(c);
    bench_book_deltas(c);
    bench_multi_symbol_candles(c);
}

criterion_group!(benches, benchmarks);
criterion_main!(benches);
