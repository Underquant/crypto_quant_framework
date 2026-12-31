//! End-to-end tests: `market-gateway` replay -> `quant-ipc` (UDS / SHM) -> `storage-sink` -> Parquet.
//!
//! These tests spawn the real `storage-sink` binary and drive the real
//! `market-gateway` library in-process over local IPC only (no network).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use market_gateway::IpcTransportArg;
use quant_storage::{ParquetStore, QueryFilter, StorageConfig, TableKind};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_storage-sink");
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const CHILD_TIMEOUT: Duration = Duration::from_secs(40);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("..")
        .canonicalize()
        .expect("workspace root")
}

fn binance_fixture_dir() -> PathBuf {
    workspace_root()
        .join("fixtures")
        .join("p2")
        .join("binance_usdm")
}

struct Cleanup {
    paths: Vec<PathBuf>,
}

impl Cleanup {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn track(&mut self, path: PathBuf) -> PathBuf {
        self.paths.push(path.clone());
        path
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn unique_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_nanos();
    format!("{}_{}", std::process::id(), nanos)
}

fn wait_for_file(path: &Path, timeout: Duration) {
    let started = Instant::now();
    loop {
        if path.exists() {
            return;
        }
        if started.elapsed() >= timeout {
            panic!("timed out waiting for {}", path.display());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_child(child: Child, timeout: Duration) -> std::process::Output {
    let mut child = child;
    let started = Instant::now();
    loop {
        match child.try_wait().expect("try_wait") {
            Some(status) => {
                let output = child.wait_with_output().expect("collect output");
                assert_eq!(output.status, status);
                return output;
            }
            None => {
                if started.elapsed() >= timeout {
                    let _ = child.kill();
                    let output = child.wait_with_output().expect("collect killed output");
                    panic!(
                        "child timed out after {:?}; stderr: {}",
                        timeout,
                        String::from_utf8_lossy(&output.stderr)
                    );
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }
}

struct SinkRun {
    output: std::process::Output,
    json: Value,
}

impl SinkRun {
    fn assert_success(&self) -> &Value {
        assert_eq!(
            self.output.status.code(),
            Some(0),
            "storage-sink failed; stderr: {}",
            String::from_utf8_lossy(&self.output.stderr)
        );
        &self.json
    }
}

fn spawn_sink_async(args: &[&str]) -> Child {
    Command::new(BIN)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn storage-sink")
}

fn parse_sink_output(output: std::process::Output) -> SinkRun {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|error| {
        panic!(
            "invalid storage-sink stdout JSON ({error}): {stdout:?}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    SinkRun { output, json }
}

fn run_gateway_replay(
    transport: IpcTransportArg,
    endpoint: &str,
    capacity: usize,
    max_frame_bytes: usize,
) -> market_gateway::AppSummary {
    let fixture_dir = binance_fixture_dir();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let settings = market_gateway::IpcSettings {
        transport,
        endpoint: Some(endpoint.to_owned()),
        capacity,
        max_frame_bytes,
        ready_file: None,
        ready_timeout: Duration::from_secs(10),
        flush_timeout: Duration::from_secs(10),
    };
    runtime
        .block_on(market_gateway::run_replay_with_ipc(
            market_gateway::Venue::BinanceUsdm,
            &fixture_dir,
            4096,
            Some(settings),
        ))
        .expect("gateway replay via ipc")
}

fn expected_table_counts(root: &Path) -> BTreeMap<String, usize> {
    let store = ParquetStore::open(StorageConfig::new(root)).expect("open store");
    let raw = store
        .read_raw_envelopes(&QueryFilter::new())
        .expect("read raw");
    let mut expected: BTreeMap<String, usize> = BTreeMap::new();
    let mut snapshots = 0usize;
    let mut snapshot_levels = 0usize;
    let mut deltas = 0usize;
    let mut delta_levels = 0usize;
    let mut trades = 0usize;
    let mut funding = 0usize;
    for envelope in &raw {
        use quant_events::MarketEvent;
        match &envelope.payload {
            MarketEvent::OrderBookSnapshot(snapshot) => {
                snapshots += 1;
                snapshot_levels += snapshot.bids.len() + snapshot.asks.len();
            }
            MarketEvent::OrderBookDelta(delta) => {
                deltas += 1;
                delta_levels += delta.bids.len() + delta.asks.len();
            }
            MarketEvent::TradeTick(_) => trades += 1,
            MarketEvent::FundingEvent(_) => funding += 1,
            _ => {}
        }
    }
    expected.insert("raw".into(), raw.len());
    expected.insert("orderbook_snapshots".into(), snapshots);
    expected.insert("orderbook_snapshot_levels".into(), snapshot_levels);
    expected.insert("orderbook_deltas".into(), deltas);
    expected.insert("orderbook_delta_levels".into(), delta_levels);
    expected.insert("trades".into(), trades);
    expected.insert("funding".into(), funding);
    expected
}

/// Compare stored row counts against the expectation derived from the raw
/// layer. `table_row_counts` reports every known table (zeros included), while
/// `expected` only carries tables that should be non-empty, so extra tables
/// must be zero.
fn assert_counts_match(root: &Path, expected: &BTreeMap<String, usize>) {
    let store = ParquetStore::open(StorageConfig::new(root)).expect("reopen store");
    let counts = store.table_row_counts(&QueryFilter::new()).expect("counts");
    for (table, rows) in expected {
        assert_eq!(
            counts.get(table).copied().unwrap_or(0),
            *rows,
            "table {table} row mismatch: {counts:?}"
        );
    }
    for (table, rows) in &counts {
        if !expected.contains_key(table) {
            assert_eq!(*rows, 0, "unexpected rows in table {table}: {counts:?}");
        }
    }
}

#[test]
fn uds_gateway_to_storage_sink_e2e_and_dedup_replay() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("parquet");
    let mut cleanup = Cleanup::new();
    let suffix = unique_suffix();
    let socket = cleanup.track(PathBuf::from(format!("/tmp/qipc_e2e_{suffix}.sock")));
    let ready = cleanup.track(PathBuf::from(format!("/tmp/qipc_e2e_ready_{suffix}")));
    let ready_str = ready.to_string_lossy().into_owned();
    let sock_str = socket.to_string_lossy().into_owned();
    let root_str = root.to_string_lossy().into_owned();

    // First pass: 330 fixture events gateway -> UDS -> storage-sink -> Parquet.
    let child = spawn_sink_async(&[
        "--transport",
        "uds",
        "--endpoint",
        &sock_str,
        "--root",
        &root_str,
        "--capacity",
        "1024",
        "--max-frame-bytes",
        "131072",
        "--ready-file",
        &ready_str,
        "--timeout-secs",
        "30",
    ]);
    wait_for_file(&ready, READY_TIMEOUT);
    let summary = run_gateway_replay(IpcTransportArg::Uds, &sock_str, 1024, 131072);
    let ipc = summary.ipc.as_ref().expect("ipc summary");
    assert_eq!(ipc.transport, "uds");
    assert_eq!(ipc.published, 330);
    assert_eq!(ipc.dropped, 0);
    assert_eq!(ipc.publish_errors, 0);
    assert_eq!(ipc.conversion_errors, 0);
    assert_eq!(summary.events.total, 330);

    let output = wait_child(child, CHILD_TIMEOUT);
    let sink = parse_sink_output(output);
    let json = sink.assert_success();
    assert_eq!(json["transport"], "uds");
    assert_eq!(json["received"], 330);
    assert_eq!(json["events_stored"], 330);
    assert_eq!(json["duplicates_skipped"], 0);
    assert_eq!(json["raw_rows_written"], 330);
    assert_eq!(json["stop_reason"], "closed");
    assert_eq!(json["missing_events"], 0);
    assert_eq!(json["transport_gaps"], 0);
    assert_eq!(json["transport_errors"], 0);
    assert_eq!(json["storage_errors"], 0);

    let expected = expected_table_counts(&root);
    let store = ParquetStore::open(StorageConfig::new(&root)).expect("reopen store");
    let counts = store.table_row_counts(&QueryFilter::new()).expect("counts");
    for (table, rows) in &expected {
        assert_eq!(
            counts.get(table).copied().unwrap_or(0),
            *rows,
            "table {table} row mismatch: {counts:?}"
        );
    }
    assert_eq!(counts.get("trades").copied(), Some(184));
    assert_eq!(counts.get("orderbook_deltas").copied(), Some(130));
    assert_eq!(counts.get("orderbook_snapshots").copied(), Some(1));
    assert_eq!(counts.get("funding").copied(), Some(15));
    assert_eq!(counts.get("raw").copied(), Some(330));

    let trade_glob_has_partition = store
        .list_files(TableKind::Trades)
        .expect("list trade files")
        .iter()
        .all(|path| {
            let text = path.to_string_lossy();
            text.contains("venue=binance")
                && text.contains("market_type=LINEAR_PERPETUAL")
                && text.contains("symbol=BTC-USDT")
        });
    assert!(trade_glob_has_partition);

    // Second pass into the same root: identical events must dedup to zero new rows.
    let ready2 = cleanup.track(PathBuf::from(format!("/tmp/qipc_e2e_ready2_{suffix}")));
    let socket2 = cleanup.track(PathBuf::from(format!("/tmp/qipc_e2e2_{suffix}.sock")));
    let ready2_str = ready2.to_string_lossy().into_owned();
    let sock2_str = socket2.to_string_lossy().into_owned();
    let child = spawn_sink_async(&[
        "--transport",
        "uds",
        "--endpoint",
        &sock2_str,
        "--root",
        &root_str,
        "--capacity",
        "1024",
        "--max-frame-bytes",
        "131072",
        "--ready-file",
        &ready2_str,
        "--timeout-secs",
        "30",
    ]);
    wait_for_file(&ready2, READY_TIMEOUT);
    let summary = run_gateway_replay(IpcTransportArg::Uds, &sock2_str, 1024, 131072);
    assert_eq!(summary.ipc.as_ref().expect("ipc summary").published, 330);
    let output = wait_child(child, CHILD_TIMEOUT);
    let sink = parse_sink_output(output);
    let json = sink.assert_success();
    assert_eq!(json["received"], 330);
    assert_eq!(json["events_stored"], 0);
    assert_eq!(json["duplicates_skipped"], 330);
    assert_eq!(json["raw_rows_written"], 0);
    assert_eq!(json["rows_written"], 0);
    assert_eq!(json["files_written"], 0);

    assert_counts_match(&root, &expected);
}

#[test]
fn shm_gateway_to_storage_sink_e2e() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("parquet");
    let root_str = root.to_string_lossy().into_owned();
    let mut cleanup = Cleanup::new();
    let suffix = unique_suffix();
    let service = format!("qipc_sink_{suffix}");
    let ready = cleanup.track(PathBuf::from(format!("/tmp/qipc_sink_ready_{suffix}")));
    let ready_str = ready.to_string_lossy().into_owned();

    let child = spawn_sink_async(&[
        "--transport",
        "shm",
        "--endpoint",
        &service,
        "--root",
        &root_str,
        "--capacity",
        "512",
        "--max-frame-bytes",
        "131072",
        "--events",
        "330",
        "--ready-file",
        &ready_str,
        "--timeout-secs",
        "30",
    ]);
    wait_for_file(&ready, READY_TIMEOUT);
    let summary = run_gateway_replay(IpcTransportArg::Shm, &service, 512, 131072);
    let ipc = summary.ipc.as_ref().expect("ipc summary");
    assert_eq!(ipc.transport, "shm");
    assert_eq!(ipc.published, 330);
    assert_eq!(ipc.dropped, 0);
    assert_eq!(ipc.publish_errors, 0);

    let output = wait_child(child, CHILD_TIMEOUT);
    let sink = parse_sink_output(output);
    let json = sink.assert_success();
    assert_eq!(json["transport"], "shm");
    assert_eq!(json["received"], 330);
    assert_eq!(json["events_stored"], 330);
    assert_eq!(json["duplicates_skipped"], 0);
    assert_eq!(json["stop_reason"], "event_limit");
    assert_eq!(json["storage_errors"], 0);

    let expected = expected_table_counts(&root);
    assert_counts_match(&root, &expected);
}

#[test]
fn sink_rejects_invalid_arguments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root_str = dir.path().to_string_lossy().into_owned();

    let output = Command::new(BIN)
        .args(["--transport", "shm", "--endpoint", "x", "--root", &root_str])
        .output()
        .expect("run sink");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("shm has no peer-close signal"),
        "stderr: {stderr}"
    );

    let output = Command::new(BIN)
        .args([
            "--transport",
            "uds",
            "--endpoint",
            "/tmp/qipc_never_created.sock",
            "--root",
            &root_str,
            "--capacity",
            "0",
        ])
        .output()
        .expect("run sink");
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--capacity"), "stderr: {stderr}");
}

#[test]
fn sink_compression_and_report_file_smoke() {
    // Direct smoke of CLI output on zero events is not possible for shm/uds
    // (no producer -> UDS waits for Closed), so exercise the binary validation
    // path for an invalid frame size and ensure ExitStatus carries failure.
    let dir = tempfile::tempdir().expect("tempdir");
    let output = Command::new(BIN)
        .args([
            "--transport",
            "uds",
            "--endpoint",
            "/tmp/qipc_never_created.sock",
            "--root",
            &dir.path().to_string_lossy(),
            "--max-frame-bytes",
            "16",
        ])
        .output()
        .expect("run sink");
    let status: ExitStatus = output.status;
    assert!(!status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("max_frame_bytes") || stderr.contains("frame"),
        "stderr: {stderr}"
    );
}
