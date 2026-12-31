//! Criterion benchmarks for the Binance USD-M public market-data adapter.
//!
//! Both benchmarks run against the real recorded fixture in
//! `fixtures/p2/binance_usdm` (no synthetic numbers are reported):
//!
//! - `parse_depth_update`: decodes the recorded `depthUpdate` frames from
//!   `ws_stream.jsonl` (JSON parse → `DepthUpdateEvent` → validated
//!   `OrderBookDelta` with four-basis timestamps);
//! - `apply_synced_delta`: applies the recorded, `pu`-chained delta sequence to
//!   a fresh `L2OrderBook` seeded from the recorded REST snapshot.
//!
//! Sample sizes are kept small so the suite finishes quickly on a laptop.
//! Setup errors are surfaced with `expect` (the benchmark never swallows them).

use std::hint::black_box;
use std::path::PathBuf;

use criterion::{criterion_group, criterion_main, BatchSize, Criterion};
use quant_binance::{
    depth_snapshot_from_rest, depth_to_delta, parse_ws_message, BinanceWsMessage, MessageContext,
    SymbolIndex,
};
use quant_core::{InstrumentId, TimestampNs};
use quant_events::{OrderBookDelta, OrderBookSnapshot};
use quant_orderbook::{ApplyOutcome, L2OrderBook};
use serde_json::Value;

struct Fixture {
    instrument: InstrumentId,
    snapshot: OrderBookSnapshot,
    depth_frames: Vec<String>,
    deltas: Vec<OrderBookDelta>,
}

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/p2/binance_usdm")
}

fn context_from_recv_ns(recv_ns: i64) -> MessageContext {
    let _ = recv_ns;
    let receive = TimestampNs::from_epoch_ms(1_700_000_000_000).expect("valid ms timestamp");
    MessageContext {
        receive_ts_ns: receive,
        processing_ts_ns: receive,
        monotonic_ns: 0,
    }
}

fn load_fixture() -> Fixture {
    let dir = fixture_dir();
    let exchange_text = std::fs::read_to_string(dir.join("rest_exchange_info.json"))
        .expect("fixtures/p2/binance_usdm/rest_exchange_info.json must exist");
    let exchange: Value =
        serde_json::from_str(&exchange_text).expect("rest_exchange_info.json must be valid JSON");
    let index = SymbolIndex::from_exchange_info(&exchange).expect("exchangeInfo must parse");

    let depth_text = std::fs::read_to_string(dir.join("rest_depth_BTCUSDT.json"))
        .expect("fixtures/p2/binance_usdm/rest_depth_BTCUSDT.json must exist");
    let depth_json: Value =
        serde_json::from_str(&depth_text).expect("rest_depth_BTCUSDT.json must be valid JSON");
    let instrument = index
        .instrument("BTCUSDT")
        .expect("BTCUSDT must be indexed from exchangeInfo")
        .clone();
    let snapshot = depth_snapshot_from_rest(
        &depth_json,
        &instrument,
        &context_from_recv_ns(1_700_000_000_000),
    )
    .expect("recorded REST depth snapshot must parse");

    let ws_text = std::fs::read_to_string(dir.join("ws_stream.jsonl"))
        .expect("fixtures/p2/binance_usdm/ws_stream.jsonl must exist");
    let mut depth_frames = Vec::new();
    let mut deltas: Vec<OrderBookDelta> = Vec::new();
    let mut first_recv_ns: Option<i128> = None;

    for line in ws_text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let record: Value = serde_json::from_str(line).expect("fixture line must be valid JSON");
        let frame = record.get("msg").unwrap_or(&record);
        let recv_ns = record
            .get("recv_ts_ns")
            .and_then(Value::as_i64)
            .expect("recorded frame must carry recv_ts_ns");
        let baseline = *first_recv_ns.get_or_insert(i128::from(recv_ns));
        let ctx = MessageContext {
            receive_ts_ns: TimestampNs::from_epoch_ns(i128::from(recv_ns)),
            processing_ts_ns: TimestampNs::from_epoch_ns(i128::from(recv_ns)),
            monotonic_ns: u128::try_from(i128::from(recv_ns) - baseline).unwrap_or(0),
        };
        let frame_text = frame.to_string();
        let Ok(BinanceWsMessage::Depth(event)) = parse_ws_message(&frame_text) else {
            continue;
        };
        let delta = depth_to_delta(&event, &instrument, &ctx).expect("fixture depth delta");
        deltas.push(delta);
        depth_frames.push(frame_text);
    }

    // Only deltas strictly after the recorded snapshot baseline can be applied;
    // keep the first one that overlaps the snapshot window (official rule) and
    // the contiguous `pu` chain that follows.
    let baseline = snapshot.sequence.expect("snapshot has lastUpdateId");
    let first_kept = deltas
        .iter()
        .position(|delta| delta.last_update_id > baseline)
        .expect("fixture must contain deltas after the snapshot baseline");
    let chained: Vec<OrderBookDelta> = deltas[first_kept..]
        .iter()
        .enumerate()
        .take_while(|(offset, delta)| {
            if *offset == 0 {
                delta.first_update_id <= baseline.saturating_add(1)
            } else {
                delta.prev_update_id == deltas[first_kept + offset - 1].last_update_id
            }
        })
        .map(|(_, delta)| delta.clone())
        .collect();
    let expected_kept = deltas.len() - first_kept;
    assert_eq!(
        chained.len(),
        expected_kept,
        "recorded delta chain after the snapshot must be contiguous"
    );
    assert!(
        !depth_frames.is_empty(),
        "fixture must contain depth frames"
    );
    assert!(
        !chained.is_empty(),
        "fixture must contain applicable deltas"
    );

    Fixture {
        instrument,
        snapshot,
        depth_frames,
        deltas: chained,
    }
}

fn parse_depth_update(c: &mut Criterion) {
    let fixture = load_fixture();
    let frames = &fixture.depth_frames;
    let instrument = &fixture.instrument;
    let ctx = context_from_recv_ns(1_700_000_000_000);
    c.bench_function("binance/parse_depth_update", |b| {
        b.iter(|| {
            let mut applied = 0_usize;
            for frame in frames {
                let message = parse_ws_message(black_box(frame)).expect("fixture frame parses");
                let BinanceWsMessage::Depth(event) = message else {
                    continue;
                };
                let delta = depth_to_delta(&event, instrument, &ctx).expect("fixture delta");
                applied += black_box(delta).bids.len();
            }
            applied
        });
    });
}

fn apply_synced_delta(c: &mut Criterion) {
    let fixture = load_fixture();
    let snapshot = &fixture.snapshot;
    let deltas = &fixture.deltas;
    let symbol = &fixture.instrument;
    c.bench_function("binance/apply_synced_delta", |b| {
        b.iter_batched(
            || {
                let mut book = L2OrderBook::new(symbol.clone());
                book.apply_snapshot(snapshot)
                    .expect("fixture snapshot applies to a fresh book");
                book
            },
            |mut book| {
                let mut applied = 0_usize;
                for delta in deltas {
                    let outcome = book
                        .apply_delta(black_box(delta))
                        .expect("fixture delta applies");
                    assert!(
                        matches!(outcome, ApplyOutcome::Applied),
                        "fixture delta chain must stay contiguous, got {outcome:?}"
                    );
                    applied += 1;
                }
                black_box((book.last_update_id(), applied))
            },
            BatchSize::SmallInput,
        );
    });
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(20);
    targets = parse_depth_update, apply_synced_delta
}
criterion_main!(benches);
