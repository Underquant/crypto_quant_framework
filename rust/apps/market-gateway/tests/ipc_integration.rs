//! End-to-end IPC tests for the `market-gateway` binary and `IpcOutput`.
//!
//! All tests are local and deterministic: they replay recorded public fixtures
//! and use in-process ring, shared memory or Unix domain sockets only. No
//! network access is required.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use market_gateway::IpcOutput;
use quant_core::{InstrumentId, MarketType, VenueId};
use quant_events::{
    Candle, EventTimestamps, MarketEvent, Price, Quantity, TickSide, TimestampNs, TradeTick,
};
use quant_ipc::{
    DropReason, IpcError, PublishOutcome, ReceivedEvent, RingTransport, ShmTransport, Transport,
    TransportConfig, TransportKind, TransportSubscriber, UdsTransport,
};
use serde_json::Value;

/// Expected event count for the Binance USD-M fixture.
const BINANCE_EVENTS: usize = 330;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

fn binary() -> &'static str {
    env!("CARGO_BIN_EXE_market-gateway")
}

fn binance_fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .join("fixtures")
        .join("p2")
        .join("binance_usdm")
}

fn unique_suffix() -> String {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}_{id}_{nanos}", std::process::id())
}

/// Temporary file path (ready file / socket path) removed on drop.
struct TempPath {
    path: PathBuf,
}

impl TempPath {
    fn new(prefix: &str, extension: &str) -> Self {
        let path = std::env::temp_dir().join(format!("{prefix}_{}.{extension}", unique_suffix()));
        let _ = fs::remove_file(&path);
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn as_str(&self) -> &str {
        self.path.to_str().expect("utf-8 temporary path")
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn gateway_command(args: &[&str]) -> Command {
    let mut command = Command::new(binary());
    command
        .args([
            "--venue",
            "binance-usdm",
            "--fixture-dir",
            binance_fixture_dir().to_str().expect("utf-8 fixture dir"),
        ])
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn parse_stdout_json(output: &Output) -> Value {
    let stdout = String::from_utf8(output.stdout.clone()).expect("utf-8 stdout");
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        1,
        "stdout must be exactly one JSON line, got {lines:?}"
    );
    serde_json::from_str(lines[0]).expect("stdout JSON")
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "gateway failed with {:?}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_gateway_stderr_has(output: &Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(needle),
        "stderr must mention {needle:?}, got:\n{stderr}"
    );
}

/// Payload kinds observed on the IPC transport.
#[derive(Debug, Default)]
struct KindCounts {
    snapshots: usize,
    deltas: usize,
    trades: usize,
    funding: usize,
    other: usize,
}

impl KindCounts {
    fn record(&mut self, event: &MarketEvent) {
        match event {
            MarketEvent::OrderBookSnapshot(_) => self.snapshots += 1,
            MarketEvent::OrderBookDelta(_) => self.deltas += 1,
            MarketEvent::TradeTick(_) => self.trades += 1,
            MarketEvent::FundingEvent(_) => self.funding += 1,
            _ => self.other += 1,
        }
    }

    fn assert_binance_fixture_kinds(&self) {
        assert!(self.snapshots >= 1, "missing snapshots: {self:?}");
        assert!(self.deltas >= 1, "missing deltas: {self:?}");
        assert!(self.trades >= 1, "missing trades: {self:?}");
        assert!(self.funding >= 1, "missing funding: {self:?}");
        assert_eq!(self.other, 0, "unexpected payload kinds: {self:?}");
    }
}

/// Assert a contiguous transport sequence `1..=expected`, zero gaps, and that
/// envelope sequence numbers match the transport sequence numbers.
fn assert_contiguous(events: &[ReceivedEvent], expected: usize) {
    assert_eq!(events.len(), expected, "unexpected event count");
    let mut kinds = KindCounts::default();
    for (index, event) in events.iter().enumerate() {
        let expected_seq = index as u64 + 1;
        assert_eq!(
            event.transport_seq, expected_seq,
            "transport sequence must be contiguous from 1"
        );
        assert_eq!(
            event.missing_before, 0,
            "no transport gaps expected at seq {expected_seq}"
        );
        assert_eq!(
            event.envelope.sequence, expected_seq,
            "gateway envelope sequence must match the transport sequence"
        );
        kinds.record(&event.envelope.payload);
    }
    kinds.assert_binance_fixture_kinds();
}

#[test]
fn ring_cli_publishes_and_drains_all_fixture_events() {
    let output = gateway_command(&[
        "--ipc-transport",
        "ring",
        "--ipc-capacity",
        "4096",
        "--ipc-max-frame-bytes",
        "131072",
    ])
    .output()
    .expect("spawn market-gateway");
    assert_success(&output);
    let json = parse_stdout_json(&output);

    assert_eq!(json["venue"], "binance_usdm");
    assert_eq!(json["mode"], "fixture_replay");
    assert_eq!(json["events"]["total"], BINANCE_EVENTS as u64);
    assert_eq!(json["queue"]["dropped"], 0);

    let ipc = &json["ipc"];
    assert_eq!(ipc["transport"], "ring");
    assert!(
        ipc.get("endpoint").is_none(),
        "ring summary has no endpoint"
    );
    assert_eq!(ipc["published"], BINANCE_EVENTS as u64);
    assert_eq!(ipc["dropped"], 0);
    assert_eq!(ipc["publish_errors"], 0);
    assert_eq!(ipc["conversion_errors"], 0);
    assert_eq!(ipc["transport_errors"], 0);
    assert_eq!(ipc["received"], BINANCE_EVENTS as u64);
    assert_eq!(ipc["missing_events"], 0);
    assert_eq!(ipc["transport_gaps"], 0);
    assert_eq!(ipc["decode_errors"], 0);
    assert_eq!(ipc["closed"], true);
    assert!(ipc.get("flush_error").is_none());
    // The ring transport is zero-copy, so no payload bytes are counted.
    assert_eq!(ipc["bytes_published"], 0);
}

#[test]
fn without_ipc_flags_the_summary_has_no_ipc_field() {
    let output = gateway_command(&[]).output().expect("spawn market-gateway");
    assert_success(&output);
    let json = parse_stdout_json(&output);
    assert!(
        json.get("ipc").is_none(),
        "summary must omit `ipc` when no transport is configured: {json}"
    );
    assert_eq!(json["events"]["total"], BINANCE_EVENTS as u64);
}

#[test]
fn uds_two_process_delivers_all_fixture_events_in_order() {
    let socket = TempPath::new("qipc_gw", "sock");
    let config = TransportConfig::new(4096, 131_072).expect("transport config");
    let mut transport = UdsTransport::bind(socket.path(), config).expect("bind uds socket");
    let mut subscriber = transport.subscriber().expect("uds subscriber");

    let child = gateway_command(&[
        "--ipc-transport",
        "uds",
        "--ipc-endpoint",
        socket.as_str(),
        "--ipc-capacity",
        "4096",
        "--ipc-max-frame-bytes",
        "131072",
    ])
    .spawn()
    .expect("spawn market-gateway");

    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        match subscriber.recv_timeout(Duration::from_millis(50)) {
            Ok(Some(event)) => received.push(event),
            Ok(None) => {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for UDS events; got {} of {BINANCE_EVENTS}",
                    received.len()
                );
            }
            Err(IpcError::Closed) => break,
            Err(error) => panic!("uds receive failed: {error}"),
        }
    }

    let output = child.wait_with_output().expect("wait for gateway");
    assert_success(&output);
    let json = parse_stdout_json(&output);
    assert_eq!(json["events"]["total"], BINANCE_EVENTS as u64);
    let ipc = &json["ipc"];
    assert_eq!(ipc["transport"], "uds");
    assert_eq!(ipc["endpoint"], socket.as_str());
    assert_eq!(ipc["published"], BINANCE_EVENTS as u64);
    assert_eq!(ipc["dropped"], 0);
    assert_eq!(ipc["publish_errors"], 0);
    assert_eq!(ipc["conversion_errors"], 0);
    assert_eq!(ipc["transport_errors"], 0);
    assert!(ipc["bytes_published"].as_u64().expect("bytes") > 0);
    assert!(ipc.get("received").is_none(), "uds has no internal drainer");
    assert!(ipc.get("flush_error").is_none());

    assert_contiguous(&received, BINANCE_EVENTS);
    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.received, BINANCE_EVENTS as u64);
    assert_eq!(subscriber_metrics.missing_events, 0);
    assert_eq!(subscriber_metrics.transport_gaps, 0);
    assert_eq!(subscriber_metrics.decode_errors, 0);
    assert_eq!(subscriber_metrics.errors, 0);
}

#[test]
fn shm_two_process_delivers_all_fixture_events_in_order() {
    let service = format!("qipc_gw_{}", unique_suffix());
    // Shared memory preallocates `capacity * (max_frame_bytes + header)` per
    // publisher, so this test trades depth for a small footprint; 512 frames
    // is far more than the 330 fixture events.
    let config = TransportConfig::new(512, 131_072).expect("transport config");
    let mut transport = ShmTransport::new(&service, config).expect("open shm service");
    // The subscriber must exist before the gateway publishes anything.
    let mut subscriber = transport.subscriber().expect("shm subscriber");

    let ready = TempPath::new("qipc_gw_ready", "flag");
    fs::write(ready.path(), b"ready").expect("write ready file");

    let child = gateway_command(&[
        "--ipc-transport",
        "shm",
        "--ipc-endpoint",
        &service,
        "--ipc-ready-file",
        ready.as_str(),
        "--ipc-ready-timeout-secs",
        "10",
        "--ipc-capacity",
        "512",
        "--ipc-max-frame-bytes",
        "131072",
    ])
    .spawn()
    .expect("spawn market-gateway");

    let mut received = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(20);
    while received.len() < BINANCE_EVENTS && Instant::now() < deadline {
        match subscriber.recv_timeout(Duration::from_millis(250)) {
            Ok(Some(event)) => received.push(event),
            Ok(None) => {}
            Err(error) => panic!("shm receive failed: {error}"),
        }
    }

    let output = child.wait_with_output().expect("wait for gateway");
    assert_success(&output);
    let json = parse_stdout_json(&output);
    assert_eq!(json["events"]["total"], BINANCE_EVENTS as u64);
    let ipc = &json["ipc"];
    assert_eq!(ipc["transport"], "shm");
    assert_eq!(ipc["endpoint"], service);
    assert_eq!(ipc["published"], BINANCE_EVENTS as u64);
    assert_eq!(ipc["dropped"], 0);
    assert_eq!(ipc["publish_errors"], 0);
    assert_eq!(ipc["conversion_errors"], 0);
    assert_eq!(ipc["transport_errors"], 0);
    assert!(ipc["bytes_published"].as_u64().expect("bytes") > 0);
    assert!(ipc.get("received").is_none(), "shm has no internal drainer");
    assert!(ipc.get("flush_error").is_none());

    assert_contiguous(&received, BINANCE_EVENTS);
    let subscriber_metrics = subscriber.metrics();
    assert_eq!(subscriber_metrics.received, BINANCE_EVENTS as u64);
    assert_eq!(subscriber_metrics.missing_events, 0);
    assert_eq!(subscriber_metrics.transport_gaps, 0);
    assert_eq!(subscriber_metrics.decode_errors, 0);
}

#[test]
fn shm_without_endpoint_is_rejected() {
    let output = gateway_command(&["--ipc-transport", "shm"])
        .output()
        .expect("spawn market-gateway");
    assert!(!output.status.success(), "missing endpoint must fail");
    assert_gateway_stderr_has(&output, "--ipc-endpoint");
    assert!(
        output.stdout.is_empty(),
        "failed runs must not print a summary"
    );
}

#[test]
fn uds_with_blank_endpoint_is_rejected() {
    let output = gateway_command(&["--ipc-transport", "uds", "--ipc-endpoint", "  "])
        .output()
        .expect("spawn market-gateway");
    assert!(!output.status.success(), "blank endpoint must fail");
    assert_gateway_stderr_has(&output, "--ipc-endpoint");
}

#[test]
fn zero_ipc_capacity_is_rejected() {
    let output = gateway_command(&["--ipc-transport", "ring", "--ipc-capacity", "0"])
        .output()
        .expect("spawn market-gateway");
    assert!(!output.status.success(), "zero ipc capacity must fail");
    assert_gateway_stderr_has(&output, "--ipc-capacity");
}

#[test]
fn too_small_ipc_frame_budget_is_rejected() {
    let output = gateway_command(&["--ipc-transport", "ring", "--ipc-max-frame-bytes", "16"])
        .output()
        .expect("spawn market-gateway");
    assert!(!output.status.success(), "tiny frame budget must fail");
    assert_gateway_stderr_has(&output, "max_frame_bytes");
}

#[test]
fn missing_ready_file_times_out() {
    let ready = TempPath::new("qipc_gw_absent", "flag");
    let output = gateway_command(&[
        "--ipc-transport",
        "ring",
        "--ipc-ready-file",
        ready.as_str(),
        "--ipc-ready-timeout-secs",
        "0",
    ])
    .output()
    .expect("spawn market-gateway");
    assert!(!output.status.success(), "missing ready file must fail");
    assert_gateway_stderr_has(&output, "ready file");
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

fn trade_event(trade_id: &str) -> MarketEvent {
    MarketEvent::TradeTick(TradeTick {
        symbol: symbol(),
        timestamp: EventTimestamps::from_exchange_ms(1_700_000_000_000).expect("timestamp"),
        price: Price::from_str_exact("42000.00").expect("price"),
        quantity: Quantity::from_str_exact("0.5").expect("quantity"),
        side: TickSide::Buy,
        trade_id: trade_id.to_owned(),
    })
}

/// Candle whose `open_time` is after `close_time`, i.e. invalid.
fn invalid_candle() -> MarketEvent {
    MarketEvent::Candle(Candle {
        symbol: symbol(),
        open_time: TimestampNs::from_epoch_ms(1_700_000_060_000).expect("open_time"),
        close_time: TimestampNs::from_epoch_ms(1_700_000_000_000).expect("close_time"),
        interval: "1m".to_owned(),
        open: Price::from_str_exact("42000.00").expect("open"),
        high: Price::from_str_exact("42100.00").expect("high"),
        low: Price::from_str_exact("41900.00").expect("low"),
        close: Price::from_str_exact("42050.00").expect("close"),
        volume: Quantity::from_str_exact("1").expect("volume"),
        quote_volume: None,
        trade_count: None,
        is_closed: true,
    })
}

#[test]
fn ring_output_counts_drops_and_sequences_deterministically() {
    let config = TransportConfig::new(1, 4096).expect("transport config");
    let mut transport = RingTransport::new(config).expect("ring transport");
    let publisher = transport.publisher().expect("ring publisher");
    let mut subscriber = transport.subscriber().expect("ring subscriber");
    let mut output = IpcOutput::from_publisher(Box::new(publisher), TransportKind::Ring, None);

    // Capacity is one and the subscriber is intentionally not drained yet.
    assert_eq!(
        output
            .publish_event(&trade_event("t-1"))
            .expect("first publish"),
        PublishOutcome::Delivered
    );
    assert_eq!(
        output
            .publish_event(&trade_event("t-2"))
            .expect("second publish"),
        PublishOutcome::Dropped(DropReason::QueueFull),
        "full ring must drop the newest event explicitly"
    );
    assert_eq!(
        output.next_sequence(),
        3,
        "every attempt consumes a sequence"
    );

    // Conversion failures are counted, consume a sequence, and send nothing.
    let error = output
        .publish_event(&invalid_candle())
        .expect_err("invalid candle must fail conversion");
    assert!(
        matches!(error, IpcError::InvalidEvent(_)),
        "unexpected error: {error:?}"
    );
    assert_eq!(output.next_sequence(), 4);

    // The delivered event is intact; the dropped one left only a sequence gap.
    let first = subscriber
        .try_recv()
        .expect("receive first")
        .expect("first event");
    assert_eq!(first.transport_seq, 1);
    assert_eq!(first.missing_before, 0);
    assert_eq!(first.envelope.sequence, 1);
    assert!(subscriber.try_recv().expect("empty ring").is_none());

    // With room again, the next event is delivered and exposes the skipped ids.
    assert_eq!(
        output
            .publish_event(&trade_event("t-4"))
            .expect("fourth publish"),
        PublishOutcome::Delivered
    );
    let fourth = subscriber
        .try_recv()
        .expect("receive fourth")
        .expect("fourth event");
    assert_eq!(fourth.transport_seq, 3);
    assert_eq!(fourth.missing_before, 1);
    assert_eq!(fourth.envelope.sequence, 4);

    let summary = output.finish_summary(Duration::from_secs(1));
    assert_eq!(summary.transport, "ring");
    assert!(summary.endpoint.is_none());
    assert_eq!(summary.published, 2);
    assert_eq!(summary.dropped, 1);
    assert_eq!(summary.publish_errors, 0);
    assert_eq!(summary.conversion_errors, 1);
    assert_eq!(summary.transport_errors, 0);
    assert!(summary.flush_error.is_none());
    assert!(
        summary.received.is_none(),
        "ring drainer metrics come from finish()"
    );

    let metrics = output.metrics();
    assert_eq!(metrics.published, 2);
    assert_eq!(metrics.dropped, 1);
    assert_eq!(metrics.received, 2);
    assert_eq!(metrics.missing_events, 1);
    assert_eq!(metrics.transport_gaps, 1);
    assert_eq!(metrics.decode_errors, 0);
    assert_eq!(metrics.errors, 0);
    assert_eq!(metrics.dropped, summary.dropped);

    drop(output);
    assert!(
        matches!(subscriber.try_recv(), Err(IpcError::Closed)),
        "dropping the output must close the ring"
    );
}
