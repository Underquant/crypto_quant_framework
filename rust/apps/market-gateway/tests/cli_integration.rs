//! End-to-end replay tests for the `market-gateway` CLI library.

use std::path::{Path, PathBuf};

use market_gateway::{run_cli, run_replay, AppSummary, Cli, Venue};

fn fixture_dir(venue: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("fixtures")
        .join("p2")
        .join(venue)
}

fn assert_common(summary: &AppSummary, venue: &str) {
    assert_eq!(summary.mode, "fixture_replay");
    assert_eq!(summary.venue, venue);
    assert_eq!(
        summary.queue.dropped, 0,
        "generous queue must not drop fixtures"
    );
    assert_eq!(
        summary.events.total, summary.queue.published,
        "every published event must reach the consumer"
    );
    assert!(summary.events.total > 0);
}

#[tokio::test]
async fn binance_fixture_replay_synchronises_from_recorded_public_data() {
    let dir = fixture_dir("binance_usdm");
    let summary = run_replay(Venue::BinanceUsdm, &dir, 4096)
        .await
        .expect("binance replay");
    assert_common(&summary, "binance_usdm");
    assert!(
        summary.events.order_book_snapshots >= 1,
        "replay must emit the synchronised snapshot: {summary:?}"
    );
    assert!(
        summary.events.order_book_deltas >= 1,
        "aligned fixture must apply recorded depth deltas: {summary:?}"
    );
    assert_eq!(
        summary.events.gap_events, 0,
        "recorded depth chain is contiguous and snapshot-aligned: {summary:?}"
    );
    assert!(
        summary.events.trade_ticks >= 1,
        "recorded public aggTrade/trade stream must map to TradeTick: {summary:?}"
    );
}

#[tokio::test]
async fn hyperliquid_fixture_replay_emits_snapshots_trades_and_funding() {
    let dir = fixture_dir("hyperliquid");
    let summary = run_replay(Venue::Hyperliquid, &dir, 4096)
        .await
        .expect("hyperliquid replay");
    assert_common(&summary, "hyperliquid");
    assert!(
        summary.events.order_book_snapshots >= 1,
        "REST l2Book and/or WS l2Book must emit snapshots: {summary:?}"
    );
    assert!(
        summary.events.trade_ticks >= 1,
        "recorded trades channel must map to TradeTick: {summary:?}"
    );
    assert!(
        summary.events.funding_events >= 1,
        "recorded activeAssetCtx must map to FundingEvent: {summary:?}"
    );
    assert_eq!(summary.events.gap_events, 0);
}

#[tokio::test]
async fn cli_fixture_replay_path_works_for_both_venues() {
    let binance = run_cli(Cli {
        venue: Venue::BinanceUsdm,
        symbols: None,
        fixture_dir: Some(fixture_dir("binance_usdm")),
        duration_secs: 0,
        queue_capacity: 4096,
        ipc_transport: None,
        ipc_endpoint: None,
        ipc_capacity: 1024,
        ipc_max_frame_bytes: quant_ipc::DEFAULT_MAX_FRAME_BYTES,
        ipc_ready_file: None,
        ipc_ready_timeout_secs: 10,
        ipc_flush_timeout_secs: 5,
    })
    .await
    .expect("binance cli replay");
    assert_common(&binance, "binance_usdm");
    assert!(binance.ipc.is_none());

    let hyperliquid = run_cli(Cli {
        venue: Venue::Hyperliquid,
        symbols: None,
        fixture_dir: Some(fixture_dir("hyperliquid")),
        duration_secs: 0,
        queue_capacity: 4096,
        ipc_transport: None,
        ipc_endpoint: None,
        ipc_capacity: 1024,
        ipc_max_frame_bytes: quant_ipc::DEFAULT_MAX_FRAME_BYTES,
        ipc_ready_file: None,
        ipc_ready_timeout_secs: 10,
        ipc_flush_timeout_secs: 5,
    })
    .await
    .expect("hyperliquid cli replay");
    assert_common(&hyperliquid, "hyperliquid");
    assert!(hyperliquid.ipc.is_none());
}

#[tokio::test]
async fn missing_fixture_directory_is_an_error_not_a_panic() {
    let dir = fixture_dir("does-not-exist");
    let result = run_replay(Venue::Hyperliquid, &dir, 16).await;
    assert!(result.is_err(), "missing fixture directory must fail");
}
