//! Real Criterion measurements for L2 book updates (no fabricated numbers).

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use quant_core::{
    decimal_from_str, EventTimestamps, InstrumentId, MarketType, Price, Quantity, VenueId,
};
use quant_events::{OrderBookDelta, OrderBookLevel, OrderBookSnapshot};
use quant_orderbook::L2OrderBook;
use std::hint::black_box;

fn instrument() -> InstrumentId {
    InstrumentId::new(
        VenueId::new("binance").expect("valid"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("valid")
}

fn stamps() -> EventTimestamps {
    EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("valid")
}

fn initial_snapshot(depth: usize) -> OrderBookSnapshot {
    let bids = (0..depth)
        .map(|i| {
            OrderBookLevel::new(
                Price::new(
                    decimal_from_str("60000").expect("decimal")
                        - decimal_from_str(&format!("{i}.00")).expect("decimal"),
                ),
                Quantity::new(decimal_from_str("1.000").expect("decimal")),
            )
        })
        .collect();
    let asks = (0..depth)
        .map(|i| {
            OrderBookLevel::new(
                Price::new(
                    decimal_from_str("60000.01").expect("decimal")
                        + decimal_from_str(&format!("{i}.00")).expect("decimal"),
                ),
                Quantity::new(decimal_from_str("1.000").expect("decimal")),
            )
        })
        .collect();
    OrderBookSnapshot::new(instrument(), stamps(), bids, asks, Some(1000)).expect("valid")
}

fn deltas(count: u64, depth: usize) -> Vec<OrderBookDelta> {
    (1..=count)
        .map(|i| {
            let levels = (0..depth)
                .map(|j| {
                    OrderBookLevel::new(
                        Price::new(
                            decimal_from_str("60000").expect("decimal")
                                - decimal_from_str(&format!("{j}.00")).expect("decimal"),
                        ),
                        Quantity::new(
                            decimal_from_str(&format!("{}.{}", i % 9, j % 9)).expect("decimal"),
                        ),
                    )
                })
                .collect();
            OrderBookDelta::new(
                instrument(),
                stamps(),
                levels,
                vec![],
                1000 + i,
                1000 + i,
                1000 + i - 1,
            )
            .expect("valid")
        })
        .collect()
}

fn bench_apply_delta(c: &mut Criterion) {
    let snapshot = initial_snapshot(100);
    let deltas = deltas(200, 4);
    let mut group = c.benchmark_group("l2_orderbook");
    group.bench_function("apply_delta_4_levels", |b| {
        b.iter_batched(
            || {
                let mut book = L2OrderBook::new(instrument());
                book.apply_snapshot(&snapshot).expect("snapshot");
                book
            },
            |mut book| {
                for delta in &deltas {
                    black_box(book.apply_delta(delta).expect("apply"));
                }
                black_box(book)
            },
            BatchSize::SmallInput,
        )
    });
    group.finish();
}

fn bench_snapshot_rebuild(c: &mut Criterion) {
    let snapshot = initial_snapshot(500);
    c.bench_function("apply_snapshot_500_levels", |b| {
        b.iter_batched(
            || L2OrderBook::new(instrument()),
            |mut book| {
                book.apply_snapshot(&snapshot).expect("snapshot");
                black_box(book)
            },
            BatchSize::SmallInput,
        )
    });
}

criterion_group!(benches, bench_apply_delta, bench_snapshot_rebuild);
criterion_main!(benches);
