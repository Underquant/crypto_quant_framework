//! Criterion benchmarks for the `quant-storage` write/read hot paths.
//!
//! Groups:
//! - `event_id`: deterministic id derivation for a trade envelope.
//! - `standardize_trade`: conversion of one trade envelope into typed rows and
//!   an Arrow record batch (`convert_envelope` + `build_batch`).
//! - `write_read_1000_trades`: write 1000 trade envelopes to a fresh temporary
//!   root (raw + standardized layers, dedup enabled) and read them back.
//!
//! Run with a short measurement window:
//!
//! ```text
//! cargo bench -p quant-storage --bench storage_bench -- --warm-up-time 1 --measurement-time 2
//! ```

use std::hint::black_box;
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion, Throughput};
use quant_core::{MarketType, VenueId};
use quant_events::{
    EventEnvelope, EventTimestamps, InstrumentId, MarketEvent, Price, Quantity, TickSide,
    TimestampNs, TradeTick,
};
use quant_storage::{
    build_batch, convert_envelope, event_id, ParquetStore, QueryFilter, Row, StorageConfig,
    TableKind,
};
use rust_decimal::Decimal;

const BENCH_EVENTS: usize = 1000;
const SAMPLE_SIZE: usize = 20;

fn trade_envelope(sequence: u64) -> EventEnvelope {
    let instrument = InstrumentId::new(
        VenueId::new("binance").expect("valid venue"),
        "BTC",
        "USDT",
        MarketType::LinearPerpetual,
        "BTCUSDT",
    )
    .expect("valid instrument");
    let exchange_ns = 1_700_000_000_000_000_000_i128 + i128::from(sequence) * 1_000_000;
    let timestamps = EventTimestamps::new(
        Some(TimestampNs::from_epoch_ns(exchange_ns)),
        TimestampNs::from_epoch_ns(exchange_ns + 500_000),
        TimestampNs::from_epoch_ns(exchange_ns + 700_000),
        u128::from(sequence) * 1_000,
    );
    let price = Decimal::from(42_000) + Decimal::new(i64::try_from(sequence % 100).unwrap_or(0), 2);
    let quantity = Decimal::new(123 + i64::try_from(sequence % 50).unwrap_or(0), 4);
    let payload = MarketEvent::TradeTick(TradeTick {
        symbol: instrument,
        timestamp: timestamps,
        price: Price::new(price),
        quantity: Quantity::new(quantity),
        side: if sequence % 2 == 0 {
            TickSide::Buy
        } else {
            TickSide::Sell
        },
        trade_id: format!("t-{sequence}"),
    });
    EventEnvelope::new(sequence, timestamps, payload).expect("valid trade envelope")
}

fn bench_event_id(c: &mut Criterion) {
    let envelope = trade_envelope(1);
    let mut group = c.benchmark_group("event_id");
    group.bench_function("trade_tick", |b| {
        b.iter(|| event_id(black_box(&envelope)));
    });
    group.finish();
}

fn bench_standardize_trade(c: &mut Criterion) {
    let envelope = trade_envelope(1);
    let id = event_id(&envelope);
    let mut group = c.benchmark_group("standardize_trade");
    group.bench_function("convert_envelope_and_build_batch", |b| {
        b.iter(|| {
            let records =
                convert_envelope(black_box(&envelope), black_box(&id), true).expect("convert");
            let trade_row = records
                .iter()
                .find(|record| record.table == TableKind::Trades)
                .map(|record| record.row.clone())
                .expect("trade row present");
            let batch = build_batch(TableKind::Trades, &[trade_row]).expect("trade batch");
            let raw_row = records
                .iter()
                .find(|record| record.table == TableKind::Raw)
                .map(|record| record.row.clone())
                .expect("raw row present");
            let raw_batch = build_batch(TableKind::Raw, &[raw_row]).expect("raw batch");
            black_box((batch.num_rows(), raw_batch.num_rows(), records.len()))
        });
    });
    group.finish();
}

fn bench_write_read_1000_trades(c: &mut Criterion) {
    let envelopes: Vec<EventEnvelope> = (1..=BENCH_EVENTS as u64).map(trade_envelope).collect();
    let mut group = c.benchmark_group("write_read_1000_trades");
    group.sample_size(SAMPLE_SIZE);
    group.throughput(Throughput::Elements(BENCH_EVENTS as u64));
    group.bench_function("append_flush_read_trades", |b| {
        b.iter(|| {
            let dir = tempfile::tempdir().expect("temporary storage root");
            let config = StorageConfig::new(dir.path());
            let mut store = ParquetStore::open(config).expect("open store");
            let report = store
                .append_envelopes(black_box(&envelopes))
                .expect("append + flush 1000 trades");
            assert_eq!(report.events_stored, BENCH_EVENTS);
            assert_eq!(report.duplicates_skipped, 0);
            let trades = store
                .read_table(TableKind::Trades, &QueryFilter::new())
                .expect("read trades back");
            assert_eq!(trades.rows, BENCH_EVENTS);
            let raw = store
                .read_table(TableKind::Raw, &QueryFilter::new())
                .expect("read raw back");
            assert_eq!(raw.rows, BENCH_EVENTS);
            black_box((
                report.files_written,
                report.total_rows_written(),
                trades.rows,
            ))
        });
    });
    group.finish();
}

fn bench_convert_rows_only(c: &mut Criterion) {
    let envelope = trade_envelope(1);
    let id = event_id(&envelope);
    let mut group = c.benchmark_group("standardize_trade");
    group.bench_function("convert_envelope_only", |b| {
        b.iter(|| {
            let records =
                convert_envelope(black_box(&envelope), black_box(&id), true).expect("convert");
            black_box(records.len())
        });
    });
    group.bench_function("build_batch_from_rows", |b| {
        let records = convert_envelope(&envelope, &id, true).expect("convert");
        let rows: Vec<Row> = records.into_iter().map(|record| record.row).collect();
        b.iter(|| {
            let batch = build_batch(TableKind::Trades, &[rows[1].clone()]).expect("trade batch");
            black_box(batch.num_rows())
        });
    });
    group.finish();
}

fn configured_criterion() -> Criterion {
    Criterion::default()
        .sample_size(SAMPLE_SIZE)
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2))
}

criterion_group! {
    name = benches;
    config = configured_criterion();
    targets = bench_event_id, bench_standardize_trade, bench_convert_rows_only, bench_write_read_1000_trades
}
criterion_main!(benches);
