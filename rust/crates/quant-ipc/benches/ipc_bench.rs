//! Criterion benchmarks for `quant-ipc` hot paths.
//!
//! These measure the in-process building blocks only; cross-process
//! throughput, latency percentiles, RSS and drop behaviour are measured by
//! `apps/ipc-bench` (see `docs/p3/BENCH.md` for recorded results).
//!
//! - `ring_roundtrip_trade`: publish + receive a batch of trade-sized
//!   envelopes through the bounded SPSC ring (zero-copy move, no encoding);
//! - `codec_*`: MessagePack frame payload encode/decode for a trade envelope
//!   and 20-level / 1000-level L2 snapshots;
//! - `signal_gate_gap_snapshot_cycle`: `GapEvent` suppression followed by
//!   snapshot recovery through `SignalGate`.

use std::hint::black_box;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use quant_core::{InstrumentId, MarketType, TimestampNs, VenueId};
use quant_events::{
    EventEnvelope, EventTimestamps, GapAction, GapEvent, MarketEvent, OrderBookLevel,
    OrderBookSnapshot, Price, Quantity, TickSide, TradeTick,
};
use quant_ipc::{
    decode_envelope, encode_envelope, RingTransport, SignalGate, SignalGateConfig, Transport,
    TransportConfig, TransportPublisher, TransportSubscriber,
};

const SAMPLE_SIZE: usize = 20;
const MAX_FRAME_BYTES: usize = 1024 * 1024;
const RING_BATCH: usize = 1024;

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

fn stamps() -> EventTimestamps {
    EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("timestamps")
}

fn trade_envelope() -> EventEnvelope {
    let event = MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: stamps(),
        price: Price::from_str_exact("42000.50").expect("price"),
        quantity: Quantity::from_str_exact("0.0123").expect("quantity"),
        side: TickSide::Buy,
        trade_id: "1234567890".to_owned(),
    });
    EventEnvelope::new(1, stamps(), event).expect("envelope")
}

fn snapshot_envelope(levels: usize) -> EventEnvelope {
    let bids: Vec<OrderBookLevel> = (0..levels)
        .map(|i| {
            OrderBookLevel::new(
                Price::from_str_exact(&format!("{:.2}", 42_000.0 - i as f64)).expect("bid price"),
                Quantity::from_str_exact("1.2345").expect("bid qty"),
            )
        })
        .collect();
    let asks: Vec<OrderBookLevel> = (0..levels)
        .map(|i| {
            OrderBookLevel::new(
                Price::from_str_exact(&format!("{:.2}", 42_001.0 + i as f64)).expect("ask price"),
                Quantity::from_str_exact("1.2345").expect("ask qty"),
            )
        })
        .collect();
    let snapshot =
        OrderBookSnapshot::new(symbol(), stamps(), bids, asks, Some(1)).expect("snapshot");
    EventEnvelope::new(1, stamps(), MarketEvent::OrderBookSnapshot(snapshot)).expect("envelope")
}

fn bench_ring_roundtrip(criterion: &mut Criterion) {
    let mut group = criterion.benchmark_group("ring_roundtrip_trade");
    group.sample_size(SAMPLE_SIZE);
    group.throughput(Throughput::Elements(RING_BATCH as u64));

    let config = TransportConfig::new(RING_BATCH * 2, 4096).expect("ring config");
    let mut transport = RingTransport::new(config).expect("ring transport");
    let mut publisher = transport.publisher().expect("publisher");
    let mut subscriber = transport.subscriber().expect("subscriber");
    let base = trade_envelope();

    group.bench_function("publish_and_receive", |bencher| {
        bencher.iter(|| {
            for _ in 0..RING_BATCH {
                let outcome = publisher
                    .publish(base.clone())
                    .expect("ring publish must not error");
                assert!(
                    outcome.is_delivered(),
                    "ring must not drop with 2x capacity"
                );
            }
            for _ in 0..RING_BATCH {
                let event = subscriber
                    .try_recv()
                    .expect("ring receive must not error")
                    .expect("ring must deliver every published frame");
                black_box(event);
            }
        });
    });
    group.finish();
}

fn bench_codec(criterion: &mut Criterion) {
    let trade = trade_envelope();
    let trade_bytes = encode_envelope(&trade, MAX_FRAME_BYTES).expect("encode trade");
    let snapshot_20 = snapshot_envelope(20);
    let snapshot_20_bytes =
        encode_envelope(&snapshot_20, MAX_FRAME_BYTES).expect("encode snapshot");
    let snapshot_1000 = snapshot_envelope(1000);
    let snapshot_1000_bytes =
        encode_envelope(&snapshot_1000, MAX_FRAME_BYTES).expect("encode snapshot");

    let mut group = criterion.benchmark_group("codec");
    group.sample_size(SAMPLE_SIZE);

    group.bench_function("encode_trade", |bencher| {
        bencher.iter(|| {
            black_box(encode_envelope(black_box(&trade), MAX_FRAME_BYTES).expect("encode"))
        });
    });
    group.bench_function("decode_trade", |bencher| {
        bencher.iter(|| {
            black_box(decode_envelope(black_box(&trade_bytes), MAX_FRAME_BYTES).expect("decode"))
        });
    });
    group.bench_function("encode_snapshot_20_levels", |bencher| {
        bencher.iter(|| {
            black_box(encode_envelope(black_box(&snapshot_20), MAX_FRAME_BYTES).expect("encode"))
        });
    });
    group.bench_function("decode_snapshot_20_levels", |bencher| {
        bencher.iter(|| {
            black_box(
                decode_envelope(black_box(&snapshot_20_bytes), MAX_FRAME_BYTES).expect("decode"),
            )
        });
    });
    group.bench_function("encode_snapshot_1000_levels", |bencher| {
        bencher.iter(|| {
            black_box(encode_envelope(black_box(&snapshot_1000), MAX_FRAME_BYTES).expect("encode"))
        });
    });
    group.bench_function("decode_snapshot_1000_levels", |bencher| {
        bencher.iter(|| {
            black_box(
                decode_envelope(black_box(&snapshot_1000_bytes), MAX_FRAME_BYTES).expect("decode"),
            )
        });
    });
    group.finish();
}

fn bench_signal_gate(criterion: &mut Criterion) {
    let symbol = symbol();
    let gap = MarketEvent::Gap(GapEvent {
        symbol: symbol.clone(),
        expected_sequence: 100,
        received_sequence: 105,
        missing_count: 5,
        detected_at: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("timestamp"),
        action: GapAction::InvalidateBookAndSuspendSignals,
    });
    let snapshot = MarketEvent::OrderBookSnapshot(
        OrderBookSnapshot::new(symbol.clone(), stamps(), Vec::new(), Vec::new(), Some(110))
            .expect("snapshot"),
    );
    let batch = 64u64;

    let mut group = criterion.benchmark_group("signal_gate_gap_snapshot_cycle");
    group.sample_size(SAMPLE_SIZE);
    group.throughput(Throughput::Elements(batch));

    group.bench_function("observe_gap_and_snapshot", |bencher| {
        bencher.iter(|| {
            let mut gate = SignalGate::with_config(SignalGateConfig::default());
            for _ in 0..batch {
                let suppressed = gate.observe(black_box(&gap));
                assert!(!suppressed.is_empty());
                assert!(gate.is_suppressed(&symbol));
                let resumed = gate.observe(black_box(&snapshot));
                assert!(!resumed.is_empty());
                assert!(gate.is_allowed(&symbol));
            }
            black_box(gate.observed_events());
        });
    });
    group.finish();
}

criterion_group!(
    benches,
    bench_ring_roundtrip,
    bench_codec,
    bench_signal_gate
);
criterion_main!(benches);
