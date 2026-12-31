//! Golden-fixture regression test for `fixtures/p6`.
//!
//! `fixtures/p6/scenario.json` is self-contained (embedded events); `events.jsonl` and
//! the two chunk files hold the same events for streaming/chunked replay verification.

use std::path::PathBuf;

use quant_backtest::{load_events_jsonl, parse_events_jsonl, BacktestResult, Scenario};

const EXPECTED_REPLAY_HASH: &str = "c6370382d9acc7d3d5ec07cffec6d9b8";

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../fixtures/p6")
}

#[test]
fn fixture_scenario_matches_golden_result() {
    let dir = fixture_dir();
    let scenario = Scenario::from_json_file(dir.join("scenario.json")).expect("scenario");
    let result = scenario.run().expect("run scenario");
    let golden_text = std::fs::read_to_string(dir.join("golden_result.json")).expect("golden");
    let golden: BacktestResult = serde_json::from_str(&golden_text).expect("parse golden");
    assert_eq!(result, golden);
    assert_eq!(result.replay_hash, EXPECTED_REPLAY_HASH);

    // Explicit hand-computed economics for the fixture.
    assert_eq!(result.final_cash.to_string(), "9803.859775000");
    assert_eq!(result.final_equity.to_string(), "10007.859775000");
    assert_eq!(result.fills.len(), 3);
    assert_eq!(result.fills[0].price.to_string(), "100.05");
    assert_eq!(result.fills[0].fee.to_string(), "0.050025000");
    assert_eq!(result.fills[1].kind, quant_backtest::FillKind::Funding);
    assert_eq!(result.fills[1].realized_pnl.to_string(), "-0.0210000");
    assert_eq!(result.fills[1].ts_ns, 1_728_028_800_000_000_000);
    assert_eq!(result.fills[2].price.to_string(), "96.00");
    assert!(result.fills[2].is_maker);
    assert_eq!(result.fills[2].fee.to_string(), "0.019200000");
    assert_eq!(result.orders.len(), 3);
    assert_eq!(result.orders[0].status.as_str(), "FILLED");
    assert_eq!(result.orders[1].status.as_str(), "FILLED");
    assert_eq!(result.orders[2].status.as_str(), "CANCELED");
    assert_eq!(
        result.orders[2].cancel_reason,
        Some(quant_backtest::CancelReason::BacktestEnd)
    );
    assert_eq!(result.final_positions.len(), 1);
    assert_eq!(result.final_positions[0].quantity.to_string(), "2.000");
    // Weighted average `(100.05 + 96.00) / 2 = 98.025`; compare numerically so decimal
    // scale/trailing-zero differences in the serialized form do not matter.
    assert_eq!(
        result.final_positions[0].entry_price,
        quant_core::decimal_from_str("98.025").expect("decimal")
    );
    assert_eq!(result.metrics.total_fees.to_string(), "0.069225000");
    assert_eq!(result.metrics.total_funding_pnl.to_string(), "-0.0210000");

    // Same events supplied as JSONL are equivalent.
    let mut from_jsonl = scenario.clone();
    from_jsonl.events = load_events_jsonl(dir.join("events.jsonl")).expect("events.jsonl");
    assert_eq!(from_jsonl.run().expect("run jsonl"), golden);

    // Concatenating the two chunk files yields the identical replay.
    let chunk_a = std::fs::read_to_string(dir.join("events_chunk_a.jsonl")).expect("chunk a");
    let chunk_b = std::fs::read_to_string(dir.join("events_chunk_b.jsonl")).expect("chunk b");
    let chunked_events =
        parse_events_jsonl(&format!("{chunk_a}{chunk_b}")).expect("chunked events");
    assert_eq!(chunked_events.len(), scenario.events.len());
    let mut chunked = scenario.clone();
    chunked.events = chunked_events;
    assert_eq!(chunked.run().expect("run chunked"), golden);
}
