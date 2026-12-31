//! Criterion benchmarks for the Hyperliquid market-data hot path.
//!
//! Inputs come from the recorded public fixtures in `fixtures/p2/hyperliquid`:
//! - `parse_l2book_ws`: recorded `l2Book` frame -> `parse_ws_message` ->
//!   `l2book_to_snapshot` (exact-decimal parsing, sorting, validation);
//! - `apply_snapshot_replacement`: repeatedly replacing an `L2OrderBook`
//!   configured with `SequencePolicy::HyperliquidSnapshotOnly`.

use std::fs;
use std::hint::black_box;
use std::path::{Path, PathBuf};
use std::time::Duration;

use criterion::{criterion_group, criterion_main, Criterion};
use quant_hyperliquid::{
    l2book_to_snapshot, normalize_perp_coin, parse_ws_message, rest_l2book_to_snapshot,
    unwrap_recorded_ws_line, HyperliquidWsMessage, MessageContext,
};
use quant_orderbook::{L2OrderBook, SequencePolicy};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/p2/hyperliquid")
}

/// Collect `l2Book` frames as raw JSON text (the shape the gateway parses).
fn recorded_l2book_frames() -> Vec<String> {
    let dir = fixture_dir();
    let mut frames = Vec::new();
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut paths: Vec<PathBuf> = entries
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("ws_") && name.ends_with(".jsonl"))
            })
            .collect();
        paths.sort();
        for path in paths {
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Ok(payload) = unwrap_recorded_ws_line(line) else {
                    continue;
                };
                if payload.get("channel").and_then(|v| v.as_str()) == Some("l2Book") {
                    frames.push(payload.to_string());
                }
            }
        }
    }
    if frames.is_empty() {
        // Fallback: wrap the recorded REST l2Book body in a WebSocket envelope.
        let rest = fs::read_to_string(dir.join("rest_l2book_BTC.json"))
            .expect("recorded REST l2Book fixture must exist");
        frames.push(format!(r#"{{"channel":"l2Book","data":{rest}}}"#));
    }
    frames
}

fn bench_parse_l2book(criterion: &mut Criterion) {
    let symbol = normalize_perp_coin("BTC").expect("BTC");
    let frames = recorded_l2book_frames();
    // Validate once so the benchmark measures only parse + convert.
    for frame in &frames {
        let HyperliquidWsMessage::L2Book(message) =
            parse_ws_message(frame).expect("recorded l2Book frame parses")
        else {
            panic!("frame is not an l2Book message");
        };
        l2book_to_snapshot(&message, &symbol, &MessageContext).expect("recorded frame converts");
    }
    criterion.bench_function("parse_l2book_ws", |bencher| {
        bencher.iter(|| {
            for frame in &frames {
                let HyperliquidWsMessage::L2Book(message) =
                    parse_ws_message(black_box(frame)).expect("l2Book parses")
                else {
                    panic!("frame is not an l2Book message");
                };
                let snapshot = l2book_to_snapshot(&message, &symbol, &MessageContext)
                    .expect("l2Book converts");
                black_box(snapshot);
            }
        });
    });
}

fn bench_apply_snapshot_replacement(criterion: &mut Criterion) {
    let symbol = normalize_perp_coin("BTC").expect("BTC");
    let rest_text = fs::read_to_string(fixture_dir().join("rest_l2book_BTC.json"))
        .expect("recorded REST l2Book fixture must exist");
    let rest_json: serde_json::Value =
        serde_json::from_str(&rest_text).expect("REST l2Book fixture is JSON");
    let snapshot = rest_l2book_to_snapshot(&rest_json, &symbol, &MessageContext)
        .expect("recorded REST l2Book converts");
    let mut book =
        L2OrderBook::with_policy(symbol.clone(), SequencePolicy::HyperliquidSnapshotOnly);
    book.apply_snapshot(&snapshot).expect("baseline applies");
    criterion.bench_function("apply_snapshot_replacement", |bencher| {
        bencher.iter(|| {
            book.apply_snapshot(black_box(&snapshot))
                .expect("replacement applies");
            black_box(book.best_bid());
            black_box(book.best_ask());
        });
    });
}

fn bench_config() -> Criterion {
    Criterion::default()
        .sample_size(20)
        .warm_up_time(Duration::from_millis(300))
        .measurement_time(Duration::from_secs(1))
}

criterion_group! {
    name = hyperliquid_benches;
    config = bench_config();
    targets = bench_parse_l2book, bench_apply_snapshot_replacement
}
criterion_main!(hyperliquid_benches);
