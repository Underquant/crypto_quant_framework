//! Criterion benchmarks for the incremental feature engine.
//!
//! Each case processes 1000 events for one symbol over a 1s bar interval, so
//! Criterion's reported throughput is in events/second.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion, Throughput};
use rust_decimal::Decimal;

use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, Price, Quantity, TimestampNs,
    VenueId,
};
use quant_events::{
    EventEnvelope, MarketEvent, OrderBookDelta, OrderBookLevel, OrderBookSnapshot, TickSide,
    TradeTick,
};
use quant_features::{compute_batch, FeatureConfig, FeatureEngine, FeatureInterval};

const BASE_NS: i128 = 1_700_000_100_000_000_000;
const MS: i128 = 1_000_000;
const EVENTS: usize = 1000;

fn dec(value: &str) -> Decimal {
    decimal_from_str(value).expect("decimal")
}

fn price(value: &str) -> Price {
    Price::new(dec(value))
}

fn qty(value: &str) -> Quantity {
    Quantity::new(dec(value))
}

fn symbol() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("symbol")
}

fn stamps(ts_ns: i128) -> EventTimestamps {
    let ts = TimestampNs::from_epoch_ns(ts_ns);
    EventTimestamps::new(Some(ts), ts, ts, ts_ns as u128)
}

fn envelope(seq: u64, ts_ns: i128, payload: MarketEvent) -> EventEnvelope {
    EventEnvelope::new(seq, stamps(ts_ns), payload).expect("envelope")
}

fn build_trade_events() -> Vec<EventEnvelope> {
    let symbol = symbol();
    (0..EVENTS)
        .map(|index| {
            let ts = BASE_NS + (index as i128) * MS;
            let price_value = format!("50000.{}", index % 10);
            let side = if index % 2 == 0 {
                TickSide::Buy
            } else {
                TickSide::Sell
            };
            envelope(
                index as u64 + 1,
                ts,
                MarketEvent::TradeTick(TradeTick {
                    symbol: symbol.clone(),
                    timestamp: stamps(ts),
                    price: price(&price_value),
                    quantity: qty("0.5"),
                    side,
                    trade_id: format!("t-{index}"),
                }),
            )
        })
        .collect()
}

fn build_book_events() -> Vec<EventEnvelope> {
    let symbol = symbol();
    let mut events = Vec::with_capacity(EVENTS);
    let snapshot_ts = BASE_NS;
    let snapshot = OrderBookSnapshot::new(
        symbol.clone(),
        stamps(snapshot_ts),
        vec![
            OrderBookLevel::new(price("50000.0"), qty("2.0")),
            OrderBookLevel::new(price("49999.0"), qty("3.0")),
            OrderBookLevel::new(price("49998.0"), qty("4.0")),
        ],
        vec![
            OrderBookLevel::new(price("50000.5"), qty("1.5")),
            OrderBookLevel::new(price("50001.0"), qty("2.0")),
            OrderBookLevel::new(price("50002.0"), qty("2.5")),
        ],
        Some(100),
    )
    .expect("snapshot");
    events.push(envelope(
        1,
        snapshot_ts,
        MarketEvent::OrderBookSnapshot(snapshot),
    ));

    for index in 1..EVENTS {
        let ts = BASE_NS + (index as i128) * MS;
        let update_id = 100 + index as u64;
        let bid_price = format!("50000.{}", index % 5);
        let bid_qty = format!("{}", 1 + index % 3);
        let ask_qty = format!("{}", 1 + index % 4);
        let delta = OrderBookDelta::new(
            symbol.clone(),
            stamps(ts),
            vec![OrderBookLevel::new(price(&bid_price), qty(&bid_qty))],
            vec![OrderBookLevel::new(price("50000.5"), qty(&ask_qty))],
            update_id,
            update_id,
            update_id - 1,
        )
        .expect("delta");
        events.push(envelope(
            index as u64 + 1,
            ts,
            MarketEvent::OrderBookDelta(delta),
        ));
    }
    events
}

fn config() -> FeatureConfig {
    FeatureConfig::new(FeatureInterval::S1)
        .with_depth_levels(5)
        .with_funding_window(30)
        .with_cross_venue_window(20)
}

fn bench_engine(c: &mut Criterion) {
    let trade_events = build_trade_events();
    let book_events = build_book_events();

    let mut group = c.benchmark_group("feature_engine");
    group.throughput(Throughput::Elements(EVENTS as u64));

    group.bench_function("trade_tick_1000", |bench| {
        bench.iter_batched(
            || FeatureEngine::new(config()).expect("engine"),
            |mut engine| {
                let mut bars = 0_usize;
                for event in &trade_events {
                    bars += engine.on_envelope(event).expect("event").len();
                }
                bars += engine.finish().expect("finish").len();
                black_box(bars)
            },
            BatchSize::SmallInput,
        );
    });

    group.bench_function("book_delta_1000", |bench| {
        bench.iter_batched(
            || FeatureEngine::new(config()).expect("engine"),
            |mut engine| {
                let mut bars = 0_usize;
                for event in &book_events {
                    bars += engine.on_envelope(event).expect("event").len();
                }
                bars += engine.finish().expect("finish").len();
                black_box(bars)
            },
            BatchSize::SmallInput,
        );
    });

    group.finish();

    let mut batch_group = c.benchmark_group("compute_batch");
    batch_group.throughput(Throughput::Elements(EVENTS as u64));
    batch_group.bench_function("trade_tick_1000", |bench| {
        bench.iter(|| black_box(compute_batch(&trade_events, config()).expect("batch")));
    });
    batch_group.bench_function("book_delta_1000", |bench| {
        bench.iter(|| black_box(compute_batch(&book_events, config()).expect("batch")));
    });
    batch_group.finish();
}

criterion_group!(benches, bench_engine);
criterion_main!(benches);
